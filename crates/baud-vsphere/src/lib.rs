//! vSphere provider: one implementation for vCenter and standalone ESXi.
//!
//! **Wire protocol: the VIM API (vim25) over SOAP at `/sdk`, hand-written on reqwest and
//! quick-xml.** Why:
//! - vCenter and ESXi both serve it, in every version worth supporting. The Automation REST
//!   API (`/api`) is vCenter-only and lacks privileges checks, PropertyCollector push, the
//!   snapshot tree and `AcquireTicket`.
//! - VI/JSON (`/sdk/vim25/{release}/…`) is the same object model as JSON, but only on 8.0U1
//!   and later, and vcsim (the only server we can test against) answers 404 for it. It would
//!   be a second, untested path. The calls here map one-to-one onto VI/JSON if it's ever wanted.
//! - `vim_rs` (Apache-2.0, 0.7, one maintainer) generates the whole VIM type tree, a 4 MB
//!   crate, for the ~25 methods we use. A small owned XML tree (`xml.rs`) plus request bodies
//!   built from strings (`vim.rs`) is less to trust and builds in seconds.
//!
//! Behaviour:
//! - `about.apiType` tells vCenter (`VirtualCenter`) from ESXi (`HostAgent`). Cloning,
//!   templates and migration are vCenter-only; a free ESXi license (read-only API) is detected
//!   at login and every write is refused up front with a clear reason.
//! - Lists read a `ContainerView` of every VM with `RetrievePropertiesEx`, paged by the
//!   server's token. Permissions come from `HasPrivilegeOnEntities` plus the VM's state and
//!   `disabledMethod`.
//! - The change feed is a private `PropertyCollector` with `WaitForUpdatesEx` (long poll)
//!   over the same VM properties and `TaskManager.recentTask`.
//! - Ids are MoRefs (`vm-42`, `task-7`, `snapshot-3`), scoped by the connection.

mod client;
mod console;
mod convert;
mod feed;
mod guest;
mod hardware;
#[cfg(all(test, feature = "lab"))]
mod lab;
mod metrics;
mod network;
mod notes;
mod provision;
#[cfg(test)]
mod session_tests;
mod tasks;
mod vim;
mod xml;

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use baud_core::tuning::VSPHERE_PAGE;
use baud_core::{
    Action, ActionSet, Change, ConnectionId, Consoles, Error, ObjectKind, ObjectRef, PlatformKind,
    PowerOp, Provider, ProviderInfo, Result, Snapshot, SnapshotFeatures, SnapshotSpec, Snapshots,
    TaskHandle, TaskInfo, TaskRef, TaskState, Tasks, Trust, Verdict, VmDetail, VmSummary,
};
use futures::stream::BoxStream;
use secrecy::SecretString;
use url::Url;

use crate::client::{Client, Login};
use crate::convert::{Platform, ServiceContent, VmRecord, ctx};
use crate::vim::{MoRef, ObjSpec, PropSpec};
use crate::xml::Node;
use feed::feed;

pub use console::console_from_clone_ticket;

pub struct VsphereConfig {
    pub conn: ConnectionId,
    /// `https://vcenter.example/` or `https://esxi.example/`; the path is ignored.
    pub endpoint: Url,
    /// `administrator@vsphere.local`, `DOMAIN\user` or, on ESXi, `root`.
    pub user: String,
    pub password: SecretString,
    /// The usual self-signed certificate needs a pin (see `baud_net::probe_fingerprint`).
    pub tls: Trust,
}

