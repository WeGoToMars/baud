//! Groups of machines the platform runs as one (Cloud Director vApps): their details and the
//! controls they offer, as the [`Groups`] facet. A group is an [`ObjectRef`] of kind
//! [`crate::ObjectKind::VmGroup`].
//!
//! Leases belong to the group: [`GroupChange::Leases`] renews them or changes their lengths,
//! and [`Groups::lease_limits`] says how long the org lets them run. Each machine's
//! [`crate::Leases`] reads them. A new VM joins an existing
//! group through [`crate::NewVm::group`].

use std::time::Duration;

use crate::actions::{Action, ActionSet};
use crate::error::Result;
use crate::ids::ObjectRef;
use crate::provider::{LeaseRenewal, Principal, Snapshot, SnapshotSpec};
use crate::task::TaskHandle;
use crate::vm::PowerOp;

/// One group as its details view shows it.
#[derive(Clone, Debug)]
pub struct GroupDetail {
    pub r#ref: ObjectRef,
    pub name: String,
    /// What people wrote about the group, shown as its notes; `None` when blank.
    pub description: Option<String>,
    pub owner: Option<Principal>,
    /// The group's snapshot of all its machines; platforms keep at most one.
    pub snapshot: Option<Snapshot>,
    /// Every machine in the group, listed or not.
    pub machines: Vec<ObjectRef>,
    /// What the user may do to the group now. Power verdicts are about the whole group, and
    /// `Power(Off)` also stops its runtime lease. [`crate::Action::Delete`] is the group's own:
    /// whether each machine may go is its own verdict.
    pub actions: ActionSet,
}

/// One control run on a whole group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupChange {
    /// `On` starts (or resumes) every machine; `Off` powers them off and stops the group's
    /// runtime lease (Cloud Director's undeploy). `Resume` is `On`.
    Power(PowerOp),
    /// Throws away a suspended group's saved memory, leaving its machines off.
    DiscardSuspended,
    /// Renames the group and replaces its description; an empty one clears it.
    Edit { name: String, description: String },
    /// Restarts the lease clocks, keeping the lengths left `None`. A length over
    /// [`Groups::lease_limits`] is refused before the server is asked (Cloud Director would
    /// shorten it without saying); `Duration::ZERO` means it never runs out, where allowed.
    Leases(LeaseRenewal),
    /// Takes the group's snapshot; there is none yet.
    TakeSnapshot(SnapshotSpec),
    /// Returns every machine to the group's snapshot, if it's still this one
    /// ([`Snapshot::ref`]).
    RevertSnapshot(ObjectRef),
    /// Removes the group's snapshot, if it's still this one.
    RemoveSnapshot(ObjectRef),
    /// Gives the group, with its machines, to the [`OrgUser`] with this id.
    Owner(String),
    /// Deletes the group and every machine in it. They must be off and their runtime lease
    /// stopped (`Power(Off)`).
    Delete,
}

/// A change confirmed for a group that has other machines now.
pub const GROUP_CHANGED: &str = "This vApp's VMs changed. Check the vApp and try again.";

/// Whether `now` are the machines `was`, in any order.
pub fn same_machines(was: &[ObjectRef], now: &[ObjectRef]) -> bool {
    was.len() == now.len() && was.iter().all(|m| now.contains(m))
}

/// Why a group's snapshot isn't reverted to or removed: it isn't the one confirmed.
pub const SNAPSHOT_REPLACED: &str =
    "Its snapshot was replaced or removed since you confirmed. Check it and try again.";

impl GroupChange {
    /// What the change does, as an Activity entry or a notice names it.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Power(op) => op.label(),
            Self::DiscardSuspended => "Discard suspended state",
            Self::Edit { .. } => "Rename",
            Self::Leases(LeaseRenewal {
                runtime_lease: None,
                storage_lease: None,
            }) => "Renew lease",
            Self::Leases(_) => "Change lease",
            Self::TakeSnapshot(_) => "Take snapshot",
            Self::RevertSnapshot(_) => "Revert to snapshot",
            Self::RemoveSnapshot(_) => "Remove snapshot",
            Self::Owner(_) => "Change owner",
            Self::Delete => "Delete",
        }
    }

    /// The action whose verdict in [`GroupDetail::actions`] allows the change.
    pub fn action(&self) -> Action {
        match self {
            Self::Power(op) => Action::Power(*op),
            Self::DiscardSuspended => Action::DiscardSuspended,
            Self::Edit { .. } => Action::Rename,
            Self::Leases(LeaseRenewal {
                runtime_lease: None,
                storage_lease: None,
            }) => Action::RenewLease,
            Self::Leases(_) => Action::EditLease,
            Self::TakeSnapshot(_) => Action::SnapshotCreate,
            Self::RevertSnapshot(_) => Action::SnapshotRevert,
            Self::RemoveSnapshot(_) => Action::SnapshotDelete,
            Self::Owner(_) => Action::ChangeOwner,
            Self::Delete => Action::Delete,
        }
    }
}

/// The longest leases a group's org allows; `None` sets no limit (a lease may never run out).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeaseLimits {
    pub runtime: Option<Duration>,
    pub storage: Option<Duration>,
}

impl LeaseLimits {
    /// Why `renewal` asks for more than these limits allow, if it does.
    pub fn refuses(&self, renewal: &LeaseRenewal) -> Option<String> {
        let over = |asked: Option<Duration>, max: Option<Duration>, what: &str| {
            let (asked, max) = (asked?, max?);
            (asked.is_zero() || asked > max).then(|| {
                format!(
                    "The {what} lease can be at most {}.",
                    crate::span_label(max)
                )
            })
        };
        over(renewal.runtime_lease, self.runtime, "runtime")
            .or_else(|| over(renewal.storage_lease, self.storage, "storage"))
    }
}

/// A user of the group's org, as the owner picker lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrgUser {
    /// What [`GroupChange::Owner`] takes.
    pub id: String,
    /// The name they sign in with.
    pub name: String,
    pub full_name: Option<String>,
}

/// Groups of machines run as one (`Provider::groups`).
#[async_trait::async_trait]
pub trait Groups: Send + Sync {
    /// The group's details and what the user may do to it now.
    async fn get(&self, group: &ObjectRef) -> Result<GroupDetail>;
    /// Runs one control on the whole group. With `was`, the machines the user confirmed it
    /// for, it's refused ([`GROUP_CHANGED`]) once the last read before the change lists others.
    async fn apply(
        &self,
        group: &ObjectRef,
        change: &GroupChange,
        was: Option<&[ObjectRef]>,
    ) -> Result<TaskHandle>;
    /// The enabled users of the group's org, by name: who [`GroupChange::Owner`] can give it to.
    async fn users(&self, group: &ObjectRef) -> Result<Vec<OrgUser>>;
    /// How long the group's org lets its leases run.
    async fn lease_limits(&self, group: &ObjectRef) -> Result<LeaseLimits>;
}
