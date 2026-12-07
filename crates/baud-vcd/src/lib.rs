//! VMware Cloud Director provider (API 39.1).
//!
//! - VM lists come from the query service (`/api/query?type=vm&format=records`), filtered to
//!   real VMs and, by default, to the user's own: shared labs show everyone's vApps.
//! - Permissions come from the links on each VM: VCD only offers a link when the user may
//!   use it in the current state.
//! - Every power action returns a VCD task, which is polled until it finishes.
//! - The change feed polls the query service and diffs it.

mod boot;
mod client;
mod convert;
mod facet;
mod groups;
mod guest;
mod hardware;
#[cfg(all(test, feature = "lab"))]
mod lab;
mod media;
mod metrics;
mod model;
mod network;
mod notes;
mod provisioning;
mod snapshots;
mod tasks;
#[cfg(test)]
mod tests;
mod transfer;

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use baud_core::{
    ActionSet, Change, ChangeHint, ConnectionId, ConsoleEndpoint, Consoles, Cursor, Error,
    ErrorCtx, LeaseInfo, LeaseRenewal, Leases, ObjectKind, ObjectRef, Page, PageRequest, Phase,
    PlatformKind, PowerOp, PowerState, Principal, Progress, Provider, ProviderInfo, Result,
    TaskHandle, TaskInfo, TaskRef, TaskState, Tasks, Trust, VmDetail, VmSummary,
};
use futures::StreamExt;
use futures::stream::BoxStream;
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::client::{Client, Login};
use crate::convert::VmFilter;
use crate::model::{LeaseSection, Linked, MksTicket, TaskJson, VmRecord, VmRecords};

pub struct VcdConfig {
    pub conn: ConnectionId,
    /// The site root, e.g. `https://vcloud.example.edu/`.
    pub endpoint: Url,
    pub org: String,
    pub user: String,
    pub password: SecretString,
    /// Only list VMs in this VDC: a uuid, `urn:vcloud:vdc:<uuid>` or its href.
    pub vdc: Option<String>,
    pub tls: Trust,
}

const PAGE_SIZE: u32 = 128;
/// How often the change feed polls the query service.
const POLL: Duration = Duration::from_secs(20);
const TASK_POLL: Duration = Duration::from_millis(1500);
/// How long a call may wait for a task it needs done before going on (video memory before the
/// rest of a hardware change, a vApp's new network, the undeploy before a delete), or for one
/// nothing can cancel.
const INNER_LIMIT: Duration = Duration::from_secs(5 * 60);
/// How many of a history page's failed tasks are read again for their whole message.
const FULL_ERRORS: usize = 4;
const LEASE_CONTENT_TYPE: &str =
    "application/vnd.vmware.vcloud.leaseSettingsSection+json;version=39.1";

struct Inner {
    client: Client,
    trust: Trust,
    info: ProviderInfo,
    /// The logged-in user's uuid, to tell which VMs are theirs.
    me: Option<String>,
    /// The user's href, for the server-side owner filter.
    me_href: Option<String>,
    /// The VDC href to restrict lists to.
    vdc_href: Option<String>,
    /// The org's uuid, for its settings.
    org: Option<String>,
    /// Last seen record per VM urn: state for permissions, vApp for leases.
    cache: Mutex<HashMap<String, VmRecord>>,
    /// The whole message of each failed task read so far, by task id: a record holds only
    /// its first line, and a finished task's message doesn't change.
    errors: Mutex<HashMap<String, baud_core::RemoteError>>,
}

pub struct VcdProvider {
    inner: Arc<Inner>,
}

