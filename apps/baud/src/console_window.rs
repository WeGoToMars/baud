//! Consoles in their own windows: a pop-out (full console, its own toolbar) or a small
//! view-only picture-in-picture (PiP) window that floats over everything.
//!
//! The windows are Rune shared windows: they draw and change the same `State` as the main
//! window, and find what they show by their window's key (`console-popout-0`, `console-pip-1`)
//! in [`hosts`]. A slot holds one console; moving a console between places moves the
//! `Console`, never its connection.

mod hosts;
mod tabs;
#[cfg(test)]
pub(crate) mod tests;

use baud_console::{ConsoleStatus, MonitorView};
use baud_core::ObjectRef;
use baud_core::tuning::WINDOW_SLOTS;
use baud_engine::Seen;
use rune::{
    Align, Chrome, CloseResponse, Color, Cx, DisplayTarget, El, MacWindowOptions, OverlayPlacement,
    ResizeEdge, ScreenEdge, SharedWindowSpec, Tx, WindowOptions, WindowPlacement, col, el, row,
    text,
};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, IconButton, IconButtonVariant, Kit, Spinner,
};

use crate::State;
use crate::console::{self, Console, Link, POP_OUT, Place, TO_MAIN};

/// The toolbar's height in a pop-out window.
const BAR: f32 = 40.0;
/// The status bar's height (`console::screen::status_bar`).
const STATS_BAR: f32 = 28.0;

pub use hosts::{
    ConsoleWindows, Mode, console, console_mut, consoles, find, free_slot, select, shown,
};
use hosts::{Host, Origin, adopt, unhost};
pub use tabs::title;

/// Brings a console's window to the front.
pub fn focus(w: &ConsoleWindows, i: usize) {
    if let Some(w) = w.host_of(i).and_then(|h| h.window.as_ref()) {
        w.focus();
    }
}

/// Shows slot `i`'s console: its tab, in its window brought to the front.
pub fn show(s: &mut State, i: usize) {
    select(s, i);
    focus(&s.ui.console_windows, i);
}

/// Opens `vm`'s console in a pop-out window in a free slot, for an agent: an agent never opens
/// one in the main pane, which is the owner's. Its ticket is asked for only while the VM is the
/// machine `seen` names (`console::reconnect`). With every slot taken, the error is the names
/// of their machines.
pub fn open(
    s: &mut State,
    tx: &mut Tx,
    vm: ObjectRef,
    name: String,
    seen: Seen,
) -> Result<(), String> {
    let mut console = Console::new(vm, name);
    console.agent.opened = true;
    let i = place(s, tx, console)?;
    console::reconnect(s, Place::Slot(i), seen);
    Ok(())
}

/// Opens `console` in a new pop-out window in a free slot, and returns the slot. With every
/// slot taken, the error is the names of their machines.
pub fn place(s: &mut State, tx: &mut Tx, console: Console) -> Result<usize, String> {
    let Some(i) = free_slot(s) else {
        let names: Vec<&str> = consoles(s).map(|(_, c)| c.name.as_str()).collect();
        return Err(names.join(", "));
    };
    s.ui.console_windows.slots[i] = Some(console);
    new_window(s, tx, Mode::PopOut, i, None);
    Ok(i)
}

/// Moves the console at `from` into a pop-out window: the main pane's into a free slot, a PiP
/// window's into a pop-out in its place.
pub fn pop_out(s: &mut State, tx: &mut Tx, from: Place) {
    move_to(s, tx, from, Mode::PopOut);
}

/// Moves the console at `from` into a picture-in-picture window.
pub fn pip(s: &mut State, tx: &mut Tx, from: Place) {
    move_to(s, tx, from, Mode::Pip);
}

fn move_to(s: &mut State, tx: &mut Tx, from: Place, mode: Mode) {
    let (i, from) = match from {
        Place::Main => {
            let Some(i) = free_slot(s) else { return };
            let Some(console) = take_main(s) else { return };
            s.ui.console_windows.slots[i] = Some(console);
            (i, Origin::Main)
        }
        Place::Slot(i) => {
            let w = &s.ui.console_windows;
            if w.host_of(i).is_none_or(|h| h.mode == mode) {
                return;
            }
            let Some(from) = unhost(s, i) else { return };
            (i, from)
        }
    };
    new_window(s, tx, mode, i, Some(from));
}

