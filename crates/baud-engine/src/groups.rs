//! Groups run as one (Cloud Director vApps): their details, read into [`AppState::groups`],
//! and the controls that act on a whole group. While a control runs, each of the group's
//! machines holds an [`Op::Group`] reservation, so it shows busy and nothing else starts on it,
//! as during a change to that machine alone. When the task ends the machines and the group are
//! read again before the reservations go.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use baud_core::tuning::GROUP_FRESH;
use baud_core::{Error, GroupChange, GroupDetail, ObjectRef, PowerState, VmSummary};

use crate::change::says;
use crate::connection::{Live, Session};
use crate::history::follow;
use crate::load::{self, Read};
use crate::state::Cached;
use crate::vm::{Op, Slot, Ticket, VmRecord};
use crate::{AppState, Engine, Facet, Reply, Seen, Shared, caught, later, refresh_vm};

/// What the engine knows about one group beyond its machines' summaries.
#[derive(Clone, Debug, Default)]
pub struct GroupView {
    /// Its details and verdicts, once read (`Command::LoadGroup`).
    pub detail: Option<Cached<GroupDetail>>,
    /// The control this app is running on it.
    pub pending: Option<GroupChange>,
    /// The read on its way, by request id.
    read: Option<u64>,
    /// The reservation of the control on its way.
    reserved: Option<u64>,
    /// What its machines looked like when the details were read ([`basis`]).
    basis: u64,
}

impl GroupView {
    /// Whether a read of its details is on its way. A reload keeps showing the last answer.
    pub fn loading(&self) -> bool {
        self.read.is_some()
    }

    /// Whether `Command::LoadGroup` would read it now: nothing is on its way, and the details
    /// are missing, failed, older than [`GROUP_FRESH`], or from before its machines last
    /// changed (one added, powered, given away), which their verdicts depend on.
    fn wants(&self, basis: u64, now: Instant) -> bool {
        self.read.is_none()
            && self.reserved.is_none()
            && self.detail.as_ref().is_none_or(|c| {
                c.ok().is_none() || now.duration_since(c.at) >= GROUP_FRESH || self.basis != basis
            })
    }
}

/// A change confirmed for a group's machines, refused once the platform lists others.
const MACHINES_CHANGED: &str = "This vApp's VMs changed. Check the vApp and try again.";
/// A delete confirmed without the machines it deletes.
const MACHINES_UNKNOWN: &str = "This vApp's VMs haven't been read yet. Try again.";

/// Which machines `d` lists, as its [`Seen::record`]: a group is the one it was while it has
/// the same machines, since its platform (Cloud Director) never gives an id out again.
fn machines(d: &GroupDetail) -> u64 {
    let mut ids: Vec<&str> = d.machines.iter().map(|vm| vm.id.as_str()).collect();
    ids.sort_unstable();
    let mut h = DefaultHasher::new();
    ids.hash(&mut h);
    h.finish()
}

/// Whether `vm` is in `group`.
fn in_group(vm: &VmSummary, group: &ObjectRef) -> bool {
    vm.group.as_ref().is_some_and(|g| g.r#ref == *group)
}

impl Live {
    /// The group's machines this session has seen, in any scope.
    fn members(&self, group: &ObjectRef) -> Vec<ObjectRef> {
        let mut members: Vec<ObjectRef> = (self.vms.iter())
            .filter(|(_, r)| in_group(r.summary(), group))
            .map(|(vm, _)| vm.clone())
            .collect();
        members.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
        members
    }

    /// A digest of what the group's verdicts depend on: which machines it has, and their power,
    /// ownership and lease end.
    fn basis(&self, group: &ObjectRef) -> u64 {
        let mut h = DefaultHasher::new();
        for vm in self.members(group) {
            let s = self.record(&vm).expect("a member").summary();
            (
                &s.r#ref,
                s.power,
                s.owned_by_me,
                s.expiry.as_ref().map(|e| e.at),
            )
                .hash(&mut h);
        }
        h.finish()
    }

    fn group_mut(&mut self, group: &ObjectRef) -> &mut GroupView {
        Arc::make_mut(self.groups.entry(group.clone()).or_default())
    }

    /// Starts a read of the group's details if `force` or the view wants one; its request id.
    fn start_group_read(&mut self, group: &ObjectRef, force: bool) -> Option<u64> {
        let basis = self.basis(group);
        let id = self.next_seq();
        let wants = (self.groups.get(group)).is_none_or(|v| v.wants(basis, Instant::now()));
        if !force && !wants {
            return None;
        }
        let view = self.group_mut(group);
        view.read = Some(id);
        view.basis = basis;
        Some(id)
    }

    /// Reserves the group, and [`Op::Group`] on each of its machines, for `change`; a power
    /// operation also shows as their pending power. The group's reservation id and each
    /// machine's, or why not.
    fn reserve_group(
        &mut self,
        group: &ObjectRef,
        change: &GroupChange,
    ) -> Result<(u64, Vec<(ObjectRef, u64)>), String> {
        if self.groups.get(group).is_some_and(|v| v.reserved.is_some()) {
            return Err("Another change to this vApp is still running.".into());
        }
        let members = self.members(group);
        for vm in &members {
            // The person acted on the vApp, so the reason speaks of it, not of one VM.
            Op::Group
                .clash(self.record(vm).expect("a member").view())
                .map_err(|_| "A change to one of its VMs is still running.")?;
        }
        let power = match change {
            GroupChange::Power(op) => Some(*op),
            _ => None,
        };
        let mut held = Vec::with_capacity(members.len());
        for vm in members {
            let id = self.reserve(&vm, Op::Group, |r| {
                if power.is_some() {
                    r.view_mut().pending_power = power;
                }
                Ok(())
            })?;
            held.push((vm, id));
        }
        let id = self.next_seq();
        let view = self.group_mut(group);
        view.reserved = Some(id);
        view.pending = Some(change.clone());
        Ok((id, held))
    }
}

/// The reservations of a control on a group, let go on every way out of its work: the
/// group's first, then its machines'.
struct Hold {
    shared: Arc<Shared>,
    session: Session,
    group: ObjectRef,
    id: u64,
    members: Vec<(ObjectRef, Ticket)>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let (group, id) = (&self.group, self.id);
        self.shared.update_live(&self.session, |_, live| {
            let held = (live.groups.get(group)).is_some_and(|v| v.reserved == Some(id));
            if held {
                let view = live.group_mut(group);
                view.reserved = None;
                view.pending = None;
            }
            held
        });
    }
}

