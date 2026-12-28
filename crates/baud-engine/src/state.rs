use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use baud_core::tuning::{PERMISSIONS_FRESH, SNAPSHOTS_FRESH};
use baud_core::{
    ActionSet, AuthError, BootConfig, CdDrive, ConnectionId, Error, GuestStatus, LeaseInfo,
    NetworkConfig, ObjectKind, ObjectRef, PlatformKind, PowerOp, PowerState, Revision, Snapshot,
    SnapshotFeatures, TaskInfo, VmDetail, VmGroup, VmSummary,
};

use crate::vm::{FACETS, Facet, OPS, Op};
use crate::{GuestSupport, SnapshotOp, ThumbnailView, UsageView, UsageWatch};

/// Everything a UI needs to draw, as one immutable snapshot. The big sections are shared
/// between snapshots: a change to one VM's details reuses the inventory (same `Arc`, so a
/// table needn't reindex), and a change to the inventory reuses every unchanged detail view.
#[derive(Clone, Debug, Default)]
pub struct AppState {
    pub connections: Vec<ConnectionView>,
    /// What each logged-in connection's platform can do.
    pub platforms: HashMap<ConnectionId, Platform>,
    /// The VMs in the chosen scope (see `show_all_vms`) across all connections, sorted by name.
    pub inventory: Arc<Inventory>,
    /// What the engine knows about each VM beyond its summary: permissions, operations on
    /// their way and the details read so far. Keyed by VM; may hold VMs the scope hides.
    pub details: Arc<HashMap<ObjectRef, Arc<VmView>>>,
    /// What the engine knows about each group beyond its machines: its details once read
    /// (`Command::LoadGroup`) and the control on its way (`Command::ChangeGroup`).
    pub groups: Arc<HashMap<ObjectRef, Arc<crate::GroupView>>>,
    /// Tasks seen starting or ending lately, newest first: the progress marks and the
    /// History rereads follow them.
    pub tasks: Vec<TaskInfo>,
    /// The signed-in user's own server tasks on each connection (`Command::LoadActivity`). The
    /// app reads a list when the sidebar first shows it and when Activity is expanded. It reads
    /// it again when this app starts, cancels or loses track of a task there, when a baud window
    /// shows again or an agent connects (`Command::Shown`), and every
    /// [`FEED_POLL`](baud_core::tuning::FEED_POLL) while it lists an unfinished task this app
    /// doesn't follow.
    pub activity: HashMap<ConnectionId, crate::ActivityView>,
    pub notices: Vec<Notice>,
    /// Lists include VMs the user can see but doesn't own. Off by default: shared labs show
    /// everyone's VMs. Toggle with `Command::ShowAllVms`.
    pub show_all_vms: bool,
    /// The VM whose usage is being kept fresh.
    pub usage_watch: Option<UsageWatch>,
    /// Uploads and new VMs, newest first, until dismissed.
    pub transfers: Vec<crate::Transfer>,
    /// Increases with every published change.
    pub revision: u64,
    next_notice: u64,
    pub(crate) next_transfer: u64,
}

/// The listed VMs in display order, with a lookup by reference.
#[derive(Clone, Debug, Default)]
pub struct Inventory {
    rows: Vec<VmRow>,
    index: HashMap<ObjectRef, usize>,
}

impl Inventory {
    /// Sorts `rows` by name and indexes them.
    pub fn new(mut rows: Vec<VmRow>) -> Self {
        rows.sort_by_cached_key(|r| (r.vm.name.to_lowercase(), r.vm.r#ref.id.0.clone()));
        let index = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.vm.r#ref.clone(), i))
            .collect();
        Self { rows, index }
    }

    pub fn rows(&self) -> &[VmRow] {
        &self.rows
    }

    pub fn get(&self, vm: &ObjectRef) -> Option<&VmRow> {
        self.index.get(vm).map(|&i| &self.rows[i])
    }
}

/// One listed VM.
#[derive(Clone, Debug, PartialEq)]
pub struct VmRow {
    pub vm: VmSummary,
}

/// What a connection's platform offers beyond the basics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Platform {
    /// The product's version, as it reports it ("8.2.4", "10.6.1").
    pub version: String,
    /// It can show network adapters.
    pub networking: bool,
    /// It has snapshots, and what it can do with them.
    pub snapshots: Option<SnapshotFeatures>,
    /// It reports guest tools, and what it can show.
    pub guest: Option<GuestSupport>,
    /// It reports usage metrics.
    pub metering: bool,
    /// It can create VMs and take uploads.
    pub provisioning: bool,
    /// It records who owns each VM ([`baud_core::ProviderInfo::owners`]).
    pub owners: bool,
    /// Its VMs can have leases (Cloud Director).
    pub leases: bool,
    /// It has controls for whole groups ([`baud_core::Groups`]).
    pub groups: bool,
}

/// Which machine a confirmation was shown for. The engine refuses the change once the VM's
/// record is another ([`VmView::record`]), and, for `identity` (`ActionSet::identity`), once
/// the platform says the VM was made again under the same id. For a group, `record` names its
/// machines, and the change is refused once the platform lists others. `Seen::default()`
/// checks nothing, so a change that can't be undone is refused with it wherever the platform
/// gives ids out again, and so is deleting a group, or a VM that would take its group with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub record: Option<u64>,
    pub identity: Option<u64>,
    /// [`Revision::At`], for a change that can't be undone.
    pub revision: Option<u64>,
    /// The name it was listed under (hashed): the list and `revision` are read apart, so
    /// the platform's name for that revision has to match it.
    pub name: Option<u64>,
    /// The group deleting it takes too ([`AppState::deleted_group`]), as its id, hashed.
    pub group: Option<u64>,
}

