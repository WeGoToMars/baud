//! Text typed into the guest one key at a time: [`ConsoleSession::type_text`].

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use baud_rfb::{InputEvent, InputPolicy, SHIFT, key_for_char, untypable};

use super::{ConsoleSession, ConsoleStatus, Shared};

/// How long typing waits between key events: Shift down, the key down, the key up, Shift up.
/// About 30 characters a second, slow enough for firmware setup screens and boot loaders,
/// which drop keys that come faster than they poll.
pub const TYPE_INTERVAL: Duration = Duration::from_millis(15);

/// How often typing asks the view to rebuild with its progress.
const TYPE_PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// One [`ConsoleSession::type_text`] on its way.
pub(super) struct Job {
    total: usize,
    typed: AtomicUsize,
    stop: AtomicBool,
    done: AtomicBool,
}

/// How far typing has got, in characters (a `"\r\n"` counts as one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypingProgress {
    pub typed: usize,
    pub total: usize,
}

/// Why [`ConsoleSession::type_text`] typed nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeTextError {
    /// Characters a US keyboard has no key for, each once.
    Untypable(Vec<char>),
    /// The session doesn't send keys ([`InputPolicy::Full`] does).
    KeysNotAllowed,
}

impl std::fmt::Display for TypeTextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TypeTextError::Untypable(cs) => {
                let list: Vec<String> = cs.iter().map(|c| format!("{c:?}")).collect();
                write!(f, "no US keyboard key types {}", list.join(", "))
            }
            TypeTextError::KeysNotAllowed => f.write_str("this console doesn't send keys"),
        }
    }
}

impl std::error::Error for TypeTextError {}

/// One typing job, for the caller that started it: [`ConsoleSession::type_text`] returns it.
/// Unlike [`ConsoleSession::typing`], which follows whatever is being typed now, it follows
/// this job only, so its caller can tell the job finishing from another job replacing it.
#[derive(Clone)]
pub struct Typing(Arc<Job>);

impl Typing {
    /// Characters typed so far (a `"\r\n"` counts as one).
    pub fn typed(&self) -> usize {
        self.0.typed.load(Ordering::SeqCst)
    }

    /// Characters in the whole text.
    pub fn total(&self) -> usize {
        self.0.total
    }

    /// The whole text was typed.
    pub fn finished(&self) -> bool {
        self.0.done.load(Ordering::SeqCst) && self.typed() == self.0.total
    }

    /// The job is over without typing the whole text: it was stopped, newer typing replaced
    /// it, or the console disconnected. No more of it reaches the guest.
    pub fn stopped(&self) -> bool {
        self.0.done.load(Ordering::SeqCst) && self.typed() < self.0.total
    }

    /// Stops this job after the current character, as [`ConsoleSession::stop_typing`] does,
    /// but never newer typing that replaced it.
    pub fn stop(&self) {
        self.0.stop.store(true, Ordering::SeqCst);
    }
}

impl Shared {
    fn typing(&self) -> MutexGuard<'_, Option<Arc<Job>>> {
        self.typing.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The text as characters to type, with each `"\r\n"` as a single newline.
fn typed_chars(text: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        out.push(c);
    }
    out
}

/// Types `chars` one key at a time, `every` apart, until done, stopped, or disconnected.
async fn run_job(shared: Arc<Shared>, job: Arc<Job>, mut chars: Vec<char>, every: Duration) {
    // A key the user still holds would turn the text into shortcuts.
    shared.send(InputEvent::ReleaseKeys);
    let mut shown = Instant::now();
    for &c in &chars {
        let gone = matches!(shared.state().status, ConsoleStatus::Disconnected(_));
        if gone || job.stop.load(Ordering::SeqCst) {
            break;
        }
        let Some(k) = key_for_char(c) else { continue };
        // With Caps Lock on, a letter needs the opposite Shift. Servers that don't report the
        // keyboard's LEDs leave it at off.
        let caps = shared.state().leds & 4 != 0;
        let shift = k.shift ^ (caps && c.is_ascii_alphabetic());
        if shift {
            shared.send(InputEvent::Key(SHIFT.input(true)));
            tokio::time::sleep(every).await;
        }
        shared.send(InputEvent::Key(k.input(true)));
        tokio::time::sleep(every).await;
        shared.send(InputEvent::Key(k.input(false)));
        if shift {
            tokio::time::sleep(every).await;
            shared.send(InputEvent::Key(SHIFT.input(false)));
        }
        job.typed.fetch_add(1, Ordering::SeqCst);
        if shown.elapsed() >= TYPE_PROGRESS_EVERY {
            shown = Instant::now();
            shared.changed();
        }
        tokio::time::sleep(every).await;
    }
    // It may be a password. `black_box` keeps the writes the free would make dead.
    chars.fill('\0');
    std::hint::black_box(&chars);
    job.done.store(true, Ordering::SeqCst);
    shared.changed();
}

