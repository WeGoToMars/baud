//! Proxmox VE provider (PVE 8.x, `/api2/json`).
//!
//! - Guests are `qemu/100` and `lxc/200`. The node is not part of the id (guests migrate); it
//!   is looked up in `/cluster/resources`, which is also the one call that lists everything.
//! - Auth is an API token (`PVEAPIToken=` header, no session) or a ticket from
//!   `/access/ticket` (cookie + CSRF header, renewed after an hour, valid for two).
//! - Permissions come from `/access/permissions?path=/vms/{vmid}`, which PVE resolves through
//!   inheritance and pools, combined with the guest's state.
//! - Mutations return UPIDs, which are polled at `/nodes/{node}/tasks/{upid}/status`.
//! - The change feed polls `/cluster/resources` and `/cluster/tasks` and diffs them.
//! - New VMs and uploads (ISOs, disk images, OVAs) are in `provision`. Disk images and OVAs
//!   need PVE 8.4+ and an `import` storage; ISOs and blank VMs work on any PVE 8.
//! - Self-signed certificates are the norm, so connections can pin the node certificate's
//!   SHA-256 fingerprint (`Trust::PinSha256`); `baud_net::probe_fingerprint` fetches it for a
//!   trust-on-first-use prompt.

mod boot;
mod client;
mod convert;
mod guest;
mod hardware;
#[cfg(all(test, feature = "lab"))]
mod lab;
mod metrics;
mod model;
mod multipart;
mod network;
mod node;
mod notes;
mod provision;
mod snapshots;
mod tasks;
#[cfg(test)]
mod tests;

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use baud_core::tuning::{FEED_POLL, PROXMOX_PAGE, TASK_POLL};
use baud_core::{
    ActionSet, Change, ChangeHint, ConnectionId, ConsoleEndpoint, Consoles, Cursor, Error,
    GuestAgentState, ObjectRef, Page, PageRequest, PlatformKind, PowerOp, PowerState, Principal,
    Provider, ProviderInfo, Result, Snapshots, TaskHandle, TaskInfo, TaskRef, Tasks, Trust,
    VmDetail, VmSummary,
};
use futures::stream::BoxStream;
use secrecy::SecretString;
use url::Url;

use crate::client::{Client, Credentials};
use crate::convert::{GuestType, ctx, seg};
use crate::model::{
    AgentInterfaces, ClusterTask, Feature, GuestStatus, LxcInterface, Permissions, Resource,
    SnapshotEntry, TaskStatus, Version, VncProxy,
};
use crate::node::{Located, on_node};

pub enum ProxmoxAuth {
    /// `id` is `user@realm!tokenid`. Tokens need no session and never expire unless the
    /// token was given an expiry. A privilege-separated token only has the rights granted to
    /// the token itself.
    ApiToken { id: String, secret: SecretString },
    /// A realm login (`pam`, `pve`, LDAP…). Accounts with a second factor aren't supported yet.
    Password {
        user: String,
        realm: String,
        password: SecretString,
    },
}

pub struct ProxmoxConfig {
    pub conn: ConnectionId,
    /// Any node of the cluster, e.g. `https://pve1.example:8006/`.
    pub endpoint: Url,
    pub auth: ProxmoxAuth,
    pub tls: Trust,
}

struct Inner {
    client: Client,
    info: ProviderInfo,
    tls: Trust,
    /// Last `/cluster/resources` row per guest id: which node it's on, its name and state.
    cache: Mutex<HashMap<String, Resource>>,
    /// The login's own name in task lists: `user@realm`, or `user@realm!tokenid`.
    me: String,
    /// The change feed's last `/cluster/tasks`: every node's running tasks.
    feed_tasks: Mutex<Vec<ClusterTask>>,
}

pub struct ProxmoxProvider {
    inner: Arc<Inner>,
}