/// Moves slot `i` out of its pop-out, which keeps its other tabs, into a new pop-out of its own.
pub fn detach(s: &mut State, tx: &mut Tx, i: usize) {
    let w = &s.ui.console_windows;
    if w.host_of(i)
        .is_none_or(|h| h.mode != Mode::PopOut || h.tabs.len() < 2)
    {
        return;
    }
    let from = unhost(s, i);
    new_window(s, tx, Mode::PopOut, i, from);
}

/// Moves the main pane's console into pop-out `to` as its last tab; with no window to go to,
/// into a new one. It needs a free slot.
pub fn to_tab(s: &mut State, tx: &mut Tx, to: Option<&str>) {
    let Some(key) = to else {
        return pop_out(s, tx, Place::Main);
    };
    let w = &s.ui.console_windows;
    let to_popout = w.host(key).is_some_and(|h| h.mode == Mode::PopOut);
    let Some(i) = free_slot(s).filter(|_| to_popout) else {
        return;
    };
    let Some(console) = take_main(s) else { return };
    s.ui.console_windows.slots[i] = Some(console);
    adopt(s, key, i, None);
    focus(&s.ui.console_windows, i);
}

/// The pop-out windows' keys and titles, for a menu of where a console can go.
pub fn popouts(s: &State) -> Vec<(String, String)> {
    let w = &s.ui.console_windows;
    let shown = |(key, i): (&str, usize)| Some((key.to_owned(), title(s, console(s, i)?)));
    w.popouts().filter_map(shown).collect()
}

/// The main pane's console, leaving it: its menu and dialog close, and it lets go of what it
/// holds in its guest.
fn take_main(s: &mut State) -> Option<Console> {
    let c = s.ui.console.take()?;
    console::leaving(s, Place::Main);
    console::let_go(&c);
    Some(c)
}

/// Moves a window's console back into the main pane, selects its machine and raises the main
/// window. A console already in the main pane (another machine's) is closed, unless it records:
/// then it takes this one's place in the window. A link's console has no machine row, and
/// stays where it is.
pub fn to_main(s: &mut State, tx: &mut Tx, i: usize) {
    if console(s, i).is_none_or(|c| c.rowless) {
        return;
    }
    let from = unhost(s, i);
    let Some(c) = s.ui.console_windows.slots[i].take() else {
        return;
    };
    match take_main(s) {
        Some(recording) if recording.recording.is_some() => {
            s.ui.console_windows.slots[i] = Some(recording);
            rehost(s, tx, i, from, "");
        }
        Some(other) => other.end(),
        None => {}
    }
    s.select_vm(&c.vm);
    s.ui.console = Some(c);
    if let Some(app) = &s.ui.console_windows.app {
        app.open();
    }
}

/// Moves the main pane's console to a free slot if it records, for another to take its place;
/// [`reap`] opens its window. With no slot free it stays, and its machine's name is returned.
pub fn keep_recording(s: &mut State) -> Option<String> {
    let main = s.ui.console.as_ref().filter(|c| c.recording.is_some())?;
    let Some(i) = free_slot(s) else {
        return Some(main.name.clone());
    };
    s.ui.console_windows.slots[i] = take_main(s);
    None
}

/// Closes the console in slot `i` and its connection. Its window closes with its last tab.
pub fn close(s: &mut State, i: usize) {
    unhost(s, i);
    if let Some(c) = s.ui.console_windows.slots[i].take() {
        c.end();
    }
}

/// Opens windows for the consoles [`keep_recording`] moved, and puts those of windows that
/// couldn't open back where they came from, so none is lost
/// or shown twice. Called from `on_open_failed`, and from the main window's `poll` for a window
/// Rune refused before making it; Rune leaves the reason on the window's handle.
pub fn reap(s: &mut State, tx: &mut Tx) {
    let hosts = s.ui.console_windows.hosts().iter();
    let failed: Vec<(String, String)> = hosts
        .filter_map(|h| Some((h.key.clone(), h.window.as_ref()?.failure()?)))
        .collect();
    for (key, why) in failed {
        tracing::warn!("a console window didn't open ({why})");
        let Some(host) = s.ui.console_windows.remove(&key) else {
            continue;
        };
        for i in host.tabs {
            rehost(s, tx, i, host.from.clone(), &why);
        }
    }
    for i in 0..WINDOW_SLOTS {
        if console(s, i).is_some() && s.ui.console_windows.host_of(i).is_none() {
            new_window(s, tx, Mode::PopOut, i, Some(Origin::Main));
        }
    }
}

