//! The demo provider's snapshots: a small tree on agentbox (the current one holds memory), one
//! on pve-test, none elsewhere. They behave like vSphere's: a new snapshot is a child of the
//! current one, reverting to one without memory leaves the VM off, and deleting one hands its
//! children to its parent. Tests can count list calls and make every call fail.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use super::{MockProvider, lock, owned_by_other, refuse};
use crate::actions::{DenyReason, Verdict};
use crate::error::{Error, Result};
use crate::ids::{ObjectKind, ObjectRef};
use crate::provider::{Snapshot, SnapshotFeatures, SnapshotSpec, Snapshots};
use crate::task::{Change, ChangeHint, TaskHandle};
use crate::vm::{PowerState, VmSummary};

#[derive(Default)]
pub(super) struct Store {
    /// Each VM's snapshots, made up the first time they're asked for.
    by_vm: Mutex<HashMap<ObjectRef, Vec<Snapshot>>>,
    next: AtomicU32,
    lists: AtomicU32,
    fail: AtomicBool,
}

impl MockProvider {
    /// How many times [`Snapshots::list`] was called.
    pub fn snapshot_lists(&self) -> u32 {
        self.snapshots.lists.load(Ordering::Relaxed)
    }

    /// Makes every snapshot call fail (`true`) or work again.
    pub fn fail_snapshots(&self, fail: bool) {
        self.snapshots.fail.store(fail, Ordering::Relaxed);
    }

    fn snapshot_store(&self) -> std::sync::MutexGuard<'_, HashMap<ObjectRef, Vec<Snapshot>>> {
        lock(&self.snapshots.by_vm)
    }

    fn snapshot_check(&self, op: &'static str) -> Result<()> {
        if self.snapshots.fail.load(Ordering::Relaxed) {
            return Err(Error::Network(format!(
                "the demo's snapshots are switched off ({op})"
            )));
        }
        Ok(())
    }

    /// How many snapshots `vm` has, made up if needed.
    pub(super) fn snapshot_count(&self, vm: &ObjectRef) -> usize {
        self.snapshot_store()
            .entry(vm.clone())
            .or_insert_with(|| demo_snapshots(vm))
            .len()
    }

    /// The VM a snapshot belongs to, and its index in that VM's list.
    fn locate(&self, snapshot: &ObjectRef, op: &'static str) -> Result<(ObjectRef, VmSummary)> {
        let vm_id = snapshot
            .id
            .as_str()
            .split_once('@')
            .map(|(v, _)| v)
            .ok_or(Error::NotFound { ctx: Self::ctx(op) })?;
        let vm = ObjectRef::new(snapshot.conn, ObjectKind::Vm, vm_id);
        let summary = self.find(&vm)?;
        Ok((vm, summary))
    }

    fn task(&self, vm: &ObjectRef, name: &str, operation: &str, change: Change) -> TaskHandle {
        let mut inner = self.lock();
        TaskHandle {
            info: Self::finish(&mut inner, vm, name, operation, change),
        }
    }
}

/// A snapshot that isn't current; the caller marks the current one.
fn snap(
    vm: &ObjectRef,
    n: u32,
    name: &str,
    parent: Option<u32>,
    age: Duration,
    memory: bool,
    mib: u64,
) -> Snapshot {
    let r = |n: u32| ObjectRef::new(vm.conn, ObjectKind::Snapshot, format!("{}@{n}", vm.id));
    Snapshot {
        r#ref: r(n),
        name: name.into(),
        description: None,
        parent: parent.map(r),
        created_at: SystemTime::now().checked_sub(age),
        includes_memory: Some(memory),
        is_current: false,
        size_bytes: Some(mib * 1024 * 1024),
    }
}

fn demo_snapshots(vm: &ObjectRef) -> Vec<Snapshot> {
    const DAY: u64 = 24 * 3600;
    match vm.id.as_str() {
        "vm-agentbox" => vec![
            snap(
                vm,
                1,
                "clean install",
                None,
                Duration::from_secs(12 * DAY),
                false,
                1840,
            ),
            Snapshot {
                is_current: true,
                ..snap(
                    vm,
                    2,
                    "before exercise",
                    Some(1),
                    Duration::from_secs(2 * 3600),
                    true,
                    8460,
                )
            },
        ],
        "vm-pve-test" => vec![Snapshot {
            is_current: true,
            ..snap(
                vm,
                1,
                "fresh",
                None,
                Duration::from_secs(3 * DAY),
                false,
                620,
            )
        }],
        _ => Vec::new(),
    }
}

/// Snapshot verdicts for `vm` with `count` snapshots: create, revert, delete.
pub(super) fn verdicts(vm: &VmSummary, count: usize) -> [Verdict; 3] {
    if vm.owned_by_me == Some(false) {
        let no = owned_by_other();
        return [no.clone(), no.clone(), no];
    }
    let create = match vm.power {
        PowerState::Suspended => Verdict::Denied(DenyReason::WrongState {
            hint: "Resume or power off the VM first",
        }),
        PowerState::Transitioning => Verdict::Denied(DenyReason::WrongState {
            hint: "The VM is busy",
        }),
        _ => Verdict::Allowed,
    };
    let existing = if count == 0 {
        Verdict::Denied(DenyReason::WrongState {
            hint: "No snapshots",
        })
    } else {
        Verdict::Allowed
    };
    [create, existing.clone(), existing]
}

