//! baud: one native window for all your virtual machines.
//!
//! The window only draws [`AppState`] snapshots and sends [`Command`]s; everything else lives
//! in `baud-engine`. `cargo run -p baud` opens the window; `-- --snap out.png --scene demo`
//! renders it headless.

// Release builds on Windows are GUI apps: no console window opens beside baud.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod about;
mod activity;
mod agents;
mod attention;
mod boot;
mod config;
mod connect_form;
mod connections;
mod console;
mod console_window;
mod dialog;
#[cfg(any(test, debug_assertions, feature = "tooling"))]
mod fake_console;
mod favorites;
mod ffmpeg;
mod format;
mod guest;
mod hardware;
mod history;
mod lease;
mod logging;
mod mcp;
mod media;
mod network;
mod new_vm;
mod power;
mod progress;
mod rows;
#[cfg(any(test, debug_assertions, feature = "tooling"))]
mod scenes;
mod sign_in;
mod snapshots;
#[cfg(test)]
mod testing;
mod usage;
mod vapp;
mod view;
#[cfg(test)]
mod workflows;

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use baud_core::{Action, ConnectionId, DenyReason, ObjectRef, PowerOp, Verdict};
use baud_engine::{AppState, Command, Engine, Facet};
use rows::Filter;
use rune::{App, AppHandle, AppSpec, Chrome, CloseResponse, QuitCleanup, QuitResponse, Tx};
use rune_kit::TableState;
use rune_kit::shell::PaneState;

/// Hands a change to the UI thread. The window and the tests wire it to `AppHandle::update`; a
/// test can wire its own to hold changes back.
pub type Poster = Arc<dyn Fn(Box<dyn FnOnce(&mut State) + Send>) + Send + Sync>;

pub fn poster(handle: AppHandle<State>) -> Poster {
    Arc::new(move |f| handle.update(move |s: &mut State, _| f(s)))
}

pub struct State {
    pub app: Arc<AppState>,
    engine: Option<Engine>,
    /// Runs a closure on the UI thread with the state; engine callbacks use it. `None` in
    /// headless scenes.
    post: Option<Poster>,
    /// The saved connections, so removing one can update the file.
    pub profiles: Vec<config::Profile>,
    /// What was wrong with the profiles file, for `start` to show.
    problems: Vec<String>,
    pub ui: Ui,
    /// The agent server (`mcp.rs`).
    pub mcp: mcp::Mcp,
}

