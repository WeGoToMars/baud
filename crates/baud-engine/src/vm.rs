//! VM records. Each logged-in connection keeps one record per VM it has observed (listed, or
//! reported by its change feed). The record owns the VM's summary and the [`VmView`] the UI
//! sees, which holds the read on its way for each facet and the reservation held by each kind
//! of change. Removing the record drops all of it at once.
//!
//! Every read or reservation gets an id from the session's sequence, held by a [`Ticket`]. A
//! reply writes only while its session is current and the record still holds that id, so a
//! reply can't recreate a removed VM's details (a rediscovered VM gets a new record), end
//! another request's read, or release another change's reservation.

use std::sync::Arc;
use std::time::SystemTime;

use baud_core::{ObjectRef, VmSummary};

use crate::connection::{Live, Session};
use crate::state::VmView;
use crate::{AppState, Shared};

/// What the engine reads about a VM beyond its summary, one read of each at a time
/// ([`VmView::loading`]). `Command::Load` asks for one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Facet {
    Permissions,
    Boot,
    Media,
    Network,
    Snapshots,
    History,
    /// Kept fresh by `Command::WatchUsage`; `Command::Load` doesn't read it.
    Usage,
    Guest,
    Thumbnail,
    /// The lease end dates and lengths of the VM's vApp.
    Leases,
    /// The VM's facts and notes (`Provider::get_vm`).
    About,
}

pub(crate) const FACETS: usize = 11;

/// A kind of change to one VM this app may have on its way ([`VmView::busy`]). One of each
/// at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Power,
    /// Renewing the lease of the VM's vApp.
    Renew,
    /// CPUs, memory or disks.
    Reconfigure,
    /// An insert or eject, or mounting the guest tools.
    Media,
    Network,
    /// A boot options change.
    Boot,
    Snapshot,
    /// Deleting the VM. While it holds, no other change starts, and it starts only when none
    /// is on its way. The VM leaves the list once the platform's task ends.
    Delete,
    /// Saving the VM's notes.
    Notes,
    /// A control on the VM's whole group (`Command::ChangeGroup`). While it holds, no other
    /// change starts, and it starts only when none is on its way.
    Group,
}

pub(crate) const OPS: usize = 10;

const OPS_ALL: [Op; OPS] = [
    Op::Power,
    Op::Renew,
    Op::Reconfigure,
    Op::Media,
    Op::Network,
    Op::Boot,
    Op::Snapshot,
    Op::Delete,
    Op::Notes,
    Op::Group,
];

impl Op {
    /// Refuses this change, saying why, while `v` shows one it can't run beside.
    pub(crate) fn clash(self, v: &VmView) -> Result<(), String> {
        if v.busy(Op::Delete) {
            return Err("this VM is being deleted".into());
        }
        if v.busy(Op::Group) {
            return Err("a change to its vApp is running".into());
        }
        let clash: &[Op] = match self {
            Op::Power | Op::Boot => &[Op::Power, Op::Boot],
            Op::Delete | Op::Group => &OPS_ALL,
            _ => std::slice::from_ref(&self),
        };
        if !clash.iter().any(|op| v.busy(*op)) {
            return Ok(());
        }
        Err(match self {
            Op::Power | Op::Boot => "a power or boot operation on this VM is already running",
            Op::Renew => "a lease renewal of this VM is already running",
            Op::Reconfigure => "a change to this VM is already running",
            Op::Media => "a change to this VM's media is already running",
            Op::Network => "a change to this VM's network is already running",
            Op::Snapshot => "a snapshot change on this VM is already running",
            Op::Delete => "wait for the change on its way to finish",
            Op::Notes => "the notes of this VM are already being saved",
            Op::Group => "wait for the change to one of its VMs to finish",
        }
        .into())
    }
}

/// What a [`Ticket`] holds on a VM's record: a read or a change of one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    Read(Facet),
    Op(Op),
}

/// What a reply or a delayed step must still find on the VM's record before it acts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Guard {
    /// The ticket that started it still holds its slot.
    Ticket(Slot, u64),
    /// It's still the same record (the VM wasn't removed and found again).
    Record(u64),
}

impl Guard {
    pub(crate) fn admits(self, record: &VmRecord) -> bool {
        match self {
            Guard::Ticket(slot, id) => record.holder(slot) == Some(id),
            Guard::Record(id) => record.id == id,
        }
    }

    /// The VM's record number, while `session` is current and the record still admits this;
    /// else why not. A record that doesn't is the VM found again.
    pub(crate) fn record(
        self,
        shared: &Shared,
        session: &Session,
        vm: &ObjectRef,
    ) -> Result<u64, String> {
        let mut core = shared.core();
        match core.live_mut(session).and_then(|(_, live)| live.record(vm)) {
            Some(r) if self.admits(r) => Ok(r.id),
            Some(_) => Err(crate::REPLACED.into()),
            None => Err(baud_core::Error::Cancelled.user_message()),
        }
    }
}