struct Inner {
    client: Client,
    sc: ServiceContent,
    info: ProviderInfo,
    platform: Platform,
    /// On ESXi: the vCenter that manages this host (`summary.managementServerIp`).
    managed_by: Option<String>,
    /// The server as configured: consoles on its host reuse its trust, and datastore
    /// uploads go to its `/folder`.
    endpoint: Url,
    /// How the API connection trusts the server; consoles on the same host reuse it.
    trust: Trust,
    /// The VM `ContainerView` used by lists, with the login generation that created it.
    view: tokio::sync::Mutex<Option<(u64, MoRef)>>,
    /// Host MoRef → breadcrumb (`[cluster, host]`).
    hosts: Mutex<HashMap<String, Vec<String>>>,
    /// Last seen properties per VM MoRef: names for tasks, state for actions.
    cache: Mutex<HashMap<String, VmRecord>>,
    /// Finished stand-ins for guest shutdown/reboot, which aren't server tasks.
    sync_tasks: Mutex<HashMap<String, TaskInfo>>,
    sync_seq: AtomicU64,
    /// The session's user as tasks name them: `root`, `VSPHERE.LOCAL\Administrator`.
    user: String,
    /// `TaskManager.recentTask` as the change feed last saw it, by task: every running task.
    feed_tasks: Mutex<HashMap<String, TaskInfo>>,
}

pub struct VsphereProvider {
    inner: Arc<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Logs in and returns a ready provider. Call [`Provider::logout`] when done.
pub async fn connect(cfg: VsphereConfig) -> Result<Arc<VsphereProvider>> {
    let trust = cfg.tls;
    let client = Client::new(
        &cfg.endpoint,
        &trust,
        Login::Password {
            user: cfg.user.clone(),
            password: cfg.password,
        },
    )?;
    let sc = client
        .service_content()
        .await
        .map_err(|e| e.at_sign_in("vCenter or ESXi"))?;
    let session = client.login().await?;
    let vcenter = sc.about.is_vcenter();

    let mut inner = Inner {
        client,
        info: ProviderInfo {
            conn: cfg.conn,
            kind: PlatformKind::Vsphere,
            display_name: String::new(),
            product_version: format!(
                "{} {} (build {})",
                sc.about.name, sc.about.version, sc.about.build
            ),
            principal: convert::principal(&session.user_name),
            owners: false,
        },
        platform: Platform {
            vcenter,
            read_only: None,
        },
        managed_by: None,
        endpoint: cfg.endpoint.clone(),
        trust,
        sc,
        view: Default::default(),
        hosts: Default::default(),
        cache: Default::default(),
        sync_tasks: Default::default(),
        sync_seq: AtomicU64::new(0),
        user: session.user_name.clone(),
        feed_tasks: Default::default(),
    };

    let managed_by = inner.refresh_hosts().await.unwrap_or(None);
    if !vcenter {
        inner.managed_by = managed_by;
        inner.platform.read_only = inner.license_read_only().await;
    }

    let host = cfg.endpoint.host_str().unwrap_or("vsphere");
    let user = &inner.info.principal.name;
    inner.info.display_name = if vcenter {
        format!("{user} @ {host}")
    } else {
        format!("{user} @ {host} (ESXi)")
    };
    Ok(Arc::new(VsphereProvider {
        inner: Arc::new(inner),
    }))
}

fn vm_moref(obj: &ObjectRef) -> Result<MoRef> {
    match obj.kind {
        ObjectKind::Vm if !obj.id.as_str().is_empty() => {
            Ok(MoRef::new("VirtualMachine", obj.id.as_str()))
        }
        _ => Err(Error::Invalid {
            message: "not a vSphere VM".into(),
            ctx: ctx("vm"),
        }),
    }
}

fn snapshot_moref(obj: &ObjectRef) -> Result<MoRef> {
    match obj.kind {
        ObjectKind::Snapshot if !obj.id.as_str().is_empty() => {
            Ok(MoRef::new("VirtualMachineSnapshot", obj.id.as_str()))
        }
        _ => Err(Error::Invalid {
            message: "not a vSphere snapshot".into(),
            ctx: ctx("snapshot"),
        }),
    }
}

fn first_prop<'a>(resp: &'a Node, name: &str) -> Option<Option<&'a Node>> {
    let rv = resp.child("returnval")?;
    let objects = rv.child("objects")?;
    Some(
        objects
            .children("propSet")
            .find(|p| p.text_of("name") == Some(name))
            .and_then(|p| p.child("val")),
    )
}

impl Inner {
    fn conn(&self) -> ConnectionId {
        self.info.conn
    }

