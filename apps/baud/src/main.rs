//! baud: one native window for all your virtual machines.
//!
//! The window only draws [`AppState`] snapshots and sends [`Command`]s; everything else lives
//! in `baud-engine`. `cargo run -p baud` opens the window; with `--features tooling`,
//! `-- --snap out.png --scene demo` renders it headless.

// Release builds on Windows are GUI apps: no console window opens beside baud.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod about;
mod about_baud;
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
#[cfg(any(test, feature = "tooling"))]
mod fake_console;
mod favorites;
mod ffmpeg;
mod format;
mod guest;
mod hardware;
mod history;
mod lease;
mod link_handler;
mod links;
mod logging;
mod mcp;
mod media;
mod network;
mod new_vm;
mod online;
mod power;
mod progress;
mod rows;
#[cfg(any(test, feature = "tooling"))]
mod scenes;
mod sign_in;
mod snapshots;
#[cfg(test)]
mod testing;
mod ui;
mod usage;
mod vapp;
mod view;
#[cfg(test)]
mod workflows;

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use baud_core::{Action, DenyReason, ObjectRef, Verdict};
use baud_engine::{AppState, Command, Engine, Facet};
use rows::Filter;
use rune::{
    App, AppHandle, AppSpec, Chrome, ClockChangeKind, CloseResponse, QuitCleanup, QuitResponse, Tx,
};
pub use ui::{Confirm, Exit, Menus, Modal, OpenMenu, Popup, Ui};

use baud_core::tuning::{
    ABOUT_STALE, GUEST_STATUS_STALE, HISTORY_STALE, MINUTE_TICK, NETWORK_STALE, PERMISSIONS_FRESH,
    QUIT_CLEANUP, RECORDING_QUIT_WAIT, SNAPSHOTS_FRESH,
};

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
        if inventory_changed {
            console::forget_typing(self, |s, vm| favorites::deleted(&s.app, &app, vm));
            let deleted = |vm: &ObjectRef| favorites::deleted(&self.app, &app, vm);
            self.ui.notes.retain(|vm, _| !deleted(vm));
        }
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
        about::on_snapshot(self);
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
            let demo = baud_core::mock::MockProvider::demo(baud_core::ConnectionId::new());
            engine.add_provider(demo);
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
    poll_at(s, Instant::now(), tx.wall_time(), tx)
}

/// [`poll`] at `now`, with the wall clock at `wall`.
fn poll_at(s: &mut State, now: Instant, wall: SystemTime, tx: &mut Tx) -> bool {
    attention::on_poll(s, tx);
    console_window::reap(s, tx);
    if !view::dialog_open(s) {
        s.ui.notices_seen = s.app.notices.last().map_or(0, |n| n.id);
    }
    let changed = console::poll(s.ui.console.as_mut(), s.ui.console_stats, tx)
        | console::poll_clipboard(s, tx)
        | console::poll_transfers(s, console::Place::Main, now, tx)
        | console::record::poll(s, tx)
        | guest::poll(s, now, tx)
        | media::poll(s, tx)
        // Even while hidden: a lease's wake is on the wall clock, and its notice waits for the
        // window to show.
        | lease::poll(s, wall, tx);
    // Minimized, hidden or covered: no re-reads, no minute tick and no usage watch while no one
    // looks. Showing wakes `poll` once, which reads what has gone stale and restarts the watch.
    if !tx.window_visible() {
        usage::stop(s);
        wake(tx, Wake::Reads, None);
        wake(tx, Wake::Minute, None);
        return changed;
    }
    let reads = [
        sync_reads(s, now),
        vapp::reads(s, now),
        activity::sync(s, now),
    ];
    let due = reads.into_iter().flatten().min();
    wake(tx, Wake::Reads, due.map(|due| due - now));
    changed | tick(s, wall, tx)
}

/// The clock was set, the time zone changed or the computer woke: times shown count from the
/// new now, and the lease notices are worked out again. Rune redraws the local times and moves
/// the wall-clock wakes itself. Elapsed times (a recording's, a console's) stay on the
/// monotonic clock.
fn clock_changed(s: &mut State, _: ClockChangeKind, tx: &mut Tx) {
    let wall = tx.wall_time();
    s.ui.now = wall;
    lease::poll(s, wall, tx);
}

/// What `poll` asks to be woken for, one wake each. Asking again moves the wake rather than
/// adding one, as `poll` asks on every frame: a burst of frames leaves one wake behind, not
/// one per frame, and a wait that ended or went away doesn't wake the window for nothing.
#[derive(Clone, Copy)]
enum Wake {
    Reads,
    Lease,
    Minute,
    Stats,
    Recording,
    Guest,
    Clipboard,
}

/// Arms `wake` to fire `after` from now, in place of where it was, or with `None` disarms it.
/// Rune's `frame-profile` waker log names the line that called this, not this one.
#[track_caller]
fn wake(tx: &mut Tx, wake: Wake, after: Option<Duration>) {
    let key = rune::WakeKey::new(wake as u64);
    match after {
        Some(after) => tx.wake_after_key(key, after),
        None => tx.cancel_wake(key),
    }
}

