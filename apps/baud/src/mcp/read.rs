//! The read tools beyond the lists: `connection_refresh`, `vm_get` and `group_get` (in
//! [`details`]), `iso_list`, `activity_list` and `vm_create_options`. Each reads what the window
//! reads for the same view, so agents see what the owner sees: the engine's facets and lists, or
//! a dialog's read of the platform (`Engine::ask`). None of them asks the owner anything; nor
//! does `activity_cancel`, which stops only what baud itself started.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use baud_core::tuning::{
    ACTIVITY_CANCEL_WAIT, ACTIVITY_PAGE, CALL_WAIT, LIST_PAGE, LIST_PAGE_MOST, OS_TYPES,
};
use baud_core::{
    ConnectionId, IsoImage, ObjectKind, ObjectRef, Provider, Result as PlatformResult, TaskInfo,
    TaskState,
};
use baud_engine::{
    AppState, Command, ConnStatus, ConnectionView, Made, Transfer, TransferKind, TransferState,
    no_media, no_provisioning,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use super::bridge::{self, Bridge};
use super::machines::{self, Detail, cut};
use super::permit::Need;
use super::policy::Key;
use super::{Handler, ToolError, details, input, json as reply};
use crate::activity::Entry;

#[tool_router(router = read_tools, vis = "pub(super)")]
impl Handler {
    /// Lists machines again.
    #[tool(
        description = "Lists the machines of signed-in connections again (or of one), waits up to 45 s, and returns those connections as connection_list does. Use it when a machine made or changed outside baud isn't listed as it is. It never signs in: a connection that is signed out or failed needs a person in baud.",
        input_schema = input::<RefreshParams>(),
        annotations(idempotent_hint = true, destructive_hint = false, open_world_hint = false)
    )]
    async fn connection_refresh(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<RefreshParams>,
    ) -> Result<String, ToolError> {
        connection_refresh(&self.read(&cx).await?, p)
            .await
            .map(reply)
    }

    /// One machine and the parts of it asked for.
    #[tool(
        description = "Shows one machine: its vm_list summary plus the parts named in `include`: actions (each allowed, denied with why, or unknown; its class; and whether the owner's settings let an agent run it, ask first, or block it), about (notes, facts, creation), hardware (with limits), boot, media (CD/DVD drives), network (adapters), snapshots, history (recent tasks), guest (tools, hostname, OS), leases and usage. Parts are read and waited for, up to 15 s; one that couldn't be read is under `errors`.",
        input_schema = input::<details::VmGetParams>(),
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn vm_get(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<details::VmGetParams>,
    ) -> Result<String, ToolError> {
        details::vm_get(&self.read(&cx).await?, p).await.map(reply)
    }

    /// One group of machines.
    #[tool(
        description = "Shows a group of machines (a vApp, or a Proxmox pool): its listed machines and their power, how many aren't listed (someone else's), its leases, owner, description and snapshot, and its actions as vm_get gives them. group_change changes it.",
        input_schema = input::<details::GroupGetParams>(),
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn group_get(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<details::GroupGetParams>,
    ) -> Result<String, ToolError> {
        details::group_get(&self.read(&cx).await?, p)
            .await
            .map(reply)
    }

    /// ISO images.
    #[tool(
        description = "Lists ISO images by name: those a machine's CD/DVD drive can take (`vm`, for vm_media), or those a connection's stores hold (`connection`, for vm_create). Each has its id, name, store and size; narrow a long list with `query`.",
        input_schema = input::<IsoListParams>(),
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn iso_list(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<IsoListParams>,
    ) -> Result<String, ToolError> {
        iso_list(&self.read(&cx).await?, p).await.map(reply)
    }

    /// What's going on.
    #[tool(
        description = "Lists what's going on, newest first, as baud's Activity list shows it: this app's uploads and new machines, and your tasks on each server from the last day. Each has an id, what it is, its state, start, progress and any error.",
        input_schema = input::<ActivityParams>(),
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn activity_list(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ActivityParams>,
    ) -> Result<String, ToolError> {
        activity_list(&self.read(&cx).await?, p).await.map(reply)
    }

    /// Cancels this app's upload or new machine.
    #[tool(
        description = "Cancels one of baud's own uploads or new machines by its id from activity_list (\"transfer/3\"), waits for it to stop, and removes what it made on the server. One you didn't start needs the owner's permission. Agents can't cancel a server's own tasks.",
        input_schema = input::<CancelParams>(),
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn activity_cancel(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CancelParams>,
    ) -> Result<String, ToolError> {
        activity_cancel(&self.bridge(&cx).await?, p)
            .await
            .map(reply)
    }

    /// Where a new machine can go.
    #[tool(
        description = "Lists deployment targets (VDC, node, cluster, or resource pool) with their storage, networks, stores, groups, guest OS types (filterable via os_query), CPU/memory limits, nested virtualization support, and name rules. Providing appliance_path inspects an OVA's sizes and properties after user approval. Use the returned IDs with vm_create and iso_upload.",
        input_schema = input::<CreateOptionsParams>(),
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn vm_create_options(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CreateOptionsParams>,
    ) -> Result<String, ToolError> {
        // Reading a local file requires user approval; other options queries run immediately.
        let b = self.bridge(&cx).await?;
        if p.appliance_path.is_none() {
            b.read();
        }
        vm_create_options(&b, p).await.map(reply)
    }
}

