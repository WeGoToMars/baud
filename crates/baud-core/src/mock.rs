//! An in-memory provider with a handful of believable VMs. Power operations finish at once
//! (unless a test asks for [`MockProvider::slow_tasks`]) and are announced on the change feed.
//! Used by the UI before real providers exist, by headless snapshots, and by tests of UI gating.
//!
//! Known limits: a slow task is announced Running on the feed and never ends there, and
//! `watch` yields a task's whole sequence at once, so a test can't keep a task running across a
//! second command. There is no session: calls still answer after `logout`.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::channel::mpsc;
use futures::stream::{self, BoxStream, StreamExt};

use crate::actions::{Action, ActionSet, DenyReason, Verdict};
use crate::console::ConsoleEndpoint;
use crate::error::{Error, ErrorCtx, Result};
use crate::hardware::{Hardware, HardwareConfig};
use crate::ids::{ConnectionId, ObjectRef};
use crate::media::{CdDrive, Media};
use crate::page::{Page, PageRequest};
use crate::provider::{
    Consoles, LeaseInfo, LeaseRenewal, Leases, PlatformKind, Principal, Provider, ProviderInfo,
};
use crate::task::{Change, ChangeHint, TaskHandle, TaskInfo, TaskRef, TaskState, Tasks};
use crate::vm::{PowerOp, PowerState, VmDetail, VmGroup, VmSummary};

mod boot;
mod demo;
mod groups;
mod guest;
mod hardware;
mod holds;
mod media;
mod metrics;
mod network;
mod notes;
mod provisioning;
mod snapshots;

pub use demo::demo_vms;
pub use groups::{DEMO_LEASE_LIMITS, DEMO_USERS};
pub use guest::{DEMO_SCREEN, TOOLS_INSTALLER};
pub use holds::{Call, Gate};
pub use notes::DEMO_NOTES;
pub use provisioning::DEMO_STORE;

/// The most VMs or tasks one page holds.
const PAGE_SIZE: u32 = 128;

/// When every demo VM was made, after the Unix epoch: 1 May 2026, 12:00 UTC.
pub const DEMO_CREATED: Duration = Duration::from_secs(1_777_636_800);

/// How long a renewed demo lease runs.
pub const DEMO_LEASE: Duration = Duration::from_secs(14 * 24 * 3600);

/// The demo's signed-in user, who starts every task the mock runs.
pub const DEMO_USER: &str = "demo";

struct Inner {
    vms: Vec<VmSummary>,
    tasks: Vec<TaskInfo>,
    subscribers: Option<Vec<mpsc::UnboundedSender<Change>>>,
    next_task: u64,
    /// Each VM's hardware, made up from its summary the first time it's asked for.
    hardware: HashMap<ObjectRef, HardwareConfig>,
    /// Each VM's CD/DVD drives, made up the first time they're asked for.
    media: HashMap<ObjectRef, Vec<CdDrive>>,
    /// Each VM's network adapters, made up the first time they're asked for (`mock/network.rs`).
    network: HashMap<ObjectRef, crate::network::NetworkConfig>,
    /// Each VM's boot options, made up the first time they're asked for (`mock/boot.rs`).
    boot: HashMap<ObjectRef, crate::boot::BootConfig>,
    /// Each VM's notes, once changed (`mock/notes.rs`).
    notes: HashMap<ObjectRef, String>,
    /// How many times the network adapters were read.
    nic_reads: u32,
    /// How many Running polls a task started now shows before it ends; 0 finishes it at once.
    slow_tasks: usize,
    /// The Running polls each slow task's watch yields.
    polls: HashMap<TaskRef, usize>,
    /// Removals aren't announced (see [`MockProvider::quiet_removals`]).
    quiet_removals: bool,
    /// See [`MockProvider::feed_shown`].
    feed_shown: Option<bool>,
}