/// Puts slot `i`'s console, which is in no window, back where it was (`from`): its old tab, with
/// that window showing what it showed then, or the main pane if that's free. Otherwise it gets a
/// new window of the mode it had (a pop-out if it was in the main pane) and nowhere to go back
/// to, so if that window fails too, the console ends with a notice saying `why`. A console that's
/// recording takes the main pane instead of a second new window or ending, and closes the console
/// there. It can't if the console there is recording too, or if it came from a link itself.
fn rehost(s: &mut State, tx: &mut Tx, i: usize, from: Option<Origin>, why: &str) {
    let rowless = console(s, i).is_some_and(|c| c.rowless);
    let records = |c: Option<&Console>| c.is_some_and(|c| c.recording.is_some());
    let keeps = records(console(s, i)) && !rowless && !records(s.ui.console.as_ref());
    match from {
        Some(Origin::Window {
            key, at, active, ..
        }) if adopt(s, &key, i, Some(at)) => {
            let w = &s.ui.console_windows;
            if w.host(&key).is_some_and(|h| h.tabs.contains(&active)) {
                select(s, active);
            }
        }
        Some(Origin::Main) if s.ui.console.is_none() && !rowless => {
            s.ui.console = s.ui.console_windows.slots[i].take();
        }
        Some(Origin::Main) | None if keeps => {
            let other = take_main(s);
            let Some(c) = s.ui.console_windows.slots[i].take() else {
                return;
            };
            let mut text = format!("Couldn't open a window for {}'s console\n{why}", c.name);
            if let Some(other) = other {
                text = format!(
                    "{text}\n{}'s console closed to keep the recording.",
                    other.name
                );
                other.end();
            }
            s.select_vm(&c.vm);
            s.ui.console = Some(c);
            s.dispatch(baud_engine::Command::Notify(
                baud_engine::NoticeKind::Error,
                text,
            ));
        }
        Some(Origin::Window { mode, .. }) => new_window(s, tx, mode, i, None),
        Some(Origin::Main) => new_window(s, tx, Mode::PopOut, i, None),
        None => {
            let Some(c) = s.ui.console_windows.slots[i].take() else {
                return;
            };
            let text = format!("Couldn't open a window for {}'s console\n{why}", c.name);
            s.dispatch(baud_engine::Command::Notify(
                baud_engine::NoticeKind::Error,
                text,
            ));
            c.end();
        }
    }
}

/// Opens a new window of `mode` for slot `i`'s console. `from` is where the console goes back
/// to if the window can't open.
fn new_window(s: &mut State, tx: &mut Tx, mode: Mode, i: usize, from: Option<Origin>) {
    let h = s.ui.console_windows.add(mode, i, from);
    open_window(s, tx, h);
}

/// Opens window `h`, in its mode, named for the console it shows.
fn open_window(s: &mut State, tx: &mut Tx, h: usize) {
    let frame = s.ui.console_windows.pip_frame;
    let stats = s.ui.console_stats;
    let host = s.ui.console_windows.host_at(h);
    let (key, mode, i) = (host.key.clone(), host.mode, host.active);
    let Some(c) = console(s, i) else { return };
    let name = title(s, c);
    let screen = c.session().and_then(|s| s.size());
    let window = match mode {
        Mode::PopOut => tx.open_shared_window(popout_spec(key, name, popout_size(screen, stats))),
        Mode::Pip => {
            let size = pip_size(screen);
            // The first one goes to the bottom-right corner, as PiP windows do.
            let corner = frame.is_none().then(|| bottom_right(size)).flatten();
            let w = tx.open_shared_window(pip_spec(key, name, size, frame.or(corner)));
            if frame.is_none() && corner.is_none() {
                let at = OverlayPlacement::Edge {
                    edge: ScreenEdge::Bottom,
                    margin: 24.0,
                    align: Align::End,
                    inset: 24.0,
                };
                w.place(DisplayTarget::Primary, at);
            }
            w
        }
    };
    s.ui.console_windows.host_at(h).window = Some(window);
}