impl Bridge {
    /// Asks `conn`'s provider what `call` asks, as a dialog reads what it shows
    /// (`Engine::ask`), and waits up to `wait` for the answer. Its failure, in the platform's
    /// words, and an answer that doesn't come in time are an `Err` to wrap.
    pub(super) async fn fetch<T, F>(
        &self,
        conn: ConnectionId,
        wait: Duration,
        call: impl FnOnce(Arc<dyn Provider>) -> F + Send + 'static,
    ) -> Result<T, ToolError>
    where
        T: Send + 'static,
        F: Future<Output = PlatformResult<T>> + Send + 'static,
    {
        let app = self.app();
        if app.platform(conn).is_none() {
            let name = app.connection(conn).map_or("Its connection", |c| &c.name);
            return Err(ToolError(signed_out(name)));
        }
        let (tx, rx) = oneshot::channel();
        self.on_ui(move |s, _| {
            if let Some(engine) = &s.engine {
                engine.ask(conn, call, move |answer| _ = tx.send(answer));
            }
        })
        .await?;
        let answer = tokio::select! {
            answer = tokio::time::timeout(wait, rx) => answer,
            () = self.canceled() => return Err(bridge::canceled()),
        };
        match answer {
            Ok(Ok(answer)) => answer.map_err(ToolError),
            // No engine: baud is closing.
            Ok(Err(_)) => Err(bridge::canceled()),
            Err(_) => Err(ToolError(format!(
                "no answer within {} s; call again",
                wait.as_secs()
            ))),
        }
    }
}

/// The engine's revision now: once the feed's snapshot is this new, it shows what was just
/// dispatched, such as a read's loading flag.
pub(super) fn revision(s: &crate::State) -> u64 {
    s.engine.as_ref().map_or(0, |e| e.snapshot().revision)
}

/// Why a connection that isn't signed in can't be read.
fn signed_out(name: &str) -> String {
    format!("{name} isn't signed in, and only a person can sign it in again, in baud")
}

/// "Couldn't {what}: {why}.", for a read of the platform that failed.
pub(super) fn failed(what: &str, why: ToolError) -> ToolError {
    ToolError(format!("Couldn't {what}: {}.", why.0))
}

/// `connection_refresh`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RefreshParams {
    /// Only this connection; every signed-in one unless given.
    pub connection: Option<String>,
}

