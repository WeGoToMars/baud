//! The activity list and each VM's task history: a task followed to its end, and a VM's
//! history read page by page.

use std::sync::Arc;

use baud_core::{Error, ObjectRef, TaskHandle, TaskInfo, TaskState};
use futures::StreamExt;

use crate::connection::{Live, Session};
use crate::vm::{Guard, Ticket};
use crate::{AppState, Facet, HistoryView, Shared};

/// Tasks kept in the activity list.
const TASK_HISTORY: usize = 50;
/// Tasks per page of a VM's history.
const HISTORY_PAGE: u32 = 20;

/// Shows `task` in the activity list (and on its row among the user's own tasks, if listed)
/// and, when it ends, marks the history of each VM it acted on for a reread. `origin`, for a
/// change this app made, is the VM it reserved and how to tell its record: a VM found again
/// since is another record, whose history it doesn't touch.
pub(crate) fn record_task(
    s: &mut AppState,
    live: &mut Live,
    task: TaskInfo,
    origin: Option<(&ObjectRef, Guard)>,
) {
    let ended = s
        .tasks
        .iter()
        .any(|t| t.r#ref == task.r#ref && t.state.is_terminal());
    if task.noise || (!task.state.is_terminal() && ended) {
        return;
    }
    let new = !s.tasks.iter().any(|t| t.r#ref == task.r#ref);
    let listed = s.activity.get_mut(&task.r#ref.conn).into_iter();
    let row = (listed.flat_map(|a| &mut a.tasks)).find(|t| t.r#ref == task.r#ref);
    let listed = row.map(|row| crate::activity::heard(row, &task)).is_some();
    // A task first heard of here, started from another client, isn't in the list yet.
    if new && !listed {
        crate::activity::stale(s, task.r#ref.conn);
    }
    // A watch that gave up can't say how the task ended; the server's list can.
    if task.state == TaskState::Unknown {
        crate::activity::stale(s, task.r#ref.conn);
    }
    // The feed and the app's own follow may both report the end.
    if task.state.is_terminal() {
        history_stale(live, &task, origin, !ended);
    }
    // A repeat of the end keeps its place: the list stays newest first.
    if let Some(shown) = s.tasks.iter_mut().find(|t| ended && t.r#ref == task.r#ref) {
        *shown = task;
        return;
    }
    s.tasks.retain(|t| t.r#ref != task.r#ref);
    s.tasks.insert(0, task);
    s.tasks.truncate(TASK_HISTORY);
}

/// Records `handle`'s task and follows it until it finishes. Returns why it failed, if it did.
/// `origin` as for [`record_task`].
pub(crate) async fn follow(
    shared: &Shared,
    provider: &Session,
    handle: TaskHandle,
    origin: Option<(ObjectRef, Guard)>,
) -> Option<String> {
    let watch = (!handle.info.state.is_terminal())
        .then(|| provider.tasks().watch(handle.info.r#ref.clone()));
    // A task this app starts shows in the Activity list at once.
    let mut started = true;
    follow_task(handle.info, watch, |info| {
        shared.update_live(provider, |s, live| {
            if std::mem::take(&mut started) {
                crate::activity::stale(s, provider.conn());
            }
            record_task(
                s,
                live,
                info,
                origin.as_ref().map(|(vm, guard)| (vm, *guard)),
            );
            true
        });
    })
    .await
}

pub(crate) async fn follow_task(
    initial: TaskInfo,
    watch: Option<futures::stream::BoxStream<'static, baud_core::Result<TaskInfo>>>,
    mut record: impl FnMut(TaskInfo),
) -> Option<String> {
    let mut last = initial.clone();
    record(last.clone());
    if let Some(mut watch) = watch {
        while !last.state.is_terminal() {
            let mut info = match watch.next().await {
                Some(Ok(info)) => info,
                problem => {
                    let msg = match problem {
                        Some(Err(e)) if !matches!(e, baud_core::Error::Cancelled) => {
                            format!("{LOST} {}", e.user_message())
                        }
                        _ => LOST.into(),
                    };
                    last.state = TaskState::Unknown;
                    last.error = Some(baud_core::RemoteError {
                        message: msg.clone(),
                        code: None,
                    });
                    record(last);
                    return Some(msg);
                }
            };
            // Polled tasks may omit the human-facing metadata supplied at submission.
            info.operation.clone_from(&initial.operation);
            info.target = info.target.or_else(|| initial.target.clone());
            info.target_name = info.target_name.or_else(|| initial.target_name.clone());
            last = info.clone();
            record(info);
        }
    }
    match last.state {
        TaskState::Succeeded => None,
        TaskState::Failed => Some(
            last.error
                .map_or_else(|| "The server gave no reason".into(), |e| e.message),
        ),
        TaskState::Cancelled => Some(
            last.error
                .map_or_else(|| "The task was cancelled".into(), |e| e.message),
        ),
        _ => Some(LOST.into()),
    }
}

/// Why a task's end is unknown: its updates stopped before it finished.
const LOST: &str = "Lost contact before the task finished.";

/// Marks the history of each VM a task that ended acted on (or on whose vApp it acted) for a
/// reread, which shows the task. On the `first` report of the end, a read on its way may have
/// been answered before the task ended, so it's dropped. A repeat leaves a read on its way
/// alone, but marks a list read since: the server's list can lag the end (Proxmox lists a task
/// RUNNING until `pvestatd` next looks).
fn history_stale(
    live: &mut Live,
    task: &TaskInfo,
    origin: Option<(&ObjectRef, Guard)>,
    first: bool,
) {
    let Some(target) = &task.target else { return };
    let hit: Vec<ObjectRef> = live
        .vms
        .iter()
        .filter(|(vm, r)| {
            r.view().history.is_some()
                && (first || !r.view().loading(Facet::History))
                && (*vm == target || r.summary().group.as_ref().map(|g| &g.r#ref) == Some(target))
        })
        .filter(|(vm, r)| origin.is_none_or(|(o, guard)| *vm != o || guard.admits(r)))
        .map(|(vm, _)| vm.clone())
        .collect();
    for vm in hit {
        let Some(record) = live.record_mut(&vm) else {
            continue;
        };
        record.drop_read(Facet::History);
        if let Some(h) = record.view_mut().history.as_mut() {
            h.read_at = None;
        }
    }
}

/// Reads the first page of the VM's history (with `more`, the next one), unless a read is on
/// its way or there's no further page.
pub(crate) fn read_history(shared: &Arc<Shared>, vm: ObjectRef, more: bool) {
    let Some(session) = shared.session(vm.conn) else {
        return;
    };
    let ticket = shared.begin_read(&session, &vm, Facet::History, |r| {
        let next = r.view().history.as_ref().is_none_or(|h| h.next.is_some());
        let go = !r.view().loading(Facet::History) && (!more || next);
        if go {
            r.view_mut().history.get_or_insert_default();
        }
        go
    });
    if let Some(ticket) = ticket {
        let (sh, s) = (shared.clone(), session.clone());
        shared.spawn_for(&session, async move {
            load_history(&sh, &s, vm, ticket, more).await
        });
    }
}

/// Reads the first page (or, with `more`, the next one) of the VM's task history. A reread
/// keeps as many tasks as the list already shows.
async fn load_history(
    shared: &Shared,
    provider: &Session,
    vm: ObjectRef,
    ticket: Ticket,
    more: bool,
) {
    let finish = |f: &dyn Fn(&mut HistoryView)| {
        ticket.finish(|_, r| f(r.view_mut().history.get_or_insert_default()));
    };
    let (parent, request) = {
        let s = shared.state();
        let parent = s.row(&vm).and_then(|r| r.vm.group.as_ref());
        let parent = parent.map(|g| g.r#ref.clone());
        let h = s.history(&vm).cloned().unwrap_or_default();
        let request = if more {
            baud_core::PageRequest {
                cursor: h.next.clone(),
                size: Some(h.page_size.max(1)),
            }
        } else {
            let shown = u32::try_from(h.tasks.len()).unwrap_or(u32::MAX);
            baud_core::PageRequest {
                cursor: None,
                size: Some(shown.max(HISTORY_PAGE)),
            }
        };
        (parent, request)
    };
    let size = request.size.unwrap_or(HISTORY_PAGE);
    let read = provider
        .tasks()
        .for_object(&vm, parent.as_ref(), request)
        .await;
    let now = std::time::Instant::now();
    match read {
        Ok(page) => finish(&|h| {
            let items = page.items.iter().filter(|t| !t.noise).cloned();
            if more {
                let fresh: Vec<TaskInfo> = items
                    .filter(|t| h.tasks.iter().all(|o| o.r#ref != t.r#ref))
                    .collect();
                h.tasks.extend(fresh);
            } else {
                h.tasks = items.collect();
                h.page_size = size;
                h.read_at = Some(now);
            }
            h.next = page.next.clone();
            h.error = None;
        }),
        Err(Error::Unsupported { .. }) => finish(&|h| {
            h.unsupported = true;
            h.read_at = Some(now);
        }),
        Err(e) => {
            let msg = e.user_message();
            finish(&|h| {
                h.error = Some(msg.clone());
                h.read_at = Some(now);
            })
        }
    }
}
