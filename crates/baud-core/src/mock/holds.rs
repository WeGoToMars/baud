//! Holds: a test keeps chosen replies in flight until it lets them through, to set up the
//! orderings a slow server produces (a reply landing after a disconnect, a list read before a
//! feed event landing after it). A held call works out its answer when it arrives and delivers
//! it when released. Each hold catches one call; later calls of the same kind go straight
//! through. The other knobs a test sets on the server's state and feed live here too.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use futures::channel::oneshot;

use super::{Inner, MockProvider, lock};
use crate::actions::Revision;
use crate::ids::ObjectRef;
use crate::task::{Change, ChangeHint};
use crate::vm::VmSummary;

impl Inner {
    pub(super) fn emit(&mut self, change: Change) {
        if let Some(subscribers) = &mut self.subscribers
            && !(self.quiet_removals && matches!(change, Change::Removed(_)))
        {
            let lost = matches!(change, Change::SessionLost { .. });
            subscribers.retain(|tx| tx.unbounded_send(change.clone()).is_ok() && !lost);
        }
    }
}

/// The calls a test can hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Call {
    ListVms,
    GetVm,
    AllowedActions,
    BootGet,
    HardwareApply,
    /// Reading a VM's CD/DVD drives.
    Drives,
    GuestStatus,
    MetricsCurrent,
    MetricsHistory,
    TaskHistory,
    /// Listing the user's own recent tasks.
    RecentTasks,
    /// Canceling a task.
    CancelTask,
    Logout,
    /// An ISO upload or a new VM's image, after a quarter is sent.
    Upload,
    /// Reading where new VMs can go and what they can be.
    NewVmOptions,
    /// A new VM, before it's made (after its image is sent).
    CreateVm,
    /// Deleting a VM, before it's gone.
    DeleteVm,
    /// Deleting a VM, once it's gone and the feed said so, before its task is returned.
    DeleteVmDone,
    /// Mounting the Tools installer, after it's in the drive.
    InstallTools,
    Nics,
    /// Changing a VM's notes, before they change.
    SetNotes,
    /// Reading a group's details.
    GroupGet,
    /// Reading the users a group can be given to.
    GroupUsers,
    /// A control on a whole group, once it has changed the group.
    GroupApply,
    /// A console's ticket, worked out when asked for.
    ConsoleTicket,
}

struct Hold {
    call: Call,
    obj: Option<ObjectRef>,
    /// Lets it through, and says it arrived; `None` makes it panic instead.
    gate: Option<Latch>,
}

type Latch = (oneshot::Receiver<()>, mpsc::Sender<()>);

#[derive(Default)]
pub(super) struct Holds {
    held: Mutex<Vec<Hold>>,
    /// How many of each call have arrived.
    calls: Mutex<HashMap<Call, usize>>,
    /// Each VM's `ActionSet::identity`, numbered when first asked for, and the last number
    /// given. A VM taken away and set again is another machine.
    identities: Mutex<(HashMap<ObjectRef, Option<u64>>, u64)>,
    /// Whether ids are given out again ([`MockProvider::reuse_ids`]).
    reuses_ids: AtomicBool,
}

/// One held call. Opening or dropping the gate lets it through.
pub struct Gate {
    release: oneshot::Sender<()>,
    entered: mpsc::Receiver<()>,
}

impl Gate {
    /// Blocks until the held call has reached the provider; panics after 30 seconds.
    pub fn wait_entered(&self) {
        self.entered
            .recv_timeout(Duration::from_secs(30))
            .expect("the held call reached the provider");
    }

    /// Whether the held call reaches the provider within `wait`.
    pub fn entered_within(&self, wait: Duration) -> bool {
        self.entered.recv_timeout(wait).is_ok()
    }

    /// Whether the held call was dropped unanswered: its caller gave up on it.
    pub fn dropped(&self) -> bool {
        self.release.is_canceled()
    }

    /// Delivers the held call's answer, which it worked out when it arrived.
    pub fn open(self) {
        let _ = self.release.send(());
    }
}

impl MockProvider {
    /// Holds the next `call` (about `obj`, or about anything for `None`) until the returned
    /// gate opens. Holds catch calls in the order they were set.
    pub fn hold(&self, call: Call, obj: Option<&ObjectRef>) -> Gate {
        let (release, wait) = oneshot::channel();
        let (tell, entered) = mpsc::channel();
        self.add_hold(call, obj, Some((wait, tell)));
        Gate { release, entered }
    }

    /// How many `call`s have reached the provider, held or not.
    pub fn calls(&self, call: Call) -> usize {
        lock(&self.holds.calls).get(&call).copied().unwrap_or(0)
    }

    /// Makes the next `call` (about `obj`, or anything for `None`) panic, as a provider bug
    /// would.
    pub fn panic_on(&self, call: Call, obj: Option<&ObjectRef>) {
        self.add_hold(call, obj, None);
    }

