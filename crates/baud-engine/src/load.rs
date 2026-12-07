//! Reading a VM's facets into its view: `Command::Load`, and the rereads after a change. One
//! read of each facet per VM at a time, held by a ticket that the view shows as loading; a
//! reply for a read superseded since, or for a VM found again, changes nothing.

use std::sync::Arc;
use std::time::Instant;

use baud_core::{ObjectRef, PowerState};

use crate::connection::Session;
use crate::state::{Cached, VmView};
use crate::vm::{Facet, Guard, Ticket, VmRecord};
use crate::{Shared, boot, guest, network, no_media, snapshots};

/// A read of one facet, started: its ticket, and the VM's power state when it started.
pub(crate) struct Read {
    ticket: Ticket,
    power: PowerState,
}

impl Read {
    /// Starts reading `facet` of `vm` if `go` (seeing its record) agrees, superseding a read
    /// of it on its way.
    pub(crate) fn start(
        shared: &Arc<Shared>,
        session: &Session,
        vm: &ObjectRef,
        facet: Facet,
        go: impl FnOnce(&VmRecord) -> bool,
    ) -> Option<Self> {
        let mut power = PowerState::Unknown;
        let ticket = shared.begin_read(session, vm, facet, |r| {
            power = r.summary().power;
            go(r)
        })?;
        Some(Self { ticket, power })
    }

    /// Keeps the answer where `cell` says, if this read is still current.
    pub(crate) fn keep<T>(
        self,
        result: baud_core::Result<T>,
        cell: fn(&mut VmView) -> &mut Option<Cached<T>>,
    ) {
        let cached = Cached {
            result: result.map_err(|e| e.user_message()),
            at: Instant::now(),
            power: self.power,
        };
        self.ticket
            .finish(|_, r| *cell(r.view_mut()) = Some(cached));
    }
}

/// `Command::Load`: reads `facet` of `vm` if its view wants it now ([`VmView::wants`]). The UI
/// asks every time it draws an open section without a fresh answer, so this is cheap to repeat.
pub(crate) fn request(shared: &Arc<Shared>, vm: ObjectRef, facet: Facet) {
    match facet {
        Facet::History => return crate::read_history(shared, vm, false),
        Facet::Thumbnail => return guest::request_thumbnail(shared, vm),
        Facet::Usage => return,
        Facet::Permissions
        | Facet::Boot
        | Facet::Media
        | Facet::Network
        | Facet::Snapshots
        | Facet::Guest
        | Facet::Leases
        | Facet::About => {}
    }
    let Some(session) = shared.session(vm.conn) else {
        return;
    };
    let now = Instant::now();
    let wants = |r: &VmRecord| r.view().wants(facet, now);
    if let Some(read) = Read::start(shared, &session, &vm, facet, wants) {
        let s = session.clone();
        shared.spawn_for(&session, async move { fetch(&s, &vm, facet, read).await });
    }
}

/// Reads `facet` of `vm` again after a change, superseding a read on its way, while the
/// change's `guard` still holds.
pub(crate) async fn reread(
    shared: &Arc<Shared>,
    session: &Session,
    vm: &ObjectRef,
    facet: Facet,
    guard: Guard,
) {
    if let Some(read) = Read::start(shared, session, vm, facet, |r| guard.admits(r)) {
        fetch(session, vm, facet, read).await;
    }
}

/// Asks the platform for `facet` of `vm` and keeps the answer with `read`.
pub(crate) async fn fetch(s: &Session, vm: &ObjectRef, facet: Facet, read: Read) {
    match facet {
        // A panic fails the VM's controls instead of leaving them checking.
        Facet::Permissions => {
            let actions = crate::caught(s.allowed_actions(vm)).await.and_then(|r| r);
            read.keep(actions, |v| &mut v.permissions);
        }
        Facet::Boot => read.keep(boot::get(s, vm).await, |v| &mut v.boot),
        Facet::Media => {
            let drives = async { s.media().ok_or_else(no_media)?.drives(vm).await };
            read.keep(drives.await, |v| &mut v.media);
        }
        Facet::Network => {
            let nics = async { s.network().ok_or_else(network::no_network)?.nics(vm).await };
            read.keep(nics.await, |v| &mut v.network);
        }
        Facet::Snapshots => {
            let list = async {
                s.snapshots()
                    .ok_or_else(snapshots::no_snapshots)?
                    .list(vm)
                    .await
            };
            read.keep(list.await, |v| &mut v.snapshots);
        }
        Facet::Guest => {
            let status = async { s.guest().ok_or_else(guest::no_guest)?.status(vm).await };
            read.keep(status.await, |v| &mut v.guest);
        }
        Facet::Leases => {
            let info = async { s.leases().ok_or_else(crate::no_leases)?.get(vm).await };
            read.keep(info.await, |v| &mut v.leases);
        }
        Facet::About => read.keep(s.get_vm(vm).await, |v| &mut v.about),
        // Read by their own modules.
        Facet::History | Facet::Usage | Facet::Thumbnail => {}
    }
}
