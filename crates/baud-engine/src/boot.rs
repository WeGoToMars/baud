//! Boot options: reading them into `AppState::boot`, changing them, and "Power on into firmware
//! setup", which flags the VM to stop in its setup and then powers it on.

use std::sync::Arc;
use std::time::Duration;

use baud_core::{BootChange, BootConfig, Error, ObjectRef, PowerOp};

use crate::connection::Session;
use crate::load::{Read, reread};
use crate::vm::{Facet, Guard, Op, VmRecord};
use crate::{Engine, How, Seen, Shared, change, follow, refresh_vm, says};

pub fn no_boot() -> Error {
    Error::Unsupported {
        what: "boot options",
    }
}

/// Asks the platform for the VM's boot options.
pub(crate) async fn get(provider: &Session, vm: &ObjectRef) -> baud_core::Result<BootConfig> {
    provider.boot().ok_or_else(no_boot)?.get(vm).await
}

/// Reads the boot options into the VM's view (superseding any read on its way) and returns
/// them, while `guard` admits the record; otherwise the read is refused.
async fn read(
    shared: &Arc<Shared>,
    provider: &Session,
    vm: &ObjectRef,
    guard: Guard,
) -> Result<BootConfig, String> {
    let read = Read::start(shared, provider, vm, Facet::Boot, |r| guard.admits(r))
        .ok_or_else(|| Error::Cancelled.user_message())?;
    let config = get(provider, vm).await;
    let answer = config
        .as_ref()
        .map(Clone::clone)
        .map_err(|e| e.user_message());
    read.keep(config, |v| &mut v.boot);
    answer
}

async fn send_change(
    shared: &Shared,
    provider: &Session,
    vm: &ObjectRef,
    change: &BootChange,
    guard: Guard,
) -> Result<(), String> {
    let boot = provider.boot().ok_or_else(|| no_boot().user_message())?;
    let handle = boot.apply(vm, change).await.map_err(|e| e.user_message())?;
    follow(shared, provider, handle, Some((vm.clone(), guard)))
        .await
        .map_or(Ok(()), Err)
}

/// Sets "enter setup" on `vm` and confirms it, under the power reservation `guard`: if the VM
/// is removed (and maybe found again) meanwhile, the reservation no longer holds and arming
/// stops.
async fn arm_setup(
    shared: &Arc<Shared>,
    provider: &Session,
    vm: &ObjectRef,
    guard: Guard,
) -> Result<(), String> {
    match read(shared, provider, vm, guard).await?.enter_setup {
        Some(true) => return Ok(()),
        Some(false) => {}
        None => return Err("this VM doesn't support booting into firmware setup".into()),
    }
    guard.record(shared, provider, vm)?;
    let changed = send_change(shared, provider, vm, &BootChange::enter_setup(), guard).await;
    let config = read(shared, provider, vm, guard).await;
    changed?;
    if config?.enter_setup == Some(true) {
        Ok(())
    } else {
        Err("couldn't confirm that firmware setup was armed".into())
    }
}

/// How long after a boot the platform takes to clear "enter setup" (Cloud Director: a few
/// seconds; the flag still reads set right after the power-on task ends).
pub(crate) const SETTLE: Duration = Duration::from_secs(10);

/// Runs `op` on `vm`, unless it's no longer the machine `seen` names; with `setup`, first sets
/// "enter setup" and confirms it, and powers on only then. `done` hears as soon as the
/// platform's task ends, before the VM is read again; a failure also shows as a notice. After a
/// boot, the boot options are read again `delay` later (see [`settle`]).
pub(crate) fn power(
    shared: &Arc<Shared>,
    vm: ObjectRef,
    op: PowerOp,
    seen: Seen,
    setup: bool,
    delay: Duration,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    let mut notice = shared.named(op.label(), &vm);
    if setup {
        notice.push_str(" into firmware setup");
    }
    let how = How {
        op: Op::Power,
        seen,
        needs: |_| None,
        notice: Some(notice),
    };
    let arm = shared.clone();
    let send = move |s: Session, vm: ObjectRef, guard: Guard| async move {
        if setup {
            arm_setup(&arm, &s, &vm, guard).await?;
            // The VM may have left the list while arming.
            guard.record(&arm, &s, &vm)?;
        }
        says(s.power(&vm, op)).await
    };
    let reread = move |sh: Arc<Shared>, s: Session, vm: ObjectRef, guard: Guard, ok| async move {
        // Keep the marker until the row has its new power state and permissions.
        refresh_vm(&sh, &s, &vm, guard).await;
        if let (true, Ok(record)) = (ok, guard.record(&sh, &s, &vm)) {
            let (a, b) = (sh.clone(), s.clone());
            sh.spawn_for(&s, settle(a, b, vm, op, record, delay));
        }
    };
    let mark = move |r: &mut VmRecord| r.view_mut().pending_power = Some(op);
    change(shared, vm, how, mark, send, reread, done);
}

