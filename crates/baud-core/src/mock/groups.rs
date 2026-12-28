//! The demo provider's groups, played as Cloud Director vApps: a group is the VMs whose summary
//! names it, so it exists while it has one, and its name is theirs. What the summaries don't
//! carry (the description, lease lengths, the snapshot) is kept here. Every control finishes at once and
//! announces the machines it changed; the org has three users and Cloud Director's lab limits.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use super::{DEMO_LEASE, Inner, MockProvider, after, lock, owned_by_other, refuse};
use crate::actions::{Action, ActionSet, DenyReason, Verdict};
use crate::error::{Error, Result};
use crate::groups::{
    GROUP_CHANGED, GroupChange, GroupDetail, Groups, LeaseLimits, OrgUser, SNAPSHOT_REPLACED,
    same_machines,
};
use crate::ids::{ObjectKind, ObjectRef};
use crate::provider::{Principal, Snapshot};
use crate::provisioning::Choice;
use crate::task::{Change, ChangeHint, TaskHandle};
use crate::vm::{Expiry, PowerOp, PowerState, VmGroup, VmSummary};

use super::holds::Call;

/// Why Power off and Delete wait while the vApp has suspended machines and none running.
const DISCARD_FIRST: &str = "Discard the suspended state first";

/// A change to one machine's summary.
type Edit = Box<dyn Fn(&mut VmSummary)>;

/// The org's users: `(id, name, full name)`. The first is [`super::DEMO_USER`].
pub const DEMO_USERS: [(&str, &str, &str); 3] = [
    ("user-demo", "demo", "Demo Student"),
    ("user-instructor", "instructor", "Course Instructor"),
    ("user-dana", "dana", "Dana Reyes"),
];

/// The lab's: runtime leases up to 14 days, storage leases unlimited.
pub const DEMO_LEASE_LIMITS: LeaseLimits = LeaseLimits {
    runtime: Some(DEMO_LEASE),
    storage: None,
};

/// What a group keeps beyond its machines' summaries.
#[derive(Clone, Debug, Default)]
struct Kept {
    description: Option<String>,
    runtime: Option<Duration>,
    storage: Option<Duration>,
    snapshot: Option<Snapshot>,
}

#[derive(Default)]
pub(super) struct Store {
    kept: Mutex<HashMap<ObjectRef, Kept>>,
}

