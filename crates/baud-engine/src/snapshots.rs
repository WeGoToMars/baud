//! Snapshots: taking, reverting and deleting them. The list is a cached facet (`Command::Load`
//! → `AppState::snapshots`). Every change follows its task, then rereads the list and the VM;
//! a failure becomes a notice.

use std::sync::Arc;

use baud_core::{Error, ObjectRef, SnapshotSpec};

use crate::connection::Session;
use crate::load::reread;
use crate::vm::{Facet, Op, VmRecord};
use crate::{Engine, How, Seen, Shared, change, refresh_vm, says};

/// A snapshot change: what [`Engine::change_snapshot`] runs, and what a VM shows while this app
/// waits on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotOp {
    Create(SnapshotSpec),
    Revert(ObjectRef),
    Delete(ObjectRef),
}

pub(crate) fn no_snapshots() -> Error {
    Error::Unsupported { what: "snapshots" }
}

impl Engine {
    /// Takes, reverts or deletes (keeping its children) a snapshot of `vm`, then rereads the
    /// VM and the list, and hands the outcome to `done` (on an engine thread); a failure also
    /// shows as a notice. `seen` as for [`Engine::reconfigure`].
    pub fn change_snapshot(
        &self,
        vm: ObjectRef,
        seen: Seen,
        op: SnapshotOp,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        apply(&self.shared, vm, op, seen, done);
    }
}

fn apply(
    shared: &Arc<Shared>,
    vm: ObjectRef,
    op: SnapshotOp,
    seen: Seen,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    let what = match &op {
        SnapshotOp::Create(_) => "Snapshot",
        SnapshotOp::Revert(_) => "Revert",
        SnapshotOp::Delete(_) => "Delete snapshot of",
    };
    let how = How {
        op: Op::Snapshot,
        seen,
        lasting: !matches!(op, SnapshotOp::Create(_)),
        needs: |s| s.snapshots().is_none().then(no_snapshots),
        notice: Some(shared.named(what, &vm)),
    };
    let pending = op.clone();
    let mark = |r: &mut VmRecord| r.view_mut().pending_snapshot = Some(pending);
    let send = |s: Session, vm: ObjectRef, _| {
        says(async move {
            let snaps = s.snapshots().ok_or_else(no_snapshots)?;
            match op {
                SnapshotOp::Create(spec) => snaps.create(&vm, spec).await,
                SnapshotOp::Revert(snap) => snaps.revert(&snap).await,
                SnapshotOp::Delete(snap) => snaps.delete(&snap, false).await,
            }
        })
    };
    // A revert can change the power state, and the counts gate the buttons.
    let reread = |sh: Arc<Shared>, s: Session, vm: ObjectRef, guard, _| async move {
        refresh_vm(&sh, &s, &vm, guard).await;
        reread(&sh, &s, &vm, Facet::Snapshots, guard).await;
    };
    change(shared, vm, how, mark, send, reread, done);
}