/// Logs in and returns a ready provider. Call [`Provider::logout`] when done.
pub async fn connect(cfg: VcdConfig) -> Result<Arc<VcdProvider>> {
    let vdc_href = match cfg.vdc.as_deref() {
        Some(v) => Some(
            convert::vdc_href(&cfg.endpoint, v).ok_or_else(|| Error::Invalid {
                message: format!("“{v}” isn't a Cloud Director VDC id"),
                ctx: ctx("connect"),
            })?,
        ),
        None => None,
    };
    let client = Client::new(
        cfg.endpoint.clone(),
        &cfg.tls,
        Login {
            user: cfg.user,
            org: cfg.org.clone(),
            password: cfg.password,
        },
    )?;
    let session = client
        .login()
        .await
        .map_err(|e| e.at_sign_in("Cloud Director"))?;
    let uuid = |id: Option<&str>| id.and_then(|id| id.rsplit(':').next()).map(str::to_owned);
    let (me, org) = (
        uuid(session.user.id.as_deref()),
        uuid(session.org.id.as_deref()),
    );
    let me_href = me.as_deref().map(|u| convert::user_href(&cfg.endpoint, u));
    let host = cfg.endpoint.host_str().unwrap_or("vcd").to_owned();
    let info = ProviderInfo {
        conn: cfg.conn,
        kind: PlatformKind::Vcd,
        display_name: format!("{} @ {host}", session.org.name.clone().unwrap_or(cfg.org)),
        product_version: String::new(),
        principal: Principal {
            name: session.user.name.clone().unwrap_or_default(),
            realm: session.org.name.clone(),
        },
        owners: true,
    };
    Ok(Arc::new(VcdProvider {
        inner: Arc::new(Inner {
            client,
            trust: cfg.tls,
            info,
            me,
            me_href,
            vdc_href,
            org,
            cache: Mutex::new(HashMap::new()),
            errors: Mutex::default(),
        }),
    }))
}

fn ctx(op: &'static str) -> ErrorCtx {
    ErrorCtx::new(op)
}

/// A task that didn't succeed, in the server's words.
fn task_failed(task: TaskInfo) -> Error {
    let message = task.error.map(|e| e.message).filter(|m| !m.is_empty());
    let message = message.unwrap_or_else(|| match task.state {
        TaskState::Cancelled => "The task was cancelled".into(),
        _ => "Cloud Director gave no reason".into(),
    });
    Error::TaskFailed {
        message,
        task: task.r#ref,
    }
}

impl Inner {
    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, VmRecord>> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One page of the VM query, templates left out; `mine` asks for the user's own.
    async fn query_page(&self, mine: bool, page: u32) -> Result<VmRecords> {
        let filter = VmFilter {
            owner: self.me_href.clone().filter(|_| mine),
            vdc: self.vdc_href.clone(),
            ..VmFilter::default()
        };
        self.client
            .get(
                &convert::vm_query_path(&filter, page, PAGE_SIZE),
                "get vm query",
            )
            .await
    }

    fn to_summaries(&self, records: &[VmRecord], mine: bool, asked: SystemTime) -> Vec<VmSummary> {
        let mut cache = self.cache();
        records
            .iter()
            .filter_map(|r| {
                let s = convert::summary(r, self.info.conn, self.me.as_deref(), asked)?;
                cache.insert(s.r#ref.id.to_string(), r.clone());
                s.listed(mine).then_some(s)
            })
            .collect()
    }

    /// Every page of the query.
    async fn all_records(&self, mine: bool) -> Result<Vec<VmRecord>> {
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let recs = self.query_page(mine, page).await?;
            let got = recs.record.len();
            out.extend(recs.record);
            if !convert::has_next_page(page, PAGE_SIZE, got, recs.total) {
                return Ok(out);
            }
            page += 1;
        }
    }

    /// One VM's query record, by id (no VDC or owner filter: the caller named it).
    async fn record_of(&self, vm: &ObjectRef) -> Result<VmRecord> {
        let filter = VmFilter {
            include_templates: true,
            id: Some(vm.id.to_string()),
            ..Default::default()
        };
        let recs: VmRecords = self
            .client
            .get(&convert::vm_query_path(&filter, 1, 1), "get vm")
            .await?;
        let want =
            convert::vm_path(vm.id.as_str()).ok_or(Error::NotFound { ctx: ctx("get vm") })?;
        let rec = recs
            .record
            .into_iter()
            .find(|r| r.href.ends_with(&want))
            .ok_or(Error::NotFound { ctx: ctx("get vm") })?;
        self.cache().insert(vm.id.to_string(), rec.clone());
        Ok(rec)
    }