/// Text as [`Seen`] holds it.
pub(crate) fn digest(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Everything the engine knows about one VM beyond its summary.
#[derive(Clone, Debug, Default)]
pub struct VmView {
    /// Which record of the VM this is. A VM removed and found again under the same reference
    /// gets a new record, and with it a new number: a dialog opened for the old one passes this
    /// along, so its changes can't land on the new one.
    pub record: u64,
    /// The read of each facet on its way, by request id ([`VmView::loading`]).
    pub(crate) reads: [Option<u64>; FACETS],
    /// The change of each kind on its way, by reservation id ([`VmView::busy`]).
    pub(crate) reserved: [Option<u64>; OPS],
    /// What the user may do to the VM, once read (`Command::Load`). Dropped when a summary
    /// changes what the verdicts depend on.
    pub permissions: Option<Cached<ActionSet>>,
    /// A power operation this app started and is waiting on.
    pub pending_power: Option<PowerOp>,
    /// A snapshot change this app started and is waiting on.
    pub pending_snapshot: Option<SnapshotOp>,
    /// Boot options, once read (`Command::Load`).
    pub boot: Option<Cached<BootConfig>>,
    /// CD/DVD drives, once read.
    pub media: Option<Cached<Vec<CdDrive>>>,
    /// Network adapters, once read.
    pub network: Option<Cached<NetworkConfig>>,
    /// Snapshots (oldest first), once read.
    pub snapshots: Option<Cached<Vec<Snapshot>>>,
    /// Past tasks, once asked for.
    pub history: Option<HistoryView>,
    /// Usage, while or since watched with `Command::WatchUsage`.
    pub usage: Option<UsageView>,
    /// Guest tools status, once read.
    pub guest: Option<Cached<GuestStatus>>,
    /// The screen, once asked for.
    pub thumbnail: Option<ThumbnailView>,
    /// The leases of the VM's vApp, once read; forgotten when the summary's power state or
    /// lease end changes.
    pub leases: Option<Cached<LeaseInfo>>,
    /// Facts and notes, once read.
    pub about: Option<Cached<VmDetail>>,
}

impl VmView {
    /// Whether a read of `facet` is on its way. A reload keeps showing the last answer.
    pub fn loading(&self, facet: Facet) -> bool {
        self.reads[facet as usize].is_some()
    }

    /// Whether a change of kind `op` this app started is on its way.
    pub fn busy(&self, op: Op) -> bool {
        self.reserved[op as usize].is_some()
    }

    /// Whether `Command::Load` of `facet` would read it now: no read is on its way, no change
    /// that rereads it runs, and the facet isn't fresh (snapshots, and permissions unless that
    /// read failed) or backing off (thumbnails).
    pub fn wants(&self, facet: Facet, now: Instant) -> bool {
        !self.loading(facet)
            && match facet {
                Facet::Boot => !self.busy(Op::Boot) && !self.busy(Op::Power),
                Facet::Media => !self.busy(Op::Media),
                Facet::Network => !self.busy(Op::Network),
                Facet::Snapshots => {
                    let stale = |c: &Cached<_>| now.duration_since(c.at) >= SNAPSHOTS_FRESH;
                    !self.busy(Op::Snapshot) && self.snapshots.as_ref().is_none_or(stale)
                }
                Facet::Thumbnail => self.thumbnail.as_ref().is_none_or(|t| now >= t.retry_at),
                Facet::Permissions => self.permissions.as_ref().is_none_or(|c| {
                    c.ok().is_none() || now.duration_since(c.at) >= PERMISSIONS_FRESH
                }),
                Facet::About => !self.busy(Op::Notes),
                Facet::History | Facet::Usage | Facet::Guest | Facet::Leases => true,
            }
    }
}

/// A facet of a VM as last read: the answer, or the user-facing reason there is none. A
/// reload keeps showing it until the new answer arrives ([`VmView::loading`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cached<T> {
    pub result: Result<T, String>,
    /// When the answer arrived: freshness counts from here, so a slow read isn't repeated at
    /// once.
    pub at: Instant,
    /// The VM's power state when the read started: boot's "enter setup", the guest's tools and
    /// the adapters change with it.
    pub power: PowerState,
}