/// After `op` booted the VM, reads its boot options again once the firmware has taken the
/// "enter setup" flag (`delay` later), if anyone has read them and the last answer still has
/// it set. Only for `record`, the record `op` acted on: a VM found again since is left alone.
async fn settle(
    shared: Arc<Shared>,
    provider: Session,
    vm: ObjectRef,
    op: PowerOp,
    record: u64,
    delay: Duration,
) {
    if !matches!(op, PowerOp::On | PowerOp::Reboot | PowerOp::Reset) {
        return;
    }
    let flagged = |shared: &Shared| {
        let s = shared.state();
        s.record(&vm) == Some(record) && s.boot(&vm).and_then(|c| c.ok()?.enter_setup) == Some(true)
    };
    if !flagged(&shared) {
        return;
    }
    tokio::time::sleep(delay).await;
    if shared.is_current(&provider) && flagged(&shared) {
        reread(&shared, &provider, &vm, Facet::Boot, Guard::Record(record)).await;
    }
}

impl Engine {
    /// Changes the VM's boot options and hands the outcome to `done` on an engine thread: `Err`
    /// carries the user-facing reason. `AppState::boot` has the new options by then. `seen`
    /// as for [`Engine::reconfigure`].
    pub fn apply_boot(
        &self,
        vm: ObjectRef,
        seen: Seen,
        edit: BootChange,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        let how = How {
            op: Op::Boot,
            seen,
            // The send says when there are none; the dialog opens only on options it read.
            needs: |_| None,
            notice: None,
        };
        let send = |s: Session, vm: ObjectRef, _| {
            says(async move { s.boot().ok_or_else(no_boot)?.apply(&vm, &edit).await })
        };
        let reread = |sh: Arc<Shared>, s: Session, vm: ObjectRef, guard, _| async move {
            reread(&sh, &s, &vm, Facet::Boot, guard).await;
        };
        change(&self.shared, vm, how, |_| {}, send, reread, done);
    }

    /// Like [`Command::Power`](crate::Command::Power), but also calls `done` (on an engine
    /// thread) the moment the platform's task ends, before the VM is read again: a console
    /// asked for with the power-on can open while the VM is still in its firmware. A failure
    /// still shows as a notice. `seen` as for [`Engine::reconfigure`].
    pub fn power_then(
        &self,
        vm: ObjectRef,
        op: PowerOp,
        seen: Seen,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        power(&self.shared, vm, op, seen, false, SETTLE, done);
    }

    /// Flags the VM to stop in its firmware's setup on the next boot, then powers it on; `done`
    /// and `seen` as for [`Engine::power_then`]. If the flag can't be set, nothing is powered
    /// on and the reason shows as a notice.
    pub fn power_on_into_setup(
        &self,
        vm: ObjectRef,
        seen: Seen,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        power(&self.shared, vm, PowerOp::On, seen, true, SETTLE, done);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use baud_core::{ObjectKind, PowerState};

    use super::*;
    use crate::Command;
    use crate::tests::{WAIT, demo, wait_for};

    #[test]
    fn power_on_into_setup_flags_then_powers_on_and_reports_at_once() {
        let (engine, rx, _, conn) = demo();
        let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
        let (tx, done) = mpsc::channel();
        engine.power_on_into_setup(pve.clone(), Seen::default(), move |r| {
            let _ = tx.send(r);
        });
        assert_eq!(done.recv_timeout(WAIT).unwrap(), Ok(()));
        let s = wait_for(&rx, |s| {
            s.vms().iter().any(|r| {
                r.vm.r#ref == pve
                    && r.vm.power == PowerState::On
                    && s.pending_power(&r.vm.r#ref).is_none()
            })
        });
        let ops: Vec<&str> = s.tasks.iter().map(|t| t.operation.as_str()).collect();
        assert_eq!(
            ops[..2],
            ["Power on", "Edit boot options"],
            "newest first: the flag, then the power-on"
        );

        // Someone else's VM: the flag can't be set, so nothing powers on.
        let theirs = ObjectRef::new(conn, ObjectKind::Vm, "vm-scoreboard");
        engine.dispatch(Command::ShowAllVms(true));
        wait_for(&rx, |s| s.vms().iter().any(|r| r.vm.r#ref == theirs));
        let (tx, done) = mpsc::channel();
        engine.power_on_into_setup(theirs, Seen::default(), move |r| {
            let _ = tx.send(r);
        });
        assert!(done.recv_timeout(WAIT).unwrap().is_err());
        wait_for(&rx, |s| {
            s.notices
                .iter()
                .any(|n| n.text.contains("into firmware setup failed"))
        });
    }
}
