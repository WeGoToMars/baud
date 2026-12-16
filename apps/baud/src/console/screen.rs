//! A console's screen in its pane: the guest's display with its hints and status bar, or why
//! there's none.

use std::time::Duration;

use baud_console::{
    ConsoleSession, ConsoleStatus, ConsoleView, FitShortfall, Protocol, WindowKeys,
};
use baud_core::video_memory_for;
use rune::{El, col, el, row, text};
use rune_kit::{Button, ButtonVariant, Kit, Spinner};

use super::{Console, Link, Place, at_mut, close_at, reconnect};
use crate::State;

/// The main pane while a console is open.
pub fn pane(c: &Console, show_stats: bool, fit: bool, locked: bool, k: &Kit) -> El {
    pane_at(c, Place::Main, show_stats, fit, locked, None, k)
}

/// A console's screen with its status bar, or why there's no screen. With `fit`, the guest's
/// resolution follows the screen's size. `locked` is whether the window holds the pointer
/// locked (`Cx::pointer_locked`). `keys` are the window's own, if it has any.
///
/// Keyed by its connection: a console that takes another's place, or reconnects, is a new
/// element, so a press, drag or pointer capture on the one before ends with it and never
/// reaches this one. The screen inside keeps the key `console`, which focus goes back to.
pub fn pane_at(
    c: &Console,
    place: Place,
    show_stats: bool,
    fit: bool,
    locked: bool,
    keys: Option<WindowKeys>,
    k: &Kit,
) -> El {
    el().key(format!("session-{}", c.id))
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(contents(c, place, show_stats, fit, locked, keys, k))
}

fn contents(
    c: &Console,
    place: Place,
    show_stats: bool,
    fit: bool,
    locked: bool,
    keys: Option<WindowKeys>,
    k: &Kit,
) -> El {
    // A link's console has no fresh ticket to reconnect with.
    let retry = !c.rowless;
    let session = match &c.link {
        Link::Failed(why) => {
            return problem(place, k, "Couldn't open the console", why.clone(), retry);
        }
        Link::Open(session) => session,
        Link::Requesting => return requesting(k),
    };
    let connected = match session.status() {
        ConsoleStatus::Disconnected(reason) => {
            let mut why = reason.to_string();
            if c.rowless {
                why = format!("{why}\n{}", baud_core::vmrc::ONCE);
            }
            return problem(place, k, "The console disconnected", why, retry);
        }
        ConsoleStatus::Connected { width, height, .. } => Some((width, height)),
        ConsoleStatus::Connecting => None,
    };
    let mut screen = ConsoleView::new(session)
        .key("console")
        .fit_guest(fit)
        .all_keys(c.all_keys)
        .pointer_locked(locked);
    if let Some(keys) = keys {
        screen = screen.window_keys(keys);
    }
    let mut screen = screen.build::<State>();
    let short = session
        .fit_shortfall()
        .filter(|sh| connected.is_some() && c.fit_hint_hidden != Some(sh.asked));
    let vmware = session.protocol() == Protocol::VmwareMks;
    let hint =
        (connected.is_some() && session.absolute_pointer() == Some(false) && !c.mouse_hint_hidden)
            .then(|| mouse_hint(c, place, k))
            .or_else(|| short.map(|sh| fit_hint(c, place, sh, vmware, k)));
    // Over the top of the screen, not above it: a smaller screen would change what fit asks for.
    if let Some(hint) = hint {
        let hint = hint.pin(Some(0.0), Some(0.0), Some(0.0), None);
        screen = el().w_full().h_full().min_h(0.0).child(screen).child(hint);
    }
    match connected.filter(|_| show_stats) {
        Some(size) => col()
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(screen.shrink())
            .child(status_bar(c, session, size, k)),
        None => screen,
    }
}

fn requesting(k: &Kit) -> El {
    col()
        .key("console-wait")
        .w_full()
        .h_full()
        .center()
        .gap(8.0)
        .child(Spinner::new().size(16.0).build(k))
        .child(
            text("Requesting a console…")
                .font(k.ty.small)
                .color(k.c.text_muted),
        )
}

