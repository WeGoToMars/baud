//! The UI-agnostic core of baud. It owns a tokio runtime and the live providers, turns
//! [`Command`]s into provider calls, follows each provider's change feed, and publishes an
//! immutable [`AppState`] snapshot after every change. A UI renders snapshots and sends
//! commands. The reads a dialog needs go through [`Engine::ask`], which hands the call a
//! provider but keeps the UI off the provider's session, so the toolkit stays replaceable.

mod activity;
mod boot;
mod change;
mod connection;
mod delete;
mod groups;
mod guest;
mod history;
mod inventory;
mod load;
mod network;
mod notes;
mod snapshots;
mod state;
mod transfers;
mod usage;
mod vm;

use std::future::Future;
use std::ops::Deref;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use baud_core::{
    ConnectionId, Error, HardwareChange, IsoImage, LeaseRenewal, ObjectRef, PowerOp, Provider,
};

use change::{How, REPLACED, change, reread_vm, says};
use connection::{Core, Live, Session, add_provider};
use history::{follow, read_history, record_task};
use vm::{Guard, Slot, Ticket, VmRecord};

pub use activity::ActivityView;
pub use boot::no_boot;
pub use groups::{GroupView, no_groups};
pub use guest::{GuestSupport, ThumbnailView};
pub use network::no_network;
pub use notes::NOTES_CHANGED;
pub use snapshots::SnapshotOp;
pub use state::{
    AppState, Cached, ConnStatus, ConnectionView, HistoryView, Inventory, Notice, NoticeKind,
    Platform, Seen, VmRow, VmView,
};
pub use transfers::{Made, Transfer, TransferKind, TransferState, no_provisioning};
pub use usage::{UsageView, UsageWatch};
pub use vm::{Facet, Op};

/// Requests from the UI. All are fire-and-forget; results arrive as new snapshots.
#[derive(Clone, Debug)]
pub enum Command {
    RefreshAll,
    /// Lists the connection's machines again, if it's signed in; it never signs in.
    Refresh(ConnectionId),
    /// Runs `op`, unless the VM is no longer the machine `Seen` names.
    Power(ObjectRef, PowerOp, Seen),
    /// Reads the facet into the VM's view, unless the view says it isn't wanted now
    /// ([`VmView::wants`]): a read is on its way, a change that rereads it runs, or the last
    /// answer is fresh. Cheap to repeat. A thumbnail is also skipped while the VM is off.
    /// Permissions are read again after a failure or once aged; history reads its first page.
    Load(ObjectRef, Facet),
    /// `true` lists every VM the user can see, `false` (the default) only their own.
    ShowAllVms(bool),
    /// Stops following the connection and drops its VMs and tasks at once. Its uploads and new
    /// VMs are cancelled, and it logs out once they have cleaned up.
    Disconnect(ConnectionId),
    DismissNotice(u64),
    /// Shows a notice that came from outside the engine (config problems, the keychain): a
    /// headline, and the reason on the next line ([`Notice::text`]).
    Notify(NoticeKind, String),
    /// Reads the next page of the VM's task history (`Load` of `Facet::History` reads the first,
    /// keeping as many tasks as it already shows).
    LoadMoreHistory(ObjectRef),
    /// Keeps `AppState::usage` of this VM fresh over this range while the UI shows it; `None`
    /// stops. Asking for what's already watched does nothing.
    WatchUsage(Option<(ObjectRef, baud_core::UsageRange)>),
    /// Asks an upload or new VM ([`AppState::transfers`]) to stop; it cleans up on the server.
    CancelTransfer(u64),
    /// Removes a finished upload or new VM from [`AppState::transfers`].
    DismissTransfer(u64),
    /// Reads the connection's own tasks into [`AppState::activity`], unless a read is on its
    /// way. Cheap to repeat.
    LoadActivity(ConnectionId),
    /// Asks the server to stop a task; a refusal becomes a notice. The connection's
    /// [`AppState::activity`] is read again after.
    CancelTask(baud_core::TaskRef),
    /// Reads the group's details into [`AppState::groups`], unless a read or control of it is
    /// on its way, or the last answer is fresh (`GROUP_FRESH`) and its machines haven't
    /// changed since. Cheap to repeat.
    LoadGroup(ObjectRef),
    /// Runs a control on the whole group ([`Engine::change_group`] for dialogs). Until its task
    /// ends each of the group's machines shows busy (`VmView::busy(Op::Group)`, and a power
    /// operation as its pending power) and refuses changes of its own; then they and the group
    /// are read again. A failure becomes a notice.
    ChangeGroup(ObjectRef, baud_core::GroupChange),
    /// Shows the connection under a new name. Saving it is up to the app.
    RenameConnection(ConnectionId, String),
    /// Lists the connections in this order; any it leaves out follow, as they were.
    ArrangeConnections(Vec<ConnectionId>),
    /// Whether any baud window shows or an agent is connected. While neither is true, the
    /// polled change feeds pause. When either becomes true again, the feeds catch up and every
    /// [`AppState::activity`] list is marked for a reread. Transfers, consoles and followed
    /// tasks carry on either way.
    Shown(bool),
}