    fn vm_path(&self, vm: &ObjectRef) -> Result<String> {
        convert::vm_path(vm.id.as_str()).ok_or_else(|| Error::Invalid {
            message: "This isn't a Cloud Director VM".into(),
            ctx: ctx("vm"),
        })
    }

    /// The VM's last seen query record, or its record now.
    async fn record(&self, vm: &ObjectRef) -> Result<VmRecord> {
        let cached = self.cache().get(vm.id.as_str()).cloned();
        match cached {
            Some(r) => Ok(r),
            None => self.record_of(vm).await,
        }
    }

    /// The vApp holding `obj` (a VM or the vApp itself).
    async fn vapp_path_for(&self, obj: &ObjectRef) -> Result<String> {
        let urn = match obj.kind {
            ObjectKind::VmGroup => Some(obj.id.to_string()),
            _ => self
                .record(obj)
                .await?
                .container
                .as_deref()
                .and_then(convert::vapp_urn_of),
        };
        urn.as_deref()
            .and_then(convert::vapp_path)
            .ok_or_else(|| Error::Invalid {
                message: "unknown vApp for this VM".into(),
                ctx: ctx("lease"),
            })
    }

    /// Puts the lease section of the vApp at `vapp` back (`read`, the section as read, or else
    /// it's read now), which restarts the lease clocks; new lengths are optional.
    async fn put_lease(
        &self,
        vapp: &str,
        read: Option<serde_json::Value>,
        renewal: &LeaseRenewal,
    ) -> Result<TaskJson> {
        let path = format!("{vapp}/leaseSettingsSection/");
        let section = match read {
            Some(section) => section,
            None => self.client.get(&path, "get lease").await?,
        };
        let body = convert::lease_renewal_body(section, renewal).to_string();
        self.client
            .put(&path, (LEASE_CONTENT_TYPE, body), "renew lease")
            .await
    }

    async fn task(&self, id: &str) -> Result<TaskInfo> {
        let t: TaskJson = self.client.get(&convert::task_path(id), "get task").await?;
        Ok(self.reading(&t))
    }

    /// A task as the server just showed it.
    fn reading(&self, task: &TaskJson) -> TaskInfo {
        convert::task(task, self.info.conn, None)
    }

    /// Follows a task from its reading `from` until it ends, on the poller [`Tasks::watch`]
    /// uses: an error unless it succeeded, or once `limit` has passed. With `progress`, its
    /// percentage is reported as that phase, and a cancel ends the wait (not the task).
    async fn wait(
        &self,
        from: TaskInfo,
        limit: Duration,
        progress: Option<(&Progress, Phase)>,
    ) -> Result<()> {
        let id = from.r#ref.id.clone();
        let id = &*id;
        let get = || async move {
            if let Some((p, _)) = progress {
                p.check()?;
            }
            self.task(id).await
        };
        let mut readings = baud_core::poll_until_done(get, TASK_POLL);
        let deadline = tokio::time::Instant::now() + limit;
        let mut last = from;
        loop {
            if let Some((p, phase)) = progress {
                p.report(phase, u64::from(last.progress.unwrap_or(0)), Some(100));
            }
            if last.state.is_terminal() {
                break;
            }
            last = match tokio::time::timeout_at(deadline, readings.next()).await {
                Ok(Some(next)) => next?,
                Ok(None) => break,
                Err(_) => {
                    return Err(Error::InvalidState {
                        message: "Cloud Director is taking too long; check its task list.".into(),
                        ctx: ctx("wait"),
                    });
                }
            };
        }
        match last.state {
            TaskState::Succeeded => Ok(()),
            _ => Err(task_failed(last)),
        }
    }

    /// `task`, waited for briefly: nothing can cancel the wait.
    async fn finish(&self, task: &TaskJson) -> Result<()> {
        self.wait(self.reading(task), INNER_LIMIT, None).await
    }

    fn target(&self, vm: &ObjectRef) -> Option<(ObjectRef, String)> {
        self.cache()
            .get(vm.id.as_str())
            .map(|r| (vm.clone(), r.name.clone()))
    }