    async fn retrieve(&self, spec: &str, max: Option<u32>, op: &'static str) -> Result<Node> {
        self.client
            .call(
                &vim::retrieve_properties(&self.sc.property_collector, spec, max),
                op,
            )
            .await
    }

    async fn create_view(&self, types: &[&str]) -> Result<MoRef> {
        let body = vim::create_container_view(&self.sc.view_manager, &self.sc.root_folder, types);
        let resp = self.client.call(&body, "create view").await?;
        resp.child("returnval")
            .and_then(convert::moref)
            .ok_or_else(|| Error::Protocol("view reply had no MoRef".into()))
    }

    async fn destroy(&self, body: String) {
        self.client.cleanup(&body).await;
    }

    /// The list's VM view; recreated after a re-login, which drops session objects.
    async fn vm_view(&self, fresh: bool) -> Result<MoRef> {
        let mut guard = self.view.lock().await;
        let generation = self.client.generation();
        if !fresh
            && let Some((g, v)) = guard.as_ref()
            && *g == generation
        {
            return Ok(v.clone());
        }
        let view = self.create_view(&["VirtualMachine"]).await?;
        *guard = Some((self.client.generation(), view.clone()));
        Ok(view)
    }

    /// Every VM and template, through every server page. A paging token is good only for the
    /// login that made it, so signing in again midway starts the listing over, once.
    async fn all_vms(&self) -> Result<Vec<VmSummary>> {
        'list: for attempt in 0..2 {
            let mut resp = self.first_page().await?;
            let generation = self.client.generation();
            let mut records = Vec::new();
            loop {
                let (objs, token) = convert::retrieve_result(&resp);
                records.extend(objs.iter().map(VmRecord::from_props));
                let Some(token) = token else {
                    return Ok(self.summaries(records).await);
                };
                let next = vim::continue_retrieve(&self.sc.property_collector, &token);
                let got = self.client.call(&next, "list vms").await;
                if attempt == 0 && self.client.generation() != generation {
                    continue 'list;
                }
                resp = got?;
            }
        }
        unreachable!("the second attempt returns")
    }

    async fn first_page(&self) -> Result<Node> {
        for attempt in 0..2 {
            let view = self.vm_view(attempt > 0).await?;
            let spec = vim::filter_spec(
                &[PropSpec {
                    kind: "VirtualMachine",
                    paths: convert::LIST_PROPS,
                }],
                &[ObjSpec::View(&view)],
            );
            match self.retrieve(&spec, Some(VSPHERE_PAGE), "list vms").await {
                Err(Error::NotFound { .. }) if attempt == 0 => continue,
                other => return other,
            }
        }
        unreachable!("the second attempt returns")
    }

    /// Reads host and cluster names for breadcrumbs. Returns the first host's managing vCenter
    /// (only meaningful on standalone ESXi).
    async fn refresh_hosts(&self) -> Result<Option<String>> {
        let view = self
            .create_view(&["HostSystem", "ClusterComputeResource"])
            .await?;
        let spec = vim::filter_spec(
            &[
                PropSpec {
                    kind: "HostSystem",
                    paths: &["name", "parent", "summary.managementServerIp"],
                },
                PropSpec {
                    kind: "ClusterComputeResource",
                    paths: &["name"],
                },
            ],
            &[ObjSpec::View(&view)],
        );
        let resp = self.retrieve(&spec, None, "list hosts").await;
        self.destroy(vim::destroy_view(&view)).await;
        let resp = resp?;
        let (objs, _) = convert::retrieve_result(&resp);
        let managed_by = objs
            .iter()
            .filter(|o| o.obj.kind == "HostSystem")
            .flat_map(|o| o.props.iter())
            .find(|(k, _)| *k == "summary.managementServerIp")
            .and_then(|(_, v)| v.map(|n| n.text.trim().to_owned()))
            .filter(|s| !s.is_empty());
        *lock(&self.hosts) = convert::host_locations(&objs);
        Ok(managed_by)
    }

    async fn license_read_only(&self) -> Option<String> {
        let lm = self.sc.license_manager.as_ref()?;
        let spec = vim::filter_spec(
            &[PropSpec {
                kind: "LicenseManager",
                paths: &["licenses"],
            }],
            &[ObjSpec::One(lm)],
        );
        let resp = self.retrieve(&spec, None, "get licenses").await.ok()?;
        convert::read_only_license(first_prop(&resp, "licenses")?)
    }

    fn location(&self, r: &VmRecord) -> Vec<String> {
        r.host
            .as_ref()
            .and_then(|h| lock(&self.hosts).get(h).cloned())
            .unwrap_or_default()
    }

    fn summary(&self, r: &VmRecord) -> VmSummary {
        convert::summary(r, self.conn(), self.location(r), SystemTime::now())
    }

    fn name_of(&self, id: &str) -> Option<String> {
        lock(&self.cache).get(id).and_then(|r| r.name.clone())
    }

    /// Records into summaries, refreshing host names first if a VM sits on an unknown host.
    async fn summaries(&self, records: Vec<VmRecord>) -> Vec<VmSummary> {
        let unknown_host = {
            let hosts = lock(&self.hosts);
            records
                .iter()
                .any(|r| r.host.as_ref().is_some_and(|h| !hosts.contains_key(h)))
        };
        if unknown_host && self.refresh_hosts().await.is_err() {
            tracing::warn!("vSphere host refresh failed");
        }
        let mut cache = lock(&self.cache);
        records
            .into_iter()
            .map(|r| {
                let s = self.summary(&r);
                cache.insert(r.id.clone(), r);
                s
            })
            .collect()
    }

    async fn vm_record(
        &self,
        vm: &ObjectRef,
        paths: &[&str],
        op: &'static str,
    ) -> Result<VmRecord> {
        let m = vm_moref(vm)?;
        let spec = vim::filter_spec(
            &[PropSpec {
                kind: "VirtualMachine",
                paths,
            }],
            &[ObjSpec::One(&m)],
        );
        let resp = self.retrieve(&spec, None, op).await?;
        let (objs, _) = convert::retrieve_result(&resp);
        let rec = objs
            .first()
            .map(VmRecord::from_props)
            .ok_or(Error::NotFound { ctx: ctx(op) })?;
        lock(&self.cache).insert(rec.id.clone(), rec.clone());
        Ok(rec)
    }

    /// Which of `privs` the user holds on `entity`; `None` when the server won't say.
    async fn privileges(&self, entity: &MoRef, privs: &[&str]) -> Option<HashMap<String, bool>> {
        let am = self.sc.authorization_manager.as_ref()?;
        let body = |key: &str| vim::has_privilege_on_entities(am, &[entity], key, privs);
        let resp = self.client.call_as_session(body, "get privileges").await;
        let resp = resp.ok()?;
        Some(convert::privileges(&resp))
    }

    async fn task_info(&self, id: &str) -> Result<TaskInfo> {
        if let Some(t) = lock(&self.sync_tasks).get(id) {
            return Ok(t.clone());
        }
        let task = MoRef::new("Task", id);
        let spec = vim::filter_spec(
            &[PropSpec {
                kind: "Task",
                paths: &["info"],
            }],
            &[ObjSpec::One(&task)],
        );
        let resp = self.retrieve(&spec, None, "get task").await?;
        let info = first_prop(&resp, "info").flatten().ok_or(Error::NotFound {
            ctx: ctx("get task"),
        })?;
        self.convert_task(info)
            .ok_or_else(|| Error::Protocol("unreadable task".into()))
    }

    fn convert_task(&self, info: &Node) -> Option<TaskInfo> {
        let name = info
            .child("entity")
            .and_then(convert::moref)
            .filter(|m| m.kind == "VirtualMachine")
            .and_then(|m| self.name_of(&m.value));
        convert::task(info, self.conn(), name)
    }

    /// A reply carrying a Task MoRef → a handle with the task's current state.
    async fn task_handle(
        &self,
        resp: &Node,
        label: &str,
        target: Option<&ObjectRef>,
    ) -> Result<TaskHandle> {
        let task = resp
            .child("returnval")
            .and_then(convert::moref)
            .ok_or_else(|| Error::Protocol("the reply had no task".into()))?;
        let mut info = match self.task_info(&task.value).await {
            Ok(i) => i,
            // The task exists even if we couldn't read it yet; the watch will catch up.
            Err(_) => TaskInfo {
                r#ref: TaskRef {
                    conn: self.conn(),
                    id: task.value.as_str().into(),
                },
                operation: String::new(),
                target: target.cloned(),
                target_name: None,
                state: TaskState::Queued,
                progress: None,
                started_at: Some(SystemTime::now()),
                finished_at: None,
                cancellable: false,
                error: None,
                noise: false,
                user: Some(self.user.clone()),
            },
        };
        info.operation = label.into();
        if info.target_name.is_none() {
            info.target_name = target.and_then(|t| self.name_of(t.id.as_str()));
        }
        Ok(TaskHandle { info })
    }

    /// A finished stand-in task for a call that isn't a task (`convert::sync_task`), kept so
    /// `Tasks::get` finds it.
    fn sync_handle(&self, operation: &str, vm: &ObjectRef) -> TaskHandle {
        let id = format!("sync-{}", self.sync_seq.fetch_add(1, Ordering::Relaxed) + 1);
        let info = convert::sync_task(
            self.conn(),
            id.clone(),
            operation,
            vm.clone(),
            self.name_of(vm.id.as_str()),
        );
        lock(&self.sync_tasks).insert(id, info.clone());
        TaskHandle { info }
    }

    fn writable(&self, what: &'static str) -> Result<()> {
        match self.platform.read_only {
            Some(_) => Err(Error::Unsupported { what }),
            None => Ok(()),
        }
    }
}

