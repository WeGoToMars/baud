//! A console's toolbar controls: keys for the guest, and the view's own.

use baud_console::{ConsoleSession, KeyCode, key_for_code};
use rune::{El, Icon, ShortcutsInhibitStatus, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, IconButton, IconButtonVariant, Kit, MenuItem,
    glyphs,
};

use super::clipboard;
use super::menu::MenuButton;
use super::{
    Console, Place, ToolMenu, at, at_mut, capture, close, open_type_text, toggle_fit, toggle_stats,
};
use crate::{Popup, State};
use crate::{console_window, view};

/// Ctrl+Alt+Del: three stacked key caps.
static KEYS: Icon = Icon {
    name: "baud-console-keys",
    view: 16.0,
    body: r#"<rect x="1.5" y="5" width="3.5" height="6" rx="1" fill="none" stroke="currentColor" stroke-width="1.1"/><rect x="6.25" y="5" width="3.5" height="6" rx="1" fill="none" stroke="currentColor" stroke-width="1.1"/><rect x="11" y="5" width="3.5" height="6" rx="1" fill="none" stroke="currentColor" stroke-width="1.1"/>"#,
};

/// Stop typing: a filled square, as on a media player.
pub(super) static STOP: Icon = Icon {
    name: "baud-console-stop",
    view: 16.0,
    body: r#"<rect x="4" y="4" width="8" height="8" rx="1.5" fill="currentColor"/>"#,
};