    /// One poll of the change feed: the changes since `seen`, which becomes the new baseline.
    async fn poll(&self, seen: &mut Option<HashMap<String, VmRecord>>) -> Result<Vec<Change>> {
        let asked = SystemTime::now();
        let records = self.all_records(false).await?;
        let now: HashMap<String, VmRecord> = records
            .into_iter()
            .filter_map(|r| Some((convert::vm_urn(convert::href_uuid(&r.href, "vm-")?), r)))
            .collect();
        let mut changes = Vec::new();
        if let Some(before) = seen.as_ref() {
            let conn = self.info.conn;
            for (urn, rec) in &now {
                if before.get(urn) != Some(rec) {
                    let obj = ObjectRef::new(conn, ObjectKind::Vm, urn.as_str());
                    let hint = match convert::summary(rec, conn, self.me.as_deref(), asked) {
                        Some(s) => ChangeHint::Summary(Box::new(s)),
                        None => ChangeHint::Unknown,
                    };
                    changes.push(Change::Upsert { obj, hint });
                }
            }
            for urn in before.keys().filter(|u| !now.contains_key(*u)) {
                changes.push(Change::Removed(ObjectRef::new(
                    conn,
                    ObjectKind::Vm,
                    urn.as_str(),
                )));
            }
        }
        self.cache()
            .extend(now.iter().map(|(k, v)| (k.clone(), v.clone())));
        *seen = Some(now);
        Ok(changes)
    }
}

#[async_trait::async_trait]
impl Provider for VcdProvider {
    fn info(&self) -> &ProviderInfo {
        &self.inner.info
    }

    async fn list_vms(&self, mine: bool) -> Result<Vec<VmSummary>> {
        let asked = SystemTime::now();
        let records = self.inner.all_records(mine).await?;
        Ok(self.inner.to_summaries(&records, mine, asked))
    }

    async fn get_vm(&self, vm: &ObjectRef) -> Result<VmDetail> {
        let asked = SystemTime::now();
        // The query record has no description; the VM itself does.
        let (rec, entity) =
            futures::join!(self.inner.record_of(vm), self.inner.vm_entity(vm, "get vm"));
        let (rec, entity) = (rec?, entity?);
        let summary = convert::summary(&rec, self.inner.info.conn, self.inner.me.as_deref(), asked)
            .ok_or(Error::NotFound { ctx: ctx("get vm") })?;
        let mut facts = Vec::new();
        if let Some(hw) = rec.hardware_version {
            facts.push(("Hardware version".into(), format!("vmx-{hw}")));
        }
        if let Some(net) = &rec.network_name {
            facts.push(("Network".into(), net.clone()));
        }
        if let Some(tools) = &rec.vm_tools_status {
            facts.push(("VMware Tools".into(), tools.clone()));
        }
        Ok(VmDetail {
            summary,
            snapshots_count: rec.num_of_snapshots,
            created_at: rec.date_created.as_deref().and_then(convert::parse_time),
            notes: facet::text(&entity, "description").map(str::to_owned),
            facts,
        })
    }

