//! The Activity list's server tasks: the signed-in user's own tasks on each connection, read
//! with `Tasks::recent` when the app asks, and cancelled from it. A list is marked for a reread
//! when this app starts, cancels or loses track of a task there, when the change feed reports a
//! task new to this app, and when a baud window shows again or an agent connects
//! ([`Command::Shown`](crate::Command::Shown)). In between, a listed task shows what this app
//! hears of it.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use baud_core::{ConnectionId, TaskInfo, TaskRef};

use crate::{AppState, NoticeKind, Shared, caught};

/// How far back finished tasks are listed.
const ACTIVITY_SPAN: Duration = Duration::from_secs(24 * 3600);

/// One connection's own tasks, as last read.
#[derive(Clone, Debug, Default)]
pub struct ActivityView {
    /// Newest first: every running task and those that finished in the last day.
    pub tasks: Vec<TaskInfo>,
    /// When the list was last read, whether it worked or not: `None` until then, and again
    /// once marked for a reread, so a shown list is read again at once.
    pub read_at: Option<Instant>,
    /// A read is on its way.
    pub loading: bool,
    /// Why the last read failed, for the user.
    pub error: Option<String>,
    /// How often the list was marked for a reread: a read already on its way when a task
    /// starts answers too early to count as fresh.
    marks: u64,
}

/// Marks `conn`'s list for a reread at once. A list never read is read when it first shows.
pub(crate) fn stale(s: &mut AppState, conn: ConnectionId) {
    if let Some(a) = s.activity.get_mut(&conn) {
        a.read_at = None;
        a.marks += 1;
    }
}

/// Marks every list for a reread when a baud window shows again or an agent connects. Changes
/// made while the feeds were paused may be missing from the lists too, and a read that failed
/// is tried again. Returns false when there are no lists.
pub(crate) fn all_stale(s: &mut AppState) -> bool {
    let conns: Vec<ConnectionId> = s.activity.keys().copied().collect();
    conns.iter().for_each(|&conn| stale(s, conn));
    !conns.is_empty()
}

/// Reads `conn`'s tasks, unless a read is on its way.
pub(crate) fn read(shared: &Arc<Shared>, conn: ConnectionId) {
    let Some(session) = shared.session(conn) else {
        return;
    };
    let mut marks = 0;
    let go = shared.update_live(&session, |s, _| {
        let a = s.activity.entry(conn).or_default();
        marks = a.marks;
        !std::mem::replace(&mut a.loading, true)
    });
    if !go {
        return;
    }
    let (sh, s) = (shared.clone(), session.clone());
    shared.spawn_for(&session, async move {
        let since = SystemTime::now() - ACTIVITY_SPAN;
        let read = caught(s.tasks().recent(since)).await.and_then(|r| r);
        let now = Instant::now();
        sh.update_live(&s, |app, _| {
            let read = read.map(|mut tasks| {
                // A task this app started keeps its own label: the server may name it after
                // what it did instead ("Delete vApp" for a vApp's last machine). One it heard
                // end stays ended, though the server's list may lag.
                for t in &mut tasks {
                    if let Some(own) = app.tasks.iter().find(|o| o.r#ref == t.r#ref) {
                        t.operation.clone_from(&own.operation);
                        if own.state.is_terminal() {
                            heard(t, own);
                        }
                    }
                }
                tasks
            });
            let a = app.activity.entry(conn).or_default();
            a.loading = false;
            a.read_at = (a.marks == marks).then_some(now);
            match read {
                Ok(tasks) => {
                    a.tasks = tasks;
                    a.error = None;
                }
                Err(e) => a.error = Some(e.user_message()),
            }
            true
        });
    });
}

/// Updates `row`, a task in the Activity list, with what this app last heard of that task
/// between reads of the list, from following it or from the change feed. A row whose task has
/// ended stays as it is.
pub(crate) fn heard(row: &mut TaskInfo, task: &TaskInfo) {
    if row.state.is_terminal() {
        return;
    }
    row.state = task.state;
    row.progress = task.progress;
    row.finished_at = task.finished_at;
    row.error.clone_from(&task.error);
}

