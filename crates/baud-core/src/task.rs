use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream};

use crate::error::{AuthError, Error, Result};
use crate::ids::{ConnectionId, ObjectRef};
use crate::page::{Page, PageRequest};
use crate::tuning::TASK_FAILURE_BUDGET;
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
    Canceled,
    Unknown,
}

impl TaskState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Succeeded => "Done",
            Self::Failed => "Failed",
            Self::Canceled => "Canceled",
            Self::Unknown => "Unknown",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Canceled)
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
    /// What the task does, in plain words for its title ("Power on", "Create snapshot"); never
    /// the server's code for it.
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

/// Turns an operation code that no label table knows into plain words, so a title never shows
/// the code. `prefixes` holds the object names a camel-case code may start with, which are
/// dropped. Returns "Task" when nothing is left. For example:
///
/// - `vappUpgradeHwVersion`, with `vapp` in `prefixes`, becomes "Upgrade hw version".
/// - `ReconfigVM_Task` becomes "Reconfig VM".
/// - `VirtualMachine.upgradeVirtualHardware` becomes "Upgrade virtual hardware".
pub fn spell_out(code: &str, prefixes: &[&str]) -> String {
    let code = code.rsplit('.').next().unwrap_or_default();
    let code = code.strip_suffix("_Task").unwrap_or(code);
    let code = (prefixes.iter())
        .find_map(|p| {
            code.strip_prefix(p)
                .filter(|r| r.starts_with(|c: char| c.is_ascii_uppercase()))
        })
        .unwrap_or(code)
        .replace("VApp", "Vapp");
    // A capital starts a word, except inside a run of capitals (`VM`), whose last capital
    // starts the next word when lowercase follows (`VMDisks` → `VM`, `Disks`).
    let mut words: Vec<String> = Vec::new();
    let mut chars = code.chars().peekable();
    let mut after_capital = false;
    while let Some(ch) = chars.next() {
        let capital = ch.is_ascii_uppercase();
        let starts =
            capital && (!after_capital || chars.peek().is_some_and(char::is_ascii_lowercase));
        match words.last_mut() {
            Some(w) if !starts => w.push(ch),
            _ => words.push(ch.to_string()),
        }
        after_capital = capital;
    }
    let words: Vec<String> = (words.into_iter().enumerate())
        .map(|(i, w)| match w.to_ascii_lowercase().as_str() {
            "vm" => "VM".into(),
            "vapp" => "vApp".into(),
            "cd" => "CD".into(),
            // A run of capitals is an acronym: `NMI`.
            _ if w.len() > 1 && w.bytes().all(|b| b.is_ascii_uppercase()) => w,
            lower if i == 0 => {
                let mut c = lower.chars();
                c.next()
                    .map(|f| f.to_uppercase().chain(c).collect())
                    .unwrap_or_default()
            }
            lower => lower.to_owned(),
        })
        .collect();
    if words.is_empty() {
        return "Task".into();
    }
    words.join(" ")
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

/// Rides out an outage while the same thing is read again and again: retryable errors (a 502,
/// a dropped connection) are passed over until they have lasted `TASK_FAILURE_BUDGET`.
#[derive(Debug, Default)]
pub struct Outage(Option<tokio::time::Instant>);

impl Outage {
    /// The reading, or `None` to read again. An error that isn't an outage, or has lasted too
    /// long, comes back.
    pub fn ride_out<T>(&mut self, read: Result<T>) -> Result<Option<T>> {
        match read {
            Ok(v) => {
                self.0 = None;
                Ok(Some(v))
            }
            Err(e) if e.is_retryable() => {
                let since = self.0.get_or_insert_with(tokio::time::Instant::now);
                if since.elapsed() < TASK_FAILURE_BUDGET {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }
}

/// Reads a task with `get` every `every` until it's terminal, yielding each reading: what
/// [`Tasks::watch`] returns. Retryable errors (a 502, a dropped connection) are retried until
/// they have lasted `TASK_FAILURE_BUDGET`; that error, or any other, is the last item. There is
/// no overall time limit.
pub fn poll_until_done<'a, F, Fut>(get: F, every: Duration) -> BoxStream<'a, Result<TaskInfo>>
where
    F: FnMut() -> Fut + Send + 'a,
    Fut: Future<Output = Result<TaskInfo>> + Send + 'a,
{
    stream::unfold(Some(get), move |get| async move {
        let mut get = get?;
        let mut outage = Outage::default();
        loop {
            tokio::time::sleep(every).await;
            match outage.ride_out(get().await) {
                Ok(Some(info)) => {
                    let done = info.state.is_terminal();
                    return Some((Ok(info), (!done).then_some(get)));
                }
                Ok(None) => {}
                Err(e) => return Some((Err(e), None)),
            }
        }
    })
    .boxed()
}

tokio::task_local! {
    /// Whether the change feeds the app follows may poll: in the app, true while a baud window
    /// shows or an agent is connected. A [`polling_feed`] run within it waits for true before
    /// each poll. Outside it (tests, tools), feeds don't wait.
    pub static SHOWN: tokio::sync::watch::Receiver<bool>;
}

/// A change feed made by polling: `poll` runs at once, then `every` after each run, and
/// reports changes since the last successful poll. The first poll doesn't wait for [`SHOWN`].
/// While it is false, later polls wait until it turns true. Once it turns true again, the next
/// poll runs at once. A failed sign-in ends it with [`Change::SessionLost`]. If `closed` reports
/// our own logout, it ends silently.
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
                    let mut shown = SHOWN.try_with(Clone::clone).ok();
                    // A window showing or hiding ends the wait early. A hide and a show that
                    // come together count as one change.
                    let flip = async {
                        let Some(shown) = &mut shown else {
                            return std::future::pending().await;
                        };
                        shown.borrow_and_update();
                        shown.changed().await
                    };
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        Ok(()) = flip => {}
                    }
                    if let Some(shown) = &mut shown {
                        let _ = shown.wait_for(|shown| *shown).await;
                    }
                }
                if closed(&state) {
                    break;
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

    /// The codes servers send for operations no label covers read as words: Cloud Director's
    /// object-first camel case, vSphere's method names and its dotted description ids.
    #[test]
    fn operation_codes_are_spelled_out() {
        let (vcd, none): (&[&str], &[&str]) = (&["vapp", "vdc", "vm"], &[]);
        for (code, prefixes, words) in [
            ("vappEnterMaintenanceMode", vcd, "Enter maintenance mode"),
            ("vdcRecomposeVapp", vcd, "Recompose vApp"),
            ("vappInsertCdFloppyVm", vcd, "Insert CD floppy VM"),
            ("vmotion", vcd, "Vmotion"),
            ("ReconfigVM_Task", none, "Reconfig VM"),
            ("ConsolidateVMDisks_Task", none, "Consolidate VM disks"),
            ("CloneVApp_Task", none, "Clone vApp"),
            ("SendNMI", none, "Send NMI"),
            (
                "VirtualMachine.upgradeVirtualHardware",
                none,
                "Upgrade virtual hardware",
            ),
            ("", none, "Task"),
        ] {
            assert_eq!(spell_out(code, prefixes), words, "{code}");
        }
    }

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

    /// The first poll takes its baseline at once, even while no window shows.
    #[tokio::test(start_paused = true)]
    async fn a_polling_feed_takes_its_baseline_while_no_window_shows() {
        let (_shown, gate) = tokio::sync::watch::channel(false);
        let (polled, mut polls) = tokio::sync::mpsc::unbounded_channel();
        let feed = polling_feed(
            SECOND,
            (),
            |_| false,
            move |_| {
                polled.send(tokio::time::Instant::now()).unwrap();
                futures::FutureExt::boxed(std::future::ready(Ok(Vec::new())))
            },
        );
        tokio::spawn(SHOWN.scope(gate, feed.for_each(|_| async {})));
        let start = tokio::time::Instant::now();
        tokio::time::sleep(SECOND * 60).await;
        assert_eq!(polls.try_recv(), Ok(start));
        assert!(
            polls.try_recv().is_err(),
            "a later poll while no window shows"
        );
    }

    /// A window that hides and shows again within one interval brings the next poll forward.
    #[tokio::test(start_paused = true)]
    async fn a_polling_feed_polls_as_a_window_shows_again() {
        let (shown, gate) = tokio::sync::watch::channel(true);
        let (polled, mut polls) = tokio::sync::mpsc::unbounded_channel();
        let feed = polling_feed(
            SECOND * 10,
            (),
            |_| false,
            move |_| {
                polled.send(tokio::time::Instant::now()).unwrap();
                futures::FutureExt::boxed(std::future::ready(Ok(Vec::new())))
            },
        );
        tokio::spawn(SHOWN.scope(gate, feed.for_each(|_| async {})));
        let start = tokio::time::Instant::now();
        assert_eq!(polls.recv().await, Some(start));
        shown.send_replace(false);
        tokio::time::sleep(SECOND).await;
        shown.send_replace(true);
        assert_eq!(polls.recv().await, Some(start + SECOND));
        assert_eq!(polls.recv().await, Some(start + SECOND * 11));
    }

    /// A hide and a show that come before the feed sees either still bring the next poll forward.
    #[tokio::test(start_paused = true)]
    async fn a_polling_feed_polls_after_a_quick_hide_and_show() {
        let (shown, gate) = tokio::sync::watch::channel(true);
        let (polled, mut polls) = tokio::sync::mpsc::unbounded_channel();
        let feed = polling_feed(
            SECOND * 10,
            (),
            |_| false,
            move |_| {
                polled.send(tokio::time::Instant::now()).unwrap();
                futures::FutureExt::boxed(std::future::ready(Ok(Vec::new())))
            },
        );
        tokio::spawn(SHOWN.scope(gate, feed.for_each(|_| async {})));
        let start = tokio::time::Instant::now();
        assert_eq!(polls.recv().await, Some(start));
        tokio::time::sleep(SECOND).await;
        shown.send_replace(false);
        shown.send_replace(true);
        assert_eq!(polls.recv().await, Some(start + SECOND));
    }

    /// While no window shows, the feed doesn't poll; as one shows, it polls at once, then at its
    /// pace again.
    #[tokio::test(start_paused = true)]
    async fn a_polling_feed_waits_while_no_window_shows() {
        let (shown, gate) = tokio::sync::watch::channel(true);
        let (polled, mut polls) = tokio::sync::mpsc::unbounded_channel();
        let feed = polling_feed(
            SECOND,
            (),
            |_| false,
            move |_| {
                polled.send(tokio::time::Instant::now()).unwrap();
                futures::FutureExt::boxed(std::future::ready(Ok(Vec::new())))
            },
        );
        tokio::spawn(SHOWN.scope(gate, feed.for_each(|_| async {})));
        let start = tokio::time::Instant::now();
        assert_eq!(polls.recv().await, Some(start));
        shown.send_replace(false);
        tokio::time::sleep(SECOND * 60).await;
        assert!(polls.try_recv().is_err(), "a poll while no window shows");
        shown.send_replace(true);
        let back = tokio::time::Instant::now();
        assert_eq!(polls.recv().await, Some(back));
        assert_eq!(polls.recv().await, Some(back + SECOND));
    }
}
