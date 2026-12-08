//! The Agents window: Calls, with the asks waiting for
//! the owner pinned on top ([`ask`]), Permissions and Setup. It's one shared window, opened
//! from the sidebar's Agents row and the app menu. While it isn't in front, the oldest ask
//! shows as a dialog in the main window instead, once no other dialog is up there. The main
//! window also has a machine's Agents section ([`machine`]) and each connection row's Agent
//! access menu ([`connection_menu`]).

mod ask;
mod calls;
mod machine;
mod permissions;
mod setup;

use std::collections::HashSet;

use baud_core::{ConnectionId, ObjectRef};
use baud_engine::AppState;
use rune::{
    Cx, El, MenuItem, PointerPress, SharedWindowSpec, TextEdit, Tx, WindowHandle, col, el, row,
    text,
};
use rune_kit::shell::{RowStatus, SidebarRow};
use rune_kit::{Kit, Link, MenuEntry, SegmentedControl, context_menu};

use crate::mcp::asks::AskState;
use crate::mcp::permit::mode_label;
use crate::mcp::policy::{Mode, Scope, Value};
use crate::{Exit, Modal, State};

pub use machine::section;
pub use permissions::Shown;

/// The window's key, which tests and `--window` find it by.
pub const KEY: &str = "agents";

/// What the Agents window keeps between frames.
#[derive(Default)]
pub struct Window {
    handle: Option<WindowHandle>,
    /// Whether it's in front: then asks show there rather than in the main window.
    pub focused: bool,
    pub tab: Tab,
    /// The call whose details show.
    pub selected: Option<u64>,
    /// Its screenshots, decoded to draw.
    shots: calls::Shots,
    /// Calls' search: what a call did, its machine, client or status.
    pub search: TextEdit,
    /// Whether Calls' Details, a call's parameters and result, are open.
    pub details: bool,
    /// The ask whose Deny is being written, and its reason.
    pub deny: Option<(String, TextEdit)>,
    /// The ask whose Allow ▾ menu is open.
    pub menu: Option<String>,
    /// Asks the owner put off in the main window: they wait in the Agents window.
    pub later: HashSet<String>,
    /// Setup's port, as typed.
    pub port: TextEdit,
    /// The agent Setup shows the setup for: Claude Code at each launch.
    agent: setup::Snippet,
    /// Setup's field: that agent's setup, its token masked.
    setup: TextEdit,
    /// When Setup's copy button turns back from its check, on the window's clock.
    copied: Option<f64>,
    /// The selected call's open menu: Allow from now on ▾ or Block ▾.
    pub call_menu: Option<Value>,
    /// Where Permissions looks.
    pub shown: Shown,
    /// Permissions lists only the rows set where it looks.
    pub set_here: bool,
    /// Permissions' search for a machine.
    pub find: TextEdit,
    /// A connection row's menu in the main window: where it opened, and whether its Agent
    /// access submenu is open.
    pub connection_menu: Option<(ConnectionId, PointerPress, bool)>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Calls,
    Permissions,
    Setup,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Calls, Tab::Permissions, Tab::Setup];
}

/// Opens the Agents window, or brings it to the front.
pub fn open(s: &mut State, tx: &mut Tx) {
    if let Some(w) = &s.mcp.window.handle {
        w.focus();
        return;
    }
    s.mcp.window.port = TextEdit::new(s.mcp.settings.port.to_string());
    crate::mcp::read_token(s);
    s.mcp.window.handle = Some(tx.open_shared_window(spec()));
    s.mcp.window.focused = true;
}

/// "Edit in Agents…": the window on Permissions for machine `vm`.
pub fn open_on(s: &mut State, tx: &mut Tx, vm: ObjectRef) {
    open(s, tx);
    s.mcp.window.tab = Tab::Permissions;
    s.mcp.window.shown = Shown::Machine(vm);
}

/// The app menu's "Agents…", which opens the same window as the sidebar's row.
pub fn menu_item() -> MenuItem<State> {
    MenuItem::new("Agents…", open)
}