/// A frame for a window of `size` points in the primary display's bottom-right corner, inside
/// its work area (clear of the Dock or taskbar).
fn bottom_right(size: (f32, f32)) -> Option<WindowPlacement> {
    let display = rune::displays().into_iter().find(|d| d.primary)?;
    let ((x, y), (w, h)) = display.work_area();
    let px = |points: f32| (f64::from(points) * display.scale).round() as i32;
    let (sw, sh) = (px(size.0), px(size.1));
    let position = (x + w as i32 - sw - px(24.0), y + h as i32 - sh - px(24.0));
    Some(WindowPlacement {
        position,
        content_size: (sw.max(1) as u32, sh.max(1) as u32),
        scale: display.scale,
        ..Default::default()
    })
}

/// The guest's screen at up to 1:1, within a window that fits most displays, plus the toolbar
/// and, if shown, the status bar.
pub fn popout_size(screen: Option<(u16, u16)>, stats: bool) -> (f32, f32) {
    let (w, h) = screen.map_or((1024.0, 768.0), |(w, h)| {
        (f32::from(w.max(1)), f32::from(h.max(1)))
    });
    let scale = (1280.0 / w).min(800.0 / h).min(1.0);
    (
        (w * scale).round(),
        (h * scale).round() + BAR + if stats { STATS_BAR } else { 0.0 },
    )
}

/// 400 points wide, at the guest's aspect ratio.
fn pip_size(screen: Option<(u16, u16)>) -> (f32, f32) {
    let (w, h) = screen.map_or((16.0, 10.0), |(w, h)| {
        (f32::from(w.max(1)), f32::from(h.max(1)))
    });
    (400.0, (400.0 * h / w).round().clamp(150.0, 400.0))
}

pub fn popout_spec(key: String, name: String, size: (f32, f32)) -> SharedWindowSpec<State> {
    SharedWindowSpec::new(key, name, size, popout_view)
        .min_size((480.0, 300.0))
        // A standard titled window: the title bar names the machine.
        .chrome(Chrome {
            full_size_content: false,
            traffic_lights: None,
            drag_regions: false,
        })
        .on_focus(popout_focus)
        .on_key(tabs::on_key)
        .on_close_request(close_request)
        .poll(popout_poll)
        .on_open_failed(|s, _, tx| reap(s, tx))
        .on_close(on_close)
}

fn pip_spec(
    key: String,
    name: String,
    size: (f32, f32),
    frame: Option<WindowPlacement>,
) -> SharedWindowSpec<State> {
    let options = WindowOptions::default()
        .borderless(true)
        .transparent(true)
        .always_on_top(true)
        .resizable(true)
        .min_size((192.0, 108.0));
    // On macOS a non-activating panel: clicking it doesn't bring baud's other windows forward,
    // and it joins every Space, full-screen apps included.
    let mac = MacWindowOptions::default()
        .nonactivating_panel(true)
        .shadow(true)
        .corner_radius(10.0);
    // No taskbar button of its own on Windows and X11, as a Mac panel has no Dock tile; Alt+Tab
    // still lists it. Wayland has no way to ask. Windows gives it the shadow macOS does.
    let options = options
        .macos(|_| mac)
        .windows(|w| w.skip_taskbar(true).undecorated_shadow(true))
        .linux(|l| l.skip_taskbar(true));
    let spec = SharedWindowSpec::new(key, name, size, pip_view)
        .options(options)
        .on_focus(pip_focus)
        .poll(|s: &mut State, _, tx: &mut Tx| {
            crate::attention::on_poll(s, tx);
            false
        })
        .on_open_failed(|s, _, tx| reap(s, tx))
        .on_close(on_close)
        // Where a PiP window last went, for the next one, however this one closes.
        .on_placement(|s: &mut State, p, _| {
            s.ui.console_windows.pip_frame = Some(p);
            false
        });
    // Rune reads the saved size against the scale of the display it was saved on.
    match frame {
        Some(p) => spec.window_placement(p),
        None => spec,
    }
}