/// Asks the server to stop `task`. A refusal becomes a notice; either way the list is read
/// again at once.
pub(crate) fn cancel(shared: &Arc<Shared>, task: TaskRef) {
    let Some(session) = shared.session(task.conn) else {
        return;
    };
    let (sh, s) = (shared.clone(), session.clone());
    shared.spawn_for(&session, async move {
        let result = caught(s.tasks().cancel(&task)).await.and_then(|r| r);
        sh.update_live(&s, |app, _| {
            if let Err(e) = result {
                let what = named(app, &task);
                let why = e.user_message();
                app.notify(NoticeKind::Error, format!("Couldn't cancel {what}\n{why}"));
            }
            stale(app, task.conn);
            true
        });
    });
}

/// The task as the list names it: "Power on on pve-test", or "the task" once it's gone.
fn named(app: &AppState, task: &TaskRef) -> String {
    let mut listed = app
        .activity
        .get(&task.conn)
        .into_iter()
        .flat_map(|a| &a.tasks);
    listed
        .find(|t| t.r#ref == *task)
        .map_or_else(|| "the task".into(), TaskInfo::named)
}

#[cfg(test)]
mod tests {
    use baud_core::mock::{Call, DEMO_USER};
    use baud_core::{Change, ObjectKind, ObjectRef, PowerOp, TaskState};

    use super::*;
    use crate::tests::{demo, wait_for};
    use crate::{Command, Seen};

    fn view(s: &AppState, conn: ConnectionId) -> ActivityView {
        s.activity.get(&conn).cloned().unwrap_or_default()
    }

    fn read(s: &AppState, conn: ConnectionId) -> bool {
        let a = view(s, conn);
        a.read_at.is_some() && !a.loading
    }

    /// A long task of the demo user's on pve-test, running and cancellable.
    fn cloning(conn: ConnectionId) -> TaskInfo {
        TaskInfo {
            r#ref: TaskRef {
                conn,
                id: "clone-1".into(),
            },
            operation: "Clone".into(),
            target: Some(ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test")),
            target_name: Some("pve-test".into()),
            state: TaskState::Running,
            progress: Some(10),
            started_at: Some(SystemTime::now()),
            finished_at: None,
            cancellable: true,
            error: None,
            noise: false,
            user: Some(DEMO_USER.into()),
        }
    }

    /// A read on its way when a task starts answers too early to count as fresh, and asking
    /// again meanwhile doesn't start a second read.
    #[test]
    fn a_read_overtaken_by_a_new_task_is_not_fresh() {
        let (engine, rx, mock, conn) = demo();
        let gate = mock.hold(Call::RecentTasks, None);
        engine.dispatch(Command::LoadActivity(conn));
        gate.wait_entered();
        engine.dispatch(Command::LoadActivity(conn));
        engine.dispatch(Command::Power(
            ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test"),
            PowerOp::On,
            Seen::default(),
        ));
        wait_for(&rx, |s| {
            s.tasks.iter().any(|t| t.operation == PowerOp::On.label())
        });
        gate.open();
        let s = wait_for(&rx, |s| !view(s, conn).loading);
        assert!(view(&s, conn).read_at.is_none(), "read again");
        assert_eq!(mock.calls(Call::RecentTasks), 1, "one read at a time");
    }

    /// The list isn't read again on a timer: a listed task shows the end the app hears of (here
    /// from the feed) at once, and a later read that still lists it running doesn't undo that.
    #[test]
    fn a_listed_task_shows_the_end_the_app_hears_of() {
        let (engine, rx, mock, conn) = demo();
        let task = cloning(conn);
        mock.add_past_task(task.clone());
        engine.dispatch(Command::LoadActivity(conn));
        wait_for(&rx, |s| read(s, conn));
        mock.emit(Change::Task(TaskInfo {
            state: TaskState::Succeeded,
            finished_at: Some(SystemTime::now()),
            ..task
        }));
        let s = wait_for(&rx, |s| view(s, conn).tasks[0].state.is_terminal());
        assert_eq!(view(&s, conn).tasks[0].state, TaskState::Succeeded);

        let first = view(&s, conn).read_at;
        engine.dispatch(Command::LoadActivity(conn));
        let s = wait_for(&rx, |s| read(s, conn) && view(s, conn).read_at != first);
        assert_eq!(view(&s, conn).tasks[0].state, TaskState::Succeeded);
        assert_eq!(mock.calls(Call::RecentTasks), 2);
    }

    /// A task the feed reports that the list doesn't show yet marks the list for a reread once,
    /// which then shows it.
    #[test]
    fn a_task_started_elsewhere_is_read_into_the_list() {
        let (engine, rx, mock, conn) = demo();
        engine.dispatch(Command::LoadActivity(conn));
        let s = wait_for(&rx, |s| read(s, conn));
        assert!(view(&s, conn).tasks.is_empty());
        let task = cloning(conn);
        mock.add_past_task(task.clone());
        mock.emit(Change::Task(task.clone()));
        wait_for(&rx, |s| view(s, conn).read_at.is_none());
        engine.dispatch(Command::LoadActivity(conn));
        let s = wait_for(&rx, |s| read(s, conn));
        assert_eq!(view(&s, conn).tasks[0].r#ref, task.r#ref);
        // Hearing of it again doesn't mark the list again.
        mock.emit(Change::Task(TaskInfo {
            progress: Some(50),
            ..task
        }));
        let s = wait_for(&rx, |s| view(s, conn).tasks[0].progress == Some(50));
        assert!(view(&s, conn).read_at.is_some(), "not read again");
    }

    /// A listed task this app lost track of (its watch gave up: Unknown) is due for a reread: the
    /// server's list says how it ended.
    #[test]
    fn a_task_the_app_lost_track_of_is_read_again() {
        let (engine, rx, mock, conn) = demo();
        let task = cloning(conn);
        mock.add_past_task(task.clone());
        engine.dispatch(Command::LoadActivity(conn));
        wait_for(&rx, |s| read(s, conn));
        mock.emit(Change::Task(TaskInfo {
            state: TaskState::Unknown,
            ..task
        }));
        wait_for(&rx, |s| view(s, conn).read_at.is_none());
    }

    /// Cancel asks the server and rereads the list; one the server refuses says so, naming the
    /// task as the list does.
    #[test]
    fn cancel_rereads_the_list_and_a_refusal_becomes_a_notice() {
        let (engine, rx, mock, conn) = demo();
        let task = cloning(conn);
        mock.add_past_task(task.clone());
        engine.dispatch(Command::LoadActivity(conn));
        wait_for(&rx, |s| read(s, conn));
        engine.dispatch(Command::CancelTask(task.r#ref.clone()));
        wait_for(&rx, |s| view(s, conn).read_at.is_none());
        engine.dispatch(Command::LoadActivity(conn));
        let s = wait_for(&rx, |s| read(s, conn));
        assert_eq!(view(&s, conn).tasks[0].state, TaskState::Cancelled);
        assert!(s.notices.is_empty(), "{:?}", s.notices);

        // Listed running, but it ended on the server before the cancel reached it.
        mock.add_past_task(TaskInfo {
            state: TaskState::Running,
            ..task.clone()
        });
        engine.dispatch(Command::LoadActivity(conn));
        wait_for(&rx, |s| {
            read(s, conn) && view(s, conn).tasks[0].state == TaskState::Running
        });
        mock.add_past_task(TaskInfo {
            state: TaskState::Succeeded,
            ..task.clone()
        });
        engine.dispatch(Command::CancelTask(task.r#ref.clone()));
        let s = wait_for(&rx, |s| !s.notices.is_empty());
        assert_eq!(
            s.notices[0].text,
            "Couldn't cancel Clone on pve-test\nThe task has already finished"
        );
        assert!(view(&s, conn).read_at.is_none(), "read again");
    }
}