/// What the window keeps between snapshots: pane sizes, the table's selection and sort, which
/// connection the list shows, and the open dialog and menu.
pub struct Ui {
    pub table: TableState,
    pub sidebar: PaneState,
    /// The window was narrower than [`view::SIDEBAR_BELOW`] when last laid out.
    pub narrow: bool,
    /// Whether the sidebar was open before the window narrowed, for when it widens again.
    pub wide_open: bool,
    pub inspector: PaneState,
    /// What the table lists: the sidebar row selected.
    pub filter: Filter,
    /// The starred machines and groups (`favorites.rs`).
    pub favorites: config::favorites::Favorites,
    /// The table's rows, filtered, grouped and in its sort order.
    pub rows: Vec<rows::Row>,
    /// Each shown row's index in `rows`, by its table key.
    pub row_at: std::collections::HashMap<String, usize>,
    /// The groups the user closed. They start open, and stay closed until baud quits.
    pub closed: std::collections::HashSet<ObjectRef>,
    /// The engine's last notice before the open dialog: later ones wait for it to close.
    pub notices_seen: u64,
    /// How many machines each connection has, for the sidebar.
    pub counts: std::collections::HashMap<ConnectionId, usize>,
    pub modal: Modal,
    /// Fences what dialogs and consoles ask the engine: each request takes its own attempt, so
    /// an answer for one that closed, moved or asked again changes nothing.
    pub seq: rune::machine::Seq,
    pub popup: Popup,
    /// The console shown in the main pane, if one is open.
    pub console: Option<console::Console>,
    /// Whether the console's status bar (frame rate, resolution, traffic) is shown.
    pub console_stats: bool,
    /// Whether consoles keep the guest's resolution matched to their pane or window (VMware
    /// Tools, or a display the server can resize).
    pub console_fit: bool,
    /// Consoles in pop-out and picture-in-picture windows.
    pub console_windows: console_window::ConsoleWindows,
    /// The sidebar's connections in edit mode (`connections/edit.rs`).
    pub conn_edit: Option<connections::edit::Editing>,
    /// Flashing the main window when work ends or an agent asks (`attention.rs`).
    pub attention: attention::Attention,
    /// The "Type text" dialog's delay between keys, in milliseconds, as last used.
    pub type_delay_ms: u32,
    /// The screenshot settings, and a screenshot on its way to the clipboard.
    pub capture: console::CaptureUi,
    /// The ISO picker's uploads under way, and the store last used on each connection.
    pub iso_uploads: media::Uploads,
    /// The ffmpeg recordings use, and the recordings finishing their files.
    pub record: console::RecordUi,
    /// Inspector sections the user opened or closed; the rest follow their defaults.
    pub sections: std::collections::HashMap<view::Section, bool>,
    /// Whether the app is asking to quit or signing out to do so.
    pub exit: Exit,
    /// Machines being powered on whose console opens as soon as they run, with their names.
    pub console_when_on: std::collections::HashMap<ObjectRef, String>,
    /// The guest's screen thumbnail and the window's focus (`guest.rs`).
    pub guest: guest::GuestUi,
    /// The Usage section's range and hovered chart.
    pub usage: usage::UsageUi,
    /// The lease notices of this run.
    pub leases: lease::LeaseUi,
    /// The notes being edited in the About section.
    pub notes: Option<about::NotesEdit>,
    /// Whether the sidebar's Activity list is collapsed. It starts so on every launch and
    /// isn't saved.
    pub activity_collapsed: bool,
    /// The Activity task whose details show.
    pub activity_open: Option<baud_core::TaskRef>,
    /// The time "5 min ago" and lease ends count from: moved on by each snapshot, and by
    /// `poll` once a minute while one shows.
    pub now: SystemTime,
}

/// The dialog up over the window, if any. There's one at a time ([`Ui::open`]).
#[allow(clippy::large_enum_variant)] // one, held in `State`
pub enum Modal {
    None,
    Confirm(Confirm),
    /// "Add connection".
    Connect(connect_form::ConnectForm),
    /// Typing the credentials for a connection whose stored ones didn't work.
    SignIn(sign_in::SignIn),
    /// "Type text", in the window of the console it types into.
    TypeText(console::TypeText),
    Hardware(hardware::HardwareForm),
    /// "Insert ISO".
    Media(media::IsoPicker),
    NewVm(new_vm::NewVmForm),
    Boot(boot::BootForm),
    /// Editing, adding or removing a network adapter.
    Nic(network::NicForm),
    TakeSnapshot(snapshots::TakeForm),
    /// Reverting to or deleting a snapshot, waiting for the user to confirm it.
    SnapshotConfirm(snapshots::SnapConfirm),
    /// A recording's custom video size.
    VideoSize(console::CustomSize),
    /// Renaming a vApp, its lease lengths or its owner.
    Vapp(vapp::Form),
}

/// The open menu and what it was opened for. A machine's menus show only while that machine
/// is selected, so one opened on a machine never acts on another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Popup {
    None,
    /// The inspector's "More" menu of a machine, or of a vApp.
    PowerMore(ObjectRef),
    /// The menu beside Power on.
    Start(ObjectRef),
    /// A snapshot's ⋯ menu.
    Snapshot(ObjectRef),
    /// A toolbar menu of the console there.
    ConsoleMenu(console::Place, console::ToolMenu),
}

