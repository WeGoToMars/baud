//! A pop-out's tabs: one per console once it holds two, each with a menu to move or close it,
//! and keys to switch between them.

use baud_console::ConsoleStatus;
use rune::{Cx, El, Icon, KeyEvent, Mods, PhysicalKeyCode, Tx, el};
use rune_kit::shell::{TabItem, TabItemStatus, TabOrientation, TabStrip, TabWords};
use rune_kit::{Kit, MenuItem};

use super::hosts::{Host, console, move_to_window, reorder, select, step};
use crate::State;
use crate::console::{Console, Link, Place};

/// A console's tab: a screen.
static SCREEN: Icon = Icon {
    name: "baud-console-screen",
    view: 16.0,
    body: r#"<rect x="1.5" y="2.5" width="13" height="9" rx="1.2" fill="none" stroke="currentColor" stroke-width="1.1"/><path d="M5.5 14H10.5M8 11.5V14" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linecap="round"/>"#,
};

/// Its machine's name, and its connection's too while another open console's machine has the
/// same name: a tab, a window's title and a menu item tell them apart. Twins on one connection
/// also get the start of their machine's own ID.
pub fn title(s: &State, c: &Console) -> String {
    let mut twins = crate::console::all(s).filter(|(_, o)| o.name == c.name && o.vm != c.vm);
    let Some(first) = twins.next() else {
        return c.name.clone();
    };
    let same_conn = std::iter::once(first)
        .chain(twins)
        .any(|(_, o)| o.vm.conn == c.vm.conn);
    let conn = s.app.connection(c.vm.conn).map(|conn| conn.name.as_str());
    twin_title(&c.name, conn, same_conn.then(|| c.vm.id.as_str()))
}

/// A twin's title: its name, its connection's name, and a short form of its machine's ID when
/// the twin shares the connection. Proxmox's `qemu/990` gives `990`, and Cloud Director's
/// `urn:vcloud:vm:4f1c…` the first 8 characters after its last `:`.
fn twin_title(name: &str, conn: Option<&str>, id: Option<&str>) -> String {
    let id = id.map(|id| {
        let tail = id.rsplit([':', '/']).next().unwrap_or(id);
        tail.chars().take(8).collect::<String>()
    });
    match (conn, id) {
        (Some(conn), Some(id)) => format!("{name} ({conn}, {id})"),
        (Some(conn), None) => format!("{name} ({conn})"),
        (None, Some(id)) => format!("{name} ({id})"),
        (None, None) => name.to_owned(),
    }
}

/// The tab to show after (1) or before (-1) the one shown, for a key the window acts on: ⌘⇧]
/// and ⌘⇧[ on macOS, Ctrl+Page Down and Ctrl+Page Up elsewhere, as in browsers.
fn step_key(key: PhysicalKeyCode, mods: Mods) -> Option<isize> {
    let (next, previous, held) = if cfg!(target_os = "macos") {
        let held = mods.cmd && mods.shift && !mods.alt && !mods.ctrl;
        (
            PhysicalKeyCode::BracketRight,
            PhysicalKeyCode::BracketLeft,
            held,
        )
    } else {
        let held = mods.ctrl && !mods.shift && !mods.alt && !mods.logo;
        (PhysicalKeyCode::PageDown, PhysicalKeyCode::PageUp, held)
    };
    match key {
        _ if !held => None,
        k if k == next => Some(1),
        k if k == previous => Some(-1),
        _ => None,
    }
}

/// The keys a tabbed window keeps from its guest (`ConsoleView::window_keys`).
pub fn window_keys(key: PhysicalKeyCode, mods: Mods) -> bool {
    step_key(key, mods).is_some()
}

/// A pop-out's `on_key`: switches tabs.
pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(by) = tx.physical_key().and_then(|k| step_key(k, ev.mods)) else {
        return false;
    };
    let Some(key) = tx.window_key().map(str::to_owned) else {
        return false;
    };
    if s.ui
        .console_windows
        .host(&key)
        .is_none_or(|h| h.tabs.len() < 2)
    {
        return false;
    }
    // The screen it shows is new, and takes the keyboard as it mounts.
    step(s, &key, by);
    // The window's pointer lock was the old screen's. A screen that asks for one too sits in
    // the same place and would keep it: let it go, so the next guest is captured by its own click.
    tx.cancel_pointer();
    true
}

/// Busy while it connects, failed once it can't or has dropped.
fn status(c: &Console) -> Option<TabItemStatus> {
    match &c.link {
        Link::Requesting => Some(TabItemStatus::Busy),
        Link::Failed(_) => Some(TabItemStatus::Failed),
        Link::Open(session) => match session.status() {
            ConsoleStatus::Connecting => Some(TabItemStatus::Busy),
            ConsoleStatus::Disconnected(_) => Some(TabItemStatus::Failed),
            ConsoleStatus::Connected { .. } => None,
        },
    }
}

const WORDS: TabWords = TabWords {
    close: "Close",
    busy: "Connecting",
    attention: "Needs attention",
    unread: "Unread",
    failed: "Disconnected",
    saved: "Saved",
};

