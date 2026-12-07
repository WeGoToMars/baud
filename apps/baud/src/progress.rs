//! Busy marks: a ring that fills when the work reports how far along it is, a spinner when it
//! doesn't. Server tasks report a percentage on VCD and vSphere (Proxmox has none), and many
//! sit at 0 until they finish, so 0 counts as no number: an empty ring that never moves reads
//! as stuck, a spinner doesn't.

use baud_core::{ObjectRef, TaskInfo, TaskState};
use baud_engine::AppState;
use rune::El;
use rune_kit::{Kit, ProgressCircle, Spinner};

/// How far along the task is, 0–1, while it runs and says.
pub fn of_task(t: &TaskInfo) -> Option<f32> {
    match t.state {
        TaskState::Queued | TaskState::Running => t
            .progress
            .filter(|p| *p > 0)
            .map(|p| f32::from(p.min(100)) / 100.0),
        _ => None,
    }
}

/// How far along the newest running task on `vm` is, when it says.
pub fn of_vm(app: &AppState, vm: &ObjectRef) -> Option<f32> {
    app.tasks
        .iter()
        .find(|t| {
            t.target.as_ref() == Some(vm)
                && matches!(t.state, TaskState::Queued | TaskState::Running)
        })
        .and_then(of_task)
}

/// A ring filled to `done` (0–1), or a spinner without one. `what` names the work for
/// assistive technology ("Delete").
pub fn mark(done: Option<f32>, size: f32, what: &str, k: &Kit) -> El {
    match done {
        Some(f) => ProgressCircle::new(f.clamp(0.0, 1.0))
            .size(size)
            .label(what)
            .build(k),
        None => Spinner::new().size(size).build(k),
    }
}