impl VsphereProvider {
    /// On a standalone ESXi host that a vCenter manages: that vCenter's address. The UI
    /// suggests adding that vCenter instead; changes made here confuse it.
    pub fn managing_vcenter(&self) -> Option<&str> {
        self.inner.managed_by.as_deref()
    }
}

#[async_trait::async_trait]
impl Provider for VsphereProvider {
    fn info(&self) -> &ProviderInfo {
        &self.inner.info
    }

    async fn list_vms(&self, mine: bool) -> Result<Vec<VmSummary>> {
        let all = self.inner.all_vms().await?;
        Ok(all.into_iter().filter(|s| s.listed(mine)).collect())
    }

    async fn get_vm(&self, vm: &ObjectRef) -> Result<VmDetail> {
        // The snapshot count is for the About section, as the other platforms give it.
        let (rec, snaps) = futures::join!(
            self.inner.vm_record(vm, convert::DETAIL_PROPS, "get vm"),
            Snapshots::list(self, vm)
        );
        let rec = rec?;
        let summary = self.inner.summaries(vec![rec.clone()]).await;
        let summary = summary
            .into_iter()
            .next()
            .ok_or(Error::NotFound { ctx: ctx("get vm") })?;
        Ok(VmDetail {
            summary,
            snapshots_count: snaps.ok().map(|s| s.len() as u32),
            created_at: rec.created,
            notes: rec.annotation.clone(),
            facts: convert::facts(&rec, &self.inner.sc.about),
        })
    }