/// The error for a platform without group controls, as a dialog's read of
/// [`baud_core::Groups`] (through [`Engine::ask`]) needs it.
pub fn no_groups() -> Error {
    Error::Unsupported {
        what: "vApp controls",
    }
}

/// `Command::LoadGroup`: reads the group's details if its view wants them now.
pub(crate) fn request(shared: &Arc<Shared>, group: ObjectRef) {
    let Some(session) = shared.session(group.conn) else {
        return;
    };
    let mut id = None;
    shared.update_live(&session, |_, live| {
        id = live.start_group_read(&group, false);
        id.is_some()
    });
    if let Some(id) = id {
        let (sh, s) = (shared.clone(), session.clone());
        shared.spawn_for(&session, async move { fetch(&sh, &s, group, id).await });
    }
}

/// Asks the platform for the group's details and keeps them, if read `id` is still current.
async fn fetch(shared: &Shared, s: &Session, group: ObjectRef, id: u64) {
    let read = async { s.groups().ok_or_else(no_groups)?.get(&group).await };
    let cached = Cached {
        result: caught(read)
            .await
            .and_then(|r| r)
            .map_err(|e| e.user_message()),
        at: Instant::now(),
        power: PowerState::Unknown,
    };
    shared.update_live(s, |_, live| {
        let current = (live.groups.get(&group)).is_some_and(|v| v.read == Some(id));
        if current {
            let view = live.group_mut(&group);
            view.read = None;
            view.detail = Some(cached);
        }
        current
    });
}