/// [`wake`] at `at` on the wall clock, which Rune moves when the clock is set or the computer
/// wakes from sleep.
#[track_caller]
fn wake_at(tx: &mut Tx, wake: Wake, at: Option<SystemTime>) {
    let key = rune::WakeKey::new(wake as u64);
    match at {
        Some(at) => tx.wake_at_wall_time_key(key, at),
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
        let fresh = permissions.map(|c| c.at + PERMISSIONS_FRESH);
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
            keep(Facet::Guest, g.map(|g| g.at + GUEST_STATUS_STALE));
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
        let at = app.snapshots(vm).map(|c| c.at + SNAPSHOTS_FRESH);
        keep(Facet::Snapshots, at);
    }
    if open(Section::Network) && platform.networking {
        let c = app.network(vm).filter(|c| c.power == power);
        keep(Facet::Network, c.map(|c| c.at + NETWORK_STALE));
    }
    if open(Section::About) {
        keep(Facet::About, app.about(vm).map(|c| c.at + ABOUT_STALE));
    }
    let history = app.history(vm);
    if open(Section::History) && !history.is_some_and(|h| h.unsupported) {
        let at = history.and_then(|h| h.read_at);
        keep(Facet::History, at.map(|at| at + HISTORY_STALE));
    }
    next
}

/// Moves the clock relative times count from on, once a minute while one shows.
fn tick(s: &mut State, wall: SystemTime, tx: &mut Tx) -> bool {
    let shows = shows_times(s);
    // A clock set back a minute or more counts too, or the labels would count from the future.
    let ticked = shows && (s.ui.now + MINUTE_TICK <= wall || wall + MINUTE_TICK <= s.ui.now);
    if ticked {
        s.ui.now = wall;
    }
    let left = (s.ui.now + MINUTE_TICK).duration_since(wall);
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
        #[cfg(any(test, feature = "tooling"))]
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
    // pane (8 points down) the traffic lights center on it at y = 8 + 17.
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
            console_typing,
            favorites,
            links,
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
        s.ui.console_typing = console_typing;
        s.ui.favorites = favorites;
        s.ui.links.settings = links;
        s.mcp.settings = mcp;
        s
    })
    // The guest thumbnail stops refreshing while the window is in the background.
    .on_focus(|s: &mut State, focused, tx: &mut Tx| {
        guest::on_focus(s, focused, tx);
        attention::on_focus(s, attention::MAIN, focused, tx);
    })
    .on_window(attention::on_window(windows))
    .on_network_change(online::on_change)
    .on_clock_change(clock_changed)
    // In the app menu on macOS; Windows has no menu bar here and Linux no native menu.
    .menu_item(about_baud::menu_item())
    .menu_item(agents::menu_item())
    .menu_item(logging::open_folder_item())
    .on_open_url(links::on_open_url)
    .on_reopen(reopened)
    .on_close_request(close_requested)
    .on_quit_request(quit_requested)
    .on_quit(on_quit)
    .on_quit_cleanup(QUIT_CLEANUP, quit_cleanup)
}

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
/// recordings finish their files, canceled uploads clean up, and every connection logs out. It
/// blocks, so it runs off the UI thread unless the session is ending.
fn sign_out(s: &mut State) -> impl FnOnce() + Send + use<> {
    mcp::stop(s);
    attention::on_quit(s);
    let recordings = console::record::stop_all(s);
    let engine = s.engine.take();
    move || {
        ffmpeg::wait(recordings, RECORDING_QUIT_WAIT);
        if let Some(engine) = engine {
            engine.shutdown();
        }
    }
}

fn main() {
    // Only `vmrc://` launch arguments are links (Windows, Linux; macOS asks the bundle).
    rune::url_schemes(["vmrc"]);
    // Wayland's app_id and X11's WM_CLASS: names the desktop file, so docks match the window.
    rune::set_app_id(link_handler::APP_ID);
    if !rune::is_headless() {
        // One baud per user: launching it again opens the running one's main window
        // (`reopened`). A run on another connections file (labs) runs beside it.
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
        if !bundled && let Err(e) = rune::set_app_icon(about_baud::ICON) {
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
            link_handler::on_ready(s, windows.clone());
            mcp::on_ready(s, windows);
            console::record::look_for_ffmpeg(s);
            links::on_ready(s, tx);
            tx.instant();
        });
    })
}

/// A Dock click or a second launch brings the main window forward, also when a console window
/// or the picture in picture is in front of it.
fn reopened(s: &mut State, _: bool, _: &mut Tx) -> bool {
    let Some(app) = &s.ui.console_windows.app else {
        return false;
    };
    app.open();
    true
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
/// canceled.
fn ask_before_quit(s: &mut State) -> bool {
    let running = s.app.running_transfers();
    let ask = running > 0 && s.engine.is_some();
    if ask {
        s.ui.exit = Exit::Asking(running);
    }
    ask
}

/// SIGTERM, SIGHUP (its terminal closing) or Ctrl-C quits without asking, signing out first. On
/// Windows, Ctrl-C or closing the console window does the same; only a debug build has one.
async fn close_on_signal(handle: AppHandle<State>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) else {
            return;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = hup.recv() => {}
            Ok(()) = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(windows)]
    {
        let Ok(mut close) = tokio::signal::windows::ctrl_close() else {
            return;
        };
        tokio::select! {
            _ = close.recv() => {}
            Ok(()) = tokio::signal::ctrl_c() => {}
        }
    }
    handle.quit();
}

#[cfg(test)]
mod tests {
    use rune::{QuitCleanupStatus, QuitReason, QuitResponse};

    use crate::testing::{SIZE, demo};

    // Rune has this module only with `dx12-backend`; without it, Windows draws on the CPU.
    #[cfg(windows)]
    #[allow(unused_imports)]
    use rune::gpu::dx12 as _;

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