type Listener = dyn Fn(Arc<AppState>) + Send + Sync;

/// The newest snapshot not yet handed to the subscribers, and whether a thread is handing one
/// over. A newer one takes an older one's place: subscribers keep only the latest.
#[derive(Default)]
struct Outbox {
    latest: Option<Arc<AppState>>,
    delivering: bool,
}
/// How long `shutdown` waits for each logout.
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `shutdown` lets sign-ins on their way finish, so a session they authenticated is
/// logged out rather than dropped.
const LOGIN_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(5)
};
/// How long `shutdown` waits for the runtime's threads (a keychain prompt may hold one).
const RUNTIME_GRACE: Duration = Duration::from_secs(1);

struct Shared {
    /// The one engine lock. Transitions are short: async work is started or stopped after it
    /// is released, and re-enters to check its session is still current before writing.
    core: Mutex<Core>,
    listeners: Mutex<Vec<Arc<Listener>>>,
    /// The published snapshot on its way to the listeners. Set under the engine lock, so it's
    /// always the newest; delivered outside every engine lock, so a listener may call back in.
    outbox: Mutex<Outbox>,
    runtime: tokio::runtime::Handle,
    /// Sign-ins on their way, which `Engine::shutdown` lets finish (briefly) so a session they
    /// authenticated ends up logged out.
    logins: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Logouts running in the background, which `Engine::shutdown` waits for before the
    /// runtime (and with it any logout still on its way) is dropped.
    logouts: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Uploads and new VMs on their way, which their session's end cancels and lets clean up.
    jobs: transfers::Jobs,
    /// How long a cancelled job gets to clean up before its session logs out.
    cleanup_grace: Duration,
    /// Whether a window shows or an agent is connected ([`Command::Shown`]), for the feeds.
    shown: tokio::sync::watch::Sender<bool>,
}

/// Locks `m`, recovering from a panic that poisoned it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps `task` in `list` until it finishes, dropping finished ones.
fn track(list: &Mutex<Vec<tokio::task::JoinHandle<()>>>, task: tokio::task::JoinHandle<()>) {
    let mut list = lock(list);
    list.retain(|t| !t.is_finished());
    list.push(task);
}

/// A callback that runs once: with the work's answer, or with a cancellation if the work's
/// session is detached first.
struct Reply<T>(Arc<Mutex<Option<Callback<T>>>>);

type Callback<T> = Box<dyn FnOnce(T) + Send>;

impl<T> Clone for Reply<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Reply<T> {
    fn new(f: impl FnOnce(T) + Send + 'static) -> Self {
        Self(Arc::new(Mutex::new(Some(Box::new(f)))))
    }

    /// Answers, unless it already did.
    fn send(&self, value: T) {
        let f = lock(&self.0).take();
        if let Some(f) = f {
            f(value);
        }
    }
}

/// Runs `work`, turning a panic into an error, so the caller can still answer and the
/// session's other work goes on.
async fn caught<T>(work: impl Future<Output = T>) -> Result<T, Error> {
    use futures::FutureExt;
    std::panic::AssertUnwindSafe(work)
        .catch_unwind()
        .await
        .map_err(|_| Error::internal())
}