impl Ui {
    /// Opens `m` unless a dialog is up already, and says whether it did. Only another window can
    /// ask while one is up (a window's controls are behind its own dialog), so the window
    /// showing that dialog comes to the front instead.
    pub fn open(&mut self, m: Modal) -> bool {
        let w = &self.console_windows;
        match &self.modal {
            Modal::None => {
                self.modal = m;
                return true;
            }
            Modal::TypeText(t) if let console::Place::Slot(i) = t.place => {
                console_window::focus(w, i)
            }
            _ => w.app.iter().for_each(AppHandle::focus),
        }
        false
    }
}

impl Popup {
    /// Opens `p`, or closes it if it's the one open.
    pub fn toggle(&mut self, p: Popup) {
        *self = if *self == p { Popup::None } else { p };
    }
}

/// Whether the app is on its way out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Running,
    /// Asking whether to quit while this many uploads and new VMs run, over any open dialog.
    Asking(usize),
}

/// Something destructive waiting for the user to confirm it.
pub enum Confirm {
    Power {
        target: power::Target,
        op: PowerOp,
    },
    /// Delete a machine and its disks, and `vapp`, the vApp that goes with its last machine.
    Delete {
        target: power::Target,
        vapp: Option<String>,
    },
    /// Forget a connection: log out, and drop it from the file and the keychain.
    Remove {
        conn: ConnectionId,
        name: String,
    },
    /// Quit while uploads or new VMs are on their way ([`Exit::Asking`]).
    Quit {
        running: usize,
    },
    /// Put the VMware Tools installer in the VM's CD/DVD drive, taking the place of `replaces`.
    InstallTools {
        vm: ObjectRef,
        /// The machine as it was when the dialog opened.
        seen: baud_engine::Seen,
        name: String,
        replaces: Option<String>,
    },
    /// Ask the server to stop a task of the user's; `what` is "Clone on web".
    CancelTask {
        task: baud_core::TaskRef,
        what: String,
    },
    /// A change to a whole vApp that loses work or can't be undone, as `about` says.
    Group {
        group: ObjectRef,
        change: baud_core::GroupChange,
        title: String,
        about: String,
    },
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            table: TableState::new(),
            sidebar: PaneState::new(232.0).range(180.0, 420.0),
            narrow: false,
            wide_open: true,
            inspector: PaneState::new(300.0).range(260.0, 460.0),
            filter: Filter::All,
            favorites: Default::default(),
            rows: Vec::new(),
            row_at: std::collections::HashMap::new(),
            closed: Default::default(),
            notices_seen: 0,
            counts: std::collections::HashMap::new(),
            modal: Modal::None,
            seq: Default::default(),
            popup: Popup::None,
            console: None,
            console_stats: true,
            console_fit: true,
            console_windows: Default::default(),
            conn_edit: None,
            attention: Default::default(),
            type_delay_ms: baud_console::TYPE_INTERVAL.as_millis() as u32,
            capture: Default::default(),
            iso_uploads: Default::default(),
            record: Default::default(),
            sections: std::collections::HashMap::new(),
            exit: Exit::Running,
            console_when_on: std::collections::HashMap::new(),
            guest: guest::GuestUi::default(),
            usage: Default::default(),
            leases: Default::default(),
            notes: None,
            activity_collapsed: true,
            activity_open: None,
            now: SystemTime::now(),
        }
    }
}

/// The table's row id for a machine: unique across connections.
pub fn row_key(r: &ObjectRef) -> String {
    format!("{}/{}", r.conn.0.simple(), r.id)
}

impl State {
    pub fn new(app: Arc<AppState>, engine: Option<Engine>) -> Self {
        let mut s = Self {
            app,
            engine,
            post: None,
            profiles: Vec::new(),
            problems: Vec::new(),
            ui: Ui::default(),
            mcp: Default::default(),
        };
        s.reindex();
        s
    }