    fn add_hold(&self, call: Call, obj: Option<&ObjectRef>, gate: Option<Latch>) {
        let hold = Hold {
            call,
            obj: obj.cloned(),
            gate,
        };
        lock(&self.holds.held).push(hold);
    }

    /// The VM's identity, as `allowed_actions` reports it; none after [`Self::hide_identity`].
    pub(super) fn identity(&self, vm: &ObjectRef) -> Option<u64> {
        let (ids, last) = &mut *lock(&self.holds.identities);
        *ids.entry(vm.clone()).or_insert_with(|| {
            *last += 1;
            Some(*last)
        })
    }

    /// From now on `allowed_actions` can't say which machine the VM is, as Proxmox when it
    /// can't read the VM's config.
    pub fn hide_identity(&self, vm: &ObjectRef) {
        lock(&self.holds.identities).0.insert(vm.clone(), None);
    }

    /// Undoes [`Self::hide_identity`].
    pub fn show_identity(&self, vm: &ObjectRef) {
        self.forget_identity(vm);
    }

    /// From now on ids may be given out again, as on Proxmox: `allowed_actions` tells each VM's
    /// revision, until [`Self::hide_identity`].
    pub fn reuse_ids(&self) {
        self.holds.reuses_ids.store(true, Ordering::SeqCst);
    }

    pub(super) fn revision(&self, vm: &ObjectRef) -> Revision {
        if !self.holds.reuses_ids.load(Ordering::SeqCst) {
            return Revision::NotNeeded;
        }
        self.identity(vm).map_or(Revision::Unreadable, Revision::At)
    }

    /// Forgets the VM's identity: a VM set again under its ref is another machine.
    pub(super) fn forget_identity(&self, vm: &ObjectRef) {
        lock(&self.holds.identities).0.remove(vm);
    }

    /// Works out `answer` at once, then delivers it when a hold that catches the call lets
    /// it through (at once, if none does).
    pub(super) async fn reply<T>(
        &self,
        call: Call,
        obj: Option<&ObjectRef>,
        answer: impl FnOnce() -> T,
    ) -> T {
        let answer = answer();
        self.door(call, obj).await;
        answer
    }

    /// Waits before delivering if a hold catches this call.
    async fn door(&self, call: Call, obj: Option<&ObjectRef>) {
        *lock(&self.holds.calls).entry(call).or_default() += 1;
        let hold = {
            let mut holds = lock(&self.holds.held);
            let at = holds
                .iter()
                .position(|h| h.call == call && (h.obj.is_none() || h.obj.as_ref() == obj));
            at.map(|at| holds.remove(at))
        };
        if let Some(hold) = hold {
            let Some((release, entered)) = hold.gate else {
                panic!("mock: a test made {call:?} panic");
            };
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    /// Adds `vm`, or replaces the VM with its ref, without announcing it, as a server whose
    /// feed missed it.
    pub fn set_vm(&self, vm: VmSummary) {
        let mut inner = self.lock();
        match inner.vms.iter_mut().find(|v| v.r#ref == vm.r#ref) {
            Some(row) => *row = vm,
            None => inner.vms.push(vm),
        }
    }

    /// Deletes the VM without announcing it. A VM set again under its ref is another machine.
    pub fn take_vm(&self, vm: &ObjectRef) -> Option<VmSummary> {
        self.forget_identity(vm);
        let mut inner = self.lock();
        let at = inner.vms.iter().position(|v| &v.r#ref == vm)?;
        Some(inner.vms.remove(at))
    }

    /// [`Self::set_vm`], announced on the change feed.
    pub fn put_vm(&self, vm: VmSummary) {
        let obj = vm.r#ref.clone();
        self.set_vm(vm.clone());
        self.emit(Change::Upsert {
            obj,
            hint: ChangeHint::Summary(Box::new(vm)),
        });
    }

    /// [`Self::take_vm`], announced on the change feed.
    pub fn remove_vm(&self, vm: &ObjectRef) -> Option<VmSummary> {
        let removed = self.take_vm(vm)?;
        self.emit(Change::Removed(vm.clone()));
        Some(removed)
    }

    /// Announces `change` on the feed without changing anything, as a server's feed would:
    /// a lost session, a resync, or an event that only names a VM.
    pub fn emit(&self, change: Change) {
        self.lock().emit(change);
    }

    /// From now on every task is returned Running, and watching it yields `polls` Running
    /// updates before it ends. The change itself still applies at once, and task lookups,
    /// recent tasks and history report the task finished. 0 (the default) finishes tasks at
    /// once.
    pub fn slow_tasks(&self, polls: usize) {
        self.lock().slow_tasks = polls;
    }

    /// From now on removals aren't announced on the feed, as a polling feed (Proxmox) misses
    /// a VM deleted and made again under its id between two polls.
    pub fn quiet_removals(&self) {
        self.lock().quiet_removals = true;
    }
}