/// Authenticates (tickets) or checks the token, and returns a ready provider.
pub async fn connect(cfg: ProxmoxConfig) -> Result<Arc<ProxmoxProvider>> {
    let (creds, userid) = match cfg.auth {
        ProxmoxAuth::ApiToken { id, secret } => {
            let userid = id.split('!').next().unwrap_or(&id).to_owned();
            if !id.contains('!') {
                return Err(Error::Invalid {
                    message: "a token id looks like user@realm!tokenid".into(),
                    ctx: ctx("connect"),
                });
            }
            (Credentials::Token { id, secret }, userid)
        }
        ProxmoxAuth::Password {
            user,
            realm,
            password,
        } => {
            let userid = format!("{user}@{realm}");
            (
                Credentials::Password {
                    userid: userid.clone(),
                    password,
                },
                userid,
            )
        }
    };
    let client = Client::new(&cfg.endpoint, &cfg.tls, creds)?;
    let version: Version = client
        .get("version", "get version")
        .await
        .map_err(|e| e.at_sign_in("Proxmox VE"))?;
    let host = cfg.endpoint.host_str().unwrap_or("pve").to_owned();
    let (user, realm) = userid
        .rsplit_once('@')
        .map(|(u, r)| (u.to_owned(), Some(r.to_owned())))
        .unwrap_or((userid.clone(), None));
    let (principal_name, me) = match client.token_name() {
        Some(t) => (format!("{user}!{t}"), format!("{userid}!{t}")),
        None => (user, userid.clone()),
    };
    let info = ProviderInfo {
        conn: cfg.conn,
        kind: PlatformKind::Proxmox,
        display_name: format!("{userid} @ {host}"),
        product_version: version.version,
        principal: Principal {
            name: principal_name,
            realm,
        },
        owners: false,
    };
    Ok(Arc::new(ProxmoxProvider {
        inner: Arc::new(Inner {
            client,
            info,
            tls: cfg.tls,
            cache: Mutex::new(HashMap::new()),
            me,
            feed_tasks: Mutex::default(),
        }),
    }))
}

/// The change feed's last view: guests by id, tasks by UPID.
type Seen = (
    HashMap<String, Resource>,
    Option<HashMap<String, ClusterTask>>,
);

impl Inner {
    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, Resource>> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every guest the user can see, on every node; refreshes the node cache.
    async fn resources(&self) -> Result<Vec<Resource>> {
        let rs: Vec<Resource> = self
            .client
            .get("cluster/resources?type=vm", "get cluster resources")
            .await?;
        let rs: Vec<Resource> = rs
            .into_iter()
            .filter(|r| convert::parse_guest_id(&r.id).is_some())
            .collect();
        let mut cache = self.cache();
        cache.clear();
        cache.extend(rs.iter().map(|r| (r.id.clone(), r.clone())));
        Ok(rs)
    }

    fn target(&self, vm: &ObjectRef) -> Option<(ObjectRef, String)> {
        self.cache()
            .get(vm.id.as_str())
            .and_then(|r| r.name.clone())
            .map(|n| (vm.clone(), n))
    }

    fn cached_state(&self, vm: &ObjectRef) -> (PowerState, bool) {
        match self.cache().get(vm.id.as_str()) {
            Some(r) => (
                convert::power_state(r.status.as_deref(), None, r.lock.as_deref()),
                r.template,
            ),
            None => (PowerState::Unknown, false),
        }
    }

