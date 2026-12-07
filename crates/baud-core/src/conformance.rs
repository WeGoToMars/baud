//! The promises every [`Provider`] makes, as checks a provider's tests can run: the mock's
//! below, and each real provider's against its fake server. A check panics with what broke.
//!
//! The providers' fake-server tests exercise login refusal, logout and failed task polls.
//!
//! [`read_only`] and [`task_reads`] pin `Tasks::get`, `Leases::get`, `VmDetail`'s facts and
//! notes, and the Clone verdict for every provider.

use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use futures::{StreamExt, TryStreamExt};

use crate::{
    Action, AuthError, Change, Error, ExpiryKind, ObjectRef, PowerOp, Provider, TaskInfo, TaskRef,
    TaskState, VmSummary,
};

/// Cloud Director answers 403 for a VM that doesn't exist, so `NotFoundOrForbidden` counts
/// too. Other providers answer `NotFound`, the only error the engine treats as gone.
fn not_found(e: Error) -> bool {
    matches!(
        e,
        Error::NotFound { .. } | Error::NotFoundOrForbidden { .. }
    )
}

/// For every listed VM, and `missing`, a VM that doesn't exist:
/// - Lists hold no templates and no VM twice; `mine` lists some of them, none someone else's.
/// - `get_vm` returns the same ref. A summary is complete whatever call built it. A
///   list may leave unknown what only `get_vm` reads (`VmSummary::fill_from` keeps it), but
///   never says otherwise.
/// - The detail's facts have distinct labels, its notes aren't blank, and its snapshot count
///   is what `Snapshots::list` lists.
/// - `Leases::get` ends the runtime lease when the summary's expiry says.
/// - `allowed_actions` has a verdict for every power operation, and a Clone verdict for every
///   VM or for none.
/// - `Groups::get` of each listed VM's group names it among its machines, with a verdict for
///   every power operation.
/// - `get_vm`, `allowed_actions` and `Leases::get` answer `NotFound` for `missing`.
pub async fn read_only(p: &dyn Provider, missing: &ObjectRef) {
    let vms = p.list_vms(false).await.expect("list_vms");
    let mine = p.list_vms(true).await.expect("list_vms(mine)");
    assert!(vms.iter().all(|vm| !vm.is_template), "a template is listed");
    for vm in &mine {
        let listed = vms.iter().any(|v| v.r#ref == vm.r#ref);
        assert!(listed && vm.owned_by_me != Some(false), "{vm:?}");
    }
    let mut seen = HashSet::new();
    let mut clone = HashSet::new();
    for vm in &vms {
        let id = &vm.r#ref;
        assert!(seen.insert(id), "{id:?} is listed twice");
        let got = p.get_vm(id).await.expect("get_vm of a listed VM");
        let mut listed = VmSummary {
            fetched_at: got.summary.fetched_at,
            ..vm.clone()
        };
        listed.fill_from(&got.summary);
        assert_eq!(listed, got.summary, "the list and get_vm disagree");
        let labels: HashSet<&str> = got.facts.iter().map(|(k, _)| k.as_str()).collect();
        assert!(
            labels.len() == got.facts.len() && !labels.contains(""),
            "{got:?}"
        );
        assert!(
            got.notes.as_ref().is_none_or(|n| !n.trim().is_empty()),
            "{got:?}"
        );
        if let (Some(count), Some(s)) = (got.snapshots_count, p.snapshots()) {
            let listed = s.list(id).await.expect("Snapshots::list").len();
            assert_eq!(count as usize, listed, "snapshot count of {id:?}");
        }
        if let Some(leases) = p.leases() {
            let lease = leases.get(id).await.expect("Leases::get");
            let runtime = vm
                .expiry
                .as_ref()
                .filter(|e| e.kind == ExpiryKind::RuntimeLease);
            assert_eq!(lease.runtime_expires_at, runtime.map(|e| e.at), "{id:?}");
        }
        let set = p.allowed_actions(id).await.expect("allowed_actions");
        for op in PowerOp::ALL {
            let has = set.verdicts.contains_key(&Action::Power(op));
            assert!(has, "no verdict for {op:?} on {id:?}");
        }
        clone.insert(set.verdicts.contains_key(&Action::Clone));
        if let (Some(groups), Some(group)) = (p.groups(), &vm.group) {
            let got = groups.get(&group.r#ref).await.expect("Groups::get");
            assert!(
                got.r#ref == group.r#ref && got.machines.contains(id),
                "{got:?}"
            );
            for op in PowerOp::ALL {
                let has = got.actions.verdicts.contains_key(&Action::Power(op));
                assert!(has, "no verdict for {op:?} on {group:?}");
            }
        }
    }
    assert!(clone.len() < 2, "a Clone verdict for some VMs only");
    assert!(p.get_vm(missing).await.is_err_and(not_found));
    assert!(p.allowed_actions(missing).await.is_err_and(not_found));
    if let Some(leases) = p.leases() {
        assert!(leases.get(missing).await.is_err_and(not_found));
    }
}

/// `done` is a finished task. `Tasks::get` returns it, finished and no longer cancellable;
/// `recent` lists this connection's tasks newest first, each running or finished in the last
/// day, `done` (if there) as `get` has it; and cancelling `done` changes nothing, whatever
/// `cancel` answers.
pub async fn task_reads(p: &dyn Provider, done: &TaskRef) {
    let tasks = p.tasks();
    let got = tasks.get(done).await.expect("Tasks::get");
    assert_eq!(&got.r#ref, done);
    assert!(got.state.is_terminal() && !got.cancellable, "{got:?}");
    let since = SystemTime::now() - Duration::from_secs(86_400);
    let items = tasks.recent(since).await.expect("Tasks::recent");
    assert!(items.iter().all(|t| t.r#ref.conn == done.conn), "{items:?}");
    let started: Vec<_> = items.iter().filter_map(|t| t.started_at).collect();
    assert!(
        started.is_sorted_by(|a, b| a >= b),
        "not newest first: {items:?}"
    );
    let recent = |t: &TaskInfo| !t.state.is_terminal() || t.finished_at.is_none_or(|f| f >= since);
    assert!(items.iter().all(|t| recent(t) && !t.noise), "{items:?}");
    let listed = items.iter().find(|t| t.r#ref == *done);
    assert!(listed.is_none_or(|t| t.state == got.state), "{listed:?}");
    let _ = tasks.cancel(done).await;
    let after = tasks.get(done).await.expect("Tasks::get after cancel");
    assert_eq!(
        after.state, got.state,
        "cancelling a finished task changed it"
    );
}

/// Watching `task` yields Queued or Running updates, then one terminal item, and never an
/// error: a watch survives a failed poll along the way. Returns how many
/// updates came before the terminal one.
pub async fn task_watch(p: &dyn Provider, task: TaskRef) -> usize {
    let items: Vec<TaskInfo> = p.tasks().watch(task).try_collect().await.expect("watch");
    let Some((last, before)) = items.split_last() else {
        panic!("the watch yielded nothing");
    };
    let waiting = |t: &TaskInfo| matches!(t.state, TaskState::Queued | TaskState::Running);
    assert!(last.state.is_terminal(), "{items:?}");
    assert!(before.iter().all(waiting), "{items:?}");
    before.len()
}

/// A refused login ends each subscription, and later requests never retry it.
pub async fn refused_login_is_final(p: &dyn Provider, vm: &ObjectRef, logins: &dyn Fn() -> usize) {
    let before = logins();
    for feed in [p.changes(), p.changes()] {
        let changes =
            tokio::time::timeout(Duration::from_secs(30), feed.take(2).collect::<Vec<_>>())
                .await
                .expect("the feed ends");
        assert!(
            matches!(changes[..], [Change::SessionLost { .. }]),
            "{changes:?}"
        );
    }
    assert!(matches!(
        p.get_vm(vm).await,
        Err(Error::Auth(AuthError::InvalidCredentials))
    ));
    assert!(p.allowed_actions(vm).await.is_err());
    assert_eq!(logins(), before + 1, "one refused login");
}

/// Logout means no further logins. After `logout`, calls fail without logging in;
/// `logins` counts the login attempts the server saw. It ends the change feed, and
/// isn't a lost session.
pub async fn no_login_after_logout(p: &dyn Provider, vm: &ObjectRef, logins: &dyn Fn() -> usize) {
    let mut feed = p.changes();
    assert!(futures::poll!(feed.next()).is_pending());
    p.logout().await.expect("logout");
    let before = logins();
    assert!(p.get_vm(vm).await.is_err(), "a call after logout succeeded");
    for mut feed in [feed, p.changes()] {
        let next = tokio::time::timeout(Duration::from_secs(30), feed.next())
            .await
            .expect("the feed ends");
        assert!(next.is_none(), "logout sent {next:?}");
    }
    assert_eq!(logins(), before, "logged in again after logout");
}
