//! The inventory: listing each connection's VMs and following its change feed. Lists and feed
//! events meet in the VM records (`vm.rs`): a list reply can't undo what was observed after the
//! list started, and it removes only VMs its own scope covers, so a list of the user's own VMs
//! never deletes VMs the scope merely hides. What the user may do to a VM is read on demand
//! (`Command::Load`), like its other facets.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::SystemTime;

use baud_core::{Change, ChangeHint, ConnectionId, Error, ObjectRef, VmSummary};

use crate::connection::{Conn, Live, Session, SummaryRead};
use crate::vm::{Facet, Guard};
use crate::{AppState, ConnStatus, NoticeKind, Shared, load, record_task};

/// A list request recorded by [`begin_refresh`], started once the lock is released.
pub(crate) struct RefreshJob {
    session: Session,
    ticket: u64,
    mine: bool,
}

impl RefreshJob {
    pub(crate) fn spawn(self, shared: &Arc<Shared>) {
        let sh = shared.clone();
        let session = self.session.clone();
        shared.spawn_for(&session, async move {
            refresh(&sh, &self.session, self.ticket, self.mine).await
        });
    }
}

/// Shows only the user's own VMs (`false`) or everyone's. Rows outside the new scope hide at
/// once; their records stay, since hiding them says nothing about whether they still exist.
pub(crate) fn set_scope(shared: &Shared, all: bool) -> bool {
    shared.transition(|core| {
        if core.app.show_all_vms == all {
            return false;
        }
        core.app.show_all_vms = all;
        for live in core.conns.values_mut().filter_map(Conn::live_mut) {
            live.refresh = None;
            live.removed.clear();
        }
        core.rows_dirty = true;
        true
    })
}

/// Records a new list request for `live`'s connection, superseding any on its way. The
/// caller publishes the state, then spawns the returned job.
pub(crate) fn begin_refresh(s: &mut AppState, live: &mut Live) -> RefreshJob {
    let session = live.session.clone();
    let conn = session.conn();
    let ticket = live.next_seq();
    // Drives aren't on the feed: a refresh rereads them when next shown, not with a read that
    // started before it.
    let reread: Vec<ObjectRef> = live
        .vms
        .iter()
        .filter(|(_, r)| r.view().media.is_some())
        .map(|(vm, _)| vm.clone())
        .collect();
    for vm in reread {
        if let Some(record) = live.record_mut(&vm) {
            record.view_mut().media = None;
            record.drop_read(Facet::Media);
        }
    }
    if let Some(view) = s.connections.iter_mut().find(|c| c.id == conn) {
        view.status = ConnStatus::Loading;
    }
    live.refresh = Some(ticket);
    // Removals seen before this request are already in its answer.
    live.removed.clear();
    RefreshJob {
        session,
        ticket,
        mine: !s.show_all_vms,
    }
}

/// Lists the connection's VMs again; with `expected`, only while that session is current.
pub(crate) fn request_refresh(
    shared: &Arc<Shared>,
    conn: ConnectionId,
    expected: Option<&Session>,
) {
    let mut job = None;
    shared.transition(|core| {
        let Some((s, live)) = core.live_by_conn(conn) else {
            return false;
        };
        if expected.is_some_and(|e| !live.session.is(e)) {
            return false;
        }
        job = Some(begin_refresh(s, live));
        true
    });
    if let Some(job) = job {
        job.spawn(shared);
    }
}

async fn refresh(shared: &Shared, session: &Session, ticket: u64, mine: bool) {
    let listed = session.provider().list_vms(mine).await;
    finish_list(shared, session, ticket, mine, listed);
}

