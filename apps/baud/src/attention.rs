//! Asks for the owner's attention, without taking focus, when an upload or a new VM ends or an
//! agent asks for permission while no baud window is in front: the Dock icon bounces on macOS,
//! the taskbar button flashes on Windows, and Linux gets an urgency hint. On macOS the Dock icon
//! also counts the agents' asks waiting for an answer, and says nothing else about them. Also
//! tells the engine when no baud window shows at all and no agent is connected, so its change
//! feeds wait.

use std::collections::HashSet;

use baud_engine::{AppState, Command, TransferState};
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
    /// The baud windows on screen, by key, as their polls last saw.
    shown: HashSet<String>,
    /// An agent is connected to the agent server.
    agents: bool,
    /// The count last shown on the Dock icon: the asks waiting.
    badge: usize,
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
    let before = awake(s);
    s.ui.attention.shown.remove(key);
    tell_shown(s, before);
}

/// Notes whether the calling window shows, and tells the engine when the last baud window
/// hides or the first one shows again. Every window's `poll` calls this, and Rune always runs
/// `poll` on a window's first frame and each time it hides or shows.
pub fn on_poll(s: &mut State, tx: &Tx) {
    let key = tx.window_key().unwrap_or(MAIN);
    let before = awake(s);
    let shown = &mut s.ui.attention.shown;
    if !tx.window_visible() {
        shown.remove(key);
    } else if !shown.contains(key) {
        shown.insert(key.to_owned());
    }
    tell_shown(s, before);
}

/// An agent connected to the agent server, or the last one left: while one is connected, the
/// change feeds run though no baud window shows.
pub fn on_agents(s: &mut State, connected: bool) {
    let before = awake(s);
    s.ui.attention.agents = connected;
    tell_shown(s, before);
}

/// Whether the change feeds run: a baud window shows, or an agent is connected.
pub fn awake(s: &State) -> bool {
    !s.ui.attention.shown.is_empty() || s.ui.attention.agents
}

/// Tells the engine whether the feeds run ([`awake`]), if that changed from `before`.
fn tell_shown(s: &State, before: bool) {
    let awake = awake(s);
    if awake != before {
        s.dispatch(Command::Shown(awake));
    }
}

/// Flashes the main window when an upload or a new VM that was under way has finished or
/// failed in `new`, the engine's latest state. A canceled one doesn't flash, since the owner
/// canceled it.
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
    show_count(a, waiting.len());
    a.asks = waiting;
    if new {
        flash(a);
    }
}

/// Clears the Dock icon's count when quitting.
pub fn on_quit(s: &mut State) {
    show_count(&mut s.ui.attention, 0);
}

/// Shows `n` on the Dock icon, or nothing at zero. Only the count: an ask's details stay in the
/// Agents window. macOS only; Windows and Linux get only the flash or urgency hint.
fn show_count(a: &mut Attention, n: usize) {
    let changed = std::mem::replace(&mut a.badge, n) != n;
    if changed && cfg!(target_os = "macos") && !cfg!(test) {
        let count = u32::try_from(n).ok().filter(|&n| n > 0);
        if let Err(e) = rune::taskbar::set_app_badge(count) {
            tracing::debug!("couldn't set the Dock icon's count ({e})");
        }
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
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use baud_core::{ConnectionId, PowerOp};
    use baud_engine::{Transfer, TransferKind};

    use super::*;
    use crate::mcp::asks::{Answer, Ask, Asks, Fingerprint};
    use crate::mcp::policy::Key;
    use crate::testing::{Rt, SIZE, rt};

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
        let canceled = app(vec![transfer(1, TransferState::Canceled)]);
        assert!(transfer_ended(&running, &failed));
        assert!(!transfer_ended(&running, &canceled));
        assert!(!transfer_ended(&running, &running));
        // Already failed in the previous state, so it flashed then.
        assert!(!transfer_ended(&failed, &failed));
        // Failed before it ran: nothing was under way.
        assert!(!transfer_ended(&app(vec![]), &failed));
    }

    /// A call asking about power op number `n`, on its own task, waiting for the owner.
    fn call(
        tokio: &tokio::runtime::Runtime,
        asks: &Arc<Asks>,
        n: u32,
    ) -> tokio::task::JoinHandle<()> {
        let asks = asks.clone();
        let fingerprint = Fingerprint::new("vm_power", &n.to_string(), None);
        let keys = vec![Key::Power(PowerOp::Off)];
        let ask = Ask::new(fingerprint, keys, "agent", ConnectionId::default(), None);
        tokio.spawn(async move { drop(asks.wait(ask).await) })
    }

    fn waiting(rt: &Rt) -> Vec<String> {
        let asks = rt.state.mcp.asks.list().into_iter();
        let pending = asks.filter(|(_, s)| *s == AskState::Pending);
        pending.map(|(a, _)| a.id).collect()
    }

    #[track_caller]
    fn counts(rt: &mut Rt, n: usize) {
        rt.pump_until(&format!("a count of {n}"), |s| s.ui.attention.badge == n);
    }

    /// The Dock icon counts the asks waiting for an answer: each answer, approved or denied,
    /// takes one off, a call that stops waiting leaves its ask counted, a canceled call takes
    /// its ask with it, and stopping the agent server or quitting clears the count.
    #[test]
    fn the_dock_counts_the_asks_waiting() {
        let mut rt = rt(None, SIZE);
        let tokio = tokio::runtime::Runtime::new().unwrap();
        let redraw = rt.handle();
        let asks = Asks::new(Duration::from_secs(2), move || redraw.update(on_asks));
        let asks = Arc::new(asks);
        rt.state.mcp.asks = asks.clone();

        let calls: Vec<_> = (0..3).map(|n| call(&tokio, &asks, n)).collect();
        counts(&mut rt, 3);
        // Their calls stop waiting and tell the agent to call again; the asks wait on.
        rt.pump_until("the calls to stop waiting", |_| {
            calls.iter().all(|c| c.is_finished())
        });
        counts(&mut rt, 3);

        let ids = waiting(&rt);
        let policy = &mut rt.state.mcp.settings.policy;
        asks.answer(&ids[0], Answer::Approve, policy, Instant::now())
            .unwrap();
        counts(&mut rt, 2);
        let no = Answer::Deny(Some("not on a Friday".into()));
        let policy = &mut rt.state.mcp.settings.policy;
        asks.answer(&ids[1], no, policy, Instant::now()).unwrap();
        counts(&mut rt, 1);

        // A call canceled while it waits withdraws its ask.
        let canceled = call(&tokio, &asks, 7);
        counts(&mut rt, 2);
        canceled.abort();
        counts(&mut rt, 1);

        // The agent's server stops: every ask goes, and the count with them.
        crate::mcp::stop(&mut rt.state);
        counts(&mut rt, 0);

        // Quitting clears it too.
        call(&tokio, &asks, 8);
        counts(&mut rt, 1);
        rt.request_quit(rune::QuitReason::SessionEnd);
        assert_eq!(rt.state.ui.attention.badge, 0);
    }
}