pub async fn connection_refresh(b: &Bridge, p: RefreshParams) -> Result<Value, ToolError> {
    let app = b.app();
    let only = p.connection.as_deref().map(|c| bridge::connection(&app, c));
    let only = only.transpose()?;
    let asked = app
        .connections
        .iter()
        .filter(|c| only.is_none_or(|o| o == c.id));
    // Signed in means the engine has the session, so listing again needs no sign-in.
    let (live, out): (Vec<&ConnectionView>, Vec<_>) =
        asked.partition(|c| app.platform(c.id).is_some());
    let why = |c: &&ConnectionView| match c.status.failure() {
        Some(why) => format!("{} ({why})", c.name),
        None => c.name.clone(),
    };
    if let (Some(_), [], [one]) = (only, live.as_slice(), out.as_slice()) {
        let why = signed_out(&why(one));
        return Err(ToolError(format!(
            "{why}: connection_refresh never signs in."
        )));
    }
    let conns: Vec<ConnectionId> = live.iter().map(|c| c.id).collect();
    let listing = conns.clone();
    let asked_at = b
        .on_ui(move |s, _| {
            for conn in listing {
                s.dispatch(Command::Refresh(conn));
            }
            revision(s)
        })
        .await?;
    let listed = |app: &AppState| {
        let done = |c: &ConnectionId| {
            app.connection(*c)
                .is_none_or(|c| c.status != ConnStatus::Loading)
        };
        app.revision >= asked_at && conns.iter().all(done)
    };
    let say = |_: &AppState| "Listing the machines again".to_owned();
    let done = b.wait(CALL_WAIT, listed, say).await?;
    let ids = bridge::short_ids(&b.app());
    let shown: Vec<&String> = live
        .iter()
        .chain(&out)
        .filter_map(|c| ids.get(&c.id))
        .collect();
    let mut now = machines::connection_list(b).await?.connections;
    now.retain(|c| shown.contains(&&c.id));
    let mut note = match done {
        true => "Listed again.".to_owned(),
        false => format!(
            "Still listing after {} s: connection_list shows when it's done.",
            CALL_WAIT.as_secs()
        ),
    };
    if !out.is_empty() {
        let names = out.iter().map(why).collect::<Vec<_>>().join(", ");
        note = format!(
            "{note} Not signed in, so not listed again: {names}. Only a person can sign them in \
             again, in baud."
        );
    }
    Ok(json!({"connections": now, "note": note}))
}

/// `iso_list`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IsoListParams {
    /// The ISOs this machine's CD/DVD drive can take.
    pub vm: Option<String>,
    /// Without vm: the ISOs this connection's stores hold, for a new machine.
    pub connection: Option<String>,
    /// Only ISOs whose name or store contains this, ignoring case.
    pub query: Option<String>,
    /// ISOs per answer: 50 unless given, 200 at most.
    #[schemars(range(min = 1, max = LIST_PAGE_MOST))]
    pub limit: Option<u32>,
}