/// Commits a list reply, if it's still the connection's current request, and marks the
/// connection ready. A list refused for the credentials or the certificate signs it out.
fn finish_list(
    shared: &Shared,
    session: &Session,
    ticket: u64,
    mine: bool,
    listed: baud_core::Result<Vec<VmSummary>>,
) {
    let conn = session.conn();
    shared.transition(|core| {
        let Some((s, live)) = core.live_mut(session) else {
            return false;
        };
        if live.refresh != Some(ticket) {
            return false;
        }
        live.refresh = None;
        let status = match listed {
            Ok(listed) => {
                merge_list(live, ticket, mine, listed);
                ConnStatus::Ready
            }
            Err(error) => {
                live.removed.clear();
                let msg = error.user_message();
                s.notify(NoticeKind::Error, format!("Couldn't load VMs\n{msg}"));
                match error {
                    Error::Auth(_) => ConnStatus::NeedsSignIn(msg),
                    _ => ConnStatus::failed(&error),
                }
            }
        };
        if let ConnStatus::NeedsSignIn(_) | ConnStatus::CertificateChanged { .. } = status {
            return core
                .sign_out(session, status)
                .is_some_and(|out| out.finish(shared, None));
        } else if let Some(view) = s.connections.iter_mut().find(|c| c.id == conn) {
            view.status = status;
        }
        true
    });
}