/// The window, for [`open`] and the scenes.
pub fn spec() -> SharedWindowSpec<State> {
    SharedWindowSpec::new(KEY, "Agents", (860.0, 600.0), view)
        .min_size((620.0, 420.0))
        .on_focus(|s: &mut State, focused, tx: &mut Tx| {
            s.mcp.window.focused = focused;
            crate::attention::on_focus(s, KEY, focused, tx);
        })
        .poll(|s: &mut State, now, tx| {
            crate::attention::on_poll(s, tx);
            calls::poll(s, now, tx) | setup::poll(s, now, tx)
        })
        .on_close(|s: &mut State, _| {
            crate::attention::on_close(s, KEY);
            let w = &mut s.mcp.window;
            w.handle = None;
            w.focused = false;
            w.shots = calls::Shots::default();
            // A window opened again starts its clock again.
            w.copied = None;
        })
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = crate::view::kit(cx, cx.system_dark());
    // Text given no colour (headings, values, the clients) takes the kit's: Rune draws it white
    // otherwise, which a light theme can't show.
    cx.foreground(k.c.text_base);
    let mut layer = Vec::new();
    let tab = s.mcp.window.tab;
    let tabs = SegmentedControl::new(&["Calls", "Permissions", "Setup"], Some(tab as usize))
        .label("Agents")
        .fit()
        .on_pick(|s: &mut State, i, _| s.mcp.window.tab = Tab::ALL[i]);
    let body = match tab {
        Tab::Calls => {
            let calls = calls::tab(s, &k, &mut layer);
            let (size, still) = (cx.window_size(), cx.is_reduced_motion());
            layer.extend(calls::full_size(s, &k, size, still));
            calls
        }
        Tab::Permissions => permissions::tab(s, &k),
        Tab::Setup => setup::tab(s, &k),
    };
    let base = col()
        .key("agents")
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .child(header(s, tabs.build(&k).key("agents-tab"), &k))
        .child(body);
    rune_kit::root(base, layer)
}

/// The tabs, centred, and the server's state with a link that turns it on or off: an empty
/// side as wide as that one keeps the tabs in the middle. Near the window's narrowest the
/// state keeps its words and the empty side gives way, so the tabs move left a little.
fn header(s: &State, tabs: El, k: &Kit) -> El {
    let (now, why) = server_state(s);
    let mut now = text(now).font(k.ty.small).color(k.c.text_muted);
    if let Some(why) = why {
        now = now.help(why);
    }
    let turn = match s.mcp.settings.enabled {
        true => "Turn off",
        false => "Turn on",
    };
    let link = Link::new(turn)
        .on_press(|s: &mut State| crate::mcp::set_enabled(s, !s.mcp.settings.enabled))
        .build(k)
        .key("agents-server");
    let server = row()
        .grow(1.0)
        .gap(8.0)
        .center_y()
        .justify_end()
        .child(now)
        .child(link);
    row()
        .key("agents-tabs")
        .w_full()
        .padding(12.0)
        .gap(12.0)
        .center_y()
        .child(el().grow(1.0))
        .child(tabs)
        .child(server)
}

/// The agent server's state in a few words, and why it couldn't start.
fn server_state(s: &State) -> (String, Option<String>) {
    match (s.mcp.port(), &s.mcp.failed) {
        (Some(port), _) => (format!("On at 127.0.0.1:{port}"), None),
        (None, Some(why)) => ("Couldn't start".into(), Some(why.clone())),
        (None, None) if s.mcp.settings.enabled => ("Starting".into(), None),
        (None, None) => ("Agent server off".into(), None),
    }
}

/// The sidebar's Agents row: the server's state, and how many asks wait for the owner.
pub fn sidebar_row(s: &State, k: &Kit) -> El {
    let waiting = waiting(s).count();
    let (state, status) = match (s.mcp.port(), waiting, s.mcp.calls.running()) {
        (None, _, _) => ("Off", None),
        (Some(_), 1.., _) => ("Waiting for you", Some(RowStatus::Attention)),
        (Some(_), _, true) => ("Working", Some(RowStatus::Busy)),
        (Some(_), ..) => ("On", Some(RowStatus::Unread)),
    };
    let mut r = SidebarRow::new("Agents")
        .icon(&rune_kit::glyphs::SPARKLE)
        .height(32.0)
        .on_select(|s: &mut State, tx| open(s, tx));
    if waiting > 0 {
        r = r.detail(format!("{waiting} waiting"));
    }
    if let Some(status) = status {
        r = r.status(status);
    }
    r.build(k).help(state).key("agents-row")
}