pub async fn iso_list(b: &Bridge, p: IsoListParams) -> Result<Value, ToolError> {
    let app = b.app();
    // Each ISO with the places a new machine can use it at, and how many places there are.
    let (mut isos, places): (Vec<(IsoImage, Vec<String>)>, usize) = match (&p.vm, &p.connection) {
        (Some(vm), _) => {
            let vm = bridge::machine(&app, vm)?.vm.r#ref.clone();
            let conn = vm.conn;
            // The Insert ISO dialog's read.
            let read = |pr: Arc<dyn Provider>| async move {
                pr.media().ok_or_else(no_media)?.isos(&vm).await
            };
            let isos = b.fetch(conn, CALL_WAIT, read).await;
            let isos = isos.map_err(|e| failed("list the ISOs", e))?;
            (isos.into_iter().map(|i| (i, Vec::new())).collect(), 1)
        }
        (None, Some(conn)) => {
            let conn = bridge::connection(&app, conn)?;
            // The New VM dialog's reads: its places, then each one's ISOs.
            let read = |pr: Arc<dyn Provider>| async move {
                let pr = pr.provisioning().ok_or_else(no_provisioning)?;
                let places = pr.options().await?.places;
                let mut all: Vec<(IsoImage, Vec<String>)> = Vec::new();
                for place in &places {
                    for iso in pr.isos_at(&place.r#ref).await? {
                        match all.iter_mut().find(|(i, _)| i.r#ref == iso.r#ref) {
                            Some((_, at)) => at.push(place.name.clone()),
                            None => all.push((iso, vec![place.name.clone()])),
                        }
                    }
                }
                Ok((all, places.len()))
            };
            let read = b.fetch(conn, CALL_WAIT, read).await;
            read.map_err(|e| failed("list the ISOs", e))?
        }
        (None, None) => {
            return Err(ToolError(
                "Pass vm for the ISOs a machine's drive can take, or connection for the ISOs \
                 its stores hold."
                    .into(),
            ));
        }
    };
    if let Some(q) = p.query.as_deref().map(str::to_lowercase) {
        let has = |s: &str| s.to_lowercase().contains(&q);
        isos.retain(|(i, _)| has(&i.name) || i.catalog.as_deref().is_some_and(has));
    }
    isos.sort_by_cached_key(|(i, _)| i.name.to_lowercase());
    let total = isos.len();
    let limit = p.limit.unwrap_or(LIST_PAGE).clamp(1, LIST_PAGE_MOST) as usize;
    let iso = |(i, at): &(IsoImage, Vec<String>)| {
        json!({
            "id": i.r#ref.id.as_str(),
            "name": cut(&i.name),
            "store": i.catalog.as_deref().map(cut),
            "size_bytes": i.size_bytes,
            "places": (places > 1).then_some(at),
        })
    };
    let mut out = json!({"isos": isos.iter().take(limit).map(iso).collect::<Vec<_>>()});
    page(&mut out, total, limit, "Narrow the list with query.");
    Ok(tidy(out))
}

/// Adds `total` to a list's answer, and when only `shown` fit, how many are left and `hint`.
fn page(out: &mut Value, total: usize, shown: usize, hint: &str) {
    out["total"] = total.into();
    if total > shown {
        out["left"] = (total - shown).into();
        out["hint"] = hint.into();
    }
}

/// `v` without its null fields, at every depth: an answer leaves out what isn't known.
pub(super) fn tidy(v: Value) -> Value {
    match v {
        Value::Object(o) => {
            let kept = o.into_iter().filter(|(_, v)| !v.is_null());
            Value::Object(kept.map(|(k, v)| (k, tidy(v))).collect())
        }
        Value::Array(a) => Value::Array(a.into_iter().map(tidy).collect()),
        v => v,
    }
}

/// Puts the time `at` into `o` as tools give times: RFC 3339 UTC under `key`, and "5 min ago" or
/// "in 3 days" under `{key}_rel`.
pub(super) fn stamp(o: &mut Value, key: &str, at: Option<SystemTime>) {
    if let Some(at) = at {
        o[key] = baud_core::rfc3339_utc(at).into();
        o[format!("{key}_rel")] = crate::format::relative(at, SystemTime::now()).into();
    }
}

/// A label as a value: "Not running" is "not_running".
pub(super) fn snake(label: &str) -> String {
    label.to_lowercase().replace([' ', '-'], "_")
}

/// A server task, as `activity_list` and a machine's history show it.
pub(super) fn task(t: &TaskInfo, full: bool) -> Value {
    let mut out = json!({
        "what": cut(&t.named()),
        "state": snake(t.state.label()),
        "progress_percent": t.progress.filter(|_| t.state == TaskState::Running),
        "error": t.error.as_ref().map(|e| cut(&e.message)),
    });
    stamp(&mut out, "started", t.started_at);
    if full {
        stamp(&mut out, "finished", t.finished_at);
        out["user"] = t.user.as_deref().map(cut).into();
        out["cancellable"] = t.cancellable.into();
    }
    out
}

/// `activity_list`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActivityParams {
    /// Only this connection's.
    pub connection: Option<String>,
    /// Only this entry: an id an earlier answer gave.
    pub id: Option<String>,
    /// Only what's still running.
    pub running_only: Option<bool>,
    /// Entries per answer: 20 unless given, 200 at most.
    #[schemars(range(min = 1, max = LIST_PAGE_MOST))]
    pub limit: Option<u32>,
    /// "concise" unless given; "full" adds the connection, who started a task, when it ended,
    /// and an upload's or new machine's step.
    pub detail: Option<Detail>,
}

