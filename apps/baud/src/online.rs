//! Whether the computer has a network, as the system reports it: a quiet "Offline" in the
//! machines toolbar while it has none, and a notice offering Refresh once it's back. Nothing
//! runs again by itself: no power action, upload, sign-in or console ticket. Machines on a local
//! network or a VPN may still answer while the system says offline, so nothing is disabled, and
//! an unknown status counts as online.

use rune::{Cx, El, NetworkStatus, Tx, icon, row, text};
use rune_kit::{Kit, Toast, glyphs};

use crate::State;

/// What the network's changes left to show.
#[derive(Default)]
pub struct Online {
    /// The computer went offline and hasn't come back since.
    offline: bool,
    /// It came back: the notice offering Refresh is up, or waits for a dialog to close.
    back: bool,
}

/// `App::on_network_change`: each return from offline puts the notice up once; going offline
/// again takes it down.
pub fn on_change(s: &mut State, status: NetworkStatus, _: &mut Tx) {
    let o = &mut s.ui.online;
    if status.is_offline() {
        o.offline = true;
        o.back = false;
    } else if std::mem::take(&mut o.offline) {
        o.back = true;
    }
}

/// The toolbar's "Offline", while the system says the computer is offline.
pub fn badge(cx: &Cx<State>, k: &Kit) -> Option<El> {
    if !cx.network_status().is_offline() {
        return None;
    }
    let el = row()
        .gap(4.0)
        .center_y()
        .child(icon(&glyphs::WARNING, 14.0).color(k.c.text_muted))
        .child(text("Offline").font(k.ty.ui_medium).color(k.c.text_muted))
        .help(
            "This computer has no network connection. Machines on a local network or VPN may \
             still answer.",
        );
    Some(el.key("offline"))
}

/// The "Back online" notice, held back while a dialog is open.
pub fn toast(s: &State, k: &Kit) -> Option<El> {
    if !s.ui.online.back || crate::view::dialog_open(s) {
        return None;
    }
    let dismiss = |s: &mut State| s.ui.online.back = false;
    let toast = Toast::new("online-back", "Back online")
        .description("Refresh to see what changed while you were offline.")
        .lead(icon(&glyphs::INFO, 16.0).color(k.c.info.icon))
        .role("status")
        .action(k, "Refresh", true, move |s: &mut State, _: &mut Tx| {
            dismiss(s);
            crate::connections::refresh(s, None);
        })
        .on_close(dismiss);
    Some(toast.build(k))
}