/// Pop out: a window with an arrow leaving it.
pub static POP_OUT: Icon = Icon {
    name: "baud-console-pop-out",
    view: 16.0,
    body: r#"<path d="M7 2.5H3.5C2.95 2.5 2.5 2.95 2.5 3.5V12.5C2.5 13.05 2.95 13.5 3.5 13.5H12.5C13.05 13.5 13.5 13.05 13.5 12.5V9" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linecap="round"/><path d="M9.5 2.5H13.5V6.5M13.5 2.5L7.5 8.5" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Open in a tab: a window with a tab on top.
static TO_TAB: Icon = Icon {
    name: "baud-console-to-tab",
    view: 16.0,
    body: r#"<path d="M1.5 6.5V12.3C1.5 12.95 2.05 13.5 2.7 13.5H13.3C13.95 13.5 14.5 12.95 14.5 12.3V7.7C14.5 7.05 13.95 6.5 13.3 6.5H1.5ZM1.5 6.5V3.7C1.5 3.05 2.05 2.5 2.7 2.5H6.3C6.95 2.5 7.5 3.05 7.5 3.7V6.5" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linejoin="round"/>"#,
};

/// Picture in picture: a screen with a small screen in its corner.
pub static PIP: Icon = Icon {
    name: "baud-console-pip",
    view: 16.0,
    body: r#"<rect x="1.5" y="3" width="13" height="10" rx="1.2" fill="none" stroke="currentColor" stroke-width="1.1"/><rect x="8" y="8" width="5" height="3.5" rx="0.6" fill="currentColor"/>"#,
};

/// Back into the main window: an arrow entering a window.
pub static TO_MAIN: Icon = Icon {
    name: "baud-console-to-main",
    view: 16.0,
    body: r#"<path d="M9 2.5H12.5C13.05 2.5 13.5 2.95 13.5 3.5V12.5C13.5 13.05 13.05 13.5 12.5 13.5H3.5C2.95 13.5 2.5 13.05 2.5 12.5V9" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linecap="round"/><path d="M2.5 6.5V2.5M2.5 2.5H6.5M2.5 2.5L8.5 8.5M8.5 4.5V8.5H4.5" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Key chords the toolbar sends, by W3C key code names. Ctrl+Alt+Del has its own button; the
/// rest are in its menu (Linux: restart X, switch virtual terminal).
const CTRL_ALT_DEL: &[&str] = &["ControlLeft", "AltLeft", "Delete"];

const MORE_CHORDS: &[(&str, &[&str])] = &[
    (
        "Ctrl+Alt+Backspace",
        &["ControlLeft", "AltLeft", "Backspace"],
    ),
    ("Ctrl+Alt+F1", &["ControlLeft", "AltLeft", "F1"]),
    ("Ctrl+Alt+F2", &["ControlLeft", "AltLeft", "F2"]),
    ("Ctrl+Alt+F3", &["ControlLeft", "AltLeft", "F3"]),
    ("Ctrl+Alt+F4", &["ControlLeft", "AltLeft", "F4"]),
    ("Ctrl+Alt+F5", &["ControlLeft", "AltLeft", "F5"]),
    ("Ctrl+Alt+F6", &["ControlLeft", "AltLeft", "F6"]),
    ("Ctrl+Alt+F7", &["ControlLeft", "AltLeft", "F7"]),
];

fn chord(names: &[&str]) -> Vec<KeyCode> {
    names.iter().filter_map(|n| key_for_code(n)).collect()
}

/// A console's toolbar controls, in the two groups every console toolbar shows: what goes to the
/// guest on the left, and the view's own controls on the right.
#[derive(Default)]
pub struct Tools {
    /// Typing, clipboard and keyboard controls.
    pub keys: Vec<El>,
    /// Capture, view options, picture in picture, the other window, close: the same
    /// order in every window.
    pub view: Vec<El>,
}

/// The console's toolbar controls for `place`. An open menu goes into `layer`. `shortcuts` is
/// the window's [`rune::Cx::shortcuts_inhibit_status`].
pub fn toolbar(
    s: &State,
    place: Place,
    shortcuts: ShortcutsInhibitStatus,
    k: &Kit,
    layer: &mut Vec<El>,
) -> Tools {
    let Some(c) = at(s, place) else {
        return Tools::default();
    };
    let keys = keys_buttons(s, c, place, k, layer);
    let capture = capture::controls(s, c, place, k, layer);
    let mut out = vec![capture, view_options(s, c, place, shortcuts, k, layer)];
    let free = console_window::free_slot(s).is_some();
    let full = "Close a console in another window first";
    match place {
        Place::Main => {
            out.push(pip_button(place, free, k));
            out.push(tab_button(s, free, k, layer));
            out.push(
                IconButton::new(&POP_OUT)
                    .variant(IconButtonVariant::GhostMuted)
                    .label("Open in a new window")
                    .help(if free { "Open in a new window" } else { full })
                    .disabled(!free)
                    .on_press(|s: &mut State, tx: &mut rune::Tx| {
                        console_window::pop_out(s, tx, Place::Main)
                    })
                    .build(k)
                    .key("console-pop-out"),
            );
            out.push(close_button(k));
        }
        Place::Slot(i) => {
            out.push(pip_button(place, true, k));
            // The main window shows a console beside its machine's row, which a link's lacks.
            out.extend((!c.rowless).then(|| {
                IconButton::new(&TO_MAIN)
                    .variant(IconButtonVariant::GhostMuted)
                    .label("Return to main window")
                    .on_press(move |s: &mut State, tx: &mut rune::Tx| {
                        console_window::to_main(s, tx, i)
                    })
                    .build(k)
                    .key("console-to-main")
            }));
            out.push(
                IconButton::new(&rune_kit::glyphs::CLOSE)
                    .variant(IconButtonVariant::GhostMuted)
                    .label("Close console")
                    .on_press(move |s: &mut State| console_window::close(s, i))
                    .build(k)
                    .key("console-close"),
            );
        }
    }
    // A click on the toolbar leaves the keyboard with the guest: a focused button would take
    // every key after it. Tab still reaches the buttons.
    let calm = |v: Vec<El>| {
        v.into_iter()
            .map(|e| e.keyboard_focus_only().preserve_focus_on_press(true))
            .collect()
    };
    Tools {
        keys: calm(keys),
        view: calm(out),
    }
}

fn pip_button(place: Place, enabled: bool, k: &Kit) -> El {
    IconButton::new(&PIP)
        .variant(IconButtonVariant::GhostMuted)
        .label("Picture in picture")
        .help(if enabled {
            "Picture in picture"
        } else {
            "Close a console in another window first"
        })
        .disabled(!enabled)
        .on_press(move |s: &mut State, tx: &mut rune::Tx| console_window::pip(s, tx, place))
        .build(k)
        .key("console-pip")
}

/// Moves the main pane's console into a tab of the one pop-out there is, or of one picked from
/// a menu by its title; with none, into a new window.
fn tab_button(s: &State, free: bool, k: &Kit, layer: &mut Vec<El>) -> El {
    let off = (!free).then_some("Close a console in another window first");
    let windows = console_window::popouts(s);
    if let [_, _, ..] = windows.as_slice() {
        let more = MenuButton {
            key: "console-tab",
            icon: &TO_TAB,
            label: "Open in a tab",
            popup: Popup::ConsoleMenu(Place::Main, ToolMenu::Tabs),
            off,
        };
        let items = |menu: rune_kit::Menu| {
            windows.into_iter().fold(menu, |menu, (key, title)| {
                menu.item(
                    MenuItem::new(title)
                        .key(format!("console-tab/{key}"))
                        .on_select_tx(move |s: &mut State, tx: &mut rune::Tx| {
                            console_window::to_tab(s, tx, Some(&key));
                        }),
                )
            })
        };
        return more.build(s, items, k, layer);
    }
    let to = windows.into_iter().next();
    let help = match &to {
        _ if !free => "Close a console in another window first".to_owned(),
        Some((_, title)) => format!("Open in a tab beside {title}"),
        None => "Open in a tab in a new window".to_owned(),
    };
    IconButton::new(&TO_TAB)
        .variant(IconButtonVariant::GhostMuted)
        .label("Open in a tab")
        .help(help)
        .disabled(!free)
        .on_press(move |s: &mut State, tx: &mut rune::Tx| {
            console_window::to_tab(s, tx, to.as_ref().map(|(key, _)| key.as_str()))
        })
        .build(k)
        .key("console-tab")
}

/// Type text, Ctrl+Alt+Del, and a menu of other chords.
fn keys_buttons(s: &State, c: &Console, place: Place, k: &Kit, layer: &mut Vec<El>) -> Vec<El> {
    let ready = c.connected();
    let why = (!ready).then_some("The console isn't connected");
    let typing = c.session().and_then(ConsoleSession::typing);
    let type_text = match typing {
        // Only while typing: a stop button that stands out, and how far it has got.
        Some(p) => row()
            .key("console-typing")
            .gap(6.0)
            .center_y()
            .child(
                Button::new("Stop typing")
                    .icon(&STOP)
                    .variant(ButtonVariant::Danger)
                    .help("Stop typing; the rest of the text isn't sent")
                    .on_press(move |s: &mut State| {
                        if let Some(session) = at(s, place).and_then(Console::session) {
                            // It may stop an agent's typing: the owner took over.
                            session.note_owner_input();
                            session.stop_typing();
                        }
                    })
                    .build(k)
                    .key("console-type-stop")
                    .keyboard_focus_only()
                    .preserve_focus_on_press(true),
            )
            .child(
                text(format!("{} / {}", p.typed, p.total))
                    .key("console-type-progress")
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .font_features([(*b"tnum", 1)])
                    .help(format!("Typed {} of {} characters", p.typed, p.total)),
            ),
        None => IconButton::new(&glyphs::KEYBOARD)
            .variant(IconButtonVariant::GhostMuted)
            .label("Type text")
            .help(why.unwrap_or("Type text into the machine, one key at a time"))
            .disabled(!ready)
            .on_press(move |s: &mut State| open_type_text(s, place))
            .build(k)
            .key("console-type"),
    };
    let button = IconButton::new(&KEYS)
        .variant(IconButtonVariant::GhostMuted)
        .label("Send Ctrl+Alt+Del")
        .help(why.unwrap_or("Send Ctrl+Alt+Del"))
        .disabled(!ready)
        .on_press(move |s: &mut State| send_keys(s, place, CTRL_ALT_DEL))
        .build(k)
        .key("console-cad")
        .keyboard_focus_only()
        .preserve_focus_on_press(true);
    let more = MenuButton {
        key: "console-keys",
        icon: &rune_kit::glyphs::CHEVRON_DOWN,
        label: "Send other keys",
        popup: Popup::ConsoleMenu(place, ToolMenu::Keys),
        off: why,
    };
    let chords = |menu: rune_kit::Menu| {
        MORE_CHORDS.iter().fold(menu, |menu, &(label, names)| {
            menu.item(
                MenuItem::new(label)
                    .key(format!("console-keys/{label}"))
                    .on_select(move |s: &mut State| send_keys(s, place, names)),
            )
        })
    };
    let keys = row()
        .center_y()
        .child(button)
        .child(more.build(s, chords, k, layer));
    // While an agent's batch runs, so the owner knows whose input this is and how to stop it.
    let agent = c.agent.driving().then(|| {
        Badge::new("Agent")
            .variant(BadgeVariant::Accent)
            .build(k)
            .key("console-agent")
            .help("Press a key or click to take over")
    });
    let clipboard = clipboard::button(s, c, place, k, layer);
    agent
        .into_iter()
        .chain([type_text, clipboard, keys])
        .collect()
}

/// Sends a chord to the console at `place`, as the owner's input.
pub fn send_keys(s: &mut State, place: Place, names: &[&str]) {
    if let Some(session) = at(s, place).and_then(Console::session) {
        session.note_owner_input();
        session.send_keys(&chord(names));
    }
}

/// What "Send all keys" sends the guest that the system or the window would otherwise act on,
/// a pop-out's tab keys included. The system's are those Rune takes with
/// `Tx::set_inhibit_shortcuts`.
const ALL_KEYS_HELP: &str = if cfg!(target_os = "macos") {
    "⌘Tab, ⌘Space, ⌘Q, ⌘W, ⌘M and the tab keys ⌘⇧[ and ⌘⇧] go to the machine instead of the Mac or this window"
} else if cfg!(windows) {
    "Alt+Tab, the Windows key, Alt+F4, Alt+Space and the tab keys Ctrl+Page Up and Ctrl+Page Down go to the machine instead of Windows or this window"
} else {
    "Alt+Tab, Super and the tab keys Ctrl+Page Up and Ctrl+Page Down go to the machine instead of the desktop or this window. Some desktops ask first"
};

/// The help for "Send all keys", saying when the system keeps its shortcuts.
fn all_keys_help(shortcuts: ShortcutsInhibitStatus) -> &'static str {
    match shortcuts {
        ShortcutsInhibitStatus::PermissionRequired => {
            "⌘Tab, ⌘Space and the Mac's other shortcuts stay with the Mac until baud is allowed in System Settings › Privacy & Security › Accessibility"
        }
        ShortcutsInhibitStatus::Unsupported => {
            "This desktop keeps its own shortcuts, such as Alt+Tab. The tab keys and this window's other keys go to the machine"
        }
        _ => ALL_KEYS_HELP,
    }
}

/// View toggles for the guest's resolution, the connection stats bar and where the window's own
/// keys go.
fn view_options(
    s: &State,
    c: &Console,
    place: Place,
    shortcuts: ShortcutsInhibitStatus,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let more = MenuButton {
        key: "console-view",
        icon: &view::MORE,
        label: "Console view options",
        popup: Popup::ConsoleMenu(place, ToolMenu::View),
        off: None,
    };
    // The guest can only be resized once the server says it takes resolution requests.
    let able = c.session().is_some_and(ConsoleSession::can_fit_guest);
    let help = match () {
        _ if able => "",
        _ if !c.connected() => "The console isn't connected",
        _ => "This console can't change the guest's resolution",
    };
    let fit = MenuItem::new("Resize guest to fit window")
        .key("console-fit-toggle")
        .checked(s.ui.console_fit)
        .disabled(!able)
        .help(help)
        .on_select(toggle_fit);
    let stats = MenuItem::new("Show connection stats")
        .key("console-stats-toggle")
        .checked(s.ui.console_stats)
        .on_select(toggle_stats);
    let all_keys = MenuItem::new("Send all keys to the machine")
        .key("console-all-keys-toggle")
        .checked(c.all_keys)
        .help(all_keys_help(shortcuts))
        .on_select(move |s| {
            if let Some(c) = at_mut(s, place) {
                c.all_keys = !c.all_keys;
            }
        });
    let items = |menu: rune_kit::Menu| menu.item(fit).item(stats).item(all_keys);
    more.build(s, items, k, layer)
}

/// The toolbar's way back to the machine list.
pub fn close_button(k: &Kit) -> El {
    IconButton::new(&rune_kit::glyphs::CLOSE)
        .variant(IconButtonVariant::GhostMuted)
        .label("Close console")
        .on_press(close)
        .build(k)
        .key("console-close")
}