/// What [`fit_hint`] says.
pub(super) fn fit_hint_words(short: FitShortfall, vmware: bool) -> String {
    let dim = |(w, h): (u16, u16)| format!("{w} × {h}");
    let stayed = format!(
        "The guest stayed at {} instead of filling the window ({}).",
        dim(short.got),
        dim(short.asked)
    );
    match video_memory_for(short.asked.0.into(), short.asked.1.into()).filter(|_| vmware) {
        Some(mib) => format!("{stayed} This size needs {mib} MB of video memory."),
        None if vmware => {
            format!("{stayed} Its video memory is probably full, or VMware Tools isn't running.")
        }
        None => format!("{stayed} The guest may not support this size."),
    }
}

/// Over the screen when the guest didn't grow to fit it. On VMware that's almost always video
/// memory: Cloud Director gives new VMs 4 MB, which holds 1280 × 800 and no more.
pub(super) fn fit_hint(
    c: &Console,
    place: Place,
    short: FitShortfall,
    vmware: bool,
    k: &Kit,
) -> El {
    let (vm, name) = (c.vm.clone(), c.name.clone());
    let words = fit_hint_words(short, vmware);
    let memory = (vmware && !c.rowless).then(|| {
        Button::new("Video memory…")
            .variant(ButtonVariant::Neutral)
            .control_size(rune_kit::ControlSize::Small)
            .on_press(move |s: &mut State| {
                main_dialog(s, place, |s| {
                    crate::hardware::open(s, vm.clone(), name.clone())
                })
            })
            .build(k)
            .key("console-fit-memory")
    });
    let hide = Button::new("Hide")
        .variant(ButtonVariant::GhostMuted)
        .control_size(rune_kit::ControlSize::Small)
        .on_press(move |s: &mut State, tx: &mut rune::Tx| {
            if let Some(c) = at_mut(s, place) {
                c.fit_hint_hidden = Some(short.asked);
            }
            tx.focus_when_shown("console", false);
        })
        .build(k)
        .key("console-fit-hide");
    row()
        .key("console-fit-hint")
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(12.0)
        .center_y()
        .fill(k.c.warning.bg)
        .border_sides([0.0, 0.0, 0.5, 0.0], k.c.warning.border)
        .child(
            text(words)
                .font(k.ty.small)
                .color(k.c.text_base)
                .wrap()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
        .children(memory)
        .child(hide)
}

/// Opens a dialog that only the main window draws. From a pop-out, the main window comes forward
/// too, or the press would seem to do nothing. (Type text, the one dialog a pop-out draws, has
/// already brought its own window forward.)
fn main_dialog(s: &mut State, place: Place, open: impl FnOnce(&mut State)) {
    open(s);
    if place != Place::Main && !matches!(s.ui.modal, crate::Modal::TypeText(_)) {
        s.ui.console_windows
            .app
            .iter()
            .for_each(rune::AppHandle::focus);
    }
}

/// Over the screen while the guest takes no pointer positions: VMware sends those only to guests
/// running its mouse driver (VMware Tools, or Linux's built-in one). Windows Setup and a fresh
/// Windows follow relative motion instead, so the console captures the pointer on a click
/// (`ConsoleView`), and VMware Tools makes that unnecessary.
pub(super) fn mouse_hint(c: &Console, place: Place, k: &Kit) -> El {
    let (vm, name) = (c.vm.clone(), c.name.clone());
    let install = (!c.rowless).then(|| {
        Button::new("Install VMware Tools…")
            .variant(ButtonVariant::Neutral)
            .control_size(rune_kit::ControlSize::Small)
            .on_press(move |s: &mut State| {
                main_dialog(s, place, |s| {
                    crate::guest::ask_install_tools(s, vm.clone(), name.clone())
                })
            })
            .build(k)
            .key("console-mouse-install")
    });
    // Hiding hands the keys back to the guest.
    let hide = Button::new("Hide")
        .variant(ButtonVariant::GhostMuted)
        .control_size(rune_kit::ControlSize::Small)
        .on_press(move |s: &mut State, tx: &mut rune::Tx| {
            if let Some(c) = at_mut(s, place) {
                c.mouse_hint_hidden = true;
            }
            tx.focus_when_shown("console", false);
        })
        .build(k)
        .key("console-mouse-hide");
    let words = "Click the screen to use the mouse here, and press Esc to let go";
    row()
        .key("console-mouse-hint")
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(12.0)
        .center_y()
        .fill(k.c.warning.bg)
        .border_sides([0.0, 0.0, 0.5, 0.0], k.c.warning.border)
        .child(
            text(words)
                .font(k.ty.small)
                .color(k.c.text_base)
                .wrap()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
        .children(install)
        .child(hide)
}

/// A failed or ended console: what happened, wrapped to the pane, and a way back in (a fresh
/// ticket, with `retry`) or out.
fn problem(place: Place, k: &Kit, title: &str, detail: String, retry: bool) -> El {
    let retry = retry.then(|| {
        Button::new("Reconnect")
            .on_press(move |s: &mut State| reconnect(s, place, Default::default()))
            .build(k)
            .key("console-retry")
    });
    let buttons = row().gap(8.0).pt(8.0).children(retry).child(
        Button::new("Close")
            .variant(ButtonVariant::GhostMuted)
            .on_press(move |s: &mut State| close_at(s, place))
            .build(k)
            .key("console-problem-close"),
    );
    col()
        .key("console-problem")
        .w_full()
        .h_full()
        .center()
        .padding(32.0)
        .child(
            col()
                .w_full()
                .max_w(520.0)
                .gap(8.0)
                .items_center()
                .child(
                    text(title.to_owned())
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base),
                )
                .child(
                    text(detail)
                        .key("console-problem-detail")
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .wrap()
                        .w_full()
                        .align(rune::Align::Center),
                )
                .child(buttons),
        )
}

/// Under the guest's screen: what it shows and how the link is doing, and how its recording is.
fn status_bar(c: &Console, session: &ConsoleSession, (w, h): (u16, u16), k: &Kit) -> El {
    let r = &c.readout;
    let item = |key: &str, words: String, help: String| {
        text(words)
            .key(format!("stats/{key}"))
            .font(k.ty.small)
            .color(k.c.text_muted)
            .font_features([(*b"tnum", 1)])
            .help(help)
    };
    // Rates show dashes until the second sample (a second each).
    let rate = |of, f: &dyn Fn(f64) -> String| r.rate(of).map_or_else(|| "—".into(), f);
    row()
        .key("console-stats")
        .w_full()
        .h(28.0)
        .px(12.0)
        .gap(16.0)
        .center_y()
        .fill(k.c.layer_01)
        .border_sides([0.5, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(item(
            "size",
            format!("{w} × {h}"),
            "The guest's screen resolution".into(),
        ))
        .child(item(
            "fps",
            rate(|st| st.frames, &|v| format!("{v:.0} fps")),
            "Frames per second".into(),
        ))
        .child(item(
            "down",
            rate(|st| st.received, &|v| {
                format!("↓ {}/s", baud_core::size_label(v.round() as u64))
            }),
            "Received".into(),
        ))
        .child(item(
            "up",
            rate(|st| st.sent, &|v| {
                format!("↑ {}/s", baud_core::size_label(v.round() as u64))
            }),
            "Sent".into(),
        ))
        .child(el().grow(1.0))
        .children(
            super::record::stats(c)
                .into_iter()
                .flatten()
                .map(|(key, words)| item(key, words, String::new()).color(k.c.danger.fg)),
        )
        .child(item(
            "link",
            session.protocol().label().into(),
            "Console protocol".into(),
        ))
        .child(item(
            "uptime",
            r.last
                .and_then(|st| st.connected_for)
                .map_or_else(|| "—".into(), uptime),
            "Time connected".into(),
        ))
}

/// 0:42, 12:03, 1:02:03.
pub(super) fn uptime(d: Duration) -> String {
    let t = d.as_secs();
    let (h, m, sec) = (t / 3600, t / 60 % 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}
