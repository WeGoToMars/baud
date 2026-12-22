//! Consoles: asks the engine for a ticket, connects on the engine's runtime (never the UI
//! thread) and shows the guest's screen in the main pane, a pop-out window or a
//! picture-in-picture window (`console_window`). The ticket in the endpoint is a secret: it goes
//! straight from the provider into the connection and is never shown or logged.
//!
//! One console per machine, in exactly one place; moving it between places keeps its
//! connection.

mod capture;
mod clipboard;
mod menu;
pub mod record;
mod screen;
mod toolbar;
mod typing;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use baud_console::{ConsoleSession, ConsoleStats, ConsoleStatus, InputEvent, InputPolicy};
use baud_core::tuning::{CONSOLE_READOUT_EVERY, WINDOW_SLOTS};
use baud_core::{ConnectionId, Error, ObjectRef, Provider};
use baud_engine::{Command, NoticeKind, Seen};
use rune::Tx;

use crate::config::console_typing::{self, Speed};
use crate::console_window;
use crate::{Modal, Popup, State};

pub use capture::{CaptureUi, create_file, note_toast, png, poll as poll_clipboard};
pub use clipboard::poll as poll_transfers;
pub use record::{CustomSize, RecordUi};
pub use screen::{pane, pane_at};
pub use toolbar::{POP_OUT, TO_MAIN, toolbar};
pub use typing::{TypeText, open_type_text, type_text_dialog};

pub struct Console {
    pub vm: ObjectRef,
    pub name: String,
    /// Its connection, which a reconnect replaces.
    pub id: SessionId,
    pub link: Link,
    /// What the status bar shows, sampled at most once a second.
    pub readout: Readout,
    /// The user hid the "no mouse in this guest" hint.
    pub mouse_hint_hidden: bool,
    /// The size the user hid the "didn't grow to fit" hint for.
    pub fit_hint_hidden: Option<(u16, u16)>,
    /// Feedback for the last capture or clipboard action.
    pub note: Option<capture::Note>,
    clipboard: clipboard::Transfers,
    /// The recording on its way, if it records. Dropping it stops it.
    pub recording: Option<crate::ffmpeg::Recorder>,
    /// The view options' "Send all keys to the machine": the system's shortcuts and the keys this
    /// window acts on go to the guest too. Off for a new console and never saved; it moves with
    /// the console between windows.
    pub all_keys: bool,
    /// Whether an agent opened it, and its agent's batch while one runs (`mcp::console`).
    pub agent: crate::mcp::console::Agent,
    /// Opened from a `vmrc://` link with no saved connection behind it (`links.rs`): `vm` is an
    /// identity no machine has, so nothing that needs the machine or its row is offered (power,
    /// details, the main window), and its ticket can't be asked for again.
    pub rowless: bool,
}

/// Names one connection of a console: each ticket asked for gets a new one. A ticket's answer
/// finds its console by it wherever the console moved since, and element keys made with it
/// never reach the next connection or a console that took over the slot. It says nothing about
/// the machine or its ticket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(u64);

impl SessionId {
    fn fresh() -> SessionId {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        SessionId(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "s{}", self.0)
    }
}

/// Where a console's connection is.
pub enum Link {
    /// Waiting for the ticket of its [`SessionId`]: an answer for an older one is dropped.
    Requesting,
    /// The ticket request failed, and why.
    Failed(String),
    Open(ConsoleSession),
}

/// The status bar's numbers: the session's totals at the last two samples, about a second
/// apart. They change once a second, not with every rebuild, and each rate is the average
/// between the two.
#[derive(Default)]
pub struct Readout {
    last: Option<ConsoleStats>,
    before: Option<ConsoleStats>,
}

impl Readout {
    /// Takes a sample of the session's `stats` if the last is a second old, or there's none yet.
    /// Says whether it did, and how long until the next is due.
    fn sample(&mut self, stats: ConsoleStats) -> (bool, Duration) {
        let at = |s: &ConsoleStats| s.connected_for.unwrap_or_default();
        let age = self
            .last
            .as_ref()
            .map_or(CONSOLE_READOUT_EVERY, |l| at(&stats).saturating_sub(at(l)));
        // A little early still counts: a wake's second isn't exact.
        if age < CONSOLE_READOUT_EVERY.mul_f64(0.9) {
            return (false, CONSOLE_READOUT_EVERY - age);
        }
        self.before = self.last.replace(stats);
        (true, CONSOLE_READOUT_EVERY)
    }

