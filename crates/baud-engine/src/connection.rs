//! Connections. One record per connection id holds the login it waits on or the live session:
//! the provider, the change-feed task and the inventory bookkeeping that decides which replies
//! still apply. Startup logins, added connections, replacements, sign-outs, disconnects and
//! shutdown all go through [`Core::register`] and [`Core::end_session`], so a session's work is
//! invalidated, under the engine lock, before its cleanup (feed abort, logout) runs outside it.
//!
//! A connection id names a saved profile; a [`Session`] generation names one login of it. Work
//! that started under one session checks its generation before it writes, so a reply that lands
//! after a reconnect under the same id changes nothing.

use std::collections::HashMap;
use std::future::Future;
use std::ops::Deref;
use std::sync::Arc;
use std::time::SystemTime;

use baud_core::tuning::LOGOUT_TIMEOUT;
use baud_core::{ConnectionId, Error, ObjectRef, Provider};
use futures::StreamExt;
use tokio::task::AbortHandle;

use crate::inventory::{self, RefreshJob};
use crate::state::{Inventory, Platform, VmRow};
use crate::vm::VmRecord;
use crate::{
    AppState, ConnStatus, ConnectionView, Engine, GuestSupport, NoticeKind, Shared, UsageWatch,
    track,
};

/// Everything the engine knows, behind its one lock: the records that own each connection and
/// VM, and the state it publishes. The published inventory and detail sections are derived
/// from the records when a change is published (see [`Core::publish`]); nothing else writes
/// them.
pub(crate) struct Core {
    pub(crate) app: AppState,
    /// The last published snapshot, which `Engine::snapshot` hands out.
    published: Arc<AppState>,
    pub(crate) conns: HashMap<ConnectionId, Conn>,
    next_generation: u64,
    /// Set by `Engine::shutdown`; logins that finish after it log straight out.
    closing: bool,
    /// The inventory must be rebuilt (scope change, connection gone).
    pub(crate) rows_dirty: bool,
    /// The usage watch's task, which runs only while its watch is `app.usage_watch`.
    pub(crate) usage_task: Option<(UsageWatch, futures::future::AbortHandle)>,
}

pub(crate) enum Conn {
    LoggingIn(Login),
    Live(Box<Live>),
    Replacing(Box<Live>, Login),
    SignedOut { why: ConnStatus },
}

#[derive(Clone, Copy)]
pub(crate) struct Login {
    ticket: u64,
    /// Startup shows a loading row and reports failure there. The dialogs report their own.
    visible: bool,
}

impl Conn {
    pub(crate) fn live(&self) -> Option<&Live> {
        match self {
            Self::Live(live) | Self::Replacing(live, _) => Some(live),
            _ => None,
        }
    }

    pub(crate) fn live_mut(&mut self) -> Option<&mut Live> {
        match self {
            Self::Live(live) | Self::Replacing(live, _) => Some(live),
            _ => None,
        }
    }

    fn into_live(self) -> Option<Box<Live>> {
        match self {
            Self::Live(live) | Self::Replacing(live, _) => Some(live),
            _ => None,
        }
    }
}

/// A logged-in connection and the work its session owns.
pub(crate) struct Live {
    pub(crate) session: Session,
    /// The change-feed task. `None` until it's attached, just after registration.
    feed: Option<AbortHandle>,
    /// The ticket of the list request whose reply may still commit.
    pub(crate) refresh: Option<u64>,
    /// The session's sequence: request ids, list tickets and observations are drawn from it.
    pub(crate) seq: u64,
    /// One record per VM this session has observed, in or out of the chosen scope.
    pub(crate) vms: HashMap<ObjectRef, VmRecord>,
    /// Removals seen while a list is on its way, so that list can't bring the VMs back.
    /// Cleared when no list can refer to them any more.
    pub(crate) removed: HashMap<ObjectRef, u64>,
    /// Summary reads on their way (feed hints, rereads after a change). They may be about VMs
    /// without a record yet.
    pub(crate) summary_reads: HashMap<ObjectRef, SummaryRead>,
    /// A summary was added, changed or removed since the last publish.
    pub(crate) rows_dirty: bool,
    /// What this session knows about each group beyond its machines.
    pub(crate) groups: HashMap<ObjectRef, Arc<crate::GroupView>>,
}