/// A pop-out's close button or ⌘W asks first when the window would end more than one live
/// connection, or a recording; [`close_dialog`] asks.
fn close_request(s: &mut State, tx: &mut Tx) -> CloseResponse {
    let w = &s.ui.console_windows;
    let Some(host) = tx.window_key().and_then(|key| w.host(key)) else {
        return CloseResponse::Close;
    };
    if question(s, host).is_none() {
        return CloseResponse::Close;
    }
    let key = host.key.clone();
    if let Some(host) = s.ui.console_windows.host_mut(&key) {
        host.closing = true;
    }
    CloseResponse::Defer
}

/// What closing window `host` would ask, if it asks: its title and what closing ends.
fn question(s: &State, host: &Host) -> Option<(String, String)> {
    let shown: Vec<&Console> = host.tabs.iter().filter_map(|&i| console(s, i)).collect();
    let live = shown.iter().filter(|c| c.live()).count();
    let recording: Vec<String> = shown
        .iter()
        .filter(|c| c.recording.is_some())
        .map(|c| title(s, c))
        .collect();
    if live < 2 && recording.is_empty() {
        return None;
    }
    Some(match (shown.as_slice(), recording.as_slice()) {
        ([one], _) => (
            format!("Close {}'s console?", title(s, one)),
            "Ends its connection and its recording.".into(),
        ),
        (all, []) => (
            format!("Close {} consoles?", all.len()),
            "Ends their connections.".into(),
        ),
        (all, [name]) => (
            format!("Close {} consoles?", all.len()),
            format!("Ends their connections and the recording of {name}."),
        ),
        (all, _) => (
            format!("Close {} consoles?", all.len()),
            "Ends their connections and their recordings.".into(),
        ),
    })
}

/// Asks whether to close pop-out `host` and the consoles in it. Cancel leaves them all
/// running.
fn close_dialog(s: &State, host: &Host, k: &Kit, layer: &mut Vec<El>) {
    // Consoles can drop while it asks, leaving nothing to warn about: it still offers to close.
    let (title, what) =
        question(s, host).unwrap_or_else(|| ("Close this window?".into(), String::new()));
    fn cancel(s: &mut State, tx: &mut Tx) {
        let key = tx.window_key().map(str::to_owned);
        if let Some(host) = key.and_then(|key| s.ui.console_windows.host_mut(&key)) {
            host.closing = false;
        }
    }
    let buttons = row()
        .key("window-close-buttons")
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .on_press(cancel)
                .build(k)
                .key("window-close-cancel"),
        )
        .child(
            Button::new("Close")
                .variant(ButtonVariant::Danger)
                .on_press(|s: &mut State, tx: &mut Tx| {
                    let w = &s.ui.console_windows;
                    let host = tx.window_key().and_then(|key| w.host(key));
                    // The last one leaving closes the window.
                    for i in host.map(|h| h.tabs.clone()).unwrap_or_default() {
                        close(s, i);
                    }
                })
                .build(k)
                .key("window-close-ok"),
        );
    let mut dialog = Dialog::alert("window-close", title);
    if !what.is_empty() {
        dialog = dialog.description(what);
    }
    dialog
        .open(true)
        .fit()
        .width(400.0)
        .on_close_tx(cancel)
        .footer(buttons)
        .build(k, layer);
}

/// A console window closed by the user (a pop-out's close button or ⌘W) closes the consoles
/// still in it. One closed because its last console left is out of the model already, and does
/// nothing.
fn on_close(s: &mut State, tx: &mut Tx) {
    let Some(key) = tx.window_key() else { return };
    crate::attention::on_close(s, key);
    // The window is gone already: nothing to close or measure.
    let Some(host) = s.ui.console_windows.remove(key) else {
        return;
    };
    for i in host.tabs {
        console::leaving(s, Place::Slot(i));
        if let Some(c) = s.ui.console_windows.slots[i].take() {
            c.end();
        }
    }
}