/// Runs `work` until `session` is detached: `None` if that came first.
async fn or_ended<T>(session: &Session, work: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        out = work => Some(out),
        () = session.ended() => None,
    }
}

/// Read access to the published state, under the engine lock.
struct StateGuard<'a>(MutexGuard<'a, Core>);

impl Deref for StateGuard<'_> {
    type Target = AppState;

    fn deref(&self) -> &AppState {
        &self.0.app
    }
}

impl Shared {
    fn core(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn state(&self) -> StateGuard<'_> {
        StateGuard(self.core())
    }

    /// The connection's current session, if it's logged in.
    fn session(&self, conn: ConnectionId) -> Option<Session> {
        self.core().session(conn)
    }

    /// Applies `f` to the engine and publishes the state if it says something changed.
    fn transition(&self, f: impl FnOnce(&mut Core) -> bool) -> bool {
        {
            let mut core = self.core();
            if !f(&mut core) {
                return false;
            }
            let snapshot = core.publish();
            // Set under the engine lock: the slot never goes back to an older revision.
            lock(&self.outbox).latest = Some(snapshot);
        }
        self.deliver();
        true
    }

    /// Hands the newest snapshot to the listeners, in order, outside every engine lock. One
    /// thread delivers at a time; a transition made meanwhile (even by a listener) leaves its
    /// snapshot to that thread. A listener that panics doesn't stop the others or the engine.
    fn deliver(&self) {
        loop {
            let snapshot = {
                let mut outbox = lock(&self.outbox);
                if outbox.delivering {
                    return;
                }
                let Some(snapshot) = outbox.latest.take() else {
                    return;
                };
                outbox.delivering = true;
                snapshot
            };
            let listeners = lock(&self.listeners).clone();
            for listener in &listeners {
                let call = std::panic::AssertUnwindSafe(|| listener(snapshot.clone()));
                let _ = std::panic::catch_unwind(call);
            }
            lock(&self.outbox).delivering = false;
        }
    }

    /// Runs the work `start` makes on the engine runtime until it finishes or `session` is
    /// detached. The work answers `done` through the [`Reply`] it's given; if the session goes
    /// first, or the work panics before answering, `done` gets `fail` of why.
    fn spawn_for_reply<T, W>(
        &self,
        session: &Session,
        done: impl FnOnce(T) + Send + 'static,
        fail: impl FnOnce(Error) -> T + Send + 'static,
        start: impl FnOnce(Reply<T>) -> W,
    ) where
        T: Send + 'static,
        W: Future<Output = ()> + Send + 'static,
    {
        let reply = Reply::new(done);
        let work = start(reply.clone());
        let session = session.clone();
        self.runtime.spawn(async move {
            let error = match or_ended(&session, caught(work)).await {
                Some(Ok(())) => return,
                Some(Err(e)) => e,
                None => Error::Cancelled,
            };
            reply.send(fail(error));
        });
    }

    /// Runs `work` on the engine runtime until it finishes or `session` is detached. A panic
    /// ends just this task (tokio contains it); its tickets let go as it unwinds.
    fn spawn_for(&self, session: &Session, work: impl Future<Output = ()> + Send + 'static) {
        let session = session.clone();
        self.runtime.spawn(async move {
            let _ = or_ended(&session, work).await;
        });
    }

    /// Applies `f` to the state and publishes the result.
    fn update(&self, f: impl FnOnce(&mut AppState)) {
        self.update_if(|s| {
            f(s);
            true
        });
    }

    fn update_if(&self, f: impl FnOnce(&mut AppState) -> bool) -> bool {
        self.transition(|core| f(&mut core.app))
    }

    fn is_current(&self, session: &Session) -> bool {
        self.core().is_current(session)
    }

    /// Applies `f` to the state and the session's record and publishes, while `session` is
    /// still its connection's current one.
    fn update_live(
        &self,
        session: &Session,
        f: impl FnOnce(&mut AppState, &mut Live) -> bool,
    ) -> bool {
        self.transition(|core| {
            core.live_mut(session)
                .is_some_and(|(app, live)| f(app, live))
        })
    }