pub struct MockProvider {
    info: ProviderInfo,
    inner: Arc<Mutex<Inner>>,
    /// Call counts and failure switch for the usage metrics (`mock/metrics.rs`).
    metrics: metrics::Knobs,
    /// Call counts and failure switch for the guest (`mock/guest.rs`).
    guest: guest::Knobs,
    /// Each VM's snapshots, call counts and failure switch (`mock/snapshots.rs`).
    snapshots: snapshots::Store,
    /// Calls a test has stopped at the door (`mock/holds.rs`).
    holds: holds::Holds,
    /// Uploaded ISOs and the failure switch for new VMs (`mock/provisioning.rs`).
    provisioning: provisioning::Store,
    /// What groups keep beyond their machines' summaries (`mock/groups.rs`).
    groups: groups::Store,
    console_endpoints: Mutex<HashMap<ObjectRef, ConsoleEndpoint>>,
}

impl MockProvider {
    /// A provider holding `vms` (their `ref.conn` should be `conn`).
    pub fn new(conn: ConnectionId, display_name: &str, vms: Vec<VmSummary>) -> Arc<Self> {
        Arc::new(Self {
            info: ProviderInfo {
                conn,
                kind: PlatformKind::Vcd, // Leases and owners: the demo plays a Cloud Director org.
                display_name: display_name.into(),
                product_version: "1.0".into(),
                principal: Principal {
                    name: DEMO_USER.into(),
                    realm: Some("Lab".into()),
                },
                owners: true,
            },
            inner: Arc::new(Mutex::new(Inner {
                vms,
                tasks: Vec::new(),
                subscribers: Some(Vec::new()),
                next_task: 1,
                hardware: HashMap::new(),
                media: HashMap::new(),
                network: HashMap::new(),
                boot: HashMap::new(),
                notes: HashMap::new(),
                nic_reads: 0,
                slow_tasks: 0,
                polls: HashMap::new(),
                quiet_removals: false,
                feed_shown: None,
            })),
            metrics: metrics::Knobs::default(),
            guest: guest::Knobs::default(),
            snapshots: snapshots::Store::default(),
            holds: holds::Holds::default(),
            provisioning: provisioning::Store::default(),
            groups: groups::Store::default(),
            console_endpoints: Mutex::default(),
        })
    }

    /// A provider pre-filled with [`demo_vms`].
    pub fn demo(conn: ConnectionId) -> Arc<Self> {
        Self::new(conn, "Demo lab", demo_vms(conn, SystemTime::now()))
    }

    /// Serves this endpoint the next time a running VM's console is opened.
    pub fn set_console_endpoint(&self, vm: &ObjectRef, endpoint: ConsoleEndpoint) {
        lock(&self.console_endpoints).insert(vm.clone(), endpoint);
    }