    async fn allowed_actions(&self, obj: &ObjectRef) -> Result<ActionSet> {
        let m = vm_moref(obj)?;
        let (rec, privs) = futures::join!(
            self.inner.vm_record(obj, convert::DETAIL_PROPS, "get vm"),
            self.inner.privileges(&m, convert::CHECKED_PRIVILEGES)
        );
        let rec = rec?;
        let set = convert::actions(&rec, privs.as_ref(), &self.inner.platform);
        // Destroy also needs the privilege on the VM's folder or vApp; asked only when that decides it.
        if set.verdict(Action::Delete) == Verdict::Allowed
            && let Some(parent) = rec.parent_entity()
            && let Some(p) = self
                .inner
                .privileges(&parent, &[convert::PRIV_DELETE])
                .await
            && p.get(convert::PRIV_DELETE) == Some(&false)
        {
            return Ok(set.with(Action::Delete, convert::parent_denies_delete(&parent)));
        }
        Ok(set)
    }

    /// Hard operations are VIM tasks. Guest shutdown and reboot only ask VMware Tools and
    /// return at once, so they get a finished stand-in task; the feed shows the power change.
    async fn power(&self, vm: &ObjectRef, op: PowerOp) -> Result<TaskHandle> {
        let inner = &self.inner;
        inner.writable("power operations")?;
        let m = vm_moref(vm)?;
        let (method, is_task) = convert::power_method(op);
        let resp = inner.client.call(&vim::simple(method, &m), "power").await?;
        if is_task {
            return inner.task_handle(&resp, op.label(), Some(vm)).await;
        }
        Ok(inner.sync_handle(op.label(), vm))
    }

