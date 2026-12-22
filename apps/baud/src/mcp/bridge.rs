//! What the tools stand on: the engine's snapshots, a hop to the UI thread, waits, and the
//! names agents use for connections and machines.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use baud_core::tuning::{CALL_WAIT, CALLS_AT_ONCE};
use baud_core::{ConnectionId, ObjectKind, ObjectRef, VmGroup};
use baud_engine::{AppState, VmRow};
use rmcp::model::{ProgressNotificationParam, ProgressToken};
use rmcp::{Peer, RoleServer};
use rune::{AppHandle, Tx};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::ToolError;
use super::asks::{Ask, Asks, Outcome};
use super::calls::{self, Calls};
use crate::State;

/// How often a wait reports progress: more often in tests.
const PROGRESS_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    baud_core::tuning::PROGRESS_EVERY
};

/// Connection ids are shortened to this many hex digits, or more where two would clash.
const SHORT_ID: usize = 8;

/// What every call of one server shares.
pub struct Shared {
    /// The newest snapshot, from the one listener `on_ready` registered.
    feed: watch::Receiver<Arc<AppState>>,
    /// The app, for hops to the UI thread.
    app: AppHandle<State>,
    calls: Arc<Semaphore>,
    /// The server's stop: it cancels every call.
    stop: CancellationToken,
    /// The asks waiting for the owner, and the call log: the app's, which outlive the server.
    pub asks: Arc<Asks>,
    pub log: Arc<Calls>,
}

impl Shared {
    pub fn new(
        feed: watch::Receiver<Arc<AppState>>,
        app: AppHandle<State>,
        stop: CancellationToken,
    ) -> Self {
        let calls = Arc::new(Semaphore::new(CALLS_AT_ONCE));
        Self {
            feed,
            app,
            calls,
            stop,
            asks: Arc::new(Asks::new(CALL_WAIT, || {})),
            log: Arc::new(Calls::new(|| {})),
        }
    }
}

/// One call's view of the app: the snapshots, the UI thread, its cancellation and its progress.
pub struct Bridge {
    shared: Arc<Shared>,
    /// The call's cancellation: the client canceled it or went away.
    ct: CancellationToken,
    /// Where progress goes, when the request asked for it with a token.
    progress: Option<(Peer<RoleServer>, ProgressToken)>,
    /// The call's place among the running ones, given back while it waits.
    permit: Mutex<Option<OwnedSemaphorePermit>>,
    /// The last progress sent: each must be more than the one before.
    sent: Mutex<f64>,
    /// Its entry in the call log; `None` in tests that make a bridge alone.
    pub call: Option<calls::Handle>,
}

impl Bridge {
    /// The bridge for a call, once there's room for it to run.
    pub async fn new(
        shared: Arc<Shared>,
        ct: CancellationToken,
        progress: Option<(Peer<RoleServer>, ProgressToken)>,
    ) -> Result<Self, ToolError> {
        let mut bridge = Self {
            shared,
            ct,
            progress,
            permit: Mutex::new(None),
            sent: Mutex::new(f64::MIN),
            call: None,
        };
        let room = bridge.shared.calls.clone().acquire_owned();
        let permit = tokio::select! {
            permit = room => permit.ok(),
            () = bridge.canceled() => return Err(canceled()),
        };
        *bridge.permit.get_mut().unwrap_or_else(|e| e.into_inner()) = permit;
        Ok(bridge)
    }

    /// The calling agent's name, as it gave it.
    pub fn agent(&self) -> Arc<str> {
        self.call
            .as_ref()
            .map_or_else(|| "".into(), |c| c.client.clone())
    }

    /// The newest snapshot.
    pub fn app(&self) -> Arc<AppState> {
        self.shared.feed.borrow().clone()
    }