    fn ctx(op: &'static str) -> ErrorCtx {
        ErrorCtx::new(op)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    fn find(&self, vm: &ObjectRef) -> Result<VmSummary> {
        self.lock()
            .vms
            .iter()
            .find(|v| &v.r#ref == vm)
            .cloned()
            .ok_or(Error::NotFound {
                ctx: Self::ctx("find"),
            })
    }

    pub fn is_logged_out(&self) -> bool {
        self.lock().subscribers.is_none()
    }

    /// What [`crate::SHOWN`] said as the feed last delivered a change: `None` when it ran
    /// outside it.
    pub fn feed_shown(&self) -> Option<bool> {
        self.lock().feed_shown
    }

    /// Adds a task to the history as if the server had run it (older ones first), or replaces
    /// the one with its ref, without announcing it. Tests use it to show failures and long
    /// histories, and a task that moved on behind the app's back.
    pub fn add_past_task(&self, task: TaskInfo) {
        let mut inner = self.lock();
        match inner.tasks.iter_mut().find(|t| t.r#ref == task.r#ref) {
            Some(t) => *t = task,
            None => inner.tasks.push(task),
        }
    }

    /// Records a task on `vm` and announces it with `change` on the feed. The task has
    /// finished unless tasks are slow; then it's returned and announced Running.
    fn finish(
        inner: &mut Inner,
        vm: &ObjectRef,
        name: &str,
        operation: &str,
        change: Change,
    ) -> TaskInfo {
        inner.emit(change);
        Self::record_task(inner, vm, name, operation)
    }

    /// Records a task on `vm` (or a group) and announces it, as [`Self::finish`] does.
    fn record_task(inner: &mut Inner, vm: &ObjectRef, name: &str, operation: &str) -> TaskInfo {
        let id = inner.next_task;
        inner.next_task += 1;
        let now = SystemTime::now();
        let mut info = TaskInfo {
            r#ref: TaskRef {
                conn: vm.conn,
                id: format!("mock-task-{id}").into(),
            },
            operation: operation.into(),
            target: Some(vm.clone()),
            target_name: Some(name.into()),
            state: TaskState::Succeeded,
            progress: Some(100),
            started_at: Some(now),
            finished_at: Some(now),
            cancellable: false,
            error: None,
            noise: false,
            user: Some(DEMO_USER.into()),
        };
        inner.tasks.push(info.clone());
        if inner.slow_tasks > 0 {
            inner.polls.insert(info.r#ref.clone(), inner.slow_tasks);
            info = running(info);
        }
        inner.emit(Change::Task(info.clone()));
        info
    }
}

/// `task` as a poll sees it before it ends.
fn running(task: TaskInfo) -> TaskInfo {
    TaskInfo {
        state: TaskState::Running,
        progress: Some(0),
        finished_at: None,
        ..task
    }
}

fn after(state: PowerState, op: PowerOp) -> Option<PowerState> {
    use PowerOp as O;
    use PowerState as S;
    match (state, op) {
        (S::Off, O::On) => Some(S::On),
        (S::Suspended, O::On | O::Resume) => Some(S::On),
        (S::On, O::Off | O::Shutdown) => Some(S::Off),
        (S::On, O::Reboot | O::Reset) => Some(S::On),
        (S::On, O::Suspend) => Some(S::Suspended),
        _ => None,
    }
}

/// A mutex's value even if a test thread panicked while holding it.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a VM someone else owns is refused with.
fn owned_by_other() -> Verdict {
    Verdict::Denied(DenyReason::NoPermission {
        detail: Some("owned by someone else".into()),
    })
}

/// Refuses a VM someone else owns.
fn refuse_unowned(vm: &VmSummary, op: &'static str) -> Result<()> {
    match vm.owned_by_me {
        Some(false) => refuse(owned_by_other(), op),
        _ => Ok(()),
    }
}

/// A denied verdict as the error a call returns.
fn refuse(v: Verdict, op: &'static str) -> Result<()> {
    match v {
        Verdict::Denied(DenyReason::NoPermission { detail }) => Err(Error::Forbidden {
            detail,
            ctx: MockProvider::ctx(op),
        }),
        Verdict::Denied(other) => Err(Error::InvalidState {
            message: other.message(),
            ctx: MockProvider::ctx(op),
        }),
        _ => Ok(()),
    }
}

fn power_verdict(vm: &VmSummary, op: PowerOp) -> Verdict {
    let hint = match op {
        PowerOp::On => "The VM is already running",
        PowerOp::Resume => "The VM isn't suspended",
        _ => "The VM must be powered on",
    };
    if vm.owned_by_me == Some(false) {
        owned_by_other()
    } else if after(vm.power, op).is_some() {
        Verdict::Allowed
    } else {
        Verdict::Denied(DenyReason::WrongState { hint })
    }
}

#[async_trait::async_trait]
impl Provider for MockProvider {
    fn info(&self) -> &ProviderInfo {
        &self.info
    }

    async fn list_vms(&self, mine: bool) -> Result<Vec<VmSummary>> {
        self.reply(Call::ListVms, None, || -> Result<Vec<VmSummary>> {
            Ok(self
                .lock()
                .vms
                .iter()
                .filter(|v| v.listed(mine))
                .cloned()
                .collect())
        })
        .await
    }

    async fn get_vm(&self, vm: &ObjectRef) -> Result<VmDetail> {
        self.reply(Call::GetVm, Some(vm), || -> Result<VmDetail> {
            let summary = self.find(vm)?;
            Ok(VmDetail {
                facts: vec![("Platform".into(), "Demo".into())],
                summary,
                snapshots_count: Some(self.snapshot_count(vm) as u32),
                created_at: Some(SystemTime::UNIX_EPOCH + DEMO_CREATED),
                notes: self.notes(vm),
            })
        })
        .await
    }

    async fn allowed_actions(&self, obj: &ObjectRef) -> Result<ActionSet> {
        self.reply(Call::AllowedActions, Some(obj), || -> Result<ActionSet> {
            let vm = self.find(obj)?;
            // A vApp goes with its last machine, as on Cloud Director.
            let alone = |g: &VmGroup| {
                let vms = &self.lock().vms;
                vms.iter().filter(|v| v.group.as_ref() == Some(g)).count() == 1
            };
            let mut set = ActionSet {
                identity: self.identity(obj),
                revision: self.revision(obj),
                name: (self.revision(obj) != crate::actions::Revision::NotNeeded)
                    .then(|| vm.name.clone()),
                deletes_group: vm.group.clone().filter(alone).map(|g| g.name),
                ..ActionSet::default()
            };
            for op in PowerOp::ALL {
                set = set.with(Action::Power(op), power_verdict(&vm, op));
            }
            let console = if vm.power == PowerState::On {
                Verdict::Allowed
            } else {
                Verdict::Denied(DenyReason::WrongState {
                    hint: "The VM must be powered on",
                })
            };
            set = set.with(Action::OpenConsole, console);
            if vm.expiry.is_some() && vm.owned_by_me != Some(false) {
                set = set.with(Action::RenewLease, Verdict::Allowed);
            }
            let edit = reconfigure_verdict(&vm);
            let [create, revert, delete] = snapshots::verdicts(&vm, self.snapshot_count(obj));
            set = set
                .with(Action::Reconfigure, edit.clone())
                .with(Action::InsertMedia, edit.clone())
                .with(Action::EjectMedia, edit.clone())
                .with(Action::EditBoot, edit.clone())
                .with(Action::BootIntoSetup, edit)
                .with(Action::Delete, delete_verdict(&vm))
                .with(Action::InstallGuestTools, media::tools_verdict(&vm))
                .with(Action::EditNotes, notes::verdict(&vm))
                .with(Action::SnapshotCreate, create)
                .with(Action::SnapshotRevert, revert)
                .with(Action::SnapshotDelete, delete);
            Ok(set)
        })
        .await
    }

    async fn power(&self, vm: &ObjectRef, op: PowerOp) -> Result<TaskHandle> {
        let mut inner = self.lock();
        let Some(row) = inner.vms.iter_mut().find(|v| &v.r#ref == vm) else {
            return Err(Error::NotFound {
                ctx: Self::ctx("power"),
            });
        };
        refuse(power_verdict(row, op), "power")?;
        let next = after(row.power, op).expect("an allowed op changes the power state");
        // A cold start or restart runs the firmware; resuming doesn't.
        let boots = next == PowerState::On && row.power != PowerState::Suspended;
        row.power = next;
        row.fetched_at = SystemTime::now();
        let name = row.name.clone();
        if boots {
            boot::booted(&mut inner, vm);
        }
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Power(next),
        };
        let info = Self::finish(&mut inner, vm, &name, op.label(), change);
        Ok(TaskHandle { info })
    }

    async fn set_notes(&self, vm: &ObjectRef, notes: &str) -> Result<TaskHandle> {
        self.reply(Call::SetNotes, Some(vm), || self.write_notes(vm, notes))
            .await
    }

    fn tasks(&self) -> &dyn Tasks {
        self
    }

    fn changes(&self) -> BoxStream<'static, Change> {
        let (tx, rx) = mpsc::unbounded();
        if let Some(subscribers) = &mut self.lock().subscribers {
            subscribers.push(tx);
        }
        let inner = Arc::downgrade(&self.inner);
        rx.take_while(move |_| {
            let active = inner.upgrade().is_some_and(|inner| {
                let mut inner = lock(&inner);
                inner.feed_shown = crate::SHOWN.try_with(|shown| *shown.borrow()).ok();
                inner.subscribers.is_some()
            });
            std::future::ready(active)
        })
        .boxed()
    }

