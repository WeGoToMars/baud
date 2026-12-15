//! Which window holds which console. A slot owns a console; a window ([`Host`]) lists the
//! slots it holds. Every console in a slot is in exactly one window, a window always has at
//! least one, and the last one leaving closes it.

use baud_core::tuning::WINDOW_SLOTS as SLOTS;
use rune::{AppHandle, PointerPress, WindowHandle, WindowPlacement};
use rune_kit::shell::TabDragState;

use crate::State;
use crate::console::{self, Console, Place, SessionId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// A full console with its own toolbar, and tabs once it has more than one.
    PopOut,
    /// One console, view only, floating over everything.
    Pip,
}

/// A console window: a pop-out's tabs, or a PiP's one console.
pub struct Host {
    /// Its window's key, never used for another window: a late callback from a window that
    /// closed finds no host.
    pub key: String,
    pub mode: Mode,
    /// Its window's handle, once asked for.
    pub(super) window: Option<WindowHandle>,
    /// Its consoles' slots in tab order. Never empty; a PiP's has one.
    pub tabs: Vec<usize>,
    /// The slot it shows: one of `tabs`.
    pub active: usize,
    /// The tab strip's drags.
    pub drag: TabDragState,
    /// The tab whose menu is open, and where it opened.
    pub menu: Option<(SessionId, PointerPress)>,
    /// Asking whether to close the window and its consoles (`console_window::close_request`).
    pub closing: bool,
    /// Where the console it opened for came from, to go back to if it can't open.
    pub(super) from: Option<Origin>,
}

/// Where a console moving into a new window was.
#[derive(Clone, Debug)]
pub(super) enum Origin {
    Main,
    /// Tab `at` of window `key`, which showed slot `active` then.
    Window {
        key: String,
        mode: Mode,
        at: usize,
        active: usize,
    },
}

/// The console windows and the shared bits they need.
#[derive(Default)]
pub struct ConsoleWindows {
    pub slots: [Option<Console>; SLOTS],
    hosts: Vec<Host>,
    /// How many windows have been added: numbers the next one's key.
    opened: u64,
    /// Raises and quits the app, and brings results from background work back to the UI, as
    /// `links.rs` does for consoles opened from links. Set in `on_ready`, so `None` in headless
    /// runs.
    pub app: Option<AppHandle<State>>,
    /// Where a PiP window last was, with its display's scale, for the next one.
    pub(super) pip_frame: Option<WindowPlacement>,
    /// For a tab strip's late drag event, after its window closed.
    spare_drag: TabDragState,
}

impl ConsoleWindows {
    /// How many windows have been added, which numbers the next one's key.
    #[cfg(test)]
    pub(super) fn opened(&self) -> u64 {
        self.opened
    }

    pub fn hosts(&self) -> &[Host] {
        &self.hosts
    }

    /// The window keyed `key`.
    pub fn host(&self, key: &str) -> Option<&Host> {
        self.hosts.iter().find(|h| h.key == key)
    }

    /// The window holding slot `i`.
    pub fn host_of(&self, i: usize) -> Option<&Host> {
        self.hosts.iter().find(|h| h.tabs.contains(&i))
    }

    /// Adds a window of `mode` for slot `i`, whose console goes back `from` where it was if the
    /// window can't open, and returns its index; [`super::open_window`] opens it.
    pub(super) fn add(&mut self, mode: Mode, i: usize, from: Option<Origin>) -> usize {
        let name = match mode {
            Mode::PopOut => "popout",
            Mode::Pip => "pip",
        };
        let key = format!("console-{name}-{}", self.opened);
        self.opened += 1;
        self.hosts.push(Host {
            key,
            mode,
            window: None,
            tabs: vec![i],
            active: i,
            drag: TabDragState::new(),
            menu: None,
            closing: false,
            from,
        });
        self.hosts.len() - 1
    }

    pub(super) fn host_mut(&mut self, key: &str) -> Option<&mut Host> {
        self.hosts.iter_mut().find(|h| h.key == key)
    }

    pub(super) fn host_at(&mut self, h: usize) -> &mut Host {
        &mut self.hosts[h]
    }

    /// Takes window `key` out of the model without closing it: it closed, or failed to open.
    pub(super) fn remove(&mut self, key: &str) -> Option<Host> {
        let h = self.hosts.iter().position(|h| h.key == key)?;
        Some(self.hosts.remove(h))
    }

    /// The pop-out windows' keys, and the slot each shows.
    pub fn popouts(&self) -> impl Iterator<Item = (&str, usize)> {
        let popouts = self.hosts.iter().filter(|h| h.mode == Mode::PopOut);
        popouts.map(|h| (h.key.as_str(), h.active))
    }

    /// Window `key`'s tab drags.
    pub(super) fn drag(&mut self, key: &str) -> &mut TabDragState {
        match self.hosts.iter_mut().find(|h| h.key == key) {
            Some(h) => &mut h.drag,
            None => &mut self.spare_drag,
        }
    }

    /// The slot in window `key` whose console's connection is `id` (a tab's id), if it's
    /// still there.
    pub fn tab(&self, key: &str, id: &str) -> Option<usize> {
        let host = self.host(key)?;
        let is = |&i: &usize| {
            self.slots[i]
                .as_ref()
                .is_some_and(|c| c.id.to_string() == id)
        };
        host.tabs.iter().copied().find(is)
    }
}