/// Keeps a pop-out's title up to date: the name of the machine it shows, then "● REC 02:13"
/// while that console records. Also polls that console ([`console::poll`]: the system's
/// shortcuts and the status bar numbers), reports every tab's clipboard sends, shown or not, and
/// puts a finished screenshot on the clipboard, which the main window doesn't do while it's
/// hidden.
fn popout_poll(s: &mut State, _: f64, tx: &mut Tx) -> bool {
    crate::attention::on_poll(s, tx);
    let Some((host, i, c)) = shown(s, tx.window_key()) else {
        return false;
    };
    let name = title(s, c);
    let title = match console::record::badge(c) {
        Some(badge) => format!("{name} {badge}"),
        None => name,
    };
    crate::wake(tx, crate::Wake::Recording, console::record::next_tick(c));
    tx.set_title(title);
    let stats = s.ui.console_stats;
    let now = std::time::Instant::now();
    // The shown tab's last: only its menu can be open, and its clock wakes the window.
    let hidden: Vec<usize> = host.tabs.iter().copied().filter(|&t| t != i).collect();
    let hidden = hidden.into_iter().fold(false, |changed, t| {
        console::poll_transfers(s, Place::Slot(t), now, tx) | changed
    });
    hidden
        | console::poll(console_mut(s, i), stats, tx)
        | console::poll_clipboard(s, tx)
        | console::poll_transfers(s, Place::Slot(i), now, tx)
}

/// Keys typed in a pop-out go to the guest: focus its screen whenever the window comes forward.
fn popout_focus(s: &mut State, focused: bool, tx: &mut Tx) {
    pip_focus(s, focused, tx);
    if focused {
        tx.focus("console", false);
    }
}

/// A console window in front holds off the main window's flash (`attention.rs`).
fn pip_focus(s: &mut State, focused: bool, tx: &mut Tx) {
    if let Some(key) = tx.window_key().map(str::to_owned) {
        crate::attention::on_focus(s, &key, focused, tx);
    }
}

/// A pop-out window: its tabs, if it has more than one, over the toolbar and screen of the
/// console it shows.
fn popout_view(s: &State, cx: &mut Cx<State>) -> El {
    let k = crate::view::kit(cx, cx.system_dark());
    let Some((host, i, c)) = shown(s, cx.window_key()) else {
        return el().key("console-gone").w_full().h_full().fill(k.c.bg_base);
    };
    let place = Place::Slot(i);
    let mut layer = Vec::new();
    let strip = tabs::strip(s, host, cx, &k, &mut layer).map(|strip| {
        row()
            .key("console-tab-bar")
            .w_full()
            .px(6.0)
            .py(4.0)
            .fill(k.c.bg_deep)
            .border_sides([0.0, 0.0, 0.5, 0.0], k.c.border_muted)
            .child(strip)
    });
    // Its tab keys stay with the window, unless "Send all keys" sends them on.
    let keys = (host.tabs.len() > 1).then_some(tabs::window_keys as baud_console::WindowKeys);
    let tools = console::toolbar(s, place, cx.shortcuts_inhibit_status(), &k, &mut layer);
    // Keys on the left, where the console goes on the right.
    let bar = row()
        .key("console-toolbar")
        .w_full()
        .h(BAR)
        .px(8.0)
        .gap(2.0)
        .center_y()
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 0.5, 0.0], k.c.border_muted)
        .children(tools.keys)
        .child(el().grow(1.0))
        .children(tools.view);
    let base = col()
        .key("console-popout")
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .children(strip)
        .child(bar)
        .child(el().w_full().grow(1.0).min_h(0.0).child(console::pane_at(
            c,
            place,
            s.ui.console_stats,
            s.ui.console_fit,
            cx.pointer_locked(),
            keys,
            &k,
        )));
    console::type_text_dialog(s, place, &k, &mut layer);
    if host.closing {
        close_dialog(s, host, &k, &mut layer);
    }
    if let Some(note) = console::note_toast(c, place, &k) {
        layer.push(rune_kit::ToastRegion::new().toast(note).build(&k));
    }
    rune_kit::root(base, layer)
}