    /// Points the task at the guest listed under its vmid, with its name: a task names only
    /// the vmid, and `vzdump` or `vncproxy` serve VMs and containers alike.
    fn name_task(&self, mut info: TaskInfo) -> TaskInfo {
        let vmid = match &info.target {
            Some(t) => convert::parse_guest_id(t.id.as_str()).map(|(_, vmid)| vmid),
            None => convert::ha_guest(&info.r#ref.id),
        };
        let Some(vmid) = vmid else {
            return info;
        };
        let cache = self.cache();
        for t in [GuestType::Qemu, GuestType::Lxc] {
            if let Some(r) = cache.get(&convert::guest_id(t, vmid)) {
                let guest = ObjectRef::new(self.info.conn, t.object_kind(), r.id.clone());
                info.target = Some(guest);
                info.target_name = info.target_name.or_else(|| r.name.clone());
            }
        }
        info
    }

    /// A mutation's reply: a UPID string, or `null` when it finished synchronously.
    fn handle(
        &self,
        data: serde_json::Value,
        operation: &str,
        target: Option<(ObjectRef, String)>,
    ) -> TaskHandle {
        let mut info = match data.as_str() {
            Some(upid) => {
                let t = ClusterTask {
                    upid: upid.to_owned(),
                    kind: None,
                    id: None,
                    starttime: None,
                    endtime: None,
                    status: None,
                };
                convert::task_from_cluster(&t, self.info.conn)
            }
            None => convert::done_task(self.info.conn, operation, None),
        };
        info.operation = operation.into();
        if let Some((r, n)) = target {
            info.target = Some(r);
            info.target_name = Some(n);
        }
        TaskHandle { info }
    }

    async fn task_status(&self, upid: &str) -> Result<TaskInfo> {
        let u = convert::parse_upid(upid).ok_or(Error::NotFound {
            ctx: ctx("get task"),
        })?;
        let path = format!("nodes/{}/tasks/{}/status", seg(u.node), seg(upid));
        let s: TaskStatus = self.client.get(&path, "get task").await?;
        let mut info = self.name_task(convert::task_from_status(&s, self.info.conn));
        if info.state.is_terminal() {
            // The status has no end time; the cluster's task list has.
            let tasks: Result<Vec<ClusterTask>> =
                self.client.get("cluster/tasks", "get tasks").await;
            let row = tasks.iter().flatten().find(|t| t.upid == upid);
            info.finished_at = row.and_then(|t| convert::epoch(t.endtime));
        }
        Ok(info)
    }

    async fn status(&self, at: &Located) -> Result<GuestStatus> {
        self.client
            .get(&format!("{}/status/current", at.path()), "get guest status")
            .await
    }

    /// Guest addresses, and whether anything inside the guest answered. Never fails: a guest
    /// without an agent just has no known addresses.
    async fn guest_ips(
        &self,
        at: &Located,
        running: bool,
        agent_enabled: bool,
    ) -> (Vec<std::net::IpAddr>, GuestAgentState) {
        match at.t {
            GuestType::Qemu if !agent_enabled => (Vec::new(), GuestAgentState::NotInstalled),
            GuestType::Qemu if !running => (Vec::new(), GuestAgentState::NotRunning),
            GuestType::Qemu => {
                let path = format!("{}/agent/network-get-interfaces", at.path());
                match self
                    .client
                    .get::<AgentInterfaces>(&path, "get guest addresses")
                    .await
                {
                    Ok(i) => (convert::agent_ips(&i), GuestAgentState::Running),
                    Err(_) => (Vec::new(), GuestAgentState::NotRunning),
                }
            }
            GuestType::Lxc if !running => (Vec::new(), GuestAgentState::Unknown),
            GuestType::Lxc => {
                let path = format!("{}/interfaces", at.path());
                let ips = self
                    .client
                    .get::<Vec<LxcInterface>>(&path, "get guest addresses")
                    .await
                    .map(|i| convert::lxc_ips(&i));
                (ips.unwrap_or_default(), GuestAgentState::Unknown)
            }
        }
    }

    /// Every guest, templates too.
    async fn guests(&self) -> Result<Vec<VmSummary>> {
        let now = SystemTime::now();
        let rs = self.resources().await?;
        Ok(rs
            .iter()
            .filter_map(|r| convert::summary(r, self.info.conn, now))
            .collect())
    }

    /// The guest as listed now. Not the cached list's copy: a summary is as new as its stamp.
    async fn summary_of(&self, vm: &ObjectRef) -> Result<VmSummary> {
        let listed = self.guests().await?.into_iter().find(|s| s.r#ref == *vm);
        listed.ok_or(Error::NotFound { ctx: ctx("get vm") })
    }

    /// One poll of the change feed: guests and tasks, diffed against the last poll.
    async fn poll(&self, seen: &mut Option<Seen>) -> Result<Vec<Change>> {
        let asked = SystemTime::now();
        let resources = self.resources().await?;
        let tasks = self
            .client
            .get::<Vec<ClusterTask>>("cluster/tasks", "get tasks")
            .await;
        let now_r: HashMap<String, Resource> =
            resources.into_iter().map(|r| (r.id.clone(), r)).collect();
        let now_t: Option<HashMap<String, ClusterTask>> = match tasks {
            Ok(tasks) => Some(tasks.into_iter().map(|t| (t.upid.clone(), t)).collect()),
            Err(e @ Error::Auth(_)) => return Err(e),
            Err(_) => None,
        };
        let conn = self.info.conn;
        let mut changes = Vec::new();
        if let Some((before_r, _)) = seen.as_ref() {
            for (id, r) in &now_r {
                if before_r.get(id) != Some(r)
                    && let Some(s) = convert::summary(r, conn, asked)
                {
                    changes.push(Change::Upsert {
                        obj: s.r#ref.clone(),
                        hint: ChangeHint::Summary(Box::new(s)),
                    });
                }
            }
            for id in before_r.keys().filter(|id| !now_r.contains_key(*id)) {
                if let Some((t, _)) = convert::parse_guest_id(id) {
                    changes.push(Change::Removed(ObjectRef::new(
                        conn,
                        t.object_kind(),
                        id.as_str(),
                    )));
                }
            }
        }
        if let (Some((_, Some(before_t))), Some(now_t)) = (seen.as_ref(), &now_t) {
            let mut fresh: Vec<_> = now_t
                .iter()
                .filter(|(u, t)| before_t.get(*u) != Some(*t))
                .map(|(_, t)| t)
                .collect();
            fresh.sort_by_key(|t| t.starttime);
            changes.extend(
                fresh
                    .into_iter()
                    .map(|t| Change::Task(self.name_task(convert::task_from_cluster(t, conn)))),
            );
        }
        // Keep the last successful task list across a failed read.
        let tasks = now_t.or_else(|| seen.take().and_then(|(_, tasks)| tasks));
        if let Some(t) = &tasks {
            *self.feed_tasks.lock().unwrap_or_else(|e| e.into_inner()) =
                t.values().cloned().collect();
        }
        *seen = Some((now_r, tasks));
        Ok(changes)
    }
}

#[async_trait::async_trait]
impl Provider for ProxmoxProvider {
    fn info(&self) -> &ProviderInfo {
        &self.inner.info
    }

    async fn list_vms(&self, mine: bool) -> Result<Vec<VmSummary>> {
        let all = self.inner.guests().await?;
        Ok(all.into_iter().filter(|s| s.listed(mine)).collect())
    }

    async fn get_vm(&self, vm: &ObjectRef) -> Result<VmDetail> {
        on_node(&self.inner, vm, |at| async move {
            let mut summary = self.inner.summary_of(vm).await?;
            let snaps_path = format!("{}/snapshot", at.path());
            let cfg_path = format!("{}/config", at.path());
            let (status, config, snaps) = futures::join!(
                self.inner.status(&at),
                self.inner
                    .client
                    .get::<HashMap<String, serde_json::Value>>(&cfg_path, "get guest config"),
                self.inner
                    .client
                    .get::<Vec<SnapshotEntry>>(&snaps_path, "get snapshots"),
            );
            let status = status?;
            let config = config.unwrap_or_default();
            let cfg = |k: &str| {
                config.get(k).and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
            };

            summary.power = convert::power_state(
                status.status.as_deref(),
                status.qmpstatus.as_deref(),
                status.lock.as_deref(),
            );
            summary.guest_os = cfg("ostype").map(|o| convert::os_label(at.t, &o));
            let running = matches!(summary.power, PowerState::On | PowerState::Paused);
            let (ips, agent) = self.inner.guest_ips(&at, running, status.agent).await;
            summary.ips = ips;
            summary.agent = agent;

            let mut facts = vec![
                ("Node".to_string(), at.node.clone()),
                ("VMID".to_string(), at.vmid.to_string()),
                (
                    "Type".to_string(),
                    match at.t {
                        GuestType::Qemu => "QEMU virtual machine",
                        GuestType::Lxc => "LXC container",
                    }
                    .to_string(),
                ),
            ];
            if let Some(m) = &status.running_machine {
                facts.push(("Machine".into(), m.clone()));
            }
            if let Some(q) = &status.running_qemu {
                facts.push(("QEMU".into(), q.clone()));
            }
            if let Some(l) = status.lock.as_deref().filter(|l| !l.is_empty()) {
                facts.push(("Lock".into(), l.to_owned()));
            }
            if let Some(u) = status.uptime.filter(|u| *u > 0) {
                facts.push((
                    "Uptime".into(),
                    format!("{}h {:02}m", u / 3600, (u % 3600) / 60),
                ));
            }
            if let Some(ha) = self
                .inner
                .cache()
                .get(vm.id.as_str())
                .and_then(|r| r.hastate.clone())
            {
                facts.push(("HA".into(), ha));
            }
            Ok(VmDetail {
                summary,
                snapshots_count: snaps
                    .ok()
                    .map(|s| s.iter().filter(|x| x.name != "current").count() as u32),
                created_at: cfg("meta").as_deref().and_then(convert::ctime_from_meta),
                notes: cfg("description").filter(|d| !d.trim().is_empty()),
                facts,
            })
        })
        .await
    }

    async fn allowed_actions(&self, obj: &ObjectRef) -> Result<ActionSet> {
        let at = self.inner.locate(obj).await?;
        let acl_path = format!("/vms/{}", at.vmid);
        let mut q = Url::parse("https://x/").expect("static URL");
        q.query_pairs_mut().append_pair("path", &acl_path);
        let perms_path = format!("access/permissions?{}", q.query().unwrap_or_default());
        let feature_path = format!("{}/feature?feature=snapshot", at.path());
        let cfg_path = format!("{}/config", at.path());
        let (perms, status, feature, config) = futures::join!(
            self.inner
                .client
                .get::<Permissions>(&perms_path, "get permissions"),
            self.inner.status(&at),
            self.inner
                .client
                .get::<Feature>(&feature_path, "get snapshot feature"),
            self.inner
                .client
                .get::<HashMap<String, serde_json::Value>>(&cfg_path, "get guest config"),
        );
        // A user who can't read their own privileges still gets buttons: `Unknown`.
        let privs = perms.ok().map(|p| convert::privileges_for(&p, &acl_path));
        let (state, template) = match status {
            Ok(s) => (
                convert::power_state(
                    s.status.as_deref(),
                    s.qmpstatus.as_deref(),
                    s.lock.as_deref(),
                ),
                s.template || self.inner.cached_state(obj).1,
            ),
            Err(_) => self.inner.cached_state(obj),
        };
        // Hardware takes the boot options' rules: QEMU only, and `VM.Config.Options`.
        let boot = boot::verdict(at.t, template, state, privs.as_deref());
        let mut set = convert::actions(
            at.t,
            template,
            state,
            privs.as_deref(),
            feature.ok().map(|f| f.has_feature),
        )
        .with(baud_core::Action::EditBoot, boot.clone())
        .with(baud_core::Action::Reconfigure, boot);
        // A deleted VMID is handed out again at once; the creation time tells the guests apart,
        // where there is one: containers and older VMs have none.
        let config = config.ok();
        set.revision = convert::revision(config.as_ref());
        set.name = config.as_ref().and_then(convert::config_name);
        set.identity = config.and_then(|c| {
            let ctime = convert::ctime_from_meta(c.get("meta")?.as_str()?)?;
            Some(ctime.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
        });
        Ok(set)
    }

    async fn power(&self, vm: &ObjectRef, op: PowerOp) -> Result<TaskHandle> {
        on_node(&self.inner, vm, |at| async move {
            let state = match self.inner.status(&at).await {
                Ok(s) => convert::power_state(
                    s.status.as_deref(),
                    s.qmpstatus.as_deref(),
                    s.lock.as_deref(),
                ),
                Err(_) => self.inner.cached_state(vm).0,
            };
            let path = convert::power_path(at.t, convert::effective_op(state, op)).ok_or(
                Error::Unsupported {
                    what: "this power operation on a container",
                },
            )?;
            let data = self
                .inner
                .client
                .call(
                    reqwest::Method::POST,
                    &format!("{}/{path}", at.path()),
                    &[],
                    "power",
                )
                .await?;
            Ok(self.inner.handle(data, op.label(), self.inner.target(vm)))
        })
        .await
    }

    async fn set_notes(&self, vm: &ObjectRef, notes: &str) -> Result<TaskHandle> {
        self.put_notes(vm, notes).await
    }

    fn tasks(&self) -> &dyn Tasks {
        self
    }

    /// Polls guests and tasks every [`FEED_POLL`]; the first poll sets the baseline.
    fn changes(&self) -> BoxStream<'static, Change> {
        baud_core::polling_feed(
            FEED_POLL,
            (self.inner.clone(), None),
            |(inner, _)| inner.client.is_closed(),
            |(inner, seen)| Box::pin(inner.poll(seen)),
        )
    }

    /// Tokens have no session; tickets are signed rather than stored server-side, so there's
    /// nothing to revoke. Either way, forgetting the ticket is all there is to do.
    async fn logout(&self) -> Result<()> {
        self.inner.client.close().await;
        Ok(())
    }

    fn snapshots(&self) -> Option<&dyn Snapshots> {
        Some(self)
    }

    fn consoles(&self) -> Option<&dyn Consoles> {
        Some(self)
    }

    fn guest(&self) -> Option<&dyn baud_core::Guest> {
        Some(self)
    }

    fn network(&self) -> Option<&dyn baud_core::Networking> {
        Some(self)
    }

    fn boot(&self) -> Option<&dyn baud_core::Boot> {
        Some(self)
    }

    fn hardware(&self) -> Option<&dyn baud_core::Hardware> {
        Some(self)
    }

    fn metrics(&self) -> Option<&dyn baud_core::Metrics> {
        Some(self)
    }

    fn provisioning(&self) -> Option<&dyn baud_core::Provisioning> {
        Some(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl Tasks for ProxmoxProvider {
    async fn get(&self, task: &TaskRef) -> Result<TaskInfo> {
        self.inner.task_status(&task.id).await
    }

    fn watch(&self, task: TaskRef) -> BoxStream<'static, Result<TaskInfo>> {
        let inner = self.inner.clone();
        let get = move || {
            let (inner, id) = (inner.clone(), task.id.clone());
            async move { inner.task_status(&id).await }
        };
        baud_core::poll_until_done(get, TASK_POLL)
    }

    async fn recent(&self, since: SystemTime) -> Result<Vec<TaskInfo>> {
        self.inner.own_tasks(since).await
    }

    async fn cancel(&self, task: &TaskRef) -> Result<()> {
        let u = convert::parse_upid(&task.id).ok_or(Error::NotFound {
            ctx: ctx("cancel task"),
        })?;
        let path = format!("nodes/{}/tasks/{}", seg(u.node), seg(&task.id));
        self.inner
            .client
            .call(reqwest::Method::DELETE, &path, &[], "cancel task")
            .await?;
        Ok(())
    }

    /// The guest's node's task archive and running tasks (`/nodes/{node}/tasks?vmid=`),
    /// newest first, paged by offset. A failed task's exit status is its error. Console
    /// sessions are left out. Proxmox has no vApps, so `parent` is ignored.
    async fn for_object(
        &self,
        obj: &ObjectRef,
        parent: Option<&ObjectRef>,
        page: PageRequest,
    ) -> Result<Page<TaskInfo>> {
        let _ = parent;
        let at = self.inner.locate(obj).await?;
        let start: u32 = match &page.cursor {
            Some(c) => {
                c.0.parse()
                    .map_err(|_| Error::Protocol("bad cursor".into()))?
            }
            None => 0,
        };
        let size = page.size.unwrap_or(PROXMOX_PAGE).clamp(1, PROXMOX_PAGE);
        let path = convert::guest_tasks_path(&at.node, at.vmid, start, size);
        let ts: Vec<ClusterTask> = self.inner.client.get(&path, "get task history").await?;
        let got = u32::try_from(ts.len()).unwrap_or(u32::MAX);
        let mut items: Vec<TaskInfo> = ts
            .iter()
            .map(|t| {
                self.inner
                    .name_task(convert::task_from_cluster(t, self.inner.info.conn))
            })
            .filter(|t| !t.noise)
            .collect();
        items.sort_by_key(|t| std::cmp::Reverse(t.started_at));
        let next = (got >= size).then(|| Cursor((start + got).to_string()));
        Ok(Page {
            items,
            next,
            total: None,
        })
    }
}

#[async_trait::async_trait]
impl Consoles for ProxmoxProvider {
    /// `vncproxy` starts a one-shot VNC proxy on the node; the viewer must connect to the
    /// returned websocket within about ten seconds or the proxy exits. The websocket needs the
    /// same `Authorization` header (token) or `PVEAuthCookie` (ticket) as the API, and the
    /// node's certificate is the API's, so the endpoint carries the connection's trust.
    async fn open(&self, vm: &ObjectRef) -> Result<ConsoleEndpoint> {
        on_node(&self.inner, vm, |at| async move {
            let mut form = vec![("websocket", "1".to_string())];
            // QEMU can issue a separate 8-character VNC password; LXC's vncproxy doesn't know the
            // parameter, and there the ticket is the password.
            if at.t == GuestType::Qemu {
                form.push(("generate-password", "1".to_string()));
            }
            let p: VncProxy = self
                .inner
                .client
                .post(&format!("{}/vncproxy", at.path()), &form, "open console")
                .await?;
            let port = p
                .port
                .ok_or_else(|| Error::Protocol("vncproxy reply had no port".into()))?;
            let url = convert::vnc_websocket_url(
                self.inner.client.api_base(),
                &at.node,
                at.t,
                at.vmid,
                port,
                &p.ticket,
            );
            // Without a generated password the ticket doubles as the VNC password.
            let password = p.password.unwrap_or_else(|| p.ticket.clone());
            Ok(ConsoleEndpoint::Vnc {
                url: SecretString::from(url),
                password: Some(SecretString::from(password)),
                headers: self.inner.client.auth_header().into_iter().collect(),
                tls: self.inner.tls.clone(),
            })
        })
        .await
    }
}