    async fn allowed_actions(&self, obj: &ObjectRef) -> Result<ActionSet> {
        let path = self.inner.vm_path(obj)?;
        let entity: Linked = self.inner.client.get(&path, "get vm links").await?;
        // A VM made a moment ago isn't in the list yet: ask for its record.
        let cached = self.inner.record(obj).await.ok();
        let owned = cached
            .as_ref()
            .and_then(|r| convert::owned_by(r, self.inner.me.as_deref()));
        // The entity's own status is fresher than the last list.
        let state = match (entity.status, &cached) {
            (Some(code), _) => convert::power_from_code(code),
            (None, Some(r)) => {
                convert::power_state(r.status.as_deref(), r.is_busy.unwrap_or(false))
            }
            (None, None) => PowerState::Unknown,
        };
        let has = |rel: &str| entity.link.iter().any(|l| l.rel == rel);
        let verdict = |has, needs_on| facet::verdict(has, state, owned, needs_on);
        let reconfigure = verdict(has(hardware::RECONFIGURE_REL), false);
        let insert = verdict(has(media::INSERT_REL), false);
        let eject = verdict(has(media::EJECT_REL), false);
        let tools = verdict(has(guest::INSTALL_TOOLS_REL), true);
        let boot_links = entity.boot_options.iter().flat_map(|b| &b.link);
        let boot = verdict(boot_links.map(|l| &l.rel).any(|r| r == "edit"), false);
        let count = cached.as_ref().and_then(|r| r.num_of_snapshots);
        let [snap_create, snap_revert, snap_delete] =
            snapshots::verdicts(&entity.link, state, count, owned);
        let mut set = convert::actions(&entity.link, state, owned)
            .with(baud_core::Action::EditNotes, reconfigure.clone())
            .with(baud_core::Action::Reconfigure, reconfigure)
            .with(baud_core::Action::InsertMedia, insert)
            .with(baud_core::Action::EjectMedia, eject)
            .with(baud_core::Action::InstallGuestTools, tools)
            .with(baud_core::Action::SnapshotCreate, snap_create)
            .with(baud_core::Action::SnapshotRevert, snap_revert)
            .with(baud_core::Action::SnapshotDelete, snap_delete)
            .with(baud_core::Action::EditBoot, boot.clone())
            .with(baud_core::Action::BootIntoSetup, boot)
            .with(
                baud_core::Action::Delete,
                provisioning::delete_verdict(&entity.link, state, entity.deployed),
            );
        // Deleting the last VM of a vApp deletes the vApp (`provisioning::removal`).
        set.deletes_group = cached.and_then(|r| r.container_name);
        Ok(set)
    }

    async fn power(&self, vm: &ObjectRef, op: PowerOp) -> Result<TaskHandle> {
        let path = format!("{}/{}", self.inner.vm_path(vm)?, convert::action_path(op));
        let task: TaskJson = self.inner.client.post(&path, None, "power").await?;
        Ok(self.inner.handle(&task, vm, None, op.label()))
    }

    async fn set_notes(&self, vm: &ObjectRef, notes: &str) -> Result<TaskHandle> {
        self.inner.set_notes(vm, notes).await
    }

    fn tasks(&self) -> &dyn Tasks {
        self
    }

