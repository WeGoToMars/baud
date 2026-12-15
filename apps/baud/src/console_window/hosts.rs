//! Which window holds which console. A slot owns a console; a window ([`Host`]) lists the
//! slots it holds. Every console in a slot is in exactly one window, a window always has at
//! least one, and the last one leaving closes it.

use baud_core::tuning::WINDOW_SLOTS as SLOTS;
use rune::{AppHandle, WindowHandle, WindowPlacement};
use rune_kit::shell::TabDragState;

use crate::State;
use crate::console::{self, Console, Place};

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
}

impl ConsoleWindows {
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

    /// Adds a window of `mode` for slot `i`, and returns its index; [`super::open_window`]
    /// opens it.
    pub(super) fn add(&mut self, mode: Mode, i: usize) -> usize {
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
        });
        self.hosts.len() - 1
    }

    pub(super) fn host_at(&mut self, h: usize) -> &mut Host {
        &mut self.hosts[h]
    }

    /// Takes window `key` out of the model without closing it: it closed.
    pub(super) fn remove(&mut self, key: &str) -> Option<Host> {
        let h = self.hosts.iter().position(|h| h.key == key)?;
        Some(self.hosts.remove(h))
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

/// Takes slot `i` out of its window. A window that showed it shows its neighbor instead, and
/// one it was the last of closes.
pub(super) fn unhost(s: &mut State, i: usize) {
    console::leaving(s, Place::Slot(i));
    let w = &mut s.ui.console_windows;
    let Some(h) = w.hosts.iter().position(|h| h.tabs.contains(&i)) else {
        return;
    };
    let host = &mut w.hosts[h];
    let at = host.tabs.iter().position(|&t| t == i).expect("hosted");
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
}