/// A read or a reservation on one VM's record, owned by the work it started. Dropping it lets
/// the slot go if it still holds it, on every way out of that work, a panic included. Tickets
/// live in tasks, never in the engine's state, so none is dropped under the engine lock.
pub(crate) struct Ticket {
    shared: Arc<Shared>,
    session: Session,
    vm: ObjectRef,
    slot: Slot,
    id: u64,
}

impl Ticket {
    pub(crate) fn new(
        shared: &Arc<Shared>,
        session: &Session,
        vm: &ObjectRef,
        slot: Slot,
        id: u64,
    ) -> Self {
        Self {
            shared: shared.clone(),
            session: session.clone(),
            vm: vm.clone(),
            slot,
            id,
        }
    }

    /// What a reply or a later step of this work must still find on the record.
    pub(crate) fn guard(&self) -> Guard {
        Guard::Ticket(self.slot, self.id)
    }

    /// Lets the slot go with `f`, if its session is current and the record still waits on it.
    pub(crate) fn finish(self, f: impl FnOnce(&mut AppState, &mut VmRecord)) {
        let (vm, slot, id) = (&self.vm, self.slot, self.id);
        self.shared.update_live(&self.session, |s, live| {
            live.release(vm, slot, id).map(|r| f(s, r)).is_some()
        });
    }
}

impl Drop for Ticket {
    /// Work that ends without [`Ticket::finish`] (a panic) leaves nothing showing as loading,
    /// so the view can be read again.
    fn drop(&mut self) {
        let (vm, slot, id) = (&self.vm, self.slot, self.id);
        self.shared.update_live(&self.session, |_, live| {
            live.release(vm, slot, id).is_some()
        });
    }
}

pub(crate) struct VmRecord {
    /// This record's number, unique within the session (see `VmView::record`).
    pub(crate) id: u64,
    summary: VmSummary,
    /// When the summary was last observed (feed or read), in the session's sequence. A list
    /// that started earlier can't overwrite it.
    pub(crate) observed: u64,
    /// A filtered list (Mine) left the VM out. It may be gone, or just no longer match the
    /// filter (another owner): hidden, but kept with its details until an unfiltered list or
    /// an explicit removal settles it, or it's observed again.
    pub(crate) unlisted: bool,
    /// A list left the VM out but couldn't act on it, because a newer summary read was on its
    /// way: `Some(true)` for an unfiltered list (the VM is gone), `Some(false)` for a filtered
    /// one (hide it). Applied if that read fails; cleared by any observation.
    pub(crate) omitted: Option<bool>,
    view: Arc<VmView>,
}

impl VmRecord {
    fn new(summary: VmSummary, observed: u64, id: u64) -> Self {
        Self {
            id,
            summary,
            observed,
            unlisted: false,
            omitted: None,
            view: Arc::new(VmView {
                record: id,
                ..VmView::default()
            }),
        }
    }

    pub(crate) fn summary(&self) -> &VmSummary {
        &self.summary
    }

    /// Whether the table shows the VM; `mine` shows only the user's own.
    pub(crate) fn shown(&self, mine: bool) -> bool {
        !self.unlisted && self.summary.listed(mine)
    }

    pub(crate) fn view(&self) -> &VmView {
        &self.view
    }

    pub(crate) fn shared_view(&self) -> Arc<VmView> {
        self.view.clone()
    }

    /// The view to change. Copied first if a published snapshot still shares it.
    pub(crate) fn view_mut(&mut self) -> &mut VmView {
        Arc::make_mut(&mut self.view)
    }

    /// Replaces the summary, forgetting the permissions read for the old one once a field their
    /// verdicts use changes.
    fn set_summary(&mut self, summary: VmSummary) {
        let (old, new) = (&self.summary, &summary);
        if (old.power, old.agent, old.owned_by_me) != (new.power, new.agent, new.owned_by_me)
            || (&old.expiry, &old.group) != (&new.expiry, &new.group)
        {
            self.forget();
        }
        self.summary = summary;
    }

    /// Forgets the VM's permissions and lease dates (a power change or a renewal moves those),
    /// with any read of them on its way; the next `Command::Load` reads them again.
    pub(crate) fn forget(&mut self) {
        let v = self.view_mut();
        v.permissions = None;
        v.leases = None;
        self.drop_read(Facet::Permissions);
        self.drop_read(Facet::Leases);
    }

    /// Drops the read of `facet` on its way, so its reply changes nothing.
    pub(crate) fn drop_read(&mut self, facet: Facet) {
        self.hold(Slot::Read(facet), None);
    }

    /// The ticket holding `slot`. A VM removed and found again has a new record, so work
    /// started on the old one can't act on it.
    fn holder(&self, slot: Slot) -> Option<u64> {
        match slot {
            Slot::Read(facet) => self.view.reads[facet as usize],
            Slot::Op(op) => self.view.reserved[op as usize],
        }
    }

    /// Gives `slot` to ticket `id`, or lets it go for `None`.
    fn hold(&mut self, slot: Slot, id: Option<u64>) {
        let v = self.view_mut();
        match slot {
            Slot::Read(facet) => v.reads[facet as usize] = id,
            Slot::Op(op) => v.reserved[op as usize] = id,
        }
    }
}