    async fn set_notes(&self, vm: &ObjectRef, notes: &str) -> Result<TaskHandle> {
        self.inner.set_notes(vm, notes).await
    }

    fn tasks(&self) -> &dyn Tasks {
        self
    }

    fn changes(&self) -> BoxStream<'static, Change> {
        feed(self.inner.clone())
    }

    async fn logout(&self) -> Result<()> {
        let inner = &self.inner;
        if let Some((_, view)) = inner.view.lock().await.take() {
            inner.destroy(vim::destroy_view(&view)).await;
        }
        inner.client.logout().await
    }

    fn snapshots(&self) -> Option<&dyn Snapshots> {
        Some(self)
    }

    fn consoles(&self) -> Option<&dyn Consoles> {
        Some(self)
    }

    fn metrics(&self) -> Option<&dyn baud_core::Metrics> {
        Some(self)
    }

    fn network(&self) -> Option<&dyn baud_core::Networking> {
        Some(self)
    }

    fn guest(&self) -> Option<&dyn baud_core::Guest> {
        Some(self)
    }

    fn hardware(&self) -> Option<&dyn baud_core::Hardware> {
        Some(self)
    }

    /// Not on a read-only (free) ESXi host: its API refuses every change.
    fn provisioning(&self) -> Option<&dyn baud_core::Provisioning> {
        self.inner
            .platform
            .read_only
            .is_none()
            .then_some(self as &dyn baud_core::Provisioning)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl Snapshots for VsphereProvider {
    fn features(&self) -> SnapshotFeatures {
        SnapshotFeatures::FULL
    }

    async fn list(&self, vm: &ObjectRef) -> Result<Vec<Snapshot>> {
        let m = vm_moref(vm)?;
        let spec = vim::filter_spec(
            &[PropSpec {
                kind: "VirtualMachine",
                paths: &["snapshot"],
            }],
            &[ObjSpec::One(&m)],
        );
        let resp = self.inner.retrieve(&spec, None, "list snapshots").await?;
        Ok(convert::snapshots(
            first_prop(&resp, "snapshot").flatten(),
            self.inner.conn(),
        ))
    }

    async fn create(&self, vm: &ObjectRef, spec: SnapshotSpec) -> Result<TaskHandle> {
        self.inner.writable("snapshots")?;
        let m = vm_moref(vm)?;
        let body = vim::create_snapshot(
            &m,
            &spec.name,
            spec.description.as_deref(),
            spec.memory,
            spec.quiesce,
        );
        let resp = self.inner.client.call(&body, "create snapshot").await?;
        self.inner
            .task_handle(&resp, "Create snapshot", Some(vm))
            .await
    }

    async fn revert(&self, snapshot: &ObjectRef) -> Result<TaskHandle> {
        self.inner.writable("snapshots")?;
        let s = snapshot_moref(snapshot)?;
        let resp = self
            .inner
            .client
            .call(&vim::simple("RevertToSnapshot_Task", &s), "revert snapshot")
            .await?;
        self.inner
            .task_handle(&resp, "Revert to snapshot", None)
            .await
    }

    async fn delete(&self, snapshot: &ObjectRef, children: bool) -> Result<TaskHandle> {
        self.inner.writable("snapshots")?;
        let s = snapshot_moref(snapshot)?;
        let resp = self
            .inner
            .client
            .call(&vim::remove_snapshot(&s, children), "delete snapshot")
            .await?;
        self.inner.task_handle(&resp, "Delete snapshot", None).await
    }
}
