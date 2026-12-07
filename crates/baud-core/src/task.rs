use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream};

use crate::error::{AuthError, Error, Result};
use crate::ids::{ConnectionId, ObjectRef};
use crate::page::{Page, PageRequest};
use crate::vm::{PowerState, VmSummary};

/// A server-side task: a VCD task id, a VIM task MoRef, a Proxmox UPID.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TaskRef {
    pub conn: ConnectionId,
    pub id: Arc<str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

impl TaskState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Succeeded => "Done",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Unknown => "Unknown",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteError {
    pub message: String,
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskInfo {
    pub r#ref: TaskRef,
    /// Provider label: "Power on", "qmstart", "PowerOnVM_Task".
    pub operation: String,
    pub target: Option<ObjectRef>,
    /// The target's display name, so a task list can say what it acted on.
    pub target_name: Option<String>,
    pub state: TaskState,
    /// 0–100 when the platform reports it.
    pub progress: Option<u8>,
    pub started_at: Option<SystemTime>,
    pub finished_at: Option<SystemTime>,
    pub cancellable: bool,
    pub error: Option<RemoteError>,
    /// Bookkeeping tasks a feed should hide (VCD `jobAcquireScreenTicket`).
    pub noise: bool,
    /// Who started it, as the server names them: `baud@pve!token`, `VSPHERE.LOCAL\alice`.
    pub user: Option<String>,
}

impl TaskInfo {
    /// "Clone on web", or the operation alone when the server named no target.
    pub fn named(&self) -> String {
        match &self.target_name {
            Some(on) => format!("{} on {on}", self.operation),
            None => self.operation.clone(),
        }
    }

    /// How long a finished task ran, when it took a second or more.
    pub fn duration_label(&self) -> Option<String> {
        let elapsed = self.finished_at?.duration_since(self.started_at?).ok()?;
        (elapsed.as_secs() > 0).then(|| crate::span_label(elapsed))
    }
}

/// Every mutation returns one, even when the platform answered synchronously (then
/// `info.state` is already terminal).
#[derive(Clone, Debug, PartialEq)]
pub struct TaskHandle {
    pub info: TaskInfo,
}

#[async_trait::async_trait]
pub trait Tasks: Send + Sync {
    async fn get(&self, task: &TaskRef) -> Result<TaskInfo>;
    /// Updates until the task is terminal, then ends. An error is the last item: transient
    /// ones are retried first ([`poll_until_done`]). Dropping the stream stops watching; it
    /// does not cancel the task.
    fn watch(&self, task: TaskRef) -> BoxStream<'static, Result<TaskInfo>>;
    /// The signed-in user's own tasks, started from any client, newest first: every one still
    /// running and those that finished at or after `since`, noise left out. Where the server
    /// filters its history by start time (Proxmox, vSphere), a task that started before
    /// `since` is listed only while it runs (on vSphere, and minutes after it ends).
    async fn recent(&self, since: SystemTime) -> Result<Vec<TaskInfo>>;
    /// Asks the server to stop a running task. Only where `TaskInfo::cancellable` says so.
    async fn cancel(&self, task: &TaskRef) -> Result<()>;