    /// Returns a function that checks whether the call was canceled or the server stopped.
    pub(super) fn cancellation(&self) -> impl Fn() -> bool + Send + 'static + use<> {
        let (call, server) = (self.ct.clone(), self.shared.stop.clone());
        move || call.is_cancelled() || server.is_cancelled()
    }

    /// Ends when the call is canceled or the server stops.
    pub async fn canceled(&self) {
        tokio::select! {
            () = self.ct.cancelled() => {}
            () = self.shared.stop.cancelled() => {}
        }
    }

    /// Runs `f` on the UI thread, where the window's clicks run, and returns its answer. A hop
    /// still queued when the call is canceled doesn't run.
    pub async fn on_ui<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut State, &mut Tx) -> R + Send + 'static,
    ) -> Result<R, ToolError> {
        let (tx, rx) = oneshot::channel();
        let (ct, stop) = (self.ct.clone(), self.shared.stop.clone());
        self.shared.app.update(move |s, t| {
            if !ct.is_cancelled() && !stop.is_cancelled() {
                _ = tx.send(f(s, t));
            }
        });
        tokio::select! {
            answer = rx => answer.map_err(|_| canceled()),
            () = self.canceled() => Err(canceled()),
        }
    }

    /// Waits up to `timeout` for a snapshot where `done` holds, and says whether one came.
    /// Reports progress with `say`'s words about the newest snapshot. Other calls may run
    /// meanwhile: a wait takes nothing.
    pub async fn wait(
        &self,
        timeout: Duration,
        done: impl Fn(&AppState) -> bool,
        say: impl Fn(&AppState) -> String,
    ) -> Result<bool, ToolError> {
        let mut feed = self.shared.feed.clone();
        let seen = feed.wait_for(|app| done(app));
        match self.wait_on(seen, timeout, || say(&self.app())).await? {
            Some(Ok(_)) => Ok(true),
            // The app is closing.
            Some(Err(_)) => Err(canceled()),
            None => Ok(false),
        }
    }

    /// Waits up to `timeout` for `what` to end, and returns its output, or `None` if it didn't
    /// end in time. Reports progress in `say`'s words. Other calls may run meanwhile: a wait
    /// takes nothing.
    pub async fn wait_on<T>(
        &self,
        what: impl Future<Output = T>,
        timeout: Duration,
        say: impl Fn() -> String,
    ) -> Result<Option<T>, ToolError> {
        self.leave_room();
        let start = Instant::now();
        let deadline = start + timeout;
        tokio::pin!(what);
        loop {
            let tick = (Instant::now() + PROGRESS_EVERY).min(deadline);
            tokio::select! {
                biased;
                out = &mut what => return Ok(Some(out)),
                () = self.canceled() => return Err(canceled()),
                () = tokio::time::sleep_until(tick) => {}
            }
            if tick >= deadline {
                return Ok(None);
            }
            self.report(start.elapsed(), timeout, say()).await;
        }
    }

    /// Gives the call's place among the running ones back, for a wait that may be long: it
    /// isn't taken again.
    pub fn leave_room(&self) {
        drop(self.permit.lock().unwrap_or_else(|e| e.into_inner()).take());
    }

    /// Waits for the owner's answer to `ask` ([`Asks::wait`]), with progress, giving the
    /// call's place back meanwhile. Canceling the call withdraws the ask, unless another call
    /// waits on it too.
    pub async fn wait_for_owner(&self, ask: Ask) -> Result<Outcome, ToolError> {
        self.leave_room();
        let (start, asks) = (Instant::now(), self.shared.asks.clone());
        let answer = asks.wait(ask);
        tokio::pin!(answer);
        loop {
            tokio::select! {
                outcome = &mut answer => return Ok(outcome),
                () = tokio::time::sleep(PROGRESS_EVERY) => {
                    let say = "Waiting for the owner in baud".to_owned();
                    self.report(start.elapsed(), asks.wait_time(), say).await;
                }
                () = self.canceled() => return Err(canceled()),
            }
        }
    }

    /// The questions for the owner.
    pub fn asks(&self) -> &Asks {
        &self.shared.asks
    }

    /// Has the window draw again, for what it shows that no snapshot changes.
    pub fn redraw(&self) {
        self.shared.app.update(|_, _| {});
    }

    /// Sends progress for a wait: `done` of `total`, never past it.
    async fn report(&self, done: Duration, total: Duration, message: String) {
        let done = done.min(total).as_secs_f64();
        self.progress(done, total.as_secs_f64(), message).await;
    }

    /// Sends progress, if the request asked for it: `done` of `total`. A `done` no more than
    /// the last one sent isn't sent, as a call's progress only grows: one that waited for the
    /// owner before typing reports typing once it passes the wait.
    pub async fn progress(&self, done: f64, total: f64, message: String) {
        let Some((peer, token)) = &self.progress else {
            return;
        };
        {
            let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
            if done <= *sent {
                return;
            }
            *sent = done;
        }
        let p = ProgressNotificationParam::new(token.clone(), done);
        let p = p.with_total(total).with_message(message);
        // A client that went away is the cancellation's business.
        _ = peer.notify_progress(p).await;
    }
}

/// What a canceled call answers, if its client still listens.
pub fn canceled() -> ToolError {
    ToolError("The call was canceled, or baud's agent server stopped.".into())
}

/// Each connection's id for agents: the shortest prefix of its id, 8 hex digits or more, that
/// no other connection's id starts with.
pub fn short_ids(app: &AppState) -> HashMap<ConnectionId, String> {
    let hex = |c: ConnectionId| c.0.simple().to_string();
    let all: Vec<String> = app.connections.iter().map(|c| hex(c.id)).collect();
    let shared = |a: &str, b: &str| a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    let short = |id: &str| {
        let others = all.iter().filter(|o| o.as_str() != id);
        let needed = others.map(|o| shared(id, o) + 1).max().unwrap_or(0);
        id[..needed.clamp(SHORT_ID, id.len())].to_owned()
    };
    let ids = app.connections.iter().map(|c| c.id);
    ids.zip(all.iter()).map(|(c, h)| (c, short(h))).collect()
}

