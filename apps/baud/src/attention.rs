//! Asks for the owner's attention, without taking focus, when an upload or a new VM ends or an
//! agent asks for permission while no baud window is in front: the Dock icon bounces on macOS,
//! the taskbar button flashes on Windows, and Linux gets an urgency hint.

use std::collections::HashSet;

use baud_engine::{AppState, TransferState};
use rune::{AppHandle, Tx, WindowHandle};

use crate::State;
use crate::mcp::asks::AskState;

/// What the main window's flash needs between events.
#[derive(Default)]
pub struct Attention {
    /// The main window, from `App::on_window` on; `None` in headless runs.
    main: Option<WindowHandle>,
    /// The baud windows in front, by key. Focus moving between two of them arrives as two
    /// events, in either order. Empty at launch: Rune reports a window in front once it is,
    /// and a window opened behind another app may never report losing focus.
    front: HashSet<String>,
    /// A flash was asked for since a window last came forward: Linux keeps its urgency hint
    /// until it's cleared.
    flashing: bool,
    /// The asks seen waiting, so each one flashes once.
    asks: HashSet<String>,
}

/// The main window's key in [`Attention::front`]; the other windows go by their own keys.
pub const MAIN: &str = "main";

/// For `App::on_window`: keeps the main window's handle, again after each time it's made.
pub fn on_window(app: AppHandle<State>) -> impl FnMut(&WindowHandle) + 'static {
    move |w| {
        let w = w.clone();
        app.update(move |s, _| s.ui.attention.main = Some(w));
    }
}

/// Every window's focus change: a window coming forward clears a flash still showing.
pub fn on_focus(s: &mut State, key: &str, focused: bool, _: &mut Tx) {
    let a = &mut s.ui.attention;
    if !focused {
        a.front.remove(key);
        return;
    }
    a.front.insert(key.to_owned());
    if std::mem::take(&mut a.flashing)
        && let Some(main) = &a.main
    {
        main.flash(false);
    }
}

/// A window closing, which may not lose its focus first.
pub fn on_close(s: &mut State, key: &str) {
    s.ui.attention.front.remove(key);
}

/// Flashes the main window when an upload or a new VM that was under way has finished or
/// failed in `new`, the engine's latest state. A cancelled one doesn't flash, since the owner
/// cancelled it.
pub fn on_snapshot(s: &mut State, new: &AppState) {
    if transfer_ended(&s.app, new) {
        flash(&mut s.ui.attention);
    }
}

/// The asks changed: a new one waits for the owner.
pub fn on_asks(s: &mut State, _: &mut Tx) {
    let waiting = s.mcp.asks.list().into_iter();
    let waiting = waiting.filter(|(_, state)| *state == AskState::Pending);
    let waiting: HashSet<String> = waiting.map(|(ask, _)| ask.id).collect();
    let a = &mut s.ui.attention;
    let new = !waiting.is_subset(&a.asks);
    a.asks = waiting;
    if new {
        flash(a);
    }
}

/// Whether a transfer running in `old` has finished or failed in `new`. One that failed before
/// it started ("Not connected") doesn't count. The UI sees only the engine's latest state, not
/// every change in between, so a very short transfer might never be seen running. Uploads and
/// new VMs take long enough that this doesn't happen.
fn transfer_ended(old: &AppState, new: &AppState) -> bool {
    new.transfers.iter().any(|t| {
        let ended = matches!(t.state, TransferState::Done(_) | TransferState::Failed(_));
        let before = old.transfers.iter().find(|o| o.id == t.id);
        ended && before.is_some_and(|o| o.is_running())
    })
}

/// Flashes the main window unless a baud window is in front.
fn flash(a: &mut Attention) {
    if !a.front.is_empty() {
        return;
    }
    if let Some(main) = &a.main {
        main.flash(true);
        a.flashing = true;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use baud_core::ConnectionId;
    use baud_engine::{Transfer, TransferKind};

    use super::*;

    fn transfer(id: u64, state: TransferState) -> Transfer {
        Transfer {
            id,
            conn: ConnectionId::default(),
            kind: TransferKind::UploadIso,
            name: "debian.iso".into(),
            step: None,
            rate: None,
            state,
            started: Instant::now(),
        }
    }

    fn app(transfers: Vec<Transfer>) -> AppState {
        let mut a = AppState::default();
        a.transfers = transfers;
        a
    }

    #[test]
    fn a_transfer_ending_asks_for_attention_but_a_cancel_or_an_old_one_doesnt() {
        let running = app(vec![transfer(1, TransferState::Running)]);
        let failed = app(vec![transfer(1, TransferState::Failed("full".into()))]);
        let cancelled = app(vec![transfer(1, TransferState::Cancelled)]);
        assert!(transfer_ended(&running, &failed));
        assert!(!transfer_ended(&running, &cancelled));
        assert!(!transfer_ended(&running, &running));
        // Already failed in the previous state, so it flashed then.
        assert!(!transfer_ended(&failed, &failed));
        // Failed before it ran: nothing was under way.
        assert!(!transfer_ended(&app(vec![]), &failed));
    }
}