    pub fn dispatch(&self, command: Command) {
        if let Some(engine) = &self.engine {
            engine.dispatch(command);
        }
    }

    /// Takes a new snapshot and reindexes when the inventory changes.
    pub fn set_app(&mut self, app: Arc<AppState>) {
        if app.revision < self.app.revision {
            return;
        }
        // The engine keeps the inventory's Arc while the rows stay the same, so a snapshot
        // that only changed details (permissions, caches) skips the reindex.
        let inventory_changed = !Arc::ptr_eq(&self.app.inventory, &app.inventory);
        favorites::on_snapshot(self, &app);
        agents::on_snapshot(self, &app);
        attention::on_snapshot(self, &app);
        self.app = app;
        self.ui.now = SystemTime::now();
        if inventory_changed {
            self.reindex();
        }
        power::on_snapshot(self);
        boot::on_snapshot(self);
        media::on_snapshot(self);
    }

    pub fn set_filter(&mut self, filter: Filter) {
        self.ui.filter = filter;
        self.reindex();
    }

    pub fn filter_name(&self) -> String {
        match self
            .ui
            .filter
            .connection()
            .and_then(|id| self.app.connection(id))
        {
            Some(c) => c.name.clone(),
            None if self.ui.filter == Filter::Favorites => "Favorites".into(),
            None => "All machines".into(),
        }
    }

    /// Signs in to the saved connections `init` read (and adds the demo, if asked for). Runs
    /// after the first frame, which already shows them signing in.
    pub fn start(&mut self, post: Poster) {
        self.post = Some(post);
        let Some(engine) = &self.engine else { return };
        for p in &self.profiles {
            engine.connect(p.connecting(), config::connect(p.clone()));
        }
        // Only now: an earlier snapshot would drop the rows the first frame showed.
        // `-- demo` adds the demo provider, in debug and `tooling` builds.
        #[cfg(any(test, debug_assertions, feature = "tooling"))]
        if rune::extra_args().iter().any(|a| a == "demo") {
            engine.add_provider(baud_core::mock::MockProvider::demo(ConnectionId::new()));
        }
        for problem in std::mem::take(&mut self.problems) {
            engine.dispatch(Command::Notify(baud_engine::NoticeKind::Error, problem));
        }
    }

    /// Runs `work` off the UI thread (in place when there's no engine: headless tests). Only a
    /// failure comes back, as a notice headed `what`.
    pub fn off_thread(
        &self,
        what: &'static str,
        work: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) {
        self.off_thread_or(what, work, |_| {});
    }

    /// Like [`Self::off_thread`], and a failure also runs `undo` on the UI thread.
    pub fn off_thread_or(
        &self,
        what: &'static str,
        work: impl FnOnce() -> Result<(), String> + Send + 'static,
        undo: impl FnOnce(&mut State) + Send + 'static,
    ) {
        let post = self.post.clone();
        let run = move || {
            let Err(e) = work() else { return };
            let why = format!("{what}\n{e}");
            match post {
                Some(post) => post(Box::new(move |s: &mut State| {
                    undo(s);
                    s.dispatch(Command::Notify(baud_engine::NoticeKind::Error, why))
                })),
                None => tracing::warn!("{what} ({e})"),
            }
        };
        match &self.engine {
            Some(engine) => drop(engine.runtime_handle().spawn_blocking(run)),
            None => run(),
        }
    }

    pub fn open_connect(&mut self) {
        let form = connect_form::ConnectForm::new(baud_core::PlatformKind::Vcd);
        self.ui.open(Modal::Connect(form));
    }

    /// Validates the dialog and starts connecting; errors land back in the form.
    pub fn submit_connection(&mut self) {
        let Modal::Connect(form) = &mut self.ui.modal else {
            return;
        };
        if let connect_form::Step::Checking(_) = form.step {
            return;
        }
        match form.validate() {
            Err(errors) => form.errors = errors,
            Ok(draft) => {
                form.errors.clear();
                connections::start(self, draft);
            }
        }
    }
}