/// Whether `vm` is in `group`.
fn member(vm: &VmSummary, group: &ObjectRef) -> bool {
    vm.group.as_ref().is_some_and(|g| g.r#ref == *group)
}

/// Allowed for the user's own group, else why not.
fn own(members: &[&VmSummary], allowed: bool, hint: &'static str) -> Verdict {
    if members.iter().any(|vm| vm.owned_by_me == Some(false)) {
        owned_by_other()
    } else if allowed {
        Verdict::Allowed
    } else {
        Verdict::Denied(DenyReason::WrongState { hint })
    }
}

fn not_found(op: &'static str) -> Error {
    Error::NotFound {
        ctx: MockProvider::ctx(op),
    }
}

fn invalid(message: impl Into<String>, op: &'static str) -> Error {
    Error::Invalid {
        message: message.into(),
        ctx: MockProvider::ctx(op),
    }
}

impl MockProvider {
    fn kept(&self, group: &ObjectRef) -> Kept {
        lock(&self.groups.kept)
            .get(group)
            .cloned()
            .unwrap_or_default()
    }

    fn keep(&self, group: &ObjectRef, f: impl FnOnce(&mut Kept)) {
        f(lock(&self.groups.kept).entry(group.clone()).or_default());
    }

    /// The runtime and storage lease lengths of `group`, which its machines' leases report:
    /// the demo's until Lease lengths changes them.
    pub(super) fn lease_lengths(&self, group: Option<&VmGroup>) -> (Duration, Option<Duration>) {
        let kept = group.map(|g| self.kept(&g.r#ref)).unwrap_or_default();
        (kept.runtime.unwrap_or(DEMO_LEASE), kept.storage)
    }

    /// The groups a new VM can join, for New VM's place: the user's own first, then others'
    /// (the instructor's shared vApp), each saying whose it is.
    pub(super) fn group_choices(&self) -> Vec<Choice> {
        // Each group once, with its owner when it's someone else's.
        let mut seen: Vec<(ObjectRef, Option<String>)> = Vec::new();
        for vm in &self.lock().vms {
            if let Some(g) = &vm.group
                && !seen.iter().any(|(r, _)| *r == g.r#ref)
            {
                let other = vm.owned_by_me == Some(false);
                let owner = vm.owner.as_ref().map(|o| o.name.clone()).filter(|_| other);
                seen.push((g.r#ref.clone(), owner));
            }
        }
        seen.sort_by_key(|(_, owner)| owner.is_some());
        seen.into_iter()
            .filter_map(|(g, owner)| {
                let d = self.group_detail(&g).ok()?;
                let n = d.machines.len();
                let count = format!("{n} VM{}", if n == 1 { "" } else { "s" });
                let detail = match owner {
                    Some(o) => format!("Owned by {o} · {count}"),
                    None => count,
                };
                Some(Choice {
                    id: g.id.to_string(),
                    name: d.name,
                    detail: Some(detail),
                    free_bytes: None,
                })
            })
            .collect()
    }

    /// The group a new VM joins (a [`Self::group_choices`] id) and the lease it shares.
    pub(super) fn joining(&self, id: Option<&str>) -> Result<(Option<VmGroup>, Option<Expiry>)> {
        let Some(id) = id else {
            return Ok((None, None));
        };
        let group = ObjectRef::new(self.info.conn, ObjectKind::VmGroup, id);
        let detail = self.group_detail(&group)?;
        refuse(detail.actions.verdict(Action::AddVm), "add VM")?;
        let inner = self.lock();
        let expiry = inner.vms.iter().find(|v| member(v, &group));
        let group = VmGroup {
            r#ref: group,
            name: detail.name,
        };
        Ok((Some(group), expiry.and_then(|v| v.expiry.clone())))
    }

    fn group_detail(&self, group: &ObjectRef) -> Result<GroupDetail> {
        let kept = self.kept(group);
        let inner = self.lock();
        let members: Vec<&VmSummary> = inner.vms.iter().filter(|v| member(v, group)).collect();
        let Some(first) = members.first() else {
            return Err(not_found("get group"));
        };
        let name = first.group.clone().map(|g| g.name).unwrap_or_default();
        let any = |p: &dyn Fn(PowerState) -> bool| members.iter().any(|v| p(v.power));
        let on = any(&|p| p == PowerState::On);
        let suspended = any(&|p| p == PowerState::Suspended);
        let all_off = !any(&|p| p != PowerState::Off);
        // With none running, Power off would leave every machine as it is, as Cloud Director's
        // does.
        let discard_first = suspended && !on;
        let mut actions = ActionSet::default();
        for op in PowerOp::ALL {
            let can = any(&|p| after(p, op).is_some());
            let hint = match op {
                PowerOp::On | PowerOp::Resume => "Every VM in it is running",
                PowerOp::Off if discard_first => DISCARD_FIRST,
                _ => "No VM in it is running",
            };
            actions = actions.with(Action::Power(op), own(&members, can, hint));
        }
        let stop_first = if discard_first {
            DISCARD_FIRST
        } else {
            "Power off the vApp first"
        };
        let has_snapshot = kept.snapshot.is_some();
        let mine = own(&members, true, "");
        actions = actions
            .with(
                Action::DiscardSuspended,
                own(&members, suspended, "No VM in it is suspended"),
            )
            .with(Action::Rename, mine.clone())
            .with(Action::RenewLease, mine.clone())
            .with(Action::EditLease, mine.clone())
            .with(Action::ChangeOwner, mine)
            // The org shares its vApps for adding machines, the instructor's too.
            .with(Action::AddVm, Verdict::Allowed)
            .with(Action::Delete, own(&members, all_off, stop_first))
            .with(
                Action::SnapshotCreate,
                own(&members, !has_snapshot, "It has a snapshot already"),
            )
            .with(
                Action::SnapshotRevert,
                own(&members, has_snapshot, "No snapshot"),
            )
            .with(
                Action::SnapshotDelete,
                own(&members, has_snapshot, "No snapshot"),
            );
        Ok(GroupDetail {
            r#ref: group.clone(),
            name,
            description: kept.description.filter(|d| !d.trim().is_empty()),
            owner: first.owner.clone(),
            snapshot: kept.snapshot,
            machines: members.iter().map(|v| v.r#ref.clone()).collect(),
            actions,
        })
    }

    /// Runs `change` on the group's machines and announces the ones it changed.
    fn apply_group(
        &self,
        group: &ObjectRef,
        change: &GroupChange,
        was: Option<&[ObjectRef]>,
    ) -> Result<TaskHandle> {
        const OP: &str = "change group";
        let detail = self.group_detail(group)?;
        if was.is_some_and(|was| !same_machines(was, &detail.machines)) {
            return Err(invalid(GROUP_CHANGED, OP));
        }
        refuse(detail.actions.verdict(change.action()), OP)?;
        let mut name = detail.name.clone();
        let now = SystemTime::now();
        // Each changes the machines' summaries (`Some`) or what's kept here (`None`).
        let edit: Option<Edit> = match change {
            GroupChange::Power(op) => {
                let op = *op;
                Some(Box::new(move |vm| {
                    if let Some(next) = after(vm.power, op) {
                        vm.power = next;
                    }
                }))
            }
            GroupChange::DiscardSuspended => Some(Box::new(|vm| {
                if vm.power == PowerState::Suspended {
                    vm.power = PowerState::Off;
                }
            })),
            GroupChange::Edit {
                name: new,
                description,
            } => {
                if new.trim().is_empty() {
                    return Err(invalid("Give the vApp a name.", OP));
                }
                let old = std::mem::replace(&mut name, new.clone());
                self.keep(group, |k| k.description = Some(description.clone()));
                let new = new.clone();
                Some(Box::new(move |vm| {
                    if let Some(g) = vm.group.as_mut() {
                        g.name.clone_from(&new);
                    }
                    // The location ends with the vApp's name, as Cloud Director's does.
                    if let Some(last) = vm.location.last_mut().filter(|l| **l == old) {
                        last.clone_from(&new);
                    }
                }))
            }
            GroupChange::Leases(renewal) => {
                if let Some(why) = DEMO_LEASE_LIMITS.refuses(renewal) {
                    return Err(invalid(why, OP));
                }
                self.keep(group, |k| {
                    k.runtime = renewal.runtime_lease.or(k.runtime);
                    k.storage = renewal.storage_lease.or(k.storage);
                });
                let length = self.kept(group).runtime.unwrap_or(DEMO_LEASE);
                Some(Box::new(move |vm| {
                    if let Some(e) = vm.expiry.as_mut() {
                        e.at = now + length;
                    }
                }))
            }
            GroupChange::TakeSnapshot(spec) => {
                let on = self
                    .lock()
                    .vms
                    .iter()
                    .any(|v| member(v, group) && v.power == PowerState::On);
                let snapshot = Snapshot {
                    r#ref: ObjectRef::new(
                        group.conn,
                        ObjectKind::Snapshot,
                        format!("{}@1", group.id),
                    ),
                    name: spec.name.clone(),
                    description: spec.description.clone(),
                    parent: None,
                    created_at: Some(now),
                    includes_memory: Some(spec.memory && on),
                    is_current: true,
                    size_bytes: None,
                };
                self.keep(group, |k| k.snapshot = Some(snapshot));
                None
            }
            GroupChange::RevertSnapshot(at) => {
                if detail.snapshot.as_ref().map(|s| &s.r#ref) != Some(at) {
                    return Err(invalid(SNAPSHOT_REPLACED, OP));
                }
                let memory = detail.snapshot.and_then(|s| s.includes_memory) == Some(true);
                Some(Box::new(move |vm| {
                    if !memory {
                        vm.power = PowerState::Off;
                    }
                }))
            }
            GroupChange::RemoveSnapshot(at) => {
                if detail.snapshot.as_ref().map(|s| &s.r#ref) != Some(at) {
                    return Err(invalid(SNAPSHOT_REPLACED, OP));
                }
                self.keep(group, |k| k.snapshot = None);
                None
            }
            GroupChange::Owner(id) => {
                let Some(&(_, user, _)) = DEMO_USERS.iter().find(|u| u.0 == id) else {
                    return Err(invalid("No such user", OP));
                };
                let mine = user == super::DEMO_USER;
                let realm = self.info.principal.realm.clone();
                Some(Box::new(move |vm| {
                    vm.owner = Some(Principal {
                        name: user.into(),
                        realm: realm.clone(),
                    });
                    vm.owned_by_me = Some(mine);
                }))
            }
            GroupChange::Delete => None,
        };
        let mut inner = self.lock();
        if *change == GroupChange::Delete {
            inner.vms.retain(|v| !member(v, group));
            for vm in &detail.machines {
                self.forget_identity(vm);
                inner.emit(Change::Removed(vm.clone()));
            }
            lock(&self.groups.kept).remove(group);
        }
        if let Some(edit) = edit {
            announce(&mut inner, group, now, edit);
        }
        let info = Self::record_task(&mut inner, group, &name, change.label());
        Ok(TaskHandle { info })
    }
}

/// Changes every machine in `group` with `edit` and announces each.
fn announce(
    inner: &mut Inner,
    group: &ObjectRef,
    now: SystemTime,
    edit: Box<dyn Fn(&mut VmSummary)>,
) {
    let mut changed = Vec::new();
    for vm in inner.vms.iter_mut().filter(|v| member(v, group)) {
        edit(vm);
        vm.fetched_at = now;
        changed.push(vm.clone());
    }
    for vm in changed {
        let obj = vm.r#ref.clone();
        inner.emit(Change::Upsert {
            obj,
            hint: ChangeHint::Summary(Box::new(vm)),
        });
    }
}

#[async_trait::async_trait]
impl Groups for MockProvider {
    async fn get(&self, group: &ObjectRef) -> Result<GroupDetail> {
        self.reply(Call::GroupGet, Some(group), || self.group_detail(group))
            .await
    }

    async fn apply(
        &self,
        group: &ObjectRef,
        change: &GroupChange,
        was: Option<&[ObjectRef]>,
    ) -> Result<TaskHandle> {
        self.reply(Call::GroupApply, Some(group), || {
            self.apply_group(group, change, was)
        })
        .await
    }

    async fn users(&self, group: &ObjectRef) -> Result<Vec<OrgUser>> {
        let users = DEMO_USERS.iter().map(|&(id, name, full)| OrgUser {
            id: id.into(),
            name: name.into(),
            full_name: Some(full.into()),
        });
        self.reply(Call::GroupUsers, Some(group), || Ok(users.collect()))
            .await
    }

    async fn lease_limits(&self, _group: &ObjectRef) -> Result<LeaseLimits> {
        Ok(DEMO_LEASE_LIMITS)
    }
}