    async fn logout(&self) -> Result<()> {
        self.reply(Call::Logout, None, || ()).await;
        self.lock().subscribers = None;
        Ok(())
    }

    fn consoles(&self) -> Option<&dyn Consoles> {
        Some(self)
    }

    fn leases(&self) -> Option<&dyn Leases> {
        Some(self)
    }

    fn hardware(&self) -> Option<&dyn Hardware> {
        Some(self)
    }

    fn media(&self) -> Option<&dyn Media> {
        Some(self)
    }

    fn snapshots(&self) -> Option<&dyn crate::provider::Snapshots> {
        Some(self)
    }

    fn network(&self) -> Option<&dyn crate::network::Networking> {
        Some(self)
    }

    fn boot(&self) -> Option<&dyn crate::boot::Boot> {
        Some(self)
    }

    fn metrics(&self) -> Option<&dyn crate::metrics::Metrics> {
        Some(self)
    }

    fn provisioning(&self) -> Option<&dyn crate::provisioning::Provisioning> {
        Some(self)
    }

    fn guest(&self) -> Option<&dyn crate::guest::Guest> {
        Some(self)
    }

    fn groups(&self) -> Option<&dyn crate::groups::Groups> {
        Some(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl Tasks for MockProvider {
    async fn get(&self, task: &TaskRef) -> Result<TaskInfo> {
        self.lock()
            .tasks
            .iter()
            .find(|t| &t.r#ref == task)
            .cloned()
            .ok_or(Error::NotFound {
                ctx: Self::ctx("task"),
            })
    }

    fn watch(&self, task: TaskRef) -> BoxStream<'static, Result<TaskInfo>> {
        let inner = self.lock();
        let Some(done) = inner.tasks.iter().find(|t| t.r#ref == task).cloned() else {
            return stream::empty().boxed();
        };
        let polls = inner.polls.get(&task).copied().unwrap_or(0);
        let updates = std::iter::repeat_n(running(done.clone()), polls);
        stream::iter(updates.chain([done]).map(Ok)).boxed()
    }

    /// The tasks [`DEMO_USER`] started, running or finished since `since`, newest first.
    async fn recent(&self, since: SystemTime) -> Result<Vec<TaskInfo>> {
        self.reply(Call::RecentTasks, None, || {
            let inner = self.lock();
            let mine = |t: &&TaskInfo| t.user.as_deref() == Some(DEMO_USER) && !t.noise;
            let recent =
                |t: &&TaskInfo| !t.state.is_terminal() || t.finished_at.is_none_or(|f| f >= since);
            let mut tasks: Vec<TaskInfo> = inner
                .tasks
                .iter()
                .filter(mine)
                .filter(recent)
                .cloned()
                .collect();
            tasks.sort_by_key(|t| std::cmp::Reverse(t.started_at));
            Ok(tasks)
        })
        .await
    }

    /// Stops a running task that says it can be canceled; anything else is refused.
    async fn cancel(&self, task: &TaskRef) -> Result<()> {
        self.reply(Call::CancelTask, None, || {
            let mut inner = self.lock();
            let t = inner.tasks.iter_mut().find(|t| &t.r#ref == task);
            let Some(t) = t.filter(|t| t.cancellable && !t.state.is_terminal()) else {
                return Err(Error::InvalidState {
                    message: "The task has already finished".into(),
                    ctx: Self::ctx("cancel task"),
                });
            };
            t.state = TaskState::Canceled;
            t.cancellable = false;
            t.finished_at = Some(SystemTime::now());
            Ok(())
        })
        .await
    }

    /// Pages by offset, newest first.
    async fn for_object(
        &self,
        obj: &ObjectRef,
        parent: Option<&ObjectRef>,
        page: PageRequest,
    ) -> Result<Page<TaskInfo>> {
        self.reply(
            Call::TaskHistory,
            Some(obj),
            || -> Result<Page<TaskInfo>> {
                let ours = |t: &TaskInfo| {
                    t.target
                        .as_ref()
                        .is_some_and(|x| x == obj || Some(x) == parent)
                };
                let all: Vec<TaskInfo> = self
                    .lock()
                    .tasks
                    .iter()
                    .rev()
                    .filter(|t| ours(t) && !t.noise)
                    .cloned()
                    .collect();
                let at: usize = page.cursor.and_then(|c| c.0.parse().ok()).unwrap_or(0);
                let size = page.size.unwrap_or(PAGE_SIZE).clamp(1, PAGE_SIZE) as usize;
                let items: Vec<TaskInfo> = all.iter().skip(at).take(size).cloned().collect();
                let end = at + items.len();
                let next = (end < all.len()).then(|| crate::page::Cursor(end.to_string()));
                Ok(Page {
                    items,
                    next,
                    total: Some(all.len() as u64),
                })
            },
        )
        .await
    }
}

/// Every VM with an expiry has a renewable [`DEMO_LEASE`]-long runtime lease.
#[async_trait::async_trait]
impl Leases for MockProvider {
    async fn get(&self, obj: &ObjectRef) -> Result<LeaseInfo> {
        let vm = self.find(obj)?;
        let (runtime, storage) = self.lease_lengths(vm.group.as_ref());
        Ok(LeaseInfo {
            runtime_expires_at: vm.expiry.map(|e| e.at),
            storage_expires_at: None,
            runtime_lease: Some(runtime),
            storage_lease: storage,
        })
    }

    async fn renew(&self, obj: &ObjectRef, renewal: LeaseRenewal) -> Result<TaskHandle> {
        let mut inner = self.lock();
        let Some(row) = inner.vms.iter().find(|v| &v.r#ref == obj) else {
            return Err(Error::NotFound {
                ctx: Self::ctx("renew lease"),
            });
        };
        refuse_unowned(row, "renew lease")?;
        if row.expiry.is_none() {
            return Err(Error::InvalidState {
                message: "This VM has no lease".into(),
                ctx: Self::ctx("renew lease"),
            });
        }
        let name = row.name.clone();
        let group = row.group.as_ref().map(|g| g.r#ref.clone());
        let now = SystemTime::now();
        let at = now + renewal.runtime_lease.unwrap_or(DEMO_LEASE);
        // The VMs of a vApp share its lease.
        let mut changes = Vec::new();
        let in_group = |v: &VmSummary| v.group.as_ref().map(|g| &g.r#ref) == group.as_ref();
        let shares = |v: &VmSummary| &v.r#ref == obj || group.is_some() && in_group(v);
        for v in inner.vms.iter_mut().filter(|v| shares(v)) {
            if let Some(expiry) = v.expiry.as_mut() {
                expiry.at = at;
                v.fetched_at = now;
                let hint = ChangeHint::Summary(Box::new(v.clone()));
                changes.push(Change::Upsert {
                    obj: v.r#ref.clone(),
                    hint,
                });
            }
        }
        let change = changes.pop().expect("the VM renewed");
        for other in changes {
            inner.emit(other);
        }
        let info = Self::finish(&mut inner, obj, &name, "Renew lease", change);
        Ok(TaskHandle { info })
    }
}

/// A fake VNC endpoint for running VMs.
#[async_trait::async_trait]
impl Consoles for MockProvider {
    async fn open(&self, vm: &ObjectRef) -> Result<ConsoleEndpoint> {
        self.reply(
            Call::ConsoleTicket,
            Some(vm),
            || -> Result<ConsoleEndpoint> {
                let summary = self.find(vm)?;
                if summary.power != PowerState::On {
                    return Err(Error::InvalidState {
                        message: "The VM must be powered on".into(),
                        ctx: Self::ctx("console"),
                    });
                }
                if let Some(endpoint) = lock(&self.console_endpoints).remove(vm) {
                    return Ok(endpoint);
                }
                Ok(ConsoleEndpoint::Vnc {
                    url: format!("wss://demo.invalid/console/{}", vm.id).into(),
                    password: None,
                    headers: Vec::new(),
                    tls: crate::console::Trust::WebPki,
                })
            },
        )
        .await
    }
}

fn delete_verdict(vm: &VmSummary) -> Verdict {
    if vm.owned_by_me == Some(false) {
        owned_by_other()
    } else if vm.power != PowerState::Off {
        Verdict::Denied(DenyReason::WrongState {
            hint: crate::provisioning::DELETE_NEEDS_OFF,
        })
    } else {
        Verdict::Allowed
    }
}

/// Changing a VM's hardware, media or boot options.
fn reconfigure_verdict(vm: &VmSummary) -> Verdict {
    if vm.owned_by_me == Some(false) {
        owned_by_other()
    } else if vm.power == PowerState::Suspended {
        Verdict::Denied(DenyReason::WrongState {
            hint: "Resume or power off the VM first",
        })
    } else {
        Verdict::Allowed
    }
}