    /// Starts a `read` of `vm` if `start` (seeing its record) agrees. The reply ends it with
    /// [`Ticket::finish`]. A removed VM's record is gone, so a late reply recreates nothing.
    fn begin_read(
        self: &Arc<Self>,
        session: &Session,
        vm: &ObjectRef,
        facet: Facet,
        start: impl FnOnce(&mut VmRecord) -> bool,
    ) -> Option<Ticket> {
        let mut id = None;
        self.update_live(session, |_, live| {
            id = live.start_read(vm, facet, start);
            id.is_some()
        });
        Some(Ticket::new(self, session, vm, Slot::Read(facet), id?))
    }

    /// Reserves `op` on `vm` if `check` agrees; the error says why not.
    fn reserve(
        self: &Arc<Self>,
        session: &Session,
        vm: &ObjectRef,
        op: Op,
        check: impl FnOnce(&mut VmRecord) -> Result<(), String>,
    ) -> Result<Ticket, String> {
        let mut result = Err(Error::Cancelled.user_message());
        self.update_live(session, |_, live| {
            result = live.reserve(vm, op, check);
            result.is_ok()
        });
        Ok(Ticket::new(self, session, vm, Slot::Op(op), result?))
    }

    /// Shows an error notice from work `session` started, unless the session was replaced or
    /// removed meanwhile.
    fn notify_for(&self, session: &Session, text: String) {
        self.update_live(session, |s, _| {
            s.notify(NoticeKind::Error, text);
            true
        });
    }

    /// The VM's power state as last observed, shown or hidden by the scope.
    fn power_of(&self, vm: &ObjectRef) -> Option<baud_core::PowerState> {
        let core = self.core();
        Some(
            core.conns
                .get(&vm.conn)?
                .live()?
                .record(vm)?
                .summary()
                .power,
        )
    }

    /// `what` and the VM's name, as a notice names a change: "Renew lease of ubuntu".
    fn named(&self, what: &str, vm: &ObjectRef) -> String {
        let name = self.state().row(vm).map(|r| r.vm.name.clone());
        format!("{what} {}", name.as_deref().unwrap_or("VM"))
    }
}

pub struct Engine {
    runtime: tokio::runtime::Runtime,
    shared: Arc<Shared>,
}

impl Engine {
    pub fn new() -> Self {
        Self::with_cleanup_grace(transfers::CLEANUP_GRACE)
    }