/// Window `host`'s tabs, with a tab's menu in `layer` while it's open. None while it shows one
/// console: its title bar names it.
pub fn strip(
    s: &State,
    host: &Host,
    cx: &mut Cx<State>,
    k: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    if host.tabs.len() < 2 {
        return None;
    }
    let active = console(s, host.active)?.id.to_string();
    let tabs = host.tabs.iter().filter_map(|&i| {
        let c = console(s, i)?;
        let (id, key) = (c.id, host.key.clone());
        let status = status(c);
        let title = title(s, c);
        let tab = TabItem::new(id.to_string(), title.clone())
            .close_label(format!("Close {title}"))
            .status(status)
            .marked(host.menu.is_some_and(|(m, _)| m == id));
        let tab = match c.recording {
            Some(_) => tab.avatar(
                el().size(10.0, 10.0)
                    .radius(5.0)
                    .fill(k.c.danger.fg)
                    .help("Recording"),
            ),
            None => tab.icon(&SCREEN),
        };
        let recording = c.recording.is_some();
        Some(tab.decorate(move |tab, _| {
            let tab = tab.on_secondary_press(move |s: &mut State, at, _| {
                if let Some(h) = s.ui.console_windows.host_mut(&key) {
                    h.menu = Some((id, at));
                }
            });
            // The strip says what the status mark shows; this says the red dot too.
            match (recording, status) {
                (false, _) => tab,
                (true, Some(TabItemStatus::Busy)) => tab.description("Connecting, recording"),
                (true, Some(TabItemStatus::Failed)) => tab.description("Disconnected, recording"),
                (true, _) => tab.description("Recording"),
            }
        }))
    });
    let key = host.key.clone();
    let (k1, k2, k3, k4) = (key.clone(), key.clone(), key.clone(), key.clone());
    let strip = TabStrip::new("console-tabs", TabOrientation::Horizontal)
        .label("Consoles")
        .words(WORDS)
        .tabs(tabs)
        .active(Some(active.as_str()))
        .viewport_width(cx.layout_size("console-tabs").map(|z| z[0]))
        .drag_state(&host.drag, move |s: &mut State| {
            s.ui.console_windows.drag(&k1)
        })
        .on_select(move |s: &mut State, id: &str, tx: &mut Tx| {
            if let Some(i) = s.ui.console_windows.tab(&k2, id) {
                select(s, i);
                // Keys go back to the guest, from the tab the click focused.
                tx.focus_when_shown("console", false);
            }
        })
        .on_close(move |s: &mut State, id: &str, _: &mut Tx| {
            if let Some(i) = s.ui.console_windows.tab(&k3, id) {
                super::close(s, i);
            }
        })
        .on_reorder(
            move |s: &mut State, r: rune_kit::shell::TabReorder, _: &mut Tx| {
                reorder(s, &k4, &r.id, r.from, r.to);
            },
        )
        .build_layered(k, layer);
    let open = host.menu.and_then(|(id, at)| {
        let i = s.ui.console_windows.tab(&key, &id.to_string())?;
        Some((i, at))
    });
    let shut = key.clone();
    let menu = rune_kit::context_menu("console-tab", strip, open.map(|(_, at)| at))
        .label("Console")
        .focus_return("console")
        .on_close(move |s: &mut State| {
            if let Some(h) = s.ui.console_windows.host_mut(&shut) {
                h.menu = None;
            }
        });
    let menu = match open {
        Some((i, _)) => items(s, menu, &key, i),
        None => menu,
    };
    Some(menu.build(k, layer))
}

/// A tab's menu in window `key`: where else its console can go, and closing it.
fn items(s: &State, menu: rune_kit::Menu, key: &str, i: usize) -> rune_kit::Menu {
    let others = s.ui.console_windows.popouts().filter(|&(k, _)| k != key);
    let others: Vec<(String, String)> = others
        .filter_map(|(k, shown)| Some((k.to_owned(), title(s, console(s, shown)?))))
        .collect();
    let rowless = console(s, i).is_some_and(|c| c.rowless);
    // Each item closes the menu first: what it does may close its window.
    let item = |label: String, id: &str, f: fn(&mut State, &mut Tx, usize, &str), to: String| {
        let key = key.to_owned();
        MenuItem::new(label)
            .key(format!("console-tab/{id}"))
            .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                if let Some(h) = s.ui.console_windows.host_mut(&key) {
                    h.menu = None;
                }
                f(s, tx, i, &to);
            })
    };
    let mut menu = menu.item(item(
        "Move to new window".into(),
        "detach",
        |s, tx, i, _| super::detach(s, tx, i),
        String::new(),
    ));
    for (to, name) in others {
        let id = format!("to/{to}");
        let f = |s: &mut State, _: &mut Tx, i, to: &str| move_to_window(s, i, to);
        menu = menu.item(item(format!("Move to {name}"), &id, f, to));
    }
    menu = menu.item(item(
        "Picture in picture".into(),
        "pip",
        |s, tx, i, _| super::pip(s, tx, Place::Slot(i)),
        String::new(),
    ));
    if !rowless {
        let f = |s: &mut State, tx: &mut Tx, i, _: &str| super::to_main(s, tx, i);
        menu = menu.item(item(
            "Return to main window".into(),
            "to-main",
            f,
            String::new(),
        ));
    }
    let f = |s: &mut State, _: &mut Tx, i, _: &str| super::close(s, i);
    menu.separator()
        .item(item("Close".into(), "close", f, String::new()))
}

#[cfg(test)]
mod tests {
    use super::twin_title;

    #[test]
    fn twins_on_one_connection_differ_by_their_id() {
        assert_eq!(twin_title("web", Some("Lab"), None), "web (Lab)");
        assert_eq!(
            twin_title("web", Some("Lab"), Some("990")),
            "web (Lab, 990)"
        );
        assert_eq!(
            twin_title("web", Some("Lab"), Some("qemu/991")),
            "web (Lab, 991)"
        );
        assert_eq!(
            twin_title("web", Some("Lab"), Some("urn:vcloud:vm:4f1c2a9e-77d1")),
            "web (Lab, 4f1c2a9e)"
        );
    }
}