#[async_trait::async_trait]
impl Snapshots for MockProvider {
    fn features(&self) -> SnapshotFeatures {
        SnapshotFeatures::FULL
    }

    async fn list(&self, vm: &ObjectRef) -> Result<Vec<Snapshot>> {
        self.snapshots.lists.fetch_add(1, Ordering::Relaxed);
        self.snapshot_check("get snapshots")?;
        self.find(vm)?;
        Ok(self
            .snapshot_store()
            .entry(vm.clone())
            .or_insert_with(|| demo_snapshots(vm))
            .clone())
    }

    async fn create(&self, vm: &ObjectRef, spec: SnapshotSpec) -> Result<TaskHandle> {
        let op = "create snapshot";
        self.snapshot_check(op)?;
        let summary = self.find(vm)?;
        let count = self.snapshot_count(vm);
        let [create, ..] = verdicts(&summary, count);
        refuse(create, op)?;
        if spec.name.trim().is_empty() {
            return Err(Error::Invalid {
                message: "A snapshot needs a name".into(),
                ctx: Self::ctx(op),
            });
        }
        if spec.memory && summary.power != PowerState::On {
            return Err(Error::InvalidState {
                message: "Only a running VM has memory to keep".into(),
                ctx: Self::ctx(op),
            });
        }
        let n = 100 + self.snapshots.next.fetch_add(1, Ordering::Relaxed);
        {
            let mut store = self.snapshot_store();
            let list = store.entry(vm.clone()).or_default();
            let parent = list.iter().find(|s| s.is_current).map(|s| s.r#ref.clone());
            for s in list.iter_mut() {
                s.is_current = false;
            }
            let mem_mib = if spec.memory {
                summary.memory_mib.unwrap_or(0)
            } else {
                0
            };
            let mut new = Snapshot {
                is_current: true,
                ..snap(
                    vm,
                    n,
                    spec.name.trim(),
                    None,
                    Duration::ZERO,
                    spec.memory,
                    40 + mem_mib,
                )
            };
            new.parent = parent;
            new.description = spec.description;
            list.push(new);
        }
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Summary(Box::new(summary.clone())),
        };
        Ok(self.task(vm, &summary.name, "Create snapshot", change))
    }

    async fn revert(&self, snapshot: &ObjectRef) -> Result<TaskHandle> {
        let op = "revert snapshot";
        self.snapshot_check(op)?;
        let (vm, summary) = self.locate(snapshot, op)?;
        let [_, revert, _] = verdicts(&summary, self.snapshot_count(&vm));
        refuse(revert, op)?;
        let memory = {
            let mut store = self.snapshot_store();
            let list = store.entry(vm.clone()).or_default();
            let Some(target) = list.iter().position(|s| &s.r#ref == snapshot) else {
                return Err(Error::NotFound { ctx: Self::ctx(op) });
            };
            for (i, s) in list.iter_mut().enumerate() {
                s.is_current = i == target;
            }
            list[target].includes_memory == Some(true)
        };
        let power = if memory {
            PowerState::On
        } else {
            PowerState::Off
        };
        {
            let mut inner = self.lock();
            if let Some(row) = inner.vms.iter_mut().find(|v| v.r#ref == vm) {
                row.power = power;
                row.fetched_at = SystemTime::now();
            }
        }
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Power(power),
        };
        Ok(self.task(&vm, &summary.name, "Revert to snapshot", change))
    }

    async fn delete(&self, snapshot: &ObjectRef, children: bool) -> Result<TaskHandle> {
        let op = "delete snapshot";
        self.snapshot_check(op)?;
        if children {
            return Err(Error::Unsupported {
                what: "deleting a snapshot with its children",
            });
        }
        let (vm, summary) = self.locate(snapshot, op)?;
        let [_, _, delete] = verdicts(&summary, self.snapshot_count(&vm));
        refuse(delete, op)?;
        {
            let mut store = self.snapshot_store();
            let list = store.entry(vm.clone()).or_default();
            let Some(at) = list.iter().position(|s| &s.r#ref == snapshot) else {
                return Err(Error::NotFound { ctx: Self::ctx(op) });
            };
            let gone = list.remove(at);
            for s in list
                .iter_mut()
                .filter(|s| s.parent.as_ref() == Some(&gone.r#ref))
            {
                s.parent = gone.parent.clone();
            }
            if gone.is_current
                && let Some(p) = list
                    .iter_mut()
                    .find(|s| Some(&s.r#ref) == gone.parent.as_ref())
            {
                p.is_current = true;
            }
        }
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Summary(Box::new(summary.clone())),
        };
        Ok(self.task(&vm, &summary.name, "Delete snapshot", change))
    }
}