impl<T> Cached<T> {
    /// The answer, if the read worked.
    pub fn ok(&self) -> Option<&T> {
        self.result.as_ref().ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionView {
    pub id: ConnectionId,
    pub name: String,
    pub kind: PlatformKind,
    pub user: String,
    pub status: ConnStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnStatus {
    Loading,
    Ready,
    Failed(String),
    /// Signed out: the server refused the credentials or ended the session, or they couldn't be
    /// read (no keychain, say). Typing them in may get past it. Carries the reason.
    NeedsSignIn(String),
    /// Signed out: the server shows another certificate than the one pinned. The user may trust
    /// the new one, whose SHA-256 is `fingerprint`.
    CertificateChanged {
        why: String,
        fingerprint: String,
    },
}

impl ConnStatus {
    /// The status of a connection whose login or list failed with `e`.
    pub fn failed(e: &Error) -> Self {
        let why = e.user_message();
        match e {
            Error::CertificateChanged { fingerprint } => ConnStatus::CertificateChanged {
                why,
                fingerprint: fingerprint.clone(),
            },
            // Refused or unreadable credentials, not a locked account or a second factor.
            Error::Auth(
                AuthError::InvalidCredentials | AuthError::SessionExpired | AuthError::Other(_),
            ) => ConnStatus::NeedsSignIn(why),
            _ => ConnStatus::Failed(why),
        }
    }

    /// What a failed login says went wrong, whether or not typing credentials could help.
    pub fn failure(&self) -> Option<&str> {
        match self {
            ConnStatus::Failed(why)
            | ConnStatus::NeedsSignIn(why)
            | ConnStatus::CertificateChanged { why, .. } => Some(why),
            ConnStatus::Loading | ConnStatus::Ready => None,
        }
    }
}

/// What the engine knows about one VM's past tasks.
#[derive(Clone, Debug, Default)]
pub struct HistoryView {
    /// Newest first, noise left out.
    pub tasks: Vec<TaskInfo>,
    /// Where the next page starts; `Command::LoadMoreHistory` reads it.
    pub next: Option<baud_core::Cursor>,
    /// The page size the list was read with, so later pages line up.
    pub page_size: u32,
    /// Why the last read failed, for the user.
    pub error: Option<String>,
    /// The platform keeps no per-VM history.
    pub unsupported: bool,
    /// When the list was last read. `None` until then, and again once a task on the VM
    /// finishes, so an open History section reads it again.
    pub read_at: Option<std::time::Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub id: u64,
    pub kind: NoticeKind,
    /// The headline, then the reason, if there is one, on the lines after it.
    pub text: String,
}

impl AppState {
    pub fn connection(&self, id: ConnectionId) -> Option<&ConnectionView> {
        self.connections.iter().find(|c| c.id == id)
    }

    /// [`Command::RenameConnection`](crate::Command::RenameConnection).
    pub(crate) fn rename(&mut self, id: ConnectionId, name: String) {
        if let Some(c) = self.connections.iter_mut().find(|c| c.id == id) {
            c.name = name;
        }
    }

    /// [`Command::ArrangeConnections`](crate::Command::ArrangeConnections).
    pub(crate) fn arrange(&mut self, order: &[ConnectionId]) {
        let rank = |c: &ConnectionView| order.iter().position(|id| *id == c.id);
        self.connections
            .sort_by_key(|c| rank(c).unwrap_or(usize::MAX));
    }

    pub fn notify(&mut self, kind: NoticeKind, text: String) {
        // The same thing again (a Retry that failed like the last one) replaces its toast.
        self.notices.retain(|n| n.text != text);
        self.next_notice += 1;
        self.notices.push(Notice {
            id: self.next_notice,
            kind,
            text,
        });
    }

    /// The listed VMs, sorted by name.
    pub fn vms(&self) -> &[VmRow] {
        self.inventory.rows()
    }

    /// The listed VM `vm`.
    pub fn row(&self, vm: &ObjectRef) -> Option<&VmRow> {
        self.inventory.get(vm)
    }

    /// What the engine knows about `vm` beyond its summary.
    pub fn vm(&self, vm: &ObjectRef) -> Option<&VmView> {
        self.details.get(vm).map(Arc::as_ref)
    }

    /// The number of the VM's current record (see [`VmView::record`]), if the engine knows it.
    pub fn record(&self, vm: &ObjectRef) -> Option<u64> {
        self.vm(vm).map(|v| v.record)
    }

    /// Which machine `vm` is now, for a confirmation to pass along with its change; for a
    /// group, which machines it has.
    pub fn seen(&self, vm: &ObjectRef) -> Seen {
        if vm.kind == ObjectKind::VmGroup {
            return self.group_seen(vm);
        }
        let actions = self.actions(vm);
        Seen {
            record: self.record(vm),
            identity: actions.and_then(|a| a.identity),
            revision: actions.and_then(|a| match a.revision {
                Revision::At(n) => Some(n),
                Revision::NotNeeded | Revision::Unreadable => None,
            }),
            name: self.row(vm).map(|r| digest(&r.vm.name)),
            group: self.deleted_group(vm).map(|g| digest(g.r#ref.id.as_str())),
        }
    }

    /// The group deleting `vm` takes with it: its own, where the platform deletes one with its
    /// last machine, unless another listed machine is in it.
    pub fn deleted_group(&self, vm: &ObjectRef) -> Option<&VmGroup> {
        self.actions(vm)?.deletes_group.as_ref()?;
        let group = self.row(vm)?.vm.group.as_ref()?;
        let other = |o: &VmRow| o.vm.r#ref != *vm && o.vm.group.as_ref() == Some(group);
        (!self.vms().iter().any(other)).then_some(group)
    }

    pub fn platform(&self, conn: ConnectionId) -> Option<&Platform> {
        self.platforms.get(&conn)
    }

    /// What the user may do to `vm`; `None` while that's being read or if the read failed.
    pub fn actions(&self, vm: &ObjectRef) -> Option<&ActionSet> {
        self.vm(vm)?.permissions.as_ref()?.ok()
    }

    /// Why reading what the user may do to `vm` failed, if it did.
    pub fn permission_error(&self, vm: &ObjectRef) -> Option<&str> {
        let permissions = self.vm(vm)?.permissions.as_ref()?;
        permissions.result.as_ref().err().map(String::as_str)
    }

    pub fn pending_power(&self, vm: &ObjectRef) -> Option<PowerOp> {
        self.vm(vm)?.pending_power
    }

    /// Whether a change of kind `op` this app started on `vm` is on its way.
    pub fn busy(&self, vm: &ObjectRef, op: Op) -> bool {
        self.vm(vm).is_some_and(|v| v.busy(op))
    }

    /// Whether a read of `vm`'s `facet` is on its way.
    pub fn loading(&self, vm: &ObjectRef, facet: Facet) -> bool {
        self.vm(vm).is_some_and(|v| v.loading(facet))
    }

    pub fn boot(&self, vm: &ObjectRef) -> Option<&Cached<BootConfig>> {
        self.vm(vm)?.boot.as_ref()
    }

    pub fn media(&self, vm: &ObjectRef) -> Option<&Cached<Vec<CdDrive>>> {
        self.vm(vm)?.media.as_ref()
    }

    pub fn network(&self, vm: &ObjectRef) -> Option<&Cached<NetworkConfig>> {
        self.vm(vm)?.network.as_ref()
    }

    pub fn snapshots(&self, vm: &ObjectRef) -> Option<&Cached<Vec<Snapshot>>> {
        self.vm(vm)?.snapshots.as_ref()
    }

    pub fn history(&self, vm: &ObjectRef) -> Option<&HistoryView> {
        self.vm(vm)?.history.as_ref()
    }

    pub fn usage(&self, vm: &ObjectRef) -> Option<&UsageView> {
        self.vm(vm)?.usage.as_ref()
    }

    pub fn guest(&self, vm: &ObjectRef) -> Option<&Cached<GuestStatus>> {
        self.vm(vm)?.guest.as_ref()
    }

    pub fn thumbnail(&self, vm: &ObjectRef) -> Option<&ThumbnailView> {
        self.vm(vm)?.thumbnail.as_ref()
    }

    pub fn leases(&self, vm: &ObjectRef) -> Option<&Cached<LeaseInfo>> {
        self.vm(vm)?.leases.as_ref()
    }

    pub fn about(&self, vm: &ObjectRef) -> Option<&Cached<VmDetail>> {
        self.vm(vm)?.about.as_ref()
    }

    /// Replaces the listed VMs, for scenes and tests that build a state by hand.
    pub fn set_vms(&mut self, rows: Vec<VmRow>) {
        self.inventory = Arc::new(Inventory::new(rows));
    }

    /// `vm`'s details to fill in, for scenes and tests that build a state by hand.
    pub fn vm_mut(&mut self, vm: &ObjectRef) -> &mut VmView {
        let details = Arc::make_mut(&mut self.details);
        Arc::make_mut(details.entry(vm.clone()).or_default())
    }

    /// The connection's platform to fill in, for scenes and tests that build a state by hand.
    pub fn platform_mut(&mut self, conn: ConnectionId) -> &mut Platform {
        self.platforms.entry(conn).or_default()
    }
}