impl ConsoleSession {
    /// Types `text` into the guest one keystroke at a time, [`TYPE_INTERVAL`] apart, as a US
    /// keyboard would (see [`baud_rfb::key_for_char`]); returns at once with a [`Typing`] handle
    /// on the job. A newline presses Enter and a tab Tab. Text with a character no key types is
    /// refused whole, so nothing half-typed reaches the guest. Replaces any typing still on its
    /// way. Progress is in [`ConsoleSession::typing`] too, and [`ConsoleSession::on_change`]'s
    /// callback runs as it goes.
    pub fn type_text(&self, text: &str) -> Result<Typing, TypeTextError> {
        self.type_text_every(text, TYPE_INTERVAL)
    }

    /// [`ConsoleSession::type_text`] with `every` between key events.
    pub fn type_text_every(&self, text: &str, every: Duration) -> Result<Typing, TypeTextError> {
        if self.shared.policy != InputPolicy::Full {
            return Err(TypeTextError::KeysNotAllowed);
        }
        let bad = untypable(text);
        if !bad.is_empty() {
            return Err(TypeTextError::Untypable(bad));
        }
        let chars = typed_chars(text);
        let job = Arc::new(Job {
            total: chars.len(),
            typed: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            done: AtomicBool::new(false),
        });
        if let Some(old) = self.shared.typing().replace(job.clone()) {
            old.stop.store(true, Ordering::SeqCst);
        }
        // Holds the shared state, not the session: closing the console still closes it.
        self.shared
            .rt
            .spawn(run_job(self.shared.clone(), job.clone(), chars, every));
        Ok(Typing(job))
    }

    /// How far the text being typed has got; `None` when nothing is being typed.
    pub fn typing(&self) -> Option<TypingProgress> {
        let job = self.shared.typing();
        let job = job.as_ref().filter(|j| !j.done.load(Ordering::SeqCst))?;
        Some(TypingProgress {
            typed: job.typed.load(Ordering::SeqCst),
            total: job.total,
        })
    }

    /// Stops typing after the current character; the rest isn't typed.
    pub fn stop_typing(&self) {
        if let Some(job) = self.shared.typing().as_ref() {
            job.stop.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use baud_rfb::{DisconnectReason, FrameSink};

    use super::*;
    use crate::session::{Closer, Sink};
    use crate::stats::Protocol;

    /// A full-input session on the test's runtime, with no connection behind it.
    fn session() -> ConsoleSession {
        let rt = tokio::runtime::Handle::current();
        let shared = Arc::new(Shared::new(InputPolicy::Full, Protocol::Vnc, rt));
        ConsoleSession {
            _closer: Arc::new(Closer(shared.clone())),
            shared,
        }
    }

    /// Waits on the paused clock until `done`, for a minute of it at most.
    async fn until(what: &str, done: impl Fn() -> bool) {
        let wait = async {
            while !done() {
                tokio::time::sleep(TYPE_INTERVAL).await;
            }
        };
        let waited = tokio::time::timeout(Duration::from_secs(60), wait).await;
        waited.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    fn over(job: &Typing) -> impl Fn() -> bool {
        let job = job.clone();
        move || job.finished() || job.stopped()
    }

    /// A caller's handle follows its own job: newer typing replacing it stops it, without
    /// stopping the newer job, which finishes.
    #[tokio::test(start_paused = true)]
    async fn a_typing_handle_tells_its_job_finishing_from_being_replaced() {
        let session = session();
        let first = session.type_text("a long line").unwrap();
        until("the first key", || first.typed() > 0).await;
        let second = session.type_text("ok\r\n").unwrap();
        until("the first job to end", over(&first)).await;
        assert!(first.stopped() && !first.finished());
        assert!(first.typed() < first.total(), "{}", first.typed());
        // Stopping the replaced job leaves the newer one be.
        first.stop();
        until("the second job to end", over(&second)).await;
        assert!(second.finished() && !second.stopped());
        assert_eq!((second.typed(), second.total()), (3, 3));
        assert_eq!(session.typing(), None);
    }

    /// Its own stop and the console dropping end a job short, and say so.
    #[tokio::test(start_paused = true)]
    async fn a_typing_handle_stops_its_own_job_and_on_a_disconnect() {
        let session = session();
        let job = session.type_text("a long line").unwrap();
        job.stop();
        until("the job to end", over(&job)).await;
        assert!(job.stopped());
        assert_eq!(job.typed(), 0);

        let job = session.type_text("a long line").unwrap();
        until("the first key", || job.typed() > 0).await;
        let mut sink = Sink {
            shared: session.shared.clone(),
        };
        sink.disconnected(&DisconnectReason::Closed);
        until("the job to end", over(&job)).await;
        assert!(
            job.stopped() && job.typed() < job.total(),
            "{}",
            job.typed()
        );
    }
}