/// The asks waiting for the owner, oldest first.
fn waiting(s: &State) -> impl Iterator<Item = crate::mcp::asks::Ask> {
    let list = s.mcp.asks.list().into_iter();
    list.filter(|(_, state)| *state == AskState::Pending)
        .map(|(ask, _)| ask)
}

/// The oldest ask the owner hasn't put off, as a dialog over the main window, while the
/// Agents window isn't in front and no other dialog is up.
pub fn ask_dialog(s: &State, k: &Kit, layer: &mut Vec<El>) {
    if let Some(a) = shown(s) {
        ask::dialog(s, &a, k, layer);
    }
}

/// Whether [`ask_dialog`] shows one.
pub fn asking(s: &State) -> bool {
    shown(s).is_some()
}

fn shown(s: &State) -> Option<crate::mcp::asks::Ask> {
    let other = !matches!((&s.ui.modal, s.ui.exit), (Modal::None, Exit::Running));
    if s.mcp.window.focused || other {
        return None;
    }
    waiting(s).find(|a| !s.mcp.window.later.contains(&a.id))
}

/// Connection `conn`'s row with its menu, which right-clicking opens: Agent access ▸ the
/// connection's own mode, or the mode everywhere. While YOLO is on, it says YOLO overrides them.
pub fn connection_menu(s: &State, conn: ConnectionId, row: El, k: &Kit, layer: &mut Vec<El>) -> El {
    let open = s.mcp.window.connection_menu.filter(|(c, ..)| *c == conn);
    let row = row.on_secondary_press(move |s: &mut State, at, _| {
        s.mcp.window.connection_menu = Some((conn, at, false));
    });
    let p = &s.mcp.settings.policy;
    let own = p.connection_modes.get(&conn).copied();
    let mut modes = Vec::new();
    if p.yolo {
        modes.push(MenuEntry::Label(
            "YOLO overrides these until baud quits".into(),
        ));
    }
    for mode in std::iter::once(None).chain(Mode::ALL.map(Some)) {
        let label = mode.map_or_else(
            || format!("Same as everywhere ({})", mode_label(p.mode)),
            |m| mode_label(m).to_owned(),
        );
        let pick = move |s: &mut State| {
            s.mcp.window.connection_menu = None;
            let work = s.mcp.settings.policy.set_connection_mode(conn, mode);
            crate::mcp::save(s, work);
        };
        let key = mode.map_or("same", Mode::name);
        let item = rune_kit::MenuItem::new(label).key(format!("agent-access/{key}"));
        modes.push(MenuEntry::item(item.checked(own == mode).on_select(pick)));
    }
    let sub = |s: &mut State, open: bool| {
        if let Some(menu) = &mut s.mcp.window.connection_menu {
            menu.2 = open;
        }
    };
    let access = rune_kit::MenuItem::new("Agent access")
        .key("agent-access")
        .submenu(modes, open.is_some_and(|(.., sub)| sub))
        .on_submenu(sub)
        .on_select(move |s: &mut State| sub(s, true));
    context_menu(
        format!("conn-menu/{}", conn.0),
        row,
        open.map(|(_, at, _)| at),
    )
    .label("Connection")
    .item(access)
    .on_close(|s: &mut State| s.mcp.window.connection_menu = None)
    .build(k, layer)
}

/// Before the snapshot `new` replaces the state's: forgets what agents may do to the machines
/// and groups baud deleted.
pub fn on_snapshot(s: &mut State, new: &AppState) {
    let rules = &s.mcp.settings.policy.rules;
    let machine = |scope: &Scope| match scope {
        Scope::Machine { vm, .. } => Some(vm.clone()),
        _ => None,
    };
    let gone: HashSet<ObjectRef> = (rules.iter().filter_map(|r| machine(&r.scope)))
        .filter(|vm| crate::favorites::deleted(&s.app, new, vm))
        .collect();
    for vm in gone {
        let work = s.mcp.settings.policy.forget_machine(&vm);
        crate::mcp::save(s, work);
    }
}

/// A removed connection takes what agents may do there with it. A connection with none
/// leaves the file alone.
pub fn forget_connection(s: &mut State, conn: ConnectionId) {
    let before = s.mcp.settings.policy.clone();
    let work = s.mcp.settings.policy.forget_connection(conn);
    if s.mcp.settings.policy != before {
        crate::mcp::save(s, work);
    }
}