/// Runs `change` on the group and tells `done` how it went; with `notice`, a failure also shows
/// as a notice. It's refused at once while the group or one of its machines has a change on its
/// way, and before the platform is asked to change anything once it lists other machines in
/// the group than `seen` names. After the task the machines are read again (or, once the group
/// is deleted, dropped from the list), then the group.
pub(crate) fn change(
    shared: &Arc<Shared>,
    group: ObjectRef,
    seen: Seen,
    change: GroupChange,
    notice: bool,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    let Some(session) = shared.session(group.conn) else {
        return later(shared, done, Err(Error::Canceled.user_message()));
    };
    let subject = notice.then(|| format!("{} {}", change.label(), shared.group_name(&group)));
    let (sh, s) = (shared.clone(), session.clone());
    let done = move |result: Result<(), String>| {
        if let (Err(why), Some(subject)) = (&result, subject) {
            sh.notify_for(&s, format!("{subject} failed\n{why}"));
        }
        done(result);
    };
    if session.groups().is_none() {
        return later(shared, done, Err(no_groups().user_message()));
    }
    let mut reserved = Err(Error::Canceled.user_message());
    shared.update_live(&session, |_, live| {
        reserved = live.reserve_group(&group, &change);
        reserved.is_ok()
    });
    let (id, members) = match reserved {
        Ok(r) => r,
        Err(why) => return later(shared, done, Err(why)),
    };
    // Built at once, so a panic or a lost session still lets every reservation go.
    let members = (members.into_iter())
        .map(|(vm, id)| {
            let ticket = Ticket::new(shared, &session, &vm, Slot::Op(Op::Group), id);
            (vm, ticket)
        })
        .collect();
    let hold = Hold {
        shared: shared.clone(),
        session: session.clone(),
        group: group.clone(),
        id,
        members,
    };
    let (sh, s) = (shared.clone(), session.clone());
    let work = move |reply: Reply<Result<(), String>>| async move {
        let result = async {
            let groups = s.groups().ok_or_else(|| no_groups().user_message())?;
            if seen.record.is_none() && change == GroupChange::Delete {
                return Err(MACHINES_UNKNOWN.to_owned());
            }
            if let Some(was) = seen.record {
                let now = groups.get(&group).await.map_err(|e| e.user_message())?;
                if machines(&now) != was {
                    return Err(MACHINES_CHANGED.to_owned());
                }
            }
            let task = says(groups.apply(&group, &change)).await?;
            follow(&sh, &s, task, None).await.map_or(Ok(()), Err)
        };
        let result = result.await;
        let deleted = result.is_ok() && change == GroupChange::Delete;
        // A group's snapshot is one in each machine's own list too.
        let snapshots = matches!(
            change,
            GroupChange::TakeSnapshot(_)
                | GroupChange::RevertSnapshot(_)
                | GroupChange::RemoveSnapshot(_)
        );
        // The change's own result is what `done` hears, even if a reread panics.
        let reads = reread(&sh, &s, &group, &hold.members, deleted, snapshots);
        let _ = caught(reads).await;
        drop(hold);
        reply.send(result);
    };
    shared.spawn_for_reply(&session, done, |e| Err(e.user_message()), work);
}

/// Shows what the change left: the machines read again (their snapshot lists too, where shown,
/// after a `snapshots` change), or, once the group is deleted, dropped with it (Cloud Director
/// can't tell a deleted object from a forbidden one); then the group read again. A machine found
/// again meanwhile is another record, left alone.
async fn reread(
    shared: &Arc<Shared>,
    s: &Session,
    group: &ObjectRef,
    members: &[(ObjectRef, Ticket)],
    deleted: bool,
    snapshots: bool,
) {
    if deleted {
        shared.update_live(s, |_, live| {
            for (vm, ticket) in members {
                if live.record(vm).is_some_and(|r| ticket.guard().admits(r)) {
                    live.remove_vm(vm);
                }
            }
            live.groups.remove(group);
            true
        });
        return;
    }
    let reads = members.iter().map(|(vm, ticket)| async move {
        let guard = ticket.guard();
        refresh_vm(shared, s, vm, guard).await;
        if snapshots {
            let shown = |r: &VmRecord| guard.admits(r) && r.view().snapshots.is_some();
            if let Some(read) = Read::start(shared, s, vm, Facet::Snapshots, shown) {
                load::fetch(s, vm, Facet::Snapshots, read).await;
            }
        }
    });
    futures::future::join_all(reads).await;
    let mut id = None;
    shared.update_live(s, |_, live| {
        id = live.start_group_read(group, true);
        id.is_some()
    });
    if let Some(id) = id {
        fetch(shared, s, group.clone(), id).await;
    }
}

impl Shared {
    /// The group, named as its listed machines name it, for a notice.
    fn group_name(&self, group: &ObjectRef) -> String {
        let s = self.state();
        let mut listed = s.vms().iter().filter_map(|r| r.vm.group.as_ref());
        match listed.find(|g| g.r#ref == *group) {
            Some(g) => format!("vApp {}", g.name),
            None => "vApp".into(),
        }
    }
}

impl Engine {
    /// Runs `change` on the group, as `Command::ChangeGroup` does, for the machines `seen`
    /// names ([`AppState::seen`]; `Seen::default()` checks nothing), and hands the outcome to
    /// `done` (on an engine thread) instead of a notice: `Err` carries the user-facing reason.
    /// For dialogs.
    pub fn change_group(
        &self,
        group: ObjectRef,
        seen: Seen,
        change: GroupChange,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        self::change(&self.shared, group, seen, change, false, done);
    }
}

impl AppState {
    /// The group as a change confirmed for it names it: by its machines, once its details are
    /// read ([`AppState::seen`]).
    pub(crate) fn group_seen(&self, group: &ObjectRef) -> Seen {
        Seen {
            record: self.group_detail(group).and_then(Cached::ok).map(machines),
            ..Seen::default()
        }
    }

    /// What the engine knows about `group` beyond its machines.
    pub fn group(&self, group: &ObjectRef) -> Option<&GroupView> {
        self.groups.get(group).map(Arc::as_ref)
    }

    /// The group's details as last read.
    pub fn group_detail(&self, group: &ObjectRef) -> Option<&Cached<GroupDetail>> {
        self.group(group)?.detail.as_ref()
    }
}