    /// Per second between the last two samples, of the total `of` picks.
    fn rate(&self, of: fn(&ConsoleStats) -> u64) -> Option<f64> {
        let (now, then) = (self.last.as_ref()?, self.before.as_ref()?);
        let secs = now.connected_for?.saturating_sub(then.connected_for?);
        Some(of(now).saturating_sub(of(then)) as f64 / secs.as_secs_f64())
    }
}

/// A menu of a console's toolbar ([`Popup::ConsoleMenu`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolMenu {
    /// Ctrl+Alt+Del's other chords.
    Keys,
    Clipboard,
    Capture,
    View,
    /// "Open in a tab"'s menu of the pop-outs it can go to.
    Tabs,
}

/// Where a console is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Main,
    /// A pop-out or picture-in-picture window (`console_window`).
    Slot(usize),
}

impl Console {
    /// A console for `vm` that has yet to ask for its ticket ([`reconnect`]).
    pub fn new(vm: ObjectRef, name: String) -> Console {
        Console {
            vm,
            name,
            id: SessionId::fresh(),
            link: Link::Requesting,
            readout: Readout::default(),
            mouse_hint_hidden: false,
            fit_hint_hidden: None,
            note: None,
            clipboard: Default::default(),
            recording: None,
            all_keys: false,
            agent: Default::default(),
            rowless: false,
        }
    }

    /// A console already connected, for headless scenes and tests.
    #[cfg(any(test, feature = "tooling"))]
    pub fn preview(vm: ObjectRef, name: String, session: ConsoleSession) -> Console {
        let mut c = Console {
            link: Link::Open(session),
            ..Console::new(vm, name)
        };
        c.sample();
        c
    }

    pub fn session(&self) -> Option<&ConsoleSession> {
        match &self.link {
            Link::Open(session) => Some(session),
            _ => None,
        }
    }

    /// Updates the status bar's numbers, if a second has passed and the console is connected.
    /// Says whether it did, and how long until it next may.
    fn sample(&mut self) -> (bool, Duration) {
        match &self.link {
            Link::Open(session) if matches!(session.status(), ConsoleStatus::Connected { .. }) => {
                self.readout.sample(session.stats())
            }
            _ => (false, CONSOLE_READOUT_EVERY),
        }
    }

    /// Connected, or connecting with a ticket: its session hasn't dropped.
    pub fn live(&self) -> bool {
        self.session()
            .is_some_and(|s| !matches!(s.status(), ConsoleStatus::Disconnected(_)))
    }

    fn connected(&self) -> bool {
        self.session()
            .is_some_and(|s| matches!(s.status(), ConsoleStatus::Connected { .. }))
    }

    /// Ends the connection (logging the console out); the console stays to say so.
    pub fn end(self) {
        if let Link::Open(session) = self.link {
            session.close();
        }
    }
}

/// Where the console for `vm` is, if one is open.
pub fn find(s: &State, vm: &ObjectRef) -> Option<Place> {
    if s.ui.console.as_ref().is_some_and(|c| &c.vm == vm) {
        return Some(Place::Main);
    }
    console_window::find(s, vm).map(Place::Slot)
}

pub fn at(s: &State, place: Place) -> Option<&Console> {
    match place {
        Place::Main => s.ui.console.as_ref(),
        Place::Slot(i) => console_window::console(s, i),
    }
}

pub fn at_mut(s: &mut State, place: Place) -> Option<&mut Console> {
    match place {
        Place::Main => s.ui.console.as_mut(),
        Place::Slot(i) => console_window::console_mut(s, i),
    }
}

/// Every open console, wherever it is.
pub fn all(s: &State) -> impl Iterator<Item = (Place, &Console)> {
    let main = s.ui.console.iter().map(|c| (Place::Main, c));
    main.chain(console_window::consoles(s).map(|(i, c)| (Place::Slot(i), c)))
}

/// Shows the console for `vm`: selects its tab and brings its window to the front if it's in
/// one, else opens it in the main pane, closing another machine's console there; one that
/// records moves to a window of its own first, or with none free, nothing opens.
pub fn open(s: &mut State, vm: ObjectRef, name: String) {
    match find(s, &vm) {
        Some(Place::Slot(i)) => console_window::show(s, i),
        Some(Place::Main)
            if s.ui
                .console
                .as_ref()
                .is_some_and(|c| c.live() || matches!(c.link, Link::Requesting)) => {}
        Some(Place::Main) => reconnect(s, Place::Main, Seen::default()),
        None => {
            if let Some(recording) = console_window::keep_recording(s) {
                let why = format!(
                    "Couldn't open {name}'s console\n{recording}'s console is recording and no \
                     console window is free for it. Stop the recording or close a window."
                );
                return s.dispatch(Command::Notify(NoticeKind::Error, why));
            }
            close(s);
            s.ui.console = Some(Console::new(vm, name));
            reconnect(s, Place::Main, Seen::default());
        }
    }
}