/// The console in slot `i`.
pub fn console(s: &State, i: usize) -> Option<&Console> {
    s.ui.console_windows.slots.get(i)?.as_ref()
}

pub fn console_mut(s: &mut State, i: usize) -> Option<&mut Console> {
    s.ui.console_windows.slots.get_mut(i)?.as_mut()
}

/// Every console in a window, by slot.
pub fn consoles(s: &State) -> impl Iterator<Item = (usize, &Console)> {
    let slots = s.ui.console_windows.slots.iter().enumerate();
    slots.filter_map(|(i, c)| Some((i, c.as_ref()?)))
}

/// The slot of `vm`'s console, if it's in a window.
pub fn find(s: &State, vm: &baud_core::ObjectRef) -> Option<usize> {
    consoles(s).find(|(_, c)| &c.vm == vm).map(|(i, _)| i)
}

/// A slot for one more console in a window: there are [`SLOTS`], however many windows hold them.
pub fn free_slot(s: &State) -> Option<usize> {
    s.ui.console_windows.slots.iter().position(Option::is_none)
}

/// The window keyed `key` and the slot it shows. A window that closed, or is closing because
/// its last console left, shows none.
pub fn shown<'s>(s: &'s State, key: Option<&str>) -> Option<(&'s Host, usize, &'s Console)> {
    let host = s.ui.console_windows.host(key?)?;
    Some((host, host.active, console(s, host.active)?))
}

/// Takes slot `i` out of its window and returns where it was. A window that showed it shows its
/// neighbor instead, and one it was the last of closes.
pub(super) fn unhost(s: &mut State, i: usize) -> Option<Origin> {
    hide(s, i);
    let w = &mut s.ui.console_windows;
    let h = w.hosts.iter().position(|h| h.tabs.contains(&i))?;
    let host = &mut w.hosts[h];
    let at = host.tabs.iter().position(|&t| t == i).expect("hosted");
    let from = Origin::Window {
        key: host.key.clone(),
        mode: host.mode,
        at,
        active: host.active,
    };
    host.tabs.remove(at);
    if host.tabs.is_empty() {
        // Out of the model first, so its close handler finds nothing to do.
        let host = w.hosts.remove(h);
        if let Some(window) = host.window {
            window.close();
        }
    } else if host.active == i {
        host.active = host.tabs[at.min(host.tabs.len() - 1)];
    }
    Some(from)
}

/// Adds slot `i`, hosted nowhere, to pop-out `key` at tab `at` (or last) and shows it there.
/// False if there's no such window.
pub(super) fn adopt(s: &mut State, key: &str, i: usize, at: Option<usize>) -> bool {
    let Some(host) = s.ui.console_windows.host_mut(key) else {
        return false;
    };
    let at = at.map_or(host.tabs.len(), |at| at.min(host.tabs.len()));
    host.tabs.insert(at, i);
    select(s, i);
    true
}

/// Shows slot `i` in its window. The console it replaces there stops being shown: it lets go
/// of what it holds in its guest, and its menu and Type text dialog close.
pub fn select(s: &mut State, i: usize) {
    let w = &mut s.ui.console_windows;
    let Some(host) = w.hosts.iter_mut().find(|h| h.tabs.contains(&i)) else {
        return;
    };
    let was = std::mem::replace(&mut host.active, i);
    if was != i {
        hide(s, was);
    }
}

/// Shows the tab after (`by` 1) or before (-1) the one window `key` shows, wrapping around.
pub fn step(s: &mut State, key: &str, by: isize) {
    let Some(host) = s.ui.console_windows.host(key) else {
        return;
    };
    let n = host.tabs.len() as isize;
    let at = host
        .tabs
        .iter()
        .position(|&t| t == host.active)
        .unwrap_or(0) as isize;
    let next = host.tabs[(at + by).rem_euclid(n) as usize];
    select(s, next);
}

/// Moves the tab of window `key` whose console's connection is `id` from position `from` to `to`.
/// A drop for a tab that has gone since changes nothing.
pub fn reorder(s: &mut State, key: &str, id: &str, from: usize, to: usize) {
    let w = &mut s.ui.console_windows;
    let Some(i) = w.tab(key, id) else { return };
    let Some(host) = w.host_mut(key) else { return };
    if host.tabs.get(from) != Some(&i) || to >= host.tabs.len() {
        return;
    }
    host.tabs.remove(from);
    host.tabs.insert(to, i);
}

/// Moves slot `i` into pop-out `to` as its last tab, and shows it there: no new ticket, and a
/// recording carries on.
pub fn move_to_window(s: &mut State, i: usize, to: &str) {
    let w = &s.ui.console_windows;
    let ok = w
        .host(to)
        .is_some_and(|h| h.mode == Mode::PopOut && !h.tabs.contains(&i));
    if !ok || w.host_of(i).is_none() {
        return;
    }
    unhost(s, i);
    adopt(s, to, i, None);
    super::focus(&s.ui.console_windows, i);
}

/// Slot `i`'s console stops being shown in its window: it lets go of every key and button it
/// holds in its guest, and its menu and Type text dialog close.
fn hide(s: &mut State, i: usize) {
    console::leaving(s, Place::Slot(i));
    if let Some(c) = console(s, i) {
        console::let_go(c);
    }
}