/// Reconciles the records with a list that started at `ticket`. Anything observed since
/// then (a feed summary, a read, a removal) wins over the list. A VM the list omits is gone
/// only if the list was everyone's: a list of the user's own (Mine) can leave out a VM that
/// merely changed owner, so there it's hidden (`unlisted`) and keeps its record.
fn merge_list(live: &mut Live, ticket: u64, mine: bool, listed: Vec<VmSummary>) {
    let newer = |live: &Live, vm: &ObjectRef| {
        live.record(vm).is_some_and(|r| r.observed > ticket)
            || live.summary_read(vm).is_some_and(|t| t > ticket)
            || live.removed.get(vm).is_some_and(|t| *t > ticket)
    };
    let listed: Vec<VmSummary> = listed.into_iter().filter(|vm| vm.listed(mine)).collect();
    let present: HashSet<&ObjectRef> = listed.iter().map(|vm| &vm.r#ref).collect();
    let omitted: Vec<ObjectRef> = live
        .vms
        .iter()
        .filter(|(vm, r)| r.summary().listed(mine) && !present.contains(vm))
        .map(|(vm, _)| vm.clone())
        .collect();
    let authoritative = !mine;
    // Summary reads that started before this list, about VMs it leaves out and that have no
    // record: their answers would bring back what the list just settled. (Under Mine such a
    // VM is either gone or someone else's, so nothing is lost; showing everyone's VMs lists
    // again.)
    let stale: Vec<ObjectRef> = live
        .summary_reads
        .iter()
        .filter(|(vm, r)| r.ticket < ticket && !present.contains(vm) && live.record(vm).is_none())
        .map(|(vm, _)| vm.clone())
        .collect();
    for vm in stale {
        live.summary_reads.remove(&vm);
    }
    for vm in omitted {
        let observed = live.record(&vm).is_some_and(|r| r.observed > ticket);
        if observed || live.removed.get(&vm).is_some_and(|t| *t > ticket) {
            continue;
        }
        if live.summary_read(&vm).is_some_and(|t| t > ticket) {
            // A read on its way decides; if it fails, this list's verdict stands.
            if let Some(record) = live.record_mut(&vm) {
                record.omitted = Some(authoritative);
            }
        } else {
            // An older read's answer must not undo this.
            if live.summary_read(&vm).is_some_and(|t| t < ticket) {
                live.summary_reads.remove(&vm);
            }
            apply_omission(live, &vm, authoritative);
        }
    }
    for summary in listed {
        if !newer(live, &summary.r#ref) {
            live.observe(summary, ticket);
        }
    }
    // No list on its way can refer to older removals.
    live.removed.clear();
}

/// Acts on a list leaving `vm` out: everyone's list removes it, Mine hides it.
fn apply_omission(live: &mut Live, vm: &ObjectRef, authoritative: bool) {
    if authoritative {
        live.remove_vm(vm);
    } else if let Some(record) = live.record_mut(vm) {
        record.unlisted = true;
        live.rows_dirty = true;
    }
}

/// Applies an observed summary. With `expected`, it answers that summary read, which must
/// still be current; with `create`, it may add a VM not known yet. A template is never kept:
/// the app doesn't show them, and a VM made into one is gone from its point of view.
fn publish_vm(
    shared: &Shared,
    session: &Session,
    summary: VmSummary,
    expected: Option<u64>,
    create: bool,
) {
    let vm = summary.r#ref.clone();
    shared.update_live(session, |_, live| {
        if let Some(ticket) = expected {
            if live.summary_read(&vm) != Some(ticket) {
                return false;
            }
            live.summary_reads.remove(&vm);
        }
        if summary.is_template {
            let known = live.record(&vm).is_some();
            live.remove_vm(&vm);
            return known;
        }
        if !create && live.record(&vm).is_none() {
            return false;
        }
        let seq = live.next_seq();
        live.observe(summary, seq);
        true
    });
}

/// Records a read of `vm`'s summary (applying `hint`, a power state the feed already reported)
/// and returns its ticket. Recorded before the read is sent, so a removal that arrives after
/// this point invalidates it. Without `create`, only for a VM with a record that `guard`
/// (if any) admits: a reread after a change never stands for a VM found again since.
fn begin_summary_read(
    shared: &Shared,
    session: &Session,
    vm: &ObjectRef,
    hint: Option<baud_core::PowerState>,
    create: bool,
    guard: Option<Guard>,
) -> Option<u64> {
    let mut ticket = None;
    shared.update_live(session, |_, live| {
        if !create
            && !live
                .record(vm)
                .is_some_and(|r| guard.is_none_or(|g| g.admits(r)))
        {
            return false;
        }
        let seq = live.next_seq();
        ticket = Some(seq);
        let read = SummaryRead {
            ticket: seq,
            started: SystemTime::now(),
        };
        live.summary_reads.insert(vm.clone(), read);
        hint.is_some_and(|power| live.amend(vm, seq, |summary| summary.power = power))
    });
    ticket
}

/// Reads `vm`'s summary for read `ticket`. `create` lets the answer add a VM not known yet
/// (feed events may, rereads after a change may not).
async fn finish_summary_read(
    shared: &Shared,
    session: &Session,
    vm: &ObjectRef,
    ticket: u64,
    create: bool,
) {
    match session.get_vm(vm).await {
        Ok(detail) => publish_vm(shared, session, detail.summary, Some(ticket), create),
        Err(error) => {
            shared.update_live(session, |_, live| {
                if live.summary_read(vm) != Some(ticket) {
                    return false;
                }
                live.summary_reads.remove(vm);
                if matches!(error, Error::NotFound { .. }) {
                    live.remove_vm(vm);
                    return true;
                }
                // A list that left the VM out was waiting on this read.
                match live.record_mut(vm).and_then(|r| r.omitted.take()) {
                    Some(authoritative) => {
                        apply_omission(live, vm, authoritative);
                        true
                    }
                    None => false,
                }
            });
        }
    }
}

/// Rereads a VM after this app changed it, while `guard` still admits its record. Updates the
/// record; never recreates one. Then it waits for the VM's new permissions too, so the change's
/// busy marker holds until the buttons it gates are right.
pub(crate) async fn refresh_vm(
    shared: &Arc<Shared>,
    session: &Session,
    vm: &ObjectRef,
    guard: Guard,
) {
    let Some(ticket) = begin_summary_read(shared, session, vm, None, false, Some(guard)) else {
        return;
    };
    finish_summary_read(shared, session, vm, ticket, false).await;
    load::reread(shared, session, vm, Facet::Permissions, guard).await;
}

/// Applies one change-feed event. Never waits on the network, so one slow read can't hold
/// back later events.
pub(crate) fn apply_change(shared: &Arc<Shared>, session: &Session, change: Change) {
    let conn = session.conn();
    match change {
        Change::Upsert {
            obj,
            hint: ChangeHint::Summary(summary),
        } if summary.r#ref == obj => publish_vm(shared, session, *summary, None, true),
        Change::Upsert { obj, hint } => {
            let power = match hint {
                ChangeHint::Power(power) => Some(power),
                _ => None,
            };
            // The read runs beside the feed; its ticket is recorded first, in feed order.
            if let Some(ticket) = begin_summary_read(shared, session, &obj, power, true, None) {
                let (sh, s) = (shared.clone(), session.clone());
                shared.spawn_for(session, async move {
                    finish_summary_read(&sh, &s, &obj, ticket, true).await
                });
            }
        }
        Change::Removed(obj) => {
            shared.update_live(session, |_, live| {
                live.remove_vm(&obj);
                true
            });
        }
        Change::Task(task) => {
            shared.update_live(session, |s, live| {
                record_task(s, live, task, None);
                true
            });
        }
        Change::SessionLost { reason } => {
            let status = ConnStatus::NeedsSignIn(format!("Signed out. {reason}"));
            shared.transition(|core| {
                core.sign_out(session, status)
                    .is_some_and(|out| out.finish(shared, None))
            });
        }
        Change::Resync => request_refresh(shared, conn, Some(session)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, Engine};
    use baud_core::mock::{MockProvider, demo_vms};

    /// Registers a demo provider without starting its feed or its first list.
    fn installed(engine: &Engine, conn: ConnectionId) -> Session {
        let mut session = None;
        engine.shared.transition(|core| {
            let registered = core
                .register(MockProvider::demo(conn), Some("Mock".into()), None)
                .unwrap();
            assert!(registered.replaced.session.is_none());
            session = Some(registered.session);
            true
        });
        session.unwrap()
    }

    fn ticket(engine: &Engine, conn: ConnectionId) -> u64 {
        let mut ticket = 0;
        engine.shared.transition(|core| {
            let live = core.live_by_conn(conn).unwrap().1;
            ticket = live.next_seq();
            live.refresh = Some(ticket);
            true
        });
        ticket
    }

    #[test]
    fn stale_list_cannot_override_newer_requests_scope_or_provider() {
        let engine = Engine::new();
        let conn = ConnectionId::new();
        let old = installed(&engine, conn);
        let first = ticket(&engine, conn);
        let second = ticket(&engine, conn);
        let list = || Ok(demo_vms(conn, std::time::SystemTime::now()));
        let taken = |engine: &Engine| !engine.snapshot().vms().is_empty();
        finish_list(&engine.shared, &old, first, true, list());
        assert!(!taken(&engine));

        assert!(set_scope(&engine.shared, true));
        finish_list(&engine.shared, &old, second, true, list());
        assert!(!taken(&engine));
        let third = ticket(&engine, conn);
        engine.dispatch(Command::Disconnect(conn));
        let current = installed(&engine, conn);
        let fourth = ticket(&engine, conn);
        finish_list(&engine.shared, &old, third, false, list());
        assert!(!taken(&engine));
        finish_list(&engine.shared, &current, fourth, false, list());
        assert_eq!(engine.snapshot().vms().len(), 6);
        let s = engine.snapshot();
        assert!(s.vms().iter().all(|row| s.actions(&row.vm.r#ref).is_none()));
    }

    #[test]
    fn stale_list_preserves_feed_summaries_and_removals() {
        let engine = Engine::new();
        let conn = ConnectionId::new();
        let provider = installed(&engine, conn);
        let list = demo_vms(conn, std::time::SystemTime::now());
        let refresh = ticket(&engine, conn);
        let mut updated = list[0].clone();
        updated.name = "Renamed by feed".into();
        let removed = list[1].r#ref.clone();
        let obj = updated.r#ref.clone();
        apply_change(
            &engine.shared,
            &provider,
            Change::Upsert {
                obj,
                hint: ChangeHint::Summary(Box::new(updated.clone())),
            },
        );
        apply_change(&engine.shared, &provider, Change::Removed(removed.clone()));
        finish_list(&engine.shared, &provider, refresh, true, Ok(list));
        let state = engine.snapshot();
        assert_eq!(state.connection(conn).unwrap().status, ConnStatus::Ready);
        assert!(state.vms().iter().any(|row| row.vm.name == updated.name));
        assert!(state.vms().iter().all(|row| row.vm.r#ref != removed));
    }
}