/// Per-frame work: the console stats, the guest's screen, the reads behind the inspector and
/// the clock relative times count from. True when the view needs to run again.
fn poll(s: &mut State, _: f64, tx: &mut Tx) -> bool {
    poll_at(s, Instant::now(), SystemTime::now(), tx)
}

/// [`poll`] at `now`, with the wall clock at `wall`.
fn poll_at(s: &mut State, now: Instant, wall: SystemTime, tx: &mut Tx) -> bool {
    if !view::dialog_open(s) {
        s.ui.notices_seen = s.app.notices.last().map_or(0, |n| n.id);
    }
    // Even while the window is hidden: pop-out windows show the stats too.
    let changed = console::poll(s, tx)
        | console::poll_clipboard(s, tx)
        | console::record::poll(s, tx)
        | guest::poll(s, now, tx)
        | media::poll(s, tx);
    // Minimised, hidden or covered: no re-reads, no minute tick and no usage watch while no one
    // looks. Showing wakes `poll` once, which reads what has gone stale and restarts the watch.
    if !tx.window_visible() {
        usage::stop(s);
        return changed;
    }
    let reads = [sync_reads(s, now), vapp::reads(s, now)];
    let due = reads.into_iter().flatten().min();
    wake(tx, Wake::Reads, due.map(|due| due - now));
    wake(
        tx,
        Wake::Activity,
        activity::sync(s, now).map(|due| due - now),
    );
    changed | lease::poll(s, wall, tx) | tick(s, wall, tx)
}

/// What `poll` asks to be woken for, one wake each. Asking again moves the wake rather than
/// adding one, as `poll` asks on every frame: a burst of frames leaves one wake behind, not
/// one per frame, and a wait that ended or went away doesn't wake the window for nothing.
#[derive(Clone, Copy)]
enum Wake {
    Reads,
    Activity,
    Lease,
    Minute,
    Stats,
    Recording,
    Guest,
}

/// Arms `wake` to fire `after` from now, in place of where it was, or with `None` disarms it.
fn wake(tx: &mut Tx, wake: Wake, after: Option<Duration>) {
    let key = rune::WakeKey::new(wake as u64);
    match after {
        Some(after) => tx.wake_after_key(key, after),
        None => tx.cancel_wake(key),
    }
}