impl Live {
    /// The next number in this session's sequence: request ids, list tickets, observations.
    pub(crate) fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    pub(crate) fn record(&self, vm: &ObjectRef) -> Option<&VmRecord> {
        self.vms.get(vm)
    }

    pub(crate) fn record_mut(&mut self, vm: &ObjectRef) -> Option<&mut VmRecord> {
        self.vms.get_mut(vm)
    }

    /// Records an observation of `summary` made at `seq`, creating the VM's record if needed.
    /// A changed summary may drop the permissions read for the old one (`set_summary`).
    pub(crate) fn observe(&mut self, mut summary: VmSummary, seq: u64) -> &mut VmRecord {
        let vm = summary.r#ref.clone();
        // A summary asked for before the one shown (a poll that started earlier) changes
        // nothing, whichever arrived first. One shown from ahead of the clock (the clock went
        // back) doesn't hold the row.
        let shown = self.vms.get(&vm).map(|r| r.summary.fetched_at);
        if shown.is_some_and(|t| summary.fetched_at < t && t <= SystemTime::now()) {
            return self.vms.get_mut(&vm).expect("just found");
        }
        self.removed.remove(&vm);
        // A new record gets its own number, even when one list creates many at one ticket.
        let id = if self.vms.contains_key(&vm) {
            0
        } else {
            self.next_seq()
        };
        let record = match self.vms.entry(vm) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                self.rows_dirty = true;
                e.insert(VmRecord::new(summary.clone(), seq, id))
            }
        };
        record.observed = record.observed.max(seq);
        record.omitted = None;
        // A summary read that started before this observation can't overwrite it.
        if self
            .summary_reads
            .get(&summary.r#ref)
            .is_some_and(|t| *t <= seq)
        {
            self.summary_reads.remove(&summary.r#ref);
        }
        let record = self.vms.get_mut(&summary.r#ref).expect("just inserted");
        if std::mem::take(&mut record.unlisted) {
            self.rows_dirty = true;
        }
        summary.fill_from(&record.summary);
        if record.summary != summary {
            record.set_summary(summary);
            self.rows_dirty = true;
        }
        record
    }

    /// Changes the summary in place (a power hint), as an observation made at `seq`.
    pub(crate) fn amend(
        &mut self,
        vm: &ObjectRef,
        seq: u64,
        f: impl FnOnce(&mut VmSummary),
    ) -> bool {
        let Some(record) = self.vms.get_mut(vm) else {
            return false;
        };
        let mut summary = record.summary.clone();
        f(&mut summary);
        record.set_summary(summary);
        record.observed = record.observed.max(seq);
        self.rows_dirty = true;
        true
    }

    /// Removes the VM and everything known about it. While a list is on its way, remembers
    /// the removal so that list can't bring the VM back.
    pub(crate) fn remove_vm(&mut self, vm: &ObjectRef) {
        let seq = self.next_seq();
        self.summary_reads.remove(vm);
        if self.refresh.is_some() {
            self.removed.insert(vm.clone(), seq);
        }
        if self.vms.remove(vm).is_some() {
            self.rows_dirty = true;
        }
    }

    /// Starts a `read` of `vm` if `start` agrees, superseding any read of that kind on its way.
    /// Returns the request id the reply must carry.
    pub(crate) fn start_read(
        &mut self,
        vm: &ObjectRef,
        facet: Facet,
        start: impl FnOnce(&mut VmRecord) -> bool,
    ) -> Option<u64> {
        let id = self.next_seq();
        let record = self.record_mut(vm)?;
        if !start(record) {
            return None;
        }
        record.hold(Slot::Read(facet), Some(id));
        Some(id)
    }

    /// Reserves `op` on `vm` if `check` agrees (it sees the record and says why not). Returns
    /// the reservation's id.
    pub(crate) fn reserve(
        &mut self,
        vm: &ObjectRef,
        op: Op,
        check: impl FnOnce(&mut VmRecord) -> Result<(), String>,
    ) -> Result<u64, String> {
        let id = self.next_seq();
        let record = self
            .record_mut(vm)
            .ok_or_else(|| baud_core::Error::Cancelled.user_message())?;
        check(record)?;
        record.hold(Slot::Op(op), Some(id));
        Ok(id)
    }

    /// Lets `slot` go, if ticket `id` still holds it: the record, if it did.
    pub(crate) fn release(&mut self, vm: &ObjectRef, slot: Slot, id: u64) -> Option<&mut VmRecord> {
        let record = self
            .vms
            .get_mut(vm)
            .filter(|r| r.holder(slot) == Some(id))?;
        record.hold(slot, None);
        // What the change's caller showed as pending goes with it.
        let v = record.view_mut();
        match slot {
            Slot::Op(Op::Power | Op::Group) => v.pending_power = None,
            Slot::Op(Op::Snapshot) => v.pending_snapshot = None,
            _ => {}
        }
        Some(record)
    }
}