/// Asks for a fresh ticket and connects the console at `place`, which stays where it is. The
/// ticket is asked for only while the VM is still the machine `seen` names
/// (`Engine::ask_about`): an agent's grant for one machine doesn't reach another made since
/// under its id. The owner's own clicks pass `Seen::default()`: they see what they open.
pub fn reconnect(s: &mut State, place: Place, seen: Seen) {
    look_for_ffmpeg_once(s);
    let Some(c) = at_mut(s, place) else { return };
    // A recording ends with its connection: a new one doesn't carry on with it.
    c.recording = None;
    c.clipboard = Default::default();
    let attempt = SessionId::fresh();
    c.id = attempt;
    // Dropping the old session closes its connection.
    if let Link::Open(old) = std::mem::replace(&mut c.link, Link::Requesting) {
        old.close();
    }
    let vm = c.vm.clone();
    let about = vm.clone();
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return;
    };
    let rt = engine.runtime_handle();
    let ticket = |p: Arc<dyn Provider>| async move {
        let no = Error::Unsupported { what: "consoles" };
        p.consoles().ok_or(no)?.open(&vm).await
    };
    engine.ask_about(about, seen, ticket, move |result| {
        let opened = result.map(|endpoint| {
            // The user's own console: keyboard and mouse go to the guest.
            let session = ConsoleSession::connect_on(&rt, endpoint, InputPolicy::Full);
            // Rebuild the view on session changes. Frames go straight to the screen.
            let p = post.clone();
            session.on_change(move || p(Box::new(|_| {})));
            session
        });
        post(Box::new(move |s: &mut State| {
            let asked = |c: &Console| c.id == attempt && matches!(c.link, Link::Requesting);
            let place = all(s).find(|(_, c)| asked(c)).map(|(p, _)| p);
            match (place.and_then(|p| at_mut(s, p)), opened) {
                (Some(c), Ok(session)) => {
                    c.link = Link::Open(session);
                    c.readout = Readout::default();
                }
                (Some(c), Err(why)) => c.link = Link::Failed(why),
                // The console was closed while its ticket was on the way.
                (None, Ok(session)) => session.close(),
                (None, Err(_)) => {}
            }
        }));
    });
}

/// The first console to open looks for ffmpeg, for its recording controls.
pub fn look_for_ffmpeg_once(s: &mut State) {
    if std::mem::take(&mut s.ui.record.look_on_open) {
        record::find_ffmpeg(s);
    }
}

/// Closes the main pane's console.
pub fn close(s: &mut State) {
    leaving(s, Place::Main);
    if let Some(c) = s.ui.console.take() {
        c.end();
    }
}

/// Closes the menu and dialog that belong to the console at `place`: it's closing or moving.
pub fn leaving(s: &mut State, place: Place) {
    if matches!(s.ui.menu.which(), Some(Popup::ConsoleMenu(p, _)) if *p == place) {
        s.ui.menu.close();
    }
    if matches!(&s.ui.modal, Modal::TypeText(t) if t.place == place) {
        s.ui.modal = Modal::None;
    }
}

/// Lets go of every key and button the console holds in its guest: it's no longer shown where
/// they were pressed, so their releases would never reach it.
pub fn let_go(c: &Console) {
    let Some(session) = c.session() else { return };
    session.input(InputEvent::ReleaseKeys);
    // Wheel notches go up and down at once, so only buttons can be held.
    if let (at, 1..) = session.pointer() {
        let (x, y) = at.unwrap_or_default();
        session.input(InputEvent::Pointer { x, y, buttons: 0 });
    }
}

/// Closes the console at `place`, and its window if it has one.
pub fn close_at(s: &mut State, place: Place) {
    match place {
        Place::Main => close(s),
        Place::Slot(i) => console_window::close(s, i),
    }
}

/// Closes every console and console window (the app is quitting).
pub fn close_all(s: &mut State) {
    close(s);
    for i in 0..WINDOW_SLOTS {
        console_window::close(s, i);
    }
}

/// Closes the consoles of one connection's machines (it's being removed).
pub fn close_connection(s: &mut State, conn: ConnectionId) {
    let places: Vec<Place> = all(s)
        .filter(|(_, c)| c.vm.conn == conn)
        .map(|(p, _)| p)
        .collect();
    for p in places {
        close_at(s, p);
    }
}

