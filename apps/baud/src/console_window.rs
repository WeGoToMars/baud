//! Consoles in their own windows: a pop-out (full console, its own toolbar) or a small
//! view-only picture-in-picture (PiP) window that floats over everything.
//!
//! The windows are Rune shared windows: they draw and change the same `State` as the main
//! window, and find what they show by their window's key (`console-popout-0`, `console-pip-1`)
//! in [`hosts`]. A slot holds one console; moving a console between places moves the
//! `Console`, never its connection.

mod hosts;

use baud_console::{ConsoleStatus, MonitorView};
use baud_core::ObjectRef;
use baud_engine::Seen;
use rune::{
    Align, Chrome, Color, Cx, DisplayTarget, El, MacWindowOptions, OverlayPlacement, ResizeEdge,
    ScreenEdge, SharedWindowSpec, Tx, WindowOptions, WindowPlacement, col, el, row, text,
};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, Spinner};

use crate::State;
use crate::console::{self, Console, Link, POP_OUT, Place, TO_MAIN};

/// The toolbar's height in a pop-out window.
const BAR: f32 = 40.0;
/// The status bar's height (`console::screen::status_bar`).
const STATS_BAR: f32 = 28.0;

use hosts::unhost;
pub use hosts::{ConsoleWindows, Mode, console, console_mut, consoles, find, free_slot, shown};

/// Brings a console's window to the front.
pub fn focus(w: &ConsoleWindows, i: usize) {
    if let Some(w) = w.host_of(i).and_then(|h| h.window.as_ref()) {
        w.focus();
    }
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
    new_window(s, tx, Mode::PopOut, i);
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
    let i = match from {
        Place::Main => {
            let Some(i) = free_slot(s) else { return };
            let Some(console) = s.ui.console.take() else {
                return;
            };
            console::leaving(s, Place::Main);
            s.ui.console_windows.slots[i] = Some(console);
            i
        }
        Place::Slot(i) => {
            let w = &s.ui.console_windows;
            if w.host_of(i).is_none_or(|h| h.mode == mode) {
                return;
            }
            unhost(s, i);
            i
        }
    };
    new_window(s, tx, mode, i);
}

/// Moves a window's console back into the main pane, selects its machine and raises the main
/// window. A console already in the main pane (another machine's) is closed.
pub fn to_main(s: &mut State, i: usize) {
    unhost(s, i);
    let Some(c) = s.ui.console_windows.slots[i].take() else {
        return;
    };
    console::close(s);
    s.select_vm(&c.vm);
    s.ui.console = Some(c);
    if let Some(app) = &s.ui.console_windows.app {
        app.open();
    }
}

/// Closes the console in slot `i` and its connection. Its window closes with its last tab.
pub fn close(s: &mut State, i: usize) {
    unhost(s, i);
    if let Some(c) = s.ui.console_windows.slots[i].take() {
        c.end();
    }
}

/// A new window of `mode` for slot `i`'s console.
fn new_window(s: &mut State, tx: &mut Tx, mode: Mode, i: usize) {
    let h = s.ui.console_windows.add(mode, i);
    open_window(s, tx, h);
}

/// Opens window `h`, in its mode, named for the console it shows.
fn open_window(s: &mut State, tx: &mut Tx, h: usize) {
    let frame = s.ui.console_windows.pip_frame;
    let stats = s.ui.console_stats;
    let w = &mut s.ui.console_windows;
    let host = w.host_at(h);
    let (key, mode, i) = (host.key.clone(), host.mode, host.active);
    let Some(c) = w.slots[i].as_ref() else { return };
    let name = c.name.clone();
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
        .poll(popout_poll)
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

/// A console window closed by the user (a pop-out's close button or ⌘W) closes its consoles.
/// One closed because its last console left is out of the model already, and does nothing.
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

/// Keeps a pop-out's title up to date: the machine's name, then "● REC 02:13" while its
/// console records. Also samples its console's status bar numbers, and puts a finished
/// screenshot on the clipboard, which the main window doesn't do while it's hidden.
fn popout_poll(s: &mut State, _: f64, tx: &mut Tx) -> bool {
    crate::attention::on_poll(s, tx);
    let Some((_, i, c)) = shown(s, tx.window_key()) else {
        return false;
    };
    let title = match console::record::badge(c) {
        Some(badge) => format!("{} {badge}", c.name),
        None => c.name.clone(),
    };
    crate::wake(tx, crate::Wake::Recording, console::record::next_tick(c));
    tx.set_title(title);
    let stats = s.ui.console_stats;
    let now = std::time::Instant::now();
    console::poll(console_mut(s, i), stats, tx)
        | console::poll_clipboard(s, tx)
        | console::poll_transfers(s, console::Place::Slot(i), now, tx)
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

/// A pop-out window: the console's toolbar over its screen.
fn popout_view(s: &State, cx: &mut Cx<State>) -> El {
    let k = crate::view::kit(cx, cx.system_dark());
    let Some((_, i, c)) = shown(s, cx.window_key()) else {
        return el().key("console-gone").w_full().h_full().fill(k.c.bg_base);
    };
    let place = Place::Slot(i);
    let mut layer = Vec::new();
    let tools = console::toolbar(s, place, &k, &mut layer);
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
        .child(bar)
        .child(el().w_full().grow(1.0).min_h(0.0).child(console::pane_at(
            c,
            place,
            s.ui.console_stats,
            s.ui.console_fit,
            cx.pointer_locked(),
            &k,
        )));
    console::type_text_dialog(s, place, &k, &mut layer);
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
            .on_press(move |s: &mut State| to_main(s, i))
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
        .window_drag()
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