pub async fn activity_list(b: &Bridge, p: ActivityParams) -> Result<Value, ToolError> {
    let app = b.app();
    let only = p.connection.as_deref().map(|c| bridge::connection(&app, c));
    let only = only.transpose()?;
    // Each signed-in connection's tasks, read when the Activity list would read them
    // (`activity::due`). A read already on its way is waited for, as the engine doesn't start a
    // second.
    let now = std::time::Instant::now();
    let stale: Vec<ConnectionId> = (app.platforms.keys().copied())
        .filter(|c| only.is_none_or(|o| o == *c))
        .filter(|&c| crate::activity::due(&app, c, now).is_some_and(|at| at <= now))
        .collect();
    if !stale.is_empty() {
        let reading = stale.clone();
        let asked_at = b
            .on_ui(move |s, _| {
                for conn in reading {
                    s.dispatch(Command::LoadActivity(conn));
                }
                revision(s)
            })
            .await?;
        let read = |app: &AppState| {
            let done = |c: &ConnectionId| app.activity.get(c).is_none_or(|a| !a.loading);
            app.revision >= asked_at && stale.iter().all(done)
        };
        let say = |_: &AppState| "Reading the servers' tasks".to_owned();
        b.wait(details::PART_WAIT, read, say).await?;
    }
    let app = b.app();
    let ids = bridge::short_ids(&app);
    let full = p.detail == Some(Detail::Full);
    let entry = |e: &Entry| {
        let (conn, mut out) = match e {
            Entry::Transfer(t) => (t.conn, transfer(&app, &ids, t, full)),
            Entry::Task(t) => {
                let mut out = task(t, full);
                let id = format!(
                    "{}/{}",
                    ids.get(&t.r#ref.conn).map_or("?", |s| s),
                    t.r#ref.id
                );
                out["id"] = id.into();
                out["kind"] = "task".into();
                (t.r#ref.conn, out)
            }
        };
        if full {
            out["connection"] = app.connection(conn).map(|c| cut(&c.name)).into();
        }
        (conn, out)
    };
    let running = |e: &Entry| match e {
        Entry::Transfer(t) => t.is_running(),
        Entry::Task(t) => !t.state.is_terminal(),
    };
    let listed: Vec<Value> = crate::activity::entries(&app)
        .iter()
        .filter(|e| !p.running_only.unwrap_or(false) || running(e))
        .map(entry)
        .filter(|(conn, out)| {
            only.is_none_or(|o| o == *conn) && p.id.as_ref().is_none_or(|id| out["id"] == **id)
        })
        .map(|(_, out)| out)
        .collect();
    let total = listed.len();
    let limit = p.limit.unwrap_or(ACTIVITY_PAGE).clamp(1, LIST_PAGE_MOST) as usize;
    let shown: Vec<Value> = listed.into_iter().take(limit).collect();
    let mut out = json!({"activity": shown});
    page(
        &mut out,
        total,
        limit,
        "Narrow it with connection or running_only.",
    );
    // What the list shows when a connection's tasks couldn't be read.
    let unread = app
        .activity
        .iter()
        .filter(|(c, _)| only.is_none_or(|o| o == **c));
    let unread: Map<String, Value> = unread
        .filter_map(|(c, a)| {
            Some((
                app.connection(*c)?.name.clone(),
                cut(a.error.as_deref()?).into(),
            ))
        })
        .collect();
    if !unread.is_empty() {
        out["errors"] = unread.into();
    }
    Ok(tidy(out))
}

/// `activity_cancel`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelParams {
    /// The upload's or new machine's id from `activity_list`: `"transfer/<n>"`.
    pub id: String,
}

/// Stops one of this app's uploads or new machines as the Activity list's ✕ does
/// (`CancelTransfer`, which cleans up on the server), then waits for it to stop. One this agent
/// didn't start needs the owner's leave (`Key::CancelTransfer`). A server's
/// task is never canceled: that's a person's to do.
pub async fn activity_cancel(b: &Bridge, p: CancelParams) -> Result<Value, ToolError> {
    let ours = p.id.strip_prefix("transfer/").and_then(|n| n.parse().ok());
    let Some(id) = ours else {
        return Err(ToolError(format!(
            "\"{}\" isn't one of baud's uploads or new machines (\"transfer/<n>\"): agents can \
             cancel only those, and a server's own task only a person can, in baud.",
            cut(&p.id)
        )));
    };
    let app = b.app();
    let (conn, name, kind) = match app.transfer(id) {
        None => {
            return Err(ToolError(format!(
                "There's no {}; activity_list lists what's going on.",
                p.id
            )));
        }
        Some(t) if !t.is_running() => {
            return Err(ToolError(format!("Nothing to cancel: {} has ended.", p.id)));
        }
        Some(t) => (t.conn, t.name.clone(), t.kind),
    };
    let session = b.session;
    let own = b.on_ui(move |s, _| s.mcp.started.get(&id) == Some(&session));
    if own.await? {
        b.read();
    } else {
        let what = match kind {
            TransferKind::UploadIso => "the upload of",
            TransferKind::CreateVm => "making",
        };
        let at = ObjectRef::new(conn, ObjectKind::Node, p.id.as_str());
        b.permit(Need {
            also: Some(format!(
                "Stops {what} “{}” and removes what it made so far. This session didn't start it.",
                super::asks::plain(&name)
            )),
            ..Need::vm(Key::CancelTransfer, at)
        })
        .await?;
    }
    b.on_ui(move |s, _| s.dispatch(Command::CancelTransfer(id)))
        .await?;
    let stopped = |app: &AppState| app.transfer(id).is_none_or(|t| !t.is_running());
    let say = |_: &AppState| "Waiting for it to stop and clean up".to_owned();
    let stopped = b.wait(ACTIVITY_CANCEL_WAIT, stopped, say).await?;
    let app = b.app();
    let ids = bridge::short_ids(&app);
    let mut out =
        (app.transfer(id)).map_or(json!({"id": p.id}), |t| transfer(&app, &ids, t, false));
    if !stopped {
        out["hint"] = format!("Call activity_list with id \"{}\" to see it stop.", p.id).into();
    }
    Ok(tidy(out))
}

/// An upload or new machine of this app. Its id is `transfer/<n>`.
pub(super) fn transfer(
    app: &AppState,
    ids: &std::collections::HashMap<ConnectionId, String>,
    t: &Transfer,
    full: bool,
) -> Value {
    let (state, error) = match &t.state {
        TransferState::Running => ("running", None),
        TransferState::Canceling => ("canceling", None),
        TransferState::Done(_) => ("done", None),
        TransferState::Failed(why) => ("failed", Some(cut(why))),
        TransferState::Canceled => ("canceled", None),
    };
    let mut out = json!({
        "id": format!("transfer/{}", t.id),
        "kind": match t.kind {
            TransferKind::UploadIso => "upload",
            TransferKind::CreateVm => "new_vm",
        },
        "what": cut(&t.name),
        "state": state,
        "progress_percent": t.fraction().filter(|_| t.is_running()).map(|f| (f * 100.0).round() as u8),
        "error": error,
    });
    stamp(
        &mut out,
        "started",
        Some(SystemTime::now() - t.started.elapsed()),
    );
    match &t.state {
        TransferState::Done(Made::Vm(vm)) => {
            out["vm"] = bridge::machine_id(ids, vm).into();
            out["vm_listed"] = app.row(vm).is_some().into();
        }
        TransferState::Done(Made::Iso(iso)) => out["iso"] = iso.r#ref.id.as_str().into(),
        _ => {}
    }
    if full && t.is_running() {
        out["step"] = t.step.map(|s| snake(s.phase.label())).into();
        out["eta_s"] = t.eta().map(|d| d.as_secs()).into();
    }
    out
}

/// `vm_create_options`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateOptionsParams {
    /// Connection id or name.
    pub connection: String,
    /// Only this place: its id or name.
    pub place: Option<String>,
    /// Only guest OS types whose name or id contains this, ignoring case.
    pub os_query: Option<String>,
    /// An OVA on this computer to read.
    pub appliance_path: Option<String>,
}

