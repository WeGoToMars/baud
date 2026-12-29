//! Deleting a VM: reserve it so nothing else starts on it, run `Provisioning::delete_vm`,
//! follow the platform's task, then drop the VM from the list. The VM goes as soon as the
//! task succeeds rather than when a reread says it's gone, since some platforms (VCD) can't
//! tell a deleted object from a forbidden one.

use std::sync::Arc;

use baud_core::{Change, ChangeHint, Confirmed, Error, ObjectRef, Revision};

use crate::connection::Session;
use crate::inventory::apply_change;
use crate::state::digest;
use crate::vm::{Guard, Op};
use crate::{Engine, How, Seen, Shared, change, refresh_vm, says};

fn unsupported() -> Error {
    Error::Unsupported {
        what: "deleting VMs",
    }
}

impl Engine {
    /// Deletes the VM and its disks (`Provisioning::delete_vm`), follows the task and drops the
    /// VM from the list once it ends, then hands the outcome to `done` (on an engine thread); a
    /// failure also shows as a notice. The VM must be off and no other change of this app on
    /// its way; `VmView::busy(Op::Delete)` shows it's running. `seen` as for
    /// [`Engine::reconfigure`].
    pub fn delete_vm(
        &self,
        vm: ObjectRef,
        seen: Seen,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        let how = How {
            op: Op::Delete,
            seen,
            lasting: true,
            needs: |s| s.provisioning().is_none().then(unsupported),
            notice: Some(self.shared.named("Delete", &vm)),
        };
        let group = {
            let app = self.snapshot();
            let group = app.row(&vm).and_then(|r| r.vm.group.as_ref());
            let confirmed = group.filter(|g| seen.group == Some(digest(g.r#ref.id.as_str())));
            confirmed.map(|g| g.r#ref.clone())
        };
        let was = Confirmed {
            revision: seen.revision.map_or(Revision::NotNeeded, Revision::At),
            group,
        };
        let send = |s: Session, vm: ObjectRef, _| {
            says(async move {
                let p = s.provisioning().ok_or_else(unsupported)?;
                p.delete_vm(&vm, Some(&was)).await
            })
        };
        change(&self.shared, vm, how, |_| {}, send, reread, done);
    }
}

/// After a failure, shows what's there now: the platform may have got part way (a VCD
/// undeploy). After the delete, drops the VM, but only the record it reserved: a VM made again
/// under the ref meanwhile is another machine.
async fn reread(sh: Arc<Shared>, s: Session, vm: ObjectRef, guard: Guard, deleted: bool) {
    if !deleted {
        return refresh_vm(&sh, &s, &vm, guard).await;
    }
    let removed = sh.update_live(&s, |_, live| {
        let held = live.record(&vm).is_some_and(|r| guard.admits(r));
        if held {
            live.remove_vm(&vm);
        }
        held
    });
    // Proxmox reuses ids: a VM made again under the ref within one poll kept this record. Read
    // the ref again, as a feed event would.
    if removed {
        let hint = ChangeHint::Unknown;
        apply_change(&sh, &s, Change::Upsert { obj: vm, hint });
    }
}