/// A machine's id for agents: `<connection>/<native id>`.
pub fn machine_id(ids: &HashMap<ConnectionId, String>, vm: &ObjectRef) -> String {
    let conn = ids.get(&vm.conn).map_or("?", String::as_str);
    format!("{conn}/{}", vm.id)
}

/// The connection `name` names: a prefix of its id, 8 hex digits or more, or its display name.
pub fn connection(app: &AppState, name: &str) -> Result<ConnectionId, ToolError> {
    let hex = name.len() >= SHORT_ID && name.bytes().all(|b| b.is_ascii_hexdigit());
    let by_id = |c: &&baud_engine::ConnectionView| {
        hex && c
            .id
            .0
            .simple()
            .to_string()
            .starts_with(&name.to_ascii_lowercase())
    };
    let mut found: Vec<_> = app.connections.iter().filter(by_id).collect();
    if found.is_empty() {
        let named = app
            .connections
            .iter()
            .filter(|c| c.name.eq_ignore_ascii_case(name));
        found = named.collect();
    }
    let ids = short_ids(app);
    match found.as_slice() {
        [one] => Ok(one.id),
        [] => Err(ToolError(format!(
            "No connection is called \"{name}\" or has an id starting with it; call \
             connection_list for their ids."
        ))),
        many => {
            let list = many.iter().map(|c| format!("{} ({})", ids[&c.id], c.name));
            let list = list.collect::<Vec<_>>().join(", ");
            Err(ToolError(format!(
                "Several connections match \"{name}\": {list}; pass one of these ids."
            )))
        }
    }
}

/// The listed machine `name` names: `<connection>/<native id>`, or its exact name when no
/// other listed machine has it.
pub fn machine<'a>(app: &'a AppState, name: &str) -> Result<&'a VmRow, ToolError> {
    if let Some(vm) = by_id(app, name)? {
        return app.row(&vm).ok_or_else(|| unknown(name));
    }
    let named: Vec<&VmRow> = app.vms().iter().filter(|r| r.vm.name == name).collect();
    match named.as_slice() {
        [one] => Ok(one),
        [] => Err(unknown(name)),
        many => {
            let ids = short_ids(app);
            let list = many.iter().map(|r| {
                let conn = app.connection(r.vm.r#ref.conn).map_or("", |c| &c.name);
                format!("{} ({conn})", machine_id(&ids, &r.vm.r#ref))
            });
            let list = list.collect::<Vec<_>>().join(", ");
            Err(ToolError(format!(
                "Several machines are named \"{name}\": {list}; pass one of these ids."
            )))
        }
    }
}

/// The machine `name` names, listed or not: by its id, or else by its exact name as
/// [`machine`] finds it.
pub fn machine_ref(app: &AppState, name: &str) -> Result<ObjectRef, ToolError> {
    match by_id(app, name)? {
        Some(vm) => Ok(vm),
        None => machine(app, name).map(|r| r.vm.r#ref.clone()),
    }
}

/// The group (vApp or pool) of a listed machine that `name` names: `<connection>/<native id>`,
/// or its exact name when no other listed machine's group has it.
pub fn group(app: &AppState, name: &str) -> Result<VmGroup, ToolError> {
    // Ids match whatever their kind: an `ObjectRef` is its connection and id.
    let id = by_id(app, name)?;
    let named = |g: &&VmGroup| id.as_ref().map_or(g.name == name, |id| g.r#ref == *id);
    let mut found: Vec<&VmGroup> = Vec::new();
    for g in app
        .vms()
        .iter()
        .filter_map(|r| r.vm.group.as_ref())
        .filter(named)
    {
        if !found.iter().any(|f| f.r#ref == g.r#ref) {
            found.push(g);
        }
    }
    match found.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(ToolError(format!(
            "No listed machine's group is called \"{name}\" or has that id; vm_list shows \
             each machine's group."
        ))),
        many => {
            let ids = short_ids(app);
            let list = many.iter().map(|g| machine_id(&ids, &g.r#ref));
            let list = list.collect::<Vec<_>>().join(", ");
            Err(ToolError(format!(
                "Several groups are named \"{name}\": {list}; pass one of these ids."
            )))
        }
    }
}

/// The machine of an id `<connection>/<native id>`; `None` when `name` isn't one.
fn by_id(app: &AppState, name: &str) -> Result<Option<ObjectRef>, ToolError> {
    let Some((conn, id)) = name.split_once('/') else {
        return Ok(None);
    };
    let hex = conn.len() >= SHORT_ID && conn.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex || id.is_empty() {
        return Ok(None);
    }
    let conn = connection(app, conn)?;
    Ok(Some(ObjectRef::new(conn, ObjectKind::Vm, id)))
}

fn unknown(name: &str) -> ToolError {
    ToolError(format!(
        "No listed machine is called \"{name}\" or has that id; call vm_list for their ids."
    ))
}
