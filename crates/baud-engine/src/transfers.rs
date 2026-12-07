//! Uploads and new VMs: long jobs the engine runs for the user, shown in
//! [`AppState::transfers`] with their progress until dismissed.
//!
//! Each job owns a [`Progress`]: the provider reports through it and stops at its next check
//! once the user cancels, removing what it put on the server. Reports arrive per chunk; the
//! state is published at most every [`PUBLISH_EVERY`], and whenever the phase changes.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use baud_core::{
    ConnectionId, Error, IsoImage, LocalImage, NewVm, ObjectRef, Phase, Progress, Provider,
    Provisioning, Step, Upload, VmSource,
};
use baud_image::Staging;

use crate::connection::Session;
use crate::{AppState, NoticeKind, Shared, inventory, lock};

/// How often a running job's progress is published at most.
const PUBLISH_EVERY: Duration = Duration::from_millis(250);
/// The span a transfer rate is averaged over.
const RATE_WINDOW: Duration = Duration::from_secs(3);
/// How long a job whose session ended gets to clean up on the server before the session logs
/// out. Cloud Director takes about 35 s to cancel and delete a partial upload.
pub(crate) const CLEANUP_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferKind {
    UploadIso,
    CreateVm,
}

/// One upload or new VM, as the UI shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Transfer {
    pub id: u64,
    pub conn: ConnectionId,
    pub kind: TransferKind,
    /// The ISO's or the VM's name.
    pub name: String,
    /// The latest report, `None` before the first.
    pub step: Option<Step>,
    /// Bytes per second over the last few seconds, while converting or uploading.
    pub rate: Option<f64>,
    pub state: TransferState,
    pub started: Instant,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TransferState {
    Running,
    /// Cancel was asked for; the provider is stopping and cleaning up.
    Cancelling,
    /// The new VM, or the uploaded ISO.
    Done(Made),
    /// The user-facing reason.
    Failed(String),
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Made {
    Vm(ObjectRef),
    Iso(IsoImage),
}

impl Transfer {
    pub fn is_running(&self) -> bool {
        matches!(
            self.state,
            TransferState::Running | TransferState::Cancelling
        )
    }

    /// `done / total` of the current step, 0–1, when it has a total.
    pub fn fraction(&self) -> Option<f64> {
        let step = self.step?;
        let total = step.total.filter(|&t| t > 0)?;
        Some((step.done as f64 / total as f64).clamp(0.0, 1.0))
    }

    /// Seconds left at the current rate, while sending or converting bytes.
    pub fn eta(&self) -> Option<Duration> {
        let step = self.step?;
        let left = step.total?.checked_sub(step.done)?;
        let rate = self.rate.filter(|r| *r > 0.0)?;
        Some(Duration::from_secs_f64(left as f64 / rate))
    }
}

impl AppState {
    /// Jobs still running (including ones being cancelled).
    pub fn running_transfers(&self) -> usize {
        self.transfers.iter().filter(|t| t.is_running()).count()
    }

    pub fn transfer(&self, id: u64) -> Option<&Transfer> {
        self.transfers.iter().find(|t| t.id == id)
    }
}

/// Running jobs' sessions, cancel switches and tasks, for `CancelTransfer` and for their
/// session's logout, which waits for them.
#[derive(Default)]
pub(crate) struct Jobs {
    running: Mutex<Vec<Job>>,
}

type Job = (u64, Session, Progress, tokio::task::JoinHandle<()>);

impl Jobs {
    fn cancel(&self, id: u64) {
        if let Some((.., p, _)) = lock(&self.running).iter().find(|(i, ..)| *i == id) {
            p.cancel();
        }
    }

    /// Takes the tasks of `session`'s jobs.
    pub(crate) fn take(&self, session: &Session) -> Vec<tokio::task::JoinHandle<()>> {
        let mut running = lock(&self.running);
        let theirs = running.extract_if(.., |(_, s, ..)| s.is(session));
        theirs.map(|(.., task)| task).collect()
    }

    fn forget(&self, id: u64) {
        lock(&self.running).retain(|(i, ..)| *i != id);
    }
}

/// What a running job's reports have said, for throttling and the rate.
struct RateSampler {
    last_publish: Option<Instant>,
    phase: Option<Phase>,
    samples: VecDeque<(Instant, u64)>,
}

impl RateSampler {
    /// Takes `step`; returns the rate to publish with it, or `None` to skip publishing.
    fn take(&mut self, step: Step, now: Instant) -> Option<Option<f64>> {
        let new_phase = self.phase != Some(step.phase);
        if new_phase {
            self.phase = Some(step.phase);
            self.samples.clear();
        }
        let bytes = matches!(
            step.phase,
            Phase::Uploading | Phase::Converting | Phase::Preparing
        );
        if bytes {
            self.samples.push_back((now, step.done));
            while self.samples.len() > 2
                && self
                    .samples
                    .front()
                    .is_some_and(|(t, _)| now.duration_since(*t) > RATE_WINDOW)
            {
                self.samples.pop_front();
            }
        }
        let due = self
            .last_publish
            .is_none_or(|t| now.duration_since(t) >= PUBLISH_EVERY);
        let finished = step.total.is_some_and(|t| step.done >= t);
        if !(new_phase || due || finished) {
            return None;
        }
        self.last_publish = Some(now);
        let rate = match (self.samples.front(), self.samples.back()) {
            (Some(&(t0, d0)), Some(&(t1, d1)))
                if bytes && t1.duration_since(t0) >= Duration::from_millis(500) =>
            {
                Some(d1.saturating_sub(d0) as f64 / t1.duration_since(t0).as_secs_f64())
            }
            _ => None,
        };
        Some(rate)
    }
}

pub fn no_provisioning() -> Error {
    Error::Unsupported {
        what: "creating VMs",
    }
}

/// Says what the file at `path` is, on a blocking thread, and calls `done` on it.
pub(crate) fn probe(
    shared: &Shared,
    path: PathBuf,
    done: impl FnOnce(Result<LocalImage, String>) + Send + 'static,
) {
    let task = shared
        .runtime
        .spawn_blocking(move || baud_image::probe(&path));
    shared.runtime.spawn(async move {
        done(match task.await {
            Ok(result) => result.map_err(|e| e.user_message()),
            Err(e) => Err(format!("Reading the file stopped ({e})")),
        })
    });
}

/// Starts uploading an ISO. Returns the job's id.
pub(crate) fn upload_iso(shared: &Arc<Shared>, conn: ConnectionId, upload: Upload) -> u64 {
    let name = upload.name.clone();
    start(
        shared,
        conn,
        TransferKind::UploadIso,
        name,
        move |provider, progress, staging| async move {
            let p = provisioning(&provider)?;
            let image = staging.unpacked(upload.image, &progress).await?;
            p.upload_iso(Upload { image, ..upload }, progress)
                .await
                .map(Made::Iso)
        },
    )
}

/// Starts creating a VM, uploading `iso` first (into `spec`'s blank source) when given. The ISO
/// stays if the VM step then fails or is cancelled, for a retry. Returns the job's id.
pub(crate) fn create_vm(
    shared: &Arc<Shared>,
    conn: ConnectionId,
    mut spec: NewVm,
    iso: Option<Upload>,
) -> u64 {
    let name = spec.name.clone();
    start(
        shared,
        conn,
        TransferKind::CreateVm,
        name,
        move |provider, progress, staging| async move {
            let p = provisioning(&provider)?;
            if let Some(upload) = iso {
                let image = staging.unpacked(upload.image, &progress).await?;
                let uploaded = p
                    .upload_iso(Upload { image, ..upload }, progress.clone())
                    .await?;
                if let VmSource::Blank { iso, .. } = &mut spec.source {
                    *iso = Some(uploaded);
                }
            }
            match &mut spec.source {
                VmSource::Disk { image, .. } | VmSource::Appliance { image, .. } => {
                    *image = staging.unpacked(image.clone(), &progress).await?;
                }
                VmSource::Blank { .. } => {}
            }
            p.create_vm(spec, progress).await.map(Made::Vm)
        },
    )
}

fn provisioning(provider: &Arc<dyn Provider>) -> baud_core::Result<&dyn Provisioning> {
    provider.provisioning().ok_or_else(no_provisioning)
}

/// Adds a running job to the state and runs `work` on the connection's current session.
fn start<W, F>(
    shared: &Arc<Shared>,
    conn: ConnectionId,
    kind: TransferKind,
    name: String,
    work: W,
) -> u64
where
    W: FnOnce(Arc<dyn Provider>, Progress, Staging) -> F + Send + 'static,
    F: Future<Output = baud_core::Result<Made>> + Send + 'static,
{
    let session = shared.session(conn);
    let mut id = 0;
    shared.update(|s| {
        s.next_transfer += 1;
        id = s.next_transfer;
        let state = match session {
            Some(_) => TransferState::Running,
            None => TransferState::Failed("Not connected".into()),
        };
        s.transfers.insert(
            0,
            Transfer {
                id,
                conn,
                kind,
                name,
                step: None,
                rate: None,
                state,
                started: Instant::now(),
            },
        );
    });
    let Some(session) = session else { return id };
    let progress = reporter(Arc::downgrade(shared), id);
    let (sh, s, p) = (shared.clone(), session.clone(), progress.clone());
    // Registered under the jobs lock before the task can finish and forget itself.
    let mut running = lock(&shared.jobs.running);
    let task = shared.runtime.spawn(async move {
        let provider = s.provider().clone();
        // The job's unpacked files go in a fresh folder of their own, removed with the job.
        let outcome = match Staging::new() {
            Ok(staging) => {
                // A panic fails the job instead of leaving it Running.
                let work = crate::caught(work(provider, p.clone(), staging));
                run(&sh, &s, id, p.clone(), async { work.await? }).await
            }
            Err(e) => Some(Err(e)),
        };
        finish(&sh, &s, id, outcome, p.take_notes());
    });
    running.push((id, session, progress, task));
    id
}

/// Runs job `id` until it ends. Once its session ends (a disconnect, another sign-in,
/// quitting) the job is cancelled, conversions on blocking threads included, and gets the
/// cleanup grace to remove what it made while the session waits to log out: `None` if that
/// ran out.
async fn run(
    shared: &Shared,
    session: &Session,
    id: u64,
    progress: Progress,
    work: impl Future<Output = baud_core::Result<Made>>,
) -> Option<baud_core::Result<Made>> {
    tokio::pin!(work);
    tokio::select! {
        out = &mut work => return Some(out),
        () = session.ended() => {}
    }
    progress.cancel();
    cancel(shared, id);
    tokio::time::timeout(shared.cleanup_grace, work).await.ok()
}

/// A progress that publishes job `id`'s reports, throttled.
fn reporter(shared: Weak<Shared>, id: u64) -> Progress {
    let meter = Mutex::new(RateSampler {
        last_publish: None,
        phase: None,
        samples: VecDeque::new(),
    });
    Progress::new(move |step| {
        let Some(rate) = lock(&meter).take(step, Instant::now()) else {
            return;
        };
        let Some(shared) = shared.upgrade() else {
            return;
        };
        shared.update_if(|s| {
            match s
                .transfers
                .iter_mut()
                .find(|t| t.id == id && t.is_running())
            {
                Some(t) => {
                    t.step = Some(step);
                    t.rate = rate;
                    true
                }
                None => false,
            }
        });
    })
}

fn finish(
    shared: &Arc<Shared>,
    session: &Session,
    id: u64,
    outcome: Option<baud_core::Result<Made>>,
    notes: Vec<String>,
) {
    shared.jobs.forget(id);
    let state = match outcome {
        None => TransferState::Failed(
            "Cancelled, but removing what it left on the server took too long".into(),
        ),
        Some(Ok(made)) => TransferState::Done(made),
        Some(Err(Error::Cancelled)) => TransferState::Cancelled,
        Some(Err(e)) => TransferState::Failed(e.user_message()),
    };
    let made_vm = match &state {
        TransferState::Done(Made::Vm(vm)) => Some(vm.clone()),
        _ => None,
    };
    shared.update(|s| {
        let Some(t) = s.transfers.iter_mut().find(|t| t.id == id) else {
            return;
        };
        if let TransferState::Failed(why) = &state {
            let what = match t.kind {
                TransferKind::UploadIso => format!("Uploading {}", t.name),
                TransferKind::CreateVm => format!("Creating {}", t.name),
            };
            let text = format!("{what} failed\n{why}");
            t.state = state;
            s.notify(NoticeKind::Error, text);
        } else {
            t.state = state;
        }
        for note in notes {
            s.notify(NoticeKind::Info, note);
        }
    });
    // Show the new VM now rather than at the next poll: read it as if the feed had named it.
    if let Some(obj) = made_vm {
        inventory::apply_change(
            shared,
            session,
            baud_core::Change::Upsert {
                obj,
                hint: baud_core::ChangeHint::Unknown,
            },
        );
    }
}

/// Asks job `id` to stop.
pub(crate) fn cancel(shared: &Shared, id: u64) {
    shared.jobs.cancel(id);
    shared.update_if(|s| {
        match s
            .transfers
            .iter_mut()
            .find(|t| t.id == id && t.state == TransferState::Running)
        {
            Some(t) => {
                t.state = TransferState::Cancelling;
                true
            }
            None => false,
        }
    });
}

/// Removes a finished job from the list.
pub(crate) fn dismiss(shared: &Shared, id: u64) {
    shared.update_if(|s| {
        let before = s.transfers.len();
        s.transfers.retain(|t| t.id != id || t.is_running());
        s.transfers.len() != before
    });
}
