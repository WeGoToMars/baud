//! Screen thumbnails, read into `AppState::thumbnail` when the UI asks (the guest's tools
//! status is a cached facet, `AppState::guest`). Thumbnails are cheap for the UI to ask for and
//! careful with the server: one fetch per VM at a time, none for a VM that isn't running, none
//! sooner than [`MIN_INTERVAL`] after the last, and a growing pause after each failure.

use std::sync::Arc;
use std::time::{Duration, Instant};

use baud_core::{Error, GuestToolsKind, ObjectRef, PowerState, Thumbnail};

use crate::Shared;
use crate::vm::{Facet, VmRecord};

/// The shortest time between two thumbnail fetches of one VM, however often the UI asks.
pub const MIN_INTERVAL: Duration = Duration::from_secs(5);
/// The pause after the first failed fetch; it doubles with each further failure.
const FIRST_BACKOFF: Duration = Duration::from_secs(15);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// What a connection's platform can tell about guests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestSupport {
    pub kind: GuestToolsKind,
    pub thumbnails: bool,
}

/// What the engine knows about one VM's screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailView {
    /// The latest picture. Kept through empty answers and failures.
    pub image: Option<Thumbnail>,
    /// Why the last fetch failed, if it did.
    pub error: Option<String>,
    /// Failures in a row.
    pub failures: u32,
    /// No fetch starts before this, however often the UI asks.
    pub retry_at: Instant,
}

fn backoff(failures: u32) -> Duration {
    FIRST_BACKOFF
        .saturating_mul(1 << failures.saturating_sub(1).min(8))
        .min(MAX_BACKOFF)
}

pub(crate) fn no_guest() -> Error {
    Error::Unsupported {
        what: "guest status",
    }
}

/// Fetches a new thumbnail of `vm` unless one is on its way, the VM isn't running, the
/// platform has none, or the last fetch was too recent (or failed too recently).
pub(crate) fn request_thumbnail(shared: &Arc<Shared>, vm: ObjectRef) {
    let Some(session) = shared.session(vm.conn) else {
        return;
    };
    if !session.guest().is_some_and(|g| g.has_thumbnails())
        || shared.power_of(&vm) != Some(PowerState::On)
    {
        return;
    }
    let now = Instant::now();
    // Check and mark in one transition, so two quick requests start one fetch.
    let start = |r: &mut VmRecord| r.view().wants(Facet::Thumbnail, now);
    let Some(ticket) = shared.begin_read(&session, &vm, Facet::Thumbnail, start) else {
        return;
    };
    let s = session.clone();
    shared.spawn_for(&s, async move {
        let result = match session.guest() {
            Some(guest) => guest.thumbnail(&vm).await,
            None => Err(no_guest()),
        };
        let done = Instant::now();
        ticket.finish(|_, r| {
            let view = r.view_mut().thumbnail.get_or_insert(ThumbnailView {
                image: None,
                error: None,
                failures: 0,
                retry_at: now,
            });
            match result {
                Ok(image) => {
                    if image.is_some() {
                        view.image = image;
                    }
                    view.error = None;
                    view.failures = 0;
                    view.retry_at = done + MIN_INTERVAL;
                }
                Err(e) => {
                    view.error = Some(e.user_message());
                    view.failures += 1;
                    view.retry_at = done + backoff(view.failures);
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use baud_core::ObjectKind;

    use super::*;
    use crate::Command;
    use crate::tests::{demo, wait_for};

    #[test]
    fn thumbnails_fetch_once_at_a_time_skip_stopped_vms_and_back_off() {
        let (engine, rx, mock, conn) = demo();
        let on = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
        let off = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");

        // A burst of asks starts one fetch; asking again right after it lands starts none.
        for _ in 0..5 {
            engine.dispatch(Command::Load(on.clone(), Facet::Thumbnail));
        }
        let s = wait_for(&rx, |s| {
            !s.loading(&on, Facet::Thumbnail) && s.thumbnail(&on).is_some_and(|v| v.image.is_some())
        });
        let image = s.thumbnail(&on).unwrap().image.clone().unwrap();
        assert_eq!((image.width, image.height), baud_core::mock::DEMO_SCREEN);
        engine.dispatch(Command::Load(on.clone(), Facet::Thumbnail));
        engine.dispatch(Command::Load(off.clone(), Facet::Thumbnail));
        // Each ask decides at once: a fetch it started would show as loading or be counted.
        let s = engine.snapshot();
        assert!(!s.loading(&on, Facet::Thumbnail) && s.thumbnail(&off).is_none());
        assert_eq!(
            mock.guest_calls().1,
            1,
            "one fetch for the burst, none within the interval, none while off"
        );

        // A failure keeps the last picture and pauses further fetches.
        mock.fail_guest(true);
        let vm2 = ObjectRef::new(conn, ObjectKind::Vm, "vm-ubuntu-26");
        engine.dispatch(Command::Load(vm2.clone(), Facet::Thumbnail));
        let s = wait_for(&rx, |s| {
            s.thumbnail(&vm2).is_some_and(|v| v.error.is_some())
        });
        let v = &s.thumbnail(&vm2).unwrap();
        assert_eq!(v.failures, 1);
        assert!(v.retry_at >= Instant::now() + Duration::from_secs(14));
        engine.dispatch(Command::Load(vm2.clone(), Facet::Thumbnail));
        assert!(!engine.snapshot().loading(&vm2, Facet::Thumbnail));
        assert_eq!(mock.guest_calls().1, 2, "backing off");
    }
}