/// Starts the reads the inspector's open sections want (and the selected machine's permissions
/// and drives), and moves the usage watch to what it shows: drawing asks the engine for
/// nothing. Returns when a shown answer next ages.
fn sync_reads(s: &State, now: Instant) -> Option<Instant> {
    use view::Section;
    usage::watch(s);
    // A group's view reads what it shows from its first machine: they share the leases.
    let group = s.selected_group().map(|g| g.lead(s.app.vms()));
    let r = group.or_else(|| s.selected())?;
    let (vm, app, power) = (&r.vm.r#ref, &*s.app, r.vm.power);
    let read = |facet| {
        if app.vm(vm).is_none_or(|v| v.wants(facet, now)) {
            s.dispatch(Command::Load(vm.clone(), facet));
        }
    };
    let mut next = None::<Instant>;
    // Reads `facet` unless its answer is fresh `until` then; `None` reads it now.
    let mut keep = |facet, until: Option<Instant>| match until.filter(|t| *t > now) {
        Some(t) => next = Some(next.map_or(t, |n| n.min(t))),
        None => read(facet),
    };
    // Its permissions, with the inspector closed too (Return opens its console): read when
    // missing or aged, showing the old ones meanwhile. A failure waits for the user's Retry.
    let permissions = app.vm(vm).and_then(|v| v.permissions.as_ref());
    if permissions.is_none_or(|c| c.ok().is_some()) {
        let fresh = permissions.map(|c| c.at + baud_engine::PERMISSIONS_FRESH);
        keep(Facet::Permissions, fresh);
    }
    let platform = app.platform(vm.conn)?;
    if group.is_some() {
        if s.ui.inspector.is_open() && platform.leases && app.leases(vm).is_none() {
            read(Facet::Leases);
        }
        return next;
    }
    let open = |section| s.ui.inspector.is_open() && view::is_open(s, section);
    let offered = |a| {
        app.actions(vm)
            .is_some_and(|x| x.verdict(a) != Verdict::Denied(DenyReason::NotSupported))
    };
    // Inspector or not: the console's Install VMware Tools names the disc it would replace.
    let media = offered(Action::InsertMedia) || offered(Action::EjectMedia);
    if media && app.media(vm).is_none() {
        read(Facet::Media);
    }
    if open(Section::Details) {
        if platform.guest.is_some() {
            let g = app.guest(vm).filter(|g| g.power == power);
            keep(Facet::Guest, g.map(|g| g.at + guest::STATUS_STALE));
        }
        if offered(Action::EditBoot) && boot::stale(app, r) {
            read(Facet::Boot);
        }
    }
    // In a vApp, the lease rows are in its card, which is always shown.
    let leases = view::vapp_section(s, r) || open(Section::Details);
    if leases && platform.leases && app.leases(vm).is_none() {
        read(Facet::Leases);
    }
    if open(Section::Snapshots) && platform.snapshots.is_some() && !r.vm.is_template {
        let at = app
            .snapshots(vm)
            .map(|c| c.at + baud_engine::SNAPSHOTS_FRESH);
        keep(Facet::Snapshots, at);
    }
    if open(Section::Network) && platform.networking {
        let c = app.network(vm).filter(|c| c.power == power);
        keep(Facet::Network, c.map(|c| c.at + network::STALE));
    }
    if open(Section::About) {
        keep(Facet::About, app.about(vm).map(|c| c.at + about::STALE));
    }
    let history = app.history(vm);
    if open(Section::History) && !history.is_some_and(|h| h.unsupported) {
        let at = history.and_then(|h| h.read_at);
        keep(Facet::History, at.map(|at| at + history::STALE));
    }
    next
}

/// Moves the clock relative times count from on, once a minute while one shows.
fn tick(s: &mut State, wall: SystemTime, tx: &mut Tx) -> bool {
    const MINUTE: Duration = Duration::from_secs(60);
    let shows = shows_times(s);
    // A clock set back a minute or more counts too, or the labels would count from the future.
    let ticked = shows && (s.ui.now + MINUTE <= wall || wall + MINUTE <= s.ui.now);
    if ticked {
        s.ui.now = wall;
    }
    let left = (s.ui.now + MINUTE).duration_since(wall);
    wake(tx, Wake::Minute, shows.then(|| left.unwrap_or_default()));
    ticked
}

/// Whether the window shows a time counted from now: a lease's end in the table or a lease
/// notice, the inspector's (lease, ages, charts; its sections mostly have one), or what's left
/// of 30 minutes of console access.
fn shows_times(s: &State) -> bool {
    let lease = |&i: &usize| s.app.vms()[i].vm.expiry.is_some();
    // The inspector first: every row is looked at only when it shows nothing.
    let selection = s.selected().is_some() || s.selected_group().is_some();
    let inspector = s.ui.inspector.is_open() && selection;
    let table = || s.ui.rows.iter().flat_map(rows::Row::machines).any(lease);
    let rules = &s.mcp.settings.policy.rules;
    let grant = rules.iter().any(|r| r.until.is_some());
    inspector || grant || lease::showing(s) || s.ui.console.is_none() && table()
}

/// Builds the app with the chosen engine and profile loader. [`launch_app`] supplies the
/// desktop defaults and registers the work that starts after the first frame.
fn app(
    engine: impl FnOnce() -> Option<Engine> + 'static,
    profiles: impl FnOnce() -> config::Loaded + 'static,
) -> App<State> {
    let app = App::new(AppSpec::<State> {
        min_size: Some((900.0, 520.0)),
        on_key: Some(view::on_key),
        poll: Some(poll),
        #[cfg(any(test, debug_assertions, feature = "tooling"))]
        scenes: scenes::ALL,
        ..AppSpec::new(
            "baud",
            (1240.0, 740.0),
            || unreachable!("App::init builds the state"),
            view::view,
        )
    });
    let on_change = app.handle();
    let windows = app.handle();
    // rune-kit's SplitView draws a 48 point title band; with the toolbar inside the framed
    // pane (8 points down) the traffic lights centre on it at y = 8 + 17.
    app.chrome(Chrome {
        full_size_content: true,
        traffic_lights: Some((16.0, 25.0)),
        drag_regions: true,
    })
    .init(move || {
        let engine = engine();
        let mut first = engine.as_ref().map_or_else(AppState::default, |engine| {
            engine.subscribe(move |snapshot| {
                on_change.update(move |s: &mut State, _| s.set_app(snapshot));
            });
            (*engine.snapshot()).clone()
        });
        // A small file: the first frame shows the saved connections signing in, and `on_ready`
        // signs in.
        let config::Loaded {
            profiles,
            problems,
            capture,
            favorites,
            mcp,
        } = profiles();
        let rows = profiles.iter().map(config::Profile::connecting);
        first.connections.extend(rows);
        let mut s = State {
            profiles,
            problems,
            ..State::new(Arc::new(first), engine)
        };
        s.ui.capture.settings = capture;
        s.ui.favorites = favorites;
        s.mcp.settings = mcp;
        s
    })
    // The guest thumbnail stops refreshing while the window is in the background.
    .on_focus(|s: &mut State, focused, tx: &mut Tx| {
        guest::on_focus(s, focused, tx);
        attention::on_focus(s, attention::MAIN, focused, tx);
    })
    .on_window(attention::on_window(windows))
    // In the app menu on macOS; Windows has no menu bar here and Linux no native menu.
    .menu_item(agents::menu_item())
    .menu_item(logging::open_folder_item())
    .on_close_request(close_requested)
    .on_quit_request(quit_requested)
    .on_quit(on_quit)
    .on_quit_cleanup(QUIT_CLEANUP, quit_cleanup)
}

/// How long a quit waits for [`sign_out`] before Rune ends the process anyway: the sum of its
/// own bounds. Recordings get 3 s ([`console::record::QUIT_WAIT`]); cancelled uploads and new
/// VMs get 60 s to remove what they made, then each logout 5 s, in the engine's
/// `shutdown` (which also lets sign-ins finish for 5 s meanwhile, and the runtime 1 s). A hung
/// server or keychain can't hold the quit longer.
const QUIT_CLEANUP: Duration = Duration::from_secs(75);

/// A logout or shutdown signs out here, before the OS ends the session: Rune skips
/// [`quit_cleanup`] then, and a process that is still waiting is cut off. Every other quit
/// signs out in the cleanup, with the windows hidden.
fn on_quit(s: &mut State, _: &mut Tx) {
    if rune::session_ending() {
        sign_out(s)();
    }
}

/// An interactive quit (close button, ⌘Q, the Dock, SIGTERM) hides the windows, and the engine
/// signs out on a thread meanwhile. Rune quits when `done` finishes or drops, even if the
/// thread panics, or at [`QUIT_CLEANUP`].
fn quit_cleanup(s: &mut State, done: QuitCleanup, _: &mut Tx) {
    let sign_out = sign_out(s);
    std::thread::spawn(move || {
        sign_out();
        done.finish();
    });
}

/// Stops the agent server and the recordings, takes the engine, and returns the sign-out: the
/// recordings finish their files, cancelled uploads clean up, and every connection logs out. It
/// blocks, so it runs off the UI thread unless the session is ending.
fn sign_out(s: &mut State) -> impl FnOnce() + Send + use<> {
    mcp::stop(s);
    let recordings = console::record::stop_all(s);
    let engine = s.engine.take();
    move || {
        ffmpeg::wait(recordings, console::record::QUIT_WAIT);
        if let Some(engine) = engine {
            engine.shutdown();
        }
    }
}

fn main() {
    if !rune::is_headless() {
        // One baud per user: launching it again brings the running one's window forward
        // (Rune's default reopen). A run on another connections file (labs) runs beside it.
        let own_file = std::env::var_os("BAUD_CONFIG_FILE").is_some_and(|p| !p.is_empty());
        if !own_file && !rune::single_instance("baud") {
            eprintln!("baud: already running; this launch went to it");
            return;
        }
        if let Err(e) = logging::init() {
            eprintln!("baud: could not start logging ({e})");
        }
        // Taskbar and window icon; tools/render-icon.sh makes it from assets/baud.icon. Inside
        // baud.app macOS shows the bundle's layered icon instead (with its dark and tinted styles).
        let bundled = cfg!(target_os = "macos")
            && std::env::current_exe()
                .is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"));
        if !bundled
            && let Err(e) =
                rune::set_app_icon(include_bytes!("../../../assets/icon.png").as_slice())
        {
            tracing::warn!("app icon ({e})");
        }
    }
    launch_app().run();
    logging::shutdown();
}

fn launch_app() -> App<State> {
    let app = app(|| Some(Engine::new()), config::load);
    let handle = app.handle();
    // Sign-ins start after the first frame so launch stays instant.
    app.on_ready(move |_| {
        let post = poster(handle.clone());
        let closer = handle.clone();
        let windows = handle.clone();
        handle.update(move |s: &mut State, tx| {
            // Handlers raise, hide and quit the app with it.
            s.ui.console_windows.app = Some(windows.clone());
            if let Some(engine) = &s.engine {
                engine.runtime_handle().spawn(close_on_signal(closer));
            }
            s.start(post);
            mcp::on_ready(s, windows);
            console::record::look_for_ffmpeg(s);
            tx.instant();
        });
    })
}

/// The close button, ⌘W, Alt+F4.
fn close_requested(s: &mut State, _: &mut Tx) -> CloseResponse {
    if ask_before_quit(s) {
        CloseResponse::Defer
    } else {
        CloseResponse::Close
    }
}

/// macOS ⌘Q, the Dock's Quit, logout, restart and shutdown.
fn quit_requested(s: &mut State, _: &mut Tx) -> QuitResponse {
    if ask_before_quit(s) {
        QuitResponse::Defer
    } else {
        QuitResponse::Quit
    }
}

/// Whether a close or quit request waits to ask: running uploads and new VMs would be
/// cancelled.
fn ask_before_quit(s: &mut State) -> bool {
    let running = s.app.running_transfers();
    let ask = running > 0 && s.engine.is_some();
    if ask {
        s.ui.exit = Exit::Asking(running);
    }
    ask
}

/// SIGTERM or Ctrl-C quits without asking, signing out first.
async fn close_on_signal(handle: AppHandle<State>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut term) = signal(SignalKind::terminate()) else {
            return;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    if tokio::signal::ctrl_c().await.is_err() {
        return;
    }
    handle.quit();
}

#[cfg(test)]
mod tests {
    use rune::{QuitCleanupStatus, QuitReason, QuitResponse};

    use crate::testing::{SIZE, demo};

    /// The OS won't wait for cleanup at session end, so sign-out completes before quit returns.
    #[test]
    fn session_end_signs_out_before_quit_returns() {
        let (mut rt, mock) = demo(SIZE);
        rt.settle_all();
        assert_eq!(rt.request_quit(QuitReason::SessionEnd), QuitResponse::Quit);
        assert_eq!(rt.quit_cleanup_status(), QuitCleanupStatus::Idle);
        assert!(mock.is_logged_out());
    }
}