pub async fn vm_create_options(b: &Bridge, p: CreateOptionsParams) -> Result<Value, ToolError> {
    let conn = bridge::connection(&b.app(), &p.connection)?;
    let o = super::provision::options(b, conn).await?;
    let mut places = o.places.iter().collect::<Vec<_>>();
    if let Some(want) = &p.place {
        places.retain(|pl| pl.r#ref.id.as_str() == want || pl.name == *want);
        if places.is_empty() {
            let all = o
                .places
                .iter()
                .map(|pl| format!("{} ({})", pl.r#ref.id, pl.name));
            let all = all.collect::<Vec<_>>().join(", ");
            return Err(ToolError(format!(
                "No place here is called \"{want}\"; pass one of these: {all}."
            )));
        }
    }
    let choice = |c: &baud_core::Choice| json!({"id": c.id, "name": cut(&c.name), "detail": c.detail.as_deref().map(cut), "free_bytes": c.free_bytes});
    let place = |pl: &&baud_core::Place| {
        let store = |s: &baud_core::ImageStore| json!({"id": s.r#ref.id.as_str(), "name": cut(&s.name), "isos": s.isos, "disks": s.disks, "free_bytes": s.free_bytes});
        json!({
            "id": pl.r#ref.id.as_str(),
            "name": cut(&pl.name),
            "detail": pl.detail.as_deref().map(cut),
            "storages": pl.storages.iter().map(choice).collect::<Vec<_>>(),
            "networks": pl.networks.iter().map(choice).collect::<Vec<_>>(),
            "stores": pl.stores.iter().map(store).collect::<Vec<_>>(),
            "groups": pl.groups.iter().map(choice).collect::<Vec<_>>(),
        })
    };
    let query = p.os_query.as_deref().map(str::to_lowercase);
    let os = o.guest_os.iter().filter(|g| {
        let has =
            |q: &String| g.label.to_lowercase().contains(q) || g.id.to_lowercase().contains(q);
        query.as_ref().is_none_or(has)
    });
    let os: Vec<_> = os.collect();
    let shown = if query.is_some() { os.len() } else { OS_TYPES };
    let family = |f: baud_core::OsFamily| format!("{f:?}").to_lowercase();
    let os_type = |g: &&baud_core::GuestOs| json!({"id": g.id, "label": cut(&g.label), "family": family(g.family)});
    let mut out = json!({
        "places": places.iter().map(place).collect::<Vec<_>>(),
        "guest_os": os.iter().take(shown).map(os_type).collect::<Vec<_>>(),
        "max_cpus": o.max_cpus,
        "max_memory_mib": o.max_memory_mib,
        "nested_virtualization": o.nested_virtualization,
        "names": names(o.vm_name),
    });
    if os.len() > shown {
        out["guest_os_left"] = (os.len() - shown).into();
        out["hint"] = "Find a guest OS type with os_query.".into();
    }
    if let Some(path) = &p.appliance_path {
        let place = places.first().ok_or_else(|| {
            ToolError("There's nowhere here to make a VM from an appliance.".into())
        })?;
        out["appliance"] = super::provision::appliance::options(b, &o, place, path).await?;
    }
    Ok(tidy(out))
}

/// What a new machine's name becomes, as the New VM dialog makes it: control characters
/// dropped, trimmed, at most 80 characters; then the platform's own rule, shown on an example.
fn names(rule: Option<fn(&str) -> PlatformResult<String>>) -> String {
    let kept = "Control characters are dropped, spaces trimmed, and at most 80 characters kept";
    let example = "Web Server_01";
    match rule.map(|rule| rule(example)) {
        None => format!("{kept}; otherwise the name is kept as given."),
        Some(Ok(made)) => {
            format!(
                "{kept}; then the platform makes its own name of it: \"{example}\" becomes \"{made}\"."
            )
        }
        Some(Err(e)) => format!("{kept}; then the platform's rule applies ({e})."),
    }
}