    /// The tasks that acted on `obj`, newest first, with the server's full error for failed
    /// ones and without noise where the server can filter it. `parent` (a VM's vApp) adds the
    /// tasks run on it where the platform logs some of the VM's operations there.
    async fn for_object(
        &self,
        obj: &ObjectRef,
        parent: Option<&ObjectRef>,
        page: PageRequest,
    ) -> Result<Page<TaskInfo>> {
        let _ = (obj, parent, page);
        Err(crate::error::Error::Unsupported {
            what: "task history",
        })
    }
}

/// One item of a provider's change feed. Push (vSphere PropertyCollector) and polling
/// (Cloud Director, Proxmox) look the same to the engine.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// The engine refetches the summary unless the hint carries it.
    Upsert {
        obj: ObjectRef,
        hint: ChangeHint,
    },
    Removed(ObjectRef),
    Task(TaskInfo),
    /// Signing in again failed; the feed ends.
    SessionLost {
        reason: String,
    },
    /// The feed lost events; reload everything.
    Resync,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChangeHint {
    Unknown,
    Power(PowerState),
    Summary(Box<VmSummary>),
}

/// How long a task's status may keep failing with retryable errors before a watch gives up.
const FAILURE_BUDGET: Duration = Duration::from_secs(120);

/// Reads a task with `get` every `every` until it's terminal, yielding each reading: what
/// [`Tasks::watch`] returns. Retryable errors (a 502, a dropped connection) are retried until
/// they have lasted `FAILURE_BUDGET`; that error, or any other, is the last item. There is
/// no overall time limit.
pub fn poll_until_done<'a, F, Fut>(get: F, every: Duration) -> BoxStream<'a, Result<TaskInfo>>
where
    F: FnMut() -> Fut + Send + 'a,
    Fut: Future<Output = Result<TaskInfo>> + Send + 'a,
{
    stream::unfold(Some(get), move |get| async move {
        let mut get = get?;
        let mut failing_since = None;
        loop {
            tokio::time::sleep(every).await;
            match get().await {
                Ok(info) => {
                    let done = info.state.is_terminal();
                    return Some((Ok(info), (!done).then_some(get)));
                }
                Err(e)
                    if e.is_retryable()
                        && failing_since
                            .get_or_insert_with(tokio::time::Instant::now)
                            .elapsed()
                            < FAILURE_BUDGET => {}
                Err(e) => return Some((Err(e), None)),
            }
        }
    })
    .boxed()
}

/// A change feed made by polling: `poll` runs at once, then `every` after each run, and
/// reports changes since the last successful poll. A failed sign-in ends it with
/// [`Change::SessionLost`]. If `closed` reports our own logout, it ends silently.
pub fn polling_feed<S, F>(
    every: Duration,
    state: S,
    closed: impl Fn(&S) -> bool + Send + 'static,
    poll: F,
) -> BoxStream<'static, Change>
where
    S: Send + 'static,
    F: for<'a> FnMut(&'a mut S) -> BoxFuture<'a, Result<Vec<Change>>> + Send + 'static,
{
    stream::unfold(
        Some((state, closed, poll, Duration::ZERO, Vec::new().into_iter())),
        move |next| async move {
            let (mut state, closed, mut poll, mut delay, mut pending) = next?;
            while !closed(&state) {
                if let Some(change) = pending.next() {
                    return Some((change, Some((state, closed, poll, delay, pending))));
                }
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                    if closed(&state) {
                        break;
                    }
                }
                delay = every;
                match poll(&mut state).await {
                    Ok(changes) => pending = changes.into_iter(),
                    Err(Error::Auth(AuthError::SignedOut)) => break,
                    Err(Error::Auth(e)) if !closed(&state) => {
                        return Some((
                            Change::SessionLost {
                                reason: e.to_string(),
                            },
                            None,
                        ));
                    }
                    Err(_) => {}
                }
            }
            None
        },
    )
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[tokio::test(start_paused = true)]
    async fn logout_discards_remaining_changes_from_a_poll() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        let closed = Arc::new(AtomicBool::new(false));
        let mut feed = polling_feed(
            SECOND,
            closed.clone(),
            |flag| flag.load(Relaxed),
            |_| Box::pin(async { Ok(vec![Change::Resync, Change::Resync]) }),
        );
        assert_eq!(feed.next().await, Some(Change::Resync));
        closed.store(true, Relaxed);
        assert_eq!(feed.next().await, None);
    }

    /// A failed sign-in ends the feed with one `SessionLost`, our own logout without
    /// one; nothing is polled after either. Other errors wait for the next run.
    #[tokio::test(start_paused = true)]
    async fn a_polling_feed_ends_at_a_lost_session_or_a_logout() {
        for (end, last) in [
            (AuthError::SessionExpired, Some("Session expired")),
            (AuthError::SignedOut, None),
        ] {
            let mut replies = vec![
                Err(Error::Auth(end)),
                Ok(vec![Change::Resync]),
                Err(Error::Network("down".into())),
                Ok(Vec::new()),
            ];
            let feed = polling_feed(
                SECOND,
                (),
                |_| false,
                move |_| {
                    let reply = replies.pop().expect("no poll after the feed ended");
                    futures::FutureExt::boxed(std::future::ready(reply))
                },
            );
            let start = tokio::time::Instant::now();
            let feed: Vec<_> = feed.collect().await;
            assert_eq!(start.elapsed(), SECOND * 3);
            let mut want = vec![Change::Resync];
            want.extend(last.map(|reason| Change::SessionLost {
                reason: reason.into(),
            }));
            assert_eq!(feed, want);
        }
    }
}