/// A summary read on its way: the ticket its answer carries, and when it started.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SummaryRead {
    pub(crate) ticket: u64,
    pub(crate) started: SystemTime,
}

impl Live {
    /// The ticket of the summary read of `vm` on its way.
    pub(crate) fn summary_read(&self, vm: &ObjectRef) -> Option<u64> {
        self.summary_reads.get(vm).map(|r| r.ticket)
    }

    fn new(session: Session) -> Self {
        Self {
            session,
            feed: None,
            refresh: None,
            seq: 0,
            vms: HashMap::new(),
            removed: HashMap::new(),
            summary_reads: HashMap::new(),
            rows_dirty: false,
            groups: HashMap::new(),
        }
    }
}

/// One login of one connection. Async work holds it and writes only while it's still current;
/// work spawned for it with `Shared::spawn_for` stops once it's detached.
#[derive(Clone)]
pub(crate) struct Session {
    provider: Arc<dyn Provider>,
    generation: u64,
    life: Arc<Life>,
}

/// Whether a session has been detached, and a way to wait for it.
#[derive(Default)]
struct Life {
    ended: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl Session {
    pub(crate) fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    pub(crate) fn conn(&self) -> ConnectionId {
        self.provider.info().conn
    }

    /// Whether both are the same login.
    pub(crate) fn is(&self, other: &Session) -> bool {
        self.generation == other.generation && self.conn() == other.conn()
    }

    /// Marks the session detached, waking everything waiting in [`Session::ended`].
    fn end(&self) {
        self.life
            .ended
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.life.notify.notify_waiters();
    }

    /// Completes once the session is detached (replaced, disconnected or shut down).
    pub(crate) async fn ended(&self) {
        let notified = self.life.notify.notified();
        tokio::pin!(notified);
        // Registered before the check, so an `end` in between still wakes it.
        notified.as_mut().enable();
        if self.life.ended.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

impl Deref for Session {
    type Target = dyn Provider;

    fn deref(&self) -> &Self::Target {
        self.provider.as_ref()
    }
}

/// What a newly registered session still has to start once the lock is released.
pub(crate) struct Registered {
    pub(crate) session: Session,
    pub(crate) refresh: RefreshJob,
    /// The session it replaced, if any.
    pub(crate) replaced: Detached,
}

/// A connection's runtime, taken out of the engine and no longer current: what's left is
/// cleanup, queued before the change is published.
#[derive(Default)]
#[must_use = "a detached session still has to be logged out"]
pub(crate) struct Detached {
    pub(crate) session: Option<Session>,
    pub(crate) feed: Option<AbortHandle>,
}

impl Live {
    fn detach(self) -> Detached {
        self.session.end();
        Detached {
            session: Some(self.session),
            feed: self.feed,
        }
    }
}

/// Logs `provider` out in the background once the `jobs` its session ran have ended (they
/// clean up with it); `Engine::shutdown` waits for it.
pub(crate) fn logout(
    shared: &Shared,
    provider: Arc<dyn Provider>,
    jobs: Vec<tokio::task::JoinHandle<()>>,
) {
    let task = shared.runtime.spawn(async move {
        futures::future::join_all(jobs).await;
        match tokio::time::timeout(LOGOUT_TIMEOUT, provider.logout()).await {
            Ok(Ok(()) | Err(baud_core::Error::Canceled)) => {}
            Ok(Err(_)) => tracing::warn!("provider logout failed"),
            Err(_) => tracing::warn!("provider logout timed out"),
        }
    });
    track(&shared.logouts, task);
}

impl Detached {
    /// Stops the feed and, unless the provider is `keep` (the same provider registered again),
    /// queues logout once the canceled session jobs have cleaned up.
    pub(crate) fn finish(self, shared: &Shared, keep: Option<&Arc<dyn Provider>>) -> bool {
        if let Some(feed) = self.feed {
            feed.abort();
        }
        if let Some(session) = self
            .session
            .filter(|s| keep.is_none_or(|k| !Arc::ptr_eq(s.provider(), k)))
        {
            let jobs = shared.jobs.take(&session);
            logout(shared, session.provider().clone(), jobs);
        }
        true
    }
}

impl Core {
    pub(crate) fn new() -> Self {
        Self {
            app: AppState::default(),
            published: Arc::default(),
            conns: HashMap::new(),
            next_generation: 1,
            closing: false,
            rows_dirty: false,
            usage_task: None,
        }
    }

    pub(crate) fn published(&self) -> Arc<AppState> {
        self.published.clone()
    }

    /// Brings the shared sections up to date with the records, numbers the state and returns
    /// it as the new snapshot. The inventory keeps its allocation while its rows stay the same.
    pub(crate) fn publish(&mut self) -> Arc<AppState> {
        self.sync();
        self.app.revision += 1;
        self.published = Arc::new(self.app.clone());
        self.published.clone()
    }

    fn sync(&mut self) {
        for row in &mut self.app.connections {
            if let Some(Conn::SignedOut { why }) = self.conns.get(&row.id) {
                row.status = why.clone();
            }
        }
        let mut rows = std::mem::take(&mut self.rows_dirty);
        for live in self.conns.values_mut().filter_map(Conn::live_mut) {
            rows |= std::mem::take(&mut live.rows_dirty);
        }
        // Pointer copies: each record shares its view with the snapshots.
        let lives = || self.conns.values().filter_map(Conn::live);
        let mut details = HashMap::with_capacity(lives().map(|live| live.vms.len()).sum());
        let views = lives().flat_map(|live| live.vms.iter());
        details.extend(views.map(|(vm, r)| (vm.clone(), r.shared_view())));
        self.app.details = Arc::new(details);
        let groups = lives().flat_map(|live| live.groups.iter());
        self.app.groups = Arc::new(groups.map(|(g, v)| (g.clone(), v.clone())).collect());
        // A watch ends with its VM's record: removed, or found again as a new one.
        if let Some(w) = &self.app.usage_watch {
            let record = self
                .conns
                .get(&w.vm.conn)
                .and_then(Conn::live)
                .and_then(|l| l.record(&w.vm));
            if record.is_none_or(|r| r.id != w.record) {
                self.app.usage_watch = None;
            }
        }
        let watch = &self.app.usage_watch;
        if let Some((_, task)) = self.usage_task.take_if(|(w, _)| watch.as_ref() != Some(w)) {
            task.abort();
        }
        if rows {
            let mine = !self.app.show_all_vms;
            let rows: Vec<VmRow> = lives()
                .flat_map(|live| live.vms.values())
                .filter(|r| r.shown(mine))
                .map(|r| VmRow {
                    vm: r.summary().clone(),
                })
                .collect();
            let inventory = Inventory::new(rows);
            if inventory.rows() != self.app.inventory.rows() {
                self.app.inventory = Arc::new(inventory);
            }
        }
    }

    fn next_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation += 1;
        generation
    }

    pub(crate) fn session(&self, conn: ConnectionId) -> Option<Session> {
        Some(self.conns.get(&conn)?.live()?.session.clone())
    }

    pub(crate) fn is_current(&self, session: &Session) -> bool {
        self.conns
            .get(&session.conn())
            .and_then(Conn::live)
            .is_some_and(|live| live.session.is(session))
    }

    /// The published state and the live record of `conn`.
    pub(crate) fn live_by_conn(
        &mut self,
        conn: ConnectionId,
    ) -> Option<(&mut AppState, &mut Live)> {
        let live = self.conns.get_mut(&conn)?.live_mut()?;
        Some((&mut self.app, live))
    }

    /// The published state and `session`'s record, while `session` is current.
    pub(crate) fn live_mut(&mut self, session: &Session) -> Option<(&mut AppState, &mut Live)> {
        self.live_by_conn(session.conn())
            .filter(|(_, live)| live.session.is(session))
    }

    /// The connections with a live session.
    pub(crate) fn live_conns(&self) -> Vec<ConnectionId> {
        self.conns
            .iter()
            .filter(|(_, c)| c.live().is_some())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Records the latest login. Startup supplies a loading row.
    pub(crate) fn begin_login(&mut self, conn: ConnectionId, view: Option<ConnectionView>) -> u64 {
        let ticket = self.next_generation();
        let login = Login {
            ticket,
            visible: view.is_some(),
        };
        let state = match self.conns.remove(&conn).and_then(Conn::into_live) {
            Some(live) => Conn::Replacing(live, login),
            None => Conn::LoggingIn(login),
        };
        self.conns.insert(conn, state);
        if let Some(view) = view {
            self.show(ConnectionView {
                status: ConnStatus::Loading,
                ..view
            });
        }
        ticket
    }

    /// Shows `row`. A connection already shown keeps its place.
    fn show(&mut self, row: ConnectionView) {
        match self.app.connections.iter_mut().find(|c| c.id == row.id) {
            Some(shown) => *shown = row,
            None => self.app.connections.push(row),
        }
    }

    /// Whether login `ticket` is still the one `conn` waits for.
    pub(crate) fn attempt_current(&self, conn: ConnectionId, ticket: u64) -> bool {
        !self.closing
            && matches!(self.conns.get(&conn),
                Some(Conn::LoggingIn(login) | Conn::Replacing(_, login)) if login.ticket == ticket
            )
    }

    /// Ends login `ticket`, which didn't register, if it's still the one `conn` waits for, and
    /// returns whether it was current and whether its row changed.
    pub(crate) fn end_login(
        &mut self,
        conn: ConnectionId,
        ticket: u64,
        status: ConnStatus,
    ) -> (bool, bool) {
        if !self.attempt_current(conn, ticket) {
            return (false, false);
        }
        let (login, live) = match self.conns.remove(&conn) {
            Some(Conn::LoggingIn(login)) => (login, None),
            Some(Conn::Replacing(live, login)) => (login, Some(live)),
            _ => unreachable!("matched the login ticket"),
        };
        let signed_out = live.is_none();
        if let Some(live) = live {
            self.conns.insert(conn, Conn::Live(live));
        }
        let mut changed = false;
        if let Some(row) = self.app.connections.iter_mut().find(|row| row.id == conn) {
            if login.visible || (signed_out && row.status == ConnStatus::Loading) {
                row.status = status;
                changed = true;
            }
            if signed_out {
                self.conns.insert(
                    conn,
                    Conn::SignedOut {
                        why: row.status.clone(),
                    },
                );
            }
            // A row that asks to sign in (a refused or missing password) says why itself.
            if login.visible && !matches!(row.status, ConnStatus::NeedsSignIn(_)) {
                let why = row.status.failure().unwrap_or_default();
                let notice = format!("Couldn't connect to {}\n{why}", row.name);
                self.app.notify(NoticeKind::Error, notice);
            }
        }
        (true, changed)
    }

    /// Makes `provider` the connection's session, replacing whatever was there, and records its
    /// first inventory list. With a `ticket`, only while that login is still the current one.
    /// `None` when refused: the caller still owns the provider and logs it out.
    pub(crate) fn register(
        &mut self,
        provider: Arc<dyn Provider>,
        name: Option<String>,
        ticket: Option<u64>,
    ) -> Option<Registered> {
        let info = provider.info().clone();
        let conn = info.conn;
        if self.closing || ticket.is_some_and(|t| !self.attempt_current(conn, t)) {
            return None;
        }
        // A name the row has wins: the connection may have been renamed while signing in.
        let shown = self.app.connection(conn).map(|c| c.name.clone());
        let name = shown.or(name);
        let replaced = self.end_session(conn);
        let session = Session {
            provider: provider.clone(),
            generation: self.next_generation(),
            life: Arc::default(),
        };
        self.app.platforms.insert(
            conn,
            Platform {
                version: info.product_version.clone(),
                networking: provider.network().is_some(),
                snapshots: provider.snapshots().map(|s| s.features()),
                guest: provider.guest().map(|g| GuestSupport {
                    kind: g.kind(),
                    thumbnails: g.has_thumbnails(),
                }),
                metering: provider.metrics().is_some(),
                provisioning: provider.provisioning().is_some(),
                owners: info.owners,
                leases: provider.leases().is_some(),
                groups: provider.groups().is_some(),
            },
        );
        self.show(ConnectionView {
            id: conn,
            name: name.unwrap_or(info.display_name),
            kind: info.kind,
            user: info.principal.name,
            status: ConnStatus::Loading,
        });
        let mut live = Live::new(session.clone());
        let refresh = inventory::begin_refresh(&mut self.app, &mut live);
        self.conns.insert(conn, Conn::Live(Box::new(live)));
        Some(Registered {
            session,
            refresh,
            replaced,
        })
    }

    /// Removes the connection: its login or session, its row and everything shown for it.
    pub(crate) fn disconnect(&mut self, conn: ConnectionId) -> Detached {
        self.app.connections.retain(|c| c.id != conn);
        self.end_session(conn)
    }

    /// Signs `session` out, if it's still current, its row left with `status`: why, offering
    /// Sign in or Trust where that may help. Nothing brings it back but signing in again.
    pub(crate) fn sign_out(&mut self, session: &Session, status: ConnStatus) -> Option<Detached> {
        if !self.is_current(session) {
            return None;
        }
        let conn = session.conn();
        let replacement = match self.conns.get(&conn) {
            Some(Conn::Replacing(_, login)) => Some(*login),
            _ => None,
        };
        let detached = self.end_session(conn);
        let state = if let Some(login) = replacement {
            if let Some(row) = self.app.connections.iter_mut().find(|row| row.id == conn) {
                row.status = status;
            }
            Conn::LoggingIn(login)
        } else {
            Conn::SignedOut { why: status }
        };
        self.conns.insert(conn, state);
        Some(detached)
    }

    /// Ends `conn`'s login or session (feed, inventory bookkeeping) and takes away what it
    /// showed besides the row. Work the session started can no longer write.
    fn end_session(&mut self, conn: ConnectionId) -> Detached {
        let s = &mut self.app;
        s.platforms.remove(&conn);
        s.tasks.retain(|t| t.r#ref.conn != conn);
        s.activity.remove(&conn);
        if s.usage_watch.as_ref().is_some_and(|w| w.vm.conn == conn) {
            s.usage_watch = None;
        }
        let Some(live) = self.conns.remove(&conn).and_then(Conn::into_live) else {
            return Detached::default();
        };
        self.rows_dirty = true;
        (*live).detach()
    }

    /// Stops accepting logins and takes every session out, for `Engine::shutdown`. The state
    /// isn't published again.
    pub(crate) fn close(&mut self) -> Vec<Detached> {
        self.closing = true;
        self.conns
            .drain()
            .filter_map(|(_, conn)| conn.into_live())
            .map(|live| (*live).detach())
            .collect()
    }
}

/// Follows `session`'s change feed within [`baud_core::SHOWN`], so a polled feed pauses while
/// no baud window shows and no agent is connected. Runs after registration released the lock.
/// If the session was replaced or removed meanwhile, the task is stopped at once.
pub(crate) fn start_feed(shared: &Arc<Shared>, session: &Session) {
    let mut feed = session.changes();
    let sh = shared.clone();
    let follower = session.clone();
    let follow = async move {
        while let Some(change) = feed.next().await {
            inventory::apply_change(&sh, &follower, change);
        }
    };
    let shown = shared.shown.subscribe();
    let task = shared.runtime.spawn(baud_core::SHOWN.scope(shown, follow));
    let handle = task.abort_handle();
    match shared.core().live_mut(session) {
        Some((_, live)) => live.feed = Some(handle),
        None => handle.abort(),
    }
}

impl Engine {
    /// Shows `view` as loading, runs `login` on the engine runtime, then adds the provider or
    /// shows on the row why it failed, with a notice too unless the row asks to sign in.
    /// `view.id` must be the id the provider will report.
    pub fn connect<F>(&self, view: ConnectionView, login: F)
    where
        F: Future<Output = baud_core::Result<Arc<dyn Provider>>> + Send + 'static,
    {
        let (conn, name) = (view.id, view.name.clone());
        let login = async move { Ok::<_, Error>((login.await?, async {})) };
        self.sign_in(
            conn,
            name,
            Some(view),
            login,
            || true,
            ConnStatus::failed,
            |_| {},
        );
    }

    /// Runs `task` as shutdown runs a sign-in: it gets `LOGIN_GRACE` to finish, and so to log
    /// out what it signed in to, before it's canceled.
    pub fn spawn_sign_in(&self, task: impl Future<Output = ()> + Send + 'static) {
        track(&self.shared.logins, self.runtime.spawn(task));
    }

    /// Signs in to connection `conn` (a saved profile, or one being added) without showing it
    /// until the login succeeds, and returns the attempt's number for
    /// [`Engine::abandon_sign_in`].
    ///
    /// `login` authenticates and returns the provider and a follow-up, such as saving the
    /// profile, that runs once the engine owns the provider: a shutdown meanwhile still logs it
    /// out. `commit` is asked, once the login succeeded, whether the caller still wants it (a
    /// dialog may have been canceled); then nothing can cancel it any more. A refused or
    /// superseded attempt (disconnecting `conn`, a newer attempt, abandoning it, `commit`
    /// saying no) is logged out, its follow-up doesn't run, and `done` gets
    /// `Error::Canceled`, whatever the login itself returned.
    pub fn try_connect_with<T, E, F>(
        &self,
        conn: ConnectionId,
        name: String,
        login: impl Future<Output = Result<(Arc<dyn Provider>, F), E>> + Send + 'static,
        commit: impl FnOnce() -> bool + Send + 'static,
        done: impl FnOnce(Result<T, E>) + Send + 'static,
    ) -> u64
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        self.sign_in(conn, name, None, login, commit, |_| didnt_finish(), done)
    }

    /// Runs the login and registers its provider while the ticket and `commit` agree.
    #[allow(clippy::too_many_arguments)]
    fn sign_in<T, E, F>(
        &self,
        conn: ConnectionId,
        name: String,
        view: Option<ConnectionView>,
        login: impl Future<Output = Result<(Arc<dyn Provider>, F), E>> + Send + 'static,
        commit: impl FnOnce() -> bool + Send + 'static,
        failed: impl FnOnce(&E) -> ConnStatus + Send + 'static,
        done: impl FnOnce(Result<T, E>) + Send + 'static,
    ) -> u64
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let mut ticket = 0;
        let shown = view.is_some();
        self.shared.transition(|core| {
            ticket = core.begin_login(conn, view);
            shown
        });
        let shared = self.shared.clone();
        let task = self.runtime.spawn(async move {
            let e = match login.await {
                Ok((provider, then)) => {
                    if provider.info().conn == conn
                        && shared.core().attempt_current(conn, ticket)
                        && commit()
                        && add_provider(&shared, provider.clone(), Some(name), Some(ticket))
                    {
                        return done(Ok(then.await));
                    }
                    logout(&shared, provider, Vec::new());
                    Error::Canceled.into()
                }
                Err(e) => e,
            };
            let status = failed(&e);
            let mut current = false;
            shared.transition(|core| {
                let (ended, changed) = core.end_login(conn, ticket, status);
                current = ended;
                changed
            });
            done(Err(if current { e } else { Error::Canceled.into() }));
        });
        track(&self.shared.logins, task);
        ticket
    }

    /// Gives up sign-in attempt `ticket` to `conn` (its dialog closed): if it still succeeds,
    /// it's logged out and its `done` gets `Error::Canceled`.
    pub fn abandon_sign_in(&self, conn: ConnectionId, ticket: u64) {
        self.shared
            .transition(|core| core.end_login(conn, ticket, didnt_finish()).1);
    }
}

/// What a row left loading by a sign-in attempt that ended says.
fn didnt_finish() -> ConnStatus {
    ConnStatus::NeedsSignIn("The sign-in didn't finish".into())
}

/// Registers `provider` as its connection's session (see [`Core::register`]), then starts its
/// change feed and first inventory list and logs out the session it replaced.
pub(crate) fn add_provider(
    shared: &Arc<Shared>,
    provider: Arc<dyn Provider>,
    name: Option<String>,
    ticket: Option<u64>,
) -> bool {
    let mut registered = None;
    shared.transition(|core| {
        registered = core.register(provider.clone(), name, ticket);
        registered.is_some()
    });
    let Some(Registered {
        session,
        refresh,
        replaced,
    }) = registered
    else {
        return false;
    };
    replaced.finish(shared, Some(&provider));
    start_feed(shared, &session);
    refresh.spawn(shared);
    true
}