/// Turns fitting the guest's resolution to the console on or off, for every console. Off leaves
/// each guest at the resolution it has.
pub fn toggle_fit(s: &mut State) {
    s.ui.console_fit = !s.ui.console_fit;
}

/// Shows or hides the status bar under the console.
pub fn toggle_stats(s: &mut State) {
    s.ui.console_stats = !s.ui.console_stats;
}

/// Sets the agent typing speed for one VM and saves it in the background.
pub(crate) fn set_typing_speed(s: &mut State, vm: &ObjectRef, speed: Speed) {
    let settings = &mut s.ui.console_typing;
    if settings.speed(vm) == speed {
        return;
    }
    match speed {
        Speed::Standard => {
            settings.overrides.remove(vm);
        }
        _ => {
            settings.overrides.insert(vm.clone(), speed);
        }
    }
    if let Some(file) = &settings.file {
        let work = console_typing::save(file, vm, speed);
        s.off_thread("Couldn't save the agent typing speed", work);
    }
}

/// Clears saved typing speeds for deleted VMs and removed connections.
pub fn forget_typing(s: &mut State, gone: impl Fn(&State, &ObjectRef) -> bool) {
    let machines: Vec<_> =
        s.ui.console_typing
            .overrides
            .keys()
            .filter(|vm| gone(s, vm))
            .cloned()
            .collect();
    for vm in machines {
        set_typing_speed(s, &vm, Speed::Standard);
    }
}

/// Called from a window's `poll` with `c`, the console that window shows. While "Send all keys"
/// is on and the guest is connected, asks the system to let the window have its own shortcuts
/// (⌘Tab, Alt+Tab) while it has the keyboard; Rune gives them back when the window loses it.
///
/// Also samples the status bar numbers, once a second while the console is live, `stats` is on
/// and the window can be seen. The view draws only the samples, so it doesn't change in between.
/// Returns true when the numbers changed.
pub fn poll(c: Option<&mut Console>, stats: bool, tx: &mut Tx) -> bool {
    tx.set_inhibit_shortcuts(c.as_deref().is_some_and(|c| c.all_keys && c.connected()));
    let c = c.filter(|c| stats && tx.window_visible() && c.live());
    let (took, next) = c.map(Console::sample).unzip();
    // When the next sample is due, not a second after this frame: after a burst of frames
    // that would hold back a sample due just after it by up to a second.
    crate::wake(tx, crate::Wake::Stats, next);
    took.unwrap_or(false)
}

/// Closes the "Type text" dialog. Dropping its `TextEdit` wipes what was in it.
pub fn close_type_text(s: &mut State) {
    if let Modal::TypeText(_) = s.ui.modal {
        s.ui.modal = Modal::None;
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::{SIZE, next_wake, rt};

    /// The status bar's numbers wake only a window that can show them: hidden, the main window
    /// isn't woken each second for its console's, and a popped-out console's own window samples
    /// its numbers only while it can be seen.
    #[test]
    fn only_a_window_on_screen_samples_its_status_bar() {
        let mut rt = rt(None, SIZE);
        // Without the Activity list, whose reads would wake it as often.
        rt.state.ui.sidebar.set_open(false);
        crate::scenes::fill_console(&mut rt.state);
        rt.frame(1.0 / 60.0);
        let next = next_wake(&mut rt);
        assert!(
            next.is_some_and(|w| w <= 1.0),
            "shown: a wake for the next sample: {next:?}"
        );
        rt.set_live_visible(false);
        rt.frame(1.0 / 60.0);
        let next = next_wake(&mut rt);
        assert!(
            next.is_none_or(|w| w > 1.0),
            "hidden: no wake each second: {next:?}"
        );

        rt.set_live_visible(true);
        rt.click("console-pop-out");
        rt.set_live_visible(false);
        let wakes = rt.with_window("console-popout-0", |w| {
            w.frame(1.0 / 60.0);
            let shown = next_wake(w);
            w.set_live_visible(false);
            w.frame(1.0 / 60.0);
            (shown, next_wake(w))
        });
        let (shown, hidden) = wakes.expect("the pop-out is open");
        assert!(
            shown.is_some_and(|w| w <= 1.0),
            "a shown pop-out samples its own: {shown:?}"
        );
        assert!(
            hidden.is_none_or(|w| w > 1.0),
            "a hidden pop-out doesn't: {hidden:?}"
        );
    }
}