    fn with_cleanup_grace(cleanup_grace: Duration) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("baud-engine")
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shared = Arc::new(Shared {
            core: Mutex::new(Core::new()),
            listeners: Mutex::new(Vec::new()),
            outbox: Mutex::default(),
            runtime: runtime.handle().clone(),
            logins: Mutex::new(Vec::new()),
            logouts: Mutex::new(Vec::new()),
            jobs: transfers::Jobs::default(),
            cleanup_grace,
            shown: tokio::sync::watch::Sender::new(true),
        });
        Self { runtime, shared }
    }

    /// Calls `f` with every new snapshot, on an engine thread. `f` must be quick: hand the
    /// snapshot to the UI thread and return.
    pub fn subscribe(&self, f: impl Fn(Arc<AppState>) + Send + Sync + 'static) {
        lock(&self.shared.listeners).push(Arc::new(f));
    }

    /// The engine's tokio runtime, for work that lives beside it (console connections).
    pub fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }

    /// The latest published snapshot.
    pub fn snapshot(&self) -> Arc<AppState> {
        self.shared.core().published()
    }

    /// Adds a logged-in provider, starts following its change feed and loads its VMs.
    pub fn add_provider(&self, provider: Arc<dyn Provider>) {
        add_provider(&self.shared, provider, None, None);
    }

    pub fn dispatch(&self, command: Command) {
        dispatch(&self.shared, command);
    }

    /// Asks `conn`'s provider what `call` asks and hands the answer to `done` on an engine
    /// thread, with an error in the user's words. For what dialogs read: it isn't kept in
    /// [`AppState`], and `done` should hand it to the UI thread. A disconnect meanwhile, or a
    /// panic, ends it with an error.
    pub fn ask<T, F>(
        &self,
        conn: ConnectionId,
        call: impl FnOnce(Arc<dyn Provider>) -> F,
        done: impl FnOnce(Result<T, String>) + Send + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = baud_core::Result<T>> + Send + 'static,
    {
        let Some(session) = self.shared.session(conn) else {
            return later(&self.shared, done, Err(Error::Cancelled.user_message()));
        };
        let asked = call(session.provider().clone());
        let fail = |e: Error| Err(e.user_message());
        self.shared
            .spawn_for_reply(&session, done, fail, |reply| async move {
                reply.send(asked.await.map_err(|e| e.user_message()));
            });
    }

    /// Like [`Engine::ask`], about `vm` for the machine `seen` names ([`Engine::reconfigure`]):
    /// once the platform has made another machine under its id, the provider isn't asked and
    /// `done` hears why, as a change would. For what reaches a machine without changing it,
    /// such as a console's ticket.
    pub fn ask_about<T, F>(
        &self,
        vm: ObjectRef,
        seen: Seen,
        call: impl FnOnce(Arc<dyn Provider>) -> F,
        done: impl FnOnce(Result<T, String>) + Send + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = baud_core::Result<T>> + Send + 'static,
    {
        let Some(session) = self.shared.session(vm.conn) else {
            return later(&self.shared, done, Err(Error::Cancelled.user_message()));
        };
        let asked = call(session.provider().clone());
        let (sh, s) = (self.shared.clone(), session.clone());
        let fail = |e: Error| Err(e.user_message());
        self.shared
            .spawn_for_reply(&session, done, fail, |reply| async move {
                let answer = match change::same_machine(&sh, &s, &vm, seen).await {
                    Ok(()) => asked.await.map_err(|e| e.user_message()),
                    Err(why) => Err(why),
                };
                reply.send(answer);
            });
    }

    /// Changes the VM's CPUs, memory or disks and hands the outcome to `done` (on an engine
    /// thread): `Err` carries the user-facing reason. `seen` is the machine the change was
    /// asked for ([`AppState::seen`] when the dialog opened); if the VM was removed and found
    /// again since, or the platform made another machine under its id, nothing is sent.
    pub fn reconfigure(
        &self,
        vm: ObjectRef,
        seen: Seen,
        edit: HardwareChange,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        let how = How {
            op: Op::Reconfigure,
            seen,
            needs: |s| s.hardware().is_none().then(no_hardware),
            notice: None,
        };
        let send = |s: Session, vm: ObjectRef, _| {
            says(async move {
                let hw = s.hardware().ok_or_else(no_hardware)?;
                hw.apply(&vm, &edit).await
            })
        };
        change(&self.shared, vm, how, |_| {}, send, reread_vm, done);
    }

    /// Puts `iso` in the drive and hands the outcome to `done` (on an engine thread): `Err`
    /// carries the user-facing reason. `seen` as for [`Engine::reconfigure`].
    pub fn insert_media(
        &self,
        vm: ObjectRef,
        seen: Seen,
        drive: String,
        iso: IsoImage,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        change_media(&self.shared, vm, seen, drive, Some(iso), None, done);
    }

    /// Empties the drive and hands the outcome to `done` (on an engine thread); a failure also
    /// shows as a notice. `seen` as for [`Engine::reconfigure`].
    pub fn eject_media(
        &self,
        vm: ObjectRef,
        seen: Seen,
        drive: String,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        let notice = self.shared.named("Eject ISO from", &vm);
        change_media(&self.shared, vm, seen, drive, None, Some(notice), done);
    }

    /// Mounts the guest-tools installer in the VM's first CD/DVD drive (`Guest::install_tools`),
    /// rereads the drives and hands the outcome to `done` (on an engine thread); a failure also
    /// shows as a notice. `seen` as for [`Engine::reconfigure`].
    pub fn install_guest_tools(
        &self,
        vm: ObjectRef,
        seen: Seen,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        // Under the media reservation: it mounts an ISO, so it can't race an insert or eject.
        let how = How {
            op: Op::Media,
            seen,
            needs: |s| s.guest().is_none().then(no_tools_install),
            notice: Some(self.shared.named("Install VMware Tools on", &vm)),
        };
        let send = |s: Session, vm: ObjectRef, _| {
            says(async move {
                let guest = s.guest().ok_or_else(no_tools_install)?;
                guest.install_tools(&vm).await
            })
        };
        change(&self.shared, vm, how, |_| {}, send, reread_media, done);
    }

    /// Restarts the lease clock of the VM's vApp (Cloud Director), keeping the lease lengths,
    /// and hands the outcome to `done` (on an engine thread); a failure also shows as a notice.
    /// `seen` as for [`Engine::reconfigure`].
    pub fn renew_lease(
        &self,
        vm: ObjectRef,
        seen: Seen,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        let how = How {
            op: Op::Renew,
            seen,
            needs: |s| s.leases().is_none().then(no_leases),
            notice: Some(self.shared.named("Renew lease of", &vm)),
        };
        let send = |s: Session, vm: ObjectRef, _| {
            let keep = LeaseRenewal {
                runtime_lease: None,
                storage_lease: None,
            };
            says(async move { s.leases().ok_or_else(no_leases)?.renew(&vm, keep).await })
        };
        change(&self.shared, vm, how, |_| {}, send, reread_vm, done);
    }

    /// Says what the local file at `path` is (reading its headers on a blocking thread) and
    /// calls `done` with it, or with the user-facing reason it can't be used.
    pub fn probe_image(
        &self,
        path: std::path::PathBuf,
        done: impl FnOnce(Result<baud_core::LocalImage, String>) + Send + 'static,
    ) {
        transfers::probe(&self.shared, path, done);
    }

    /// Starts copying a local ISO to one of `conn`'s stores and returns its id in
    /// [`AppState::transfers`], where its progress and outcome appear. A gzipped ISO is
    /// unpacked first.
    pub fn upload_iso(&self, conn: ConnectionId, upload: baud_core::Upload) -> u64 {
        transfers::upload_iso(&self.shared, conn, upload)
    }

    /// Starts creating a VM on `conn` (converting and uploading its image first, where it has
    /// one) and returns its id in [`AppState::transfers`]. The new VM is listed once made.
    pub fn create_vm(&self, conn: ConnectionId, spec: baud_core::NewVm) -> u64 {
        transfers::create_vm(&self.shared, conn, spec, None)
    }

    /// Like [`Engine::create_vm`] for a blank VM, but uploads a local ISO first and boots the
    /// VM from it. The ISO stays in its store if the VM can't be made.
    pub fn upload_and_create_vm(
        &self,
        conn: ConnectionId,
        iso: baud_core::Upload,
        spec: baud_core::NewVm,
    ) -> u64 {
        transfers::create_vm(&self.shared, conn, spec, Some(iso))
    }

    /// Logs every connection out. Call on exit, off the UI thread: it can take a minute.
    ///
    /// Uploads and new VMs are cancelled and get the cleanup grace to remove what they made
    /// before their session logs out, as on a disconnect. Sign-ins on their way get
    /// `LOGIN_GRACE` to finish: refused now, they log out what they authenticated. Then it
    /// waits for every logout on its way (disconnects, replaced or refused sessions), each
    /// bounded by `LOGOUT_TIMEOUT`, and gives the runtime's threads `RUNTIME_GRACE` (a
    /// keychain prompt can't hold the exit up).
    pub fn shutdown(self) {
        let Engine { runtime, shared } = self;
        let detached = shared.core().close();
        for d in detached {
            d.finish(&shared, None);
        }
        let logins = std::mem::take(&mut *lock(&shared.logins));
        let stop: Vec<_> = logins.iter().map(|t| t.abort_handle()).collect();
        // The timer needs the runtime's context, so it's made inside the future.
        let finished = runtime.block_on(async {
            tokio::time::timeout(LOGIN_GRACE, futures::future::join_all(logins)).await
        });
        if finished.is_err() {
            for task in stop {
                task.abort();
            }
        }
        // Every logout is queued by now: sessions are detached, and no sign-in is left to
        // refuse. Drain until none is left, in case one finishing queued another.
        loop {
            let running = std::mem::take(&mut *lock(&shared.logouts));
            if running.is_empty() {
                break;
            }
            runtime.block_on(futures::future::join_all(running));
        }
        runtime.shutdown_timeout(RUNTIME_GRACE);
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

fn dispatch(shared: &Arc<Shared>, command: Command) {
    match command {
        Command::RefreshAll => {
            let conns = shared.core().live_conns();
            for conn in conns {
                inventory::request_refresh(shared, conn, None);
            }
        }
        Command::Refresh(conn) => inventory::request_refresh(shared, conn, None),
        Command::Power(vm, op, seen) => {
            boot::power(shared, vm, op, seen, false, boot::SETTLE, |_| {})
        }
        Command::Load(vm, facet) => load::request(shared, vm, facet),
        Command::WatchUsage(target) => usage::watch(shared, target),
        Command::CancelTransfer(id) => transfers::cancel(shared, id),
        Command::DismissTransfer(id) => transfers::dismiss(shared, id),
        Command::LoadActivity(conn) => activity::read(shared, conn),
        Command::CancelTask(task) => activity::cancel(shared, task),
        Command::ShowAllVms(all) => {
            if inventory::set_scope(shared, all) {
                dispatch(shared, Command::RefreshAll);
            }
        }
        Command::Disconnect(conn) => {
            shared.transition(|core| core.disconnect(conn).finish(shared, None));
        }
        Command::DismissNotice(id) => shared.update(|s| s.notices.retain(|n| n.id != id)),
        Command::Notify(kind, text) => shared.update(|s| s.notify(kind, text)),
        Command::LoadMoreHistory(vm) => read_history(shared, vm, true),
        Command::LoadGroup(group) => groups::request(shared, group),
        Command::ChangeGroup(group, change) => {
            groups::change(shared, group, Seen::default(), change, true, |_| {})
        }
        Command::RenameConnection(conn, name) => shared.update(|s| s.rename(conn, name)),
        Command::ArrangeConnections(order) => shared.update(|s| s.arrange(&order)),
        Command::Shown(shown) => {
            shared.shown.send_replace(shown);
            if shown {
                shared.update_if(activity::all_stale);
            }
        }
    }
}

use inventory::refresh_vm;

/// Calls `done` with `value` on an engine thread, as the work it stands in for would have.
fn later<T: Send + 'static>(shared: &Shared, done: impl FnOnce(T) + Send + 'static, value: T) {
    shared.runtime.spawn(async move { done(value) });
}

fn no_leases() -> Error {
    Error::Unsupported { what: "leases" }
}

pub fn no_hardware() -> Error {
    Error::Unsupported {
        what: "editing hardware",
    }
}

pub fn no_media() -> Error {
    Error::Unsupported {
        what: "CD/DVD media",
    }
}

/// Rereads the drives after a change, while it holds. A platform without drives (vSphere) has
/// nothing to reread.
async fn reread_media(sh: Arc<Shared>, s: Session, vm: ObjectRef, guard: Guard, _: bool) {
    if s.media().is_some() {
        load::reread(&sh, &s, &vm, Facet::Media, guard).await;
    }
}

/// Puts `iso` in the drive, or empties it for `None`, unless the VM is no longer the machine
/// `seen` names.
fn change_media(
    shared: &Arc<Shared>,
    vm: ObjectRef,
    seen: Seen,
    drive: String,
    iso: Option<IsoImage>,
    notice: Option<String>,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    let how = How {
        op: Op::Media,
        seen,
        needs: |s| s.media().is_none().then(no_media),
        notice,
    };
    let send = |s: Session, vm: ObjectRef, _| {
        says(async move {
            let media = s.media().ok_or_else(no_media)?;
            match &iso {
                Some(iso) => media.insert(&vm, &drive, iso).await,
                None => media.eject(&vm, &drive).await,
            }
        })
    };
    change(shared, vm, how, |_| {}, send, reread_media, done);
}

fn no_tools_install() -> Error {
    Error::Unsupported {
        what: "installing guest tools",
    }
}

#[cfg(test)]
mod tests;