/// A picture-in-picture window: the guest's screen and nothing that sends input. Hovering shows
/// the machine's name and the ways out; pressing anywhere else moves the window.
fn pip_view(s: &State, cx: &mut Cx<State>) -> El {
    // Controls sit on the guest's screen, so they're always light on dark.
    let k = crate::view::kit(cx, true);
    let Some((_, i, c)) = shown(s, cx.window_key()) else {
        return el().key("pip-gone").w_full().h_full().fill(Color::BLACK);
    };
    let screen = match &c.link {
        Link::Failed(why) => disconnected(c, i, why.clone(), &k),
        Link::Open(session) => match session.status() {
            ConsoleStatus::Disconnected(reason) => disconnected(c, i, reason.to_string(), &k),
            // View-only by construction: the monitor has no way to send, and its view no handlers.
            _ => MonitorView::new(&session.monitor())
                .key("pip-screen")
                .build(),
        },
        Link::Requesting => col()
            .key("pip-wait")
            .w_full()
            .h_full()
            .center()
            .child(Spinner::new().size(16.0).build(&k)),
    };
    let to_main = (!c.rowless).then(|| {
        IconButton::new(&TO_MAIN)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label("Control in main window")
            .on_press(move |s: &mut State, tx: &mut Tx| to_main(s, tx, i))
            .build(&k)
            .key("pip-to-main")
    });
    let pop = IconButton::new(&POP_OUT)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Pop out")
        .on_press(move |s: &mut State, tx: &mut rune::Tx| pop_out(s, tx, Place::Slot(i)))
        .build(&k)
        .key("pip-pop-out");
    let shut = IconButton::new(&rune_kit::glyphs::CLOSE)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Close")
        .on_press(move |s: &mut State| close(s, i))
        .build(&k)
        .key("pip-close");
    let controls = row()
        .key("pip-controls")
        .pin(Some(0.0), Some(0.0), Some(0.0), None)
        .h(32.0)
        .pl(10.0)
        .pr(4.0)
        .gap(2.0)
        .center_y()
        .fill(Color::BLACK.alpha(0.6))
        .group_opacity(0.0, 1.0)
        .child(
            text(c.name.clone())
                .font(k.ty.small)
                .color(Color::WHITE.alpha(0.85))
                .truncate()
                .shrink()
                .min_w(0.0),
        )
        .child(el().grow(1.0))
        .children(to_main)
        .child(pop)
        .child(shut);
    // A red dot while the console records: the PiP has no toolbar to show it.
    let recording = c.recording.is_some().then(|| {
        el().key("pip-rec")
            .pin(Some(10.0), None, None, Some(10.0))
            .size(10.0, 10.0)
            .radius(5.0)
            .fill(k.c.danger.fg)
            .help("Recording")
    });
    // Windows and Linux draw no frame around a borderless window: a corner to resize it by.
    // (macOS resizes from any edge on its own, and ignores this.)
    let grip = el()
        .pin(None, None, Some(0.0), Some(0.0))
        .size(14.0, 14.0)
        .window_resize(ResizeEdge::SouthEast);
    el().key("pip")
        .w_full()
        .h_full()
        .fill(Color::BLACK)
        .hover_group_pointer()
        // A press that only just misses a button doesn't move the window.
        .window_drag_thresholded()
        .child(screen)
        .children(recording)
        .child(controls)
        .child(grip)
}

/// A PiP console that ended: one word, the reason in its tooltip, and the way back in (but for
/// a link's, which has no fresh ticket) or out.
fn disconnected(c: &Console, i: usize, why: String, k: &Kit) -> El {
    let place = Place::Slot(i);
    let retry = (!c.rowless).then(|| {
        Button::new("Reconnect")
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut State| console::reconnect(s, place, Seen::default()))
            .build(k)
            .key("pip-retry")
    });
    col()
        .key("pip-problem")
        .w_full()
        .h_full()
        .center()
        .gap(10.0)
        .child(
            text("Disconnected")
                .font(k.ty.ui_medium)
                .color(Color::WHITE.alpha(0.85))
                .help(why),
        )
        .child(
            row().gap(6.0).children(retry).child(
                Button::new("Close")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut State| close(s, i))
                    .build(k)
                    .key("pip-problem-close"),
            ),
        )
}