    /// Polls all visible VMs in the configured VDC scope every `POLL`; the first poll sets
    /// the baseline.
    fn changes(&self) -> BoxStream<'static, Change> {
        baud_core::polling_feed(
            POLL,
            (self.inner.clone(), None),
            |(inner, _)| inner.client.is_closed(),
            |(inner, seen)| Box::pin(inner.poll(seen)),
        )
    }

    async fn logout(&self) -> Result<()> {
        self.inner.client.logout().await
    }

    fn consoles(&self) -> Option<&dyn Consoles> {
        Some(self)
    }

    fn leases(&self) -> Option<&dyn Leases> {
        Some(self)
    }

    fn hardware(&self) -> Option<&dyn baud_core::Hardware> {
        Some(self)
    }

    fn media(&self) -> Option<&dyn baud_core::Media> {
        Some(self)
    }

    fn network(&self) -> Option<&dyn baud_core::Networking> {
        Some(self)
    }

    fn boot(&self) -> Option<&dyn baud_core::Boot> {
        Some(self)
    }

    fn metrics(&self) -> Option<&dyn baud_core::Metrics> {
        Some(self)
    }

    fn snapshots(&self) -> Option<&dyn baud_core::Snapshots> {
        Some(self)
    }

    fn guest(&self) -> Option<&dyn baud_core::Guest> {
        Some(self)
    }

    fn provisioning(&self) -> Option<&dyn baud_core::Provisioning> {
        Some(self)
    }

    fn groups(&self) -> Option<&dyn baud_core::Groups> {
        Some(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl Tasks for VcdProvider {
    async fn get(&self, task: &TaskRef) -> Result<TaskInfo> {
        self.inner.task(&task.id).await
    }

    fn watch(&self, task: TaskRef) -> BoxStream<'static, Result<TaskInfo>> {
        let inner = self.inner.clone();
        let get = move || {
            let (inner, id) = (inner.clone(), task.id.clone());
            async move { inner.task(&id).await }
        };
        baud_core::poll_until_done(get, TASK_POLL)
    }

    async fn recent(&self, since: SystemTime) -> Result<Vec<TaskInfo>> {
        self.inner.own_tasks(since).await
    }

    async fn cancel(&self, task: &TaskRef) -> Result<()> {
        let path = format!("{}/action/cancel", convert::task_path(&task.id));
        self.inner.client.post_empty(&path, "cancel task").await
    }

    /// The query service filtered by object href (the VM and its vApp: VCD logs vApp power
    /// and lease changes on the vApp), console tickets left out. A record holds only the first
    /// line of a failure, so the newest `FULL_ERRORS` failed tasks are read for the rest.
    async fn for_object(
        &self,
        obj: &ObjectRef,
        parent: Option<&ObjectRef>,
        page: PageRequest,
    ) -> Result<Page<TaskInfo>> {
        let n: u32 = match &page.cursor {
            Some(c) => {
                c.0.parse()
                    .map_err(|_| Error::Protocol("bad cursor".into()))?
            }
            None => 1,
        };
        let size = page.size.unwrap_or(PAGE_SIZE).clamp(1, PAGE_SIZE);
        let base = &self.inner.client.base;
        let objects: Vec<String> = [Some(obj), parent]
            .into_iter()
            .flatten()
            .filter_map(|o| convert::object_href(base, o))
            .collect();
        if objects.is_empty() {
            return Err(Error::Invalid {
                message: "This isn't a Cloud Director VM or vApp".into(),
                ctx: ctx("task history"),
            });
        }
        let recs: model::TaskRecords = self
            .inner
            .client
            .get(
                &convert::task_query_path(&objects, n, size),
                "get task history",
            )
            .await?;
        let more = convert::has_next_page(n, size, recs.record.len(), recs.total);
        let conn = self.inner.info.conn;
        let mut items: Vec<TaskInfo> = recs
            .record
            .iter()
            .map(|r| convert::task_from_record(r, conn))
            .collect();
        let failed = items.iter_mut().filter(|t| t.state == TaskState::Failed);
        let full = failed.take(FULL_ERRORS).map(|t| async move {
            if let Ok(TaskInfo { error: Some(e), .. }) = self.inner.task(&t.r#ref.id).await {
                t.error = Some(e);
            }
        });
        futures::future::join_all(full).await;
        Ok(Page {
            items,
            next: more.then(|| Cursor((n + 1).to_string())),
            total: recs.total,
        })
    }
}

#[async_trait::async_trait]
impl Consoles for VcdProvider {
    async fn open(&self, vm: &ObjectRef) -> Result<ConsoleEndpoint> {
        let path = format!("{}/screen/action/acquireMksTicket", self.inner.vm_path(vm)?);
        let t: MksTicket = self
            .inner
            .client
            .post(&path, None, "console ticket")
            .await?;
        // The reply's host may already carry ":443"; the proxy path is "/<port>;<ticket>".
        let host = t.host.split(':').next().unwrap_or(&t.host);
        let url = format!("wss://{host}/{};{}", t.port, t.ticket.expose_secret());
        // A pin is for the API's host: a console proxy elsewhere needs a certificate the OS trusts.
        let api_host = self.inner.client.base.host_str().unwrap_or_default();
        Ok(ConsoleEndpoint::VmwareMks {
            url: SecretString::from(url),
            tls: self.inner.trust.for_host(host, api_host),
        })
    }
}

#[async_trait::async_trait]
impl Leases for VcdProvider {
    async fn get(&self, obj: &ObjectRef) -> Result<LeaseInfo> {
        let path = format!(
            "{}/leaseSettingsSection/",
            self.inner.vapp_path_for(obj).await?
        );
        let section: LeaseSection = self.inner.client.get(&path, "get lease").await?;
        Ok(convert::lease_info(&section))
    }

    /// Leases belong to the vApp, so renewing a VM renews its whole vApp.
    async fn renew(&self, obj: &ObjectRef, renewal: LeaseRenewal) -> Result<TaskHandle> {
        let vapp = self.inner.vapp_path_for(obj).await?;
        let task = self.inner.put_lease(&vapp, None, &renewal).await?;
        Ok(self.inner.handle(&task, obj, None, "Renew lease"))
    }
}
