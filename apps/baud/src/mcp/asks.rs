//! Asking the owner. A call the policy asks about waits for an answer given in baud, never in
//! the client: every client holds the same token, so an agent could answer its own question
//! anywhere else. Each ask is a record in memory with a random id. A call waits up to
//! [`CALL_WAIT`], then tells the agent to call again, and the same call again (the same tool,
//! arguments and machine) waits on the same ask. An ask has no timeout: it lasts until a call
//! uses its answer, or it's withdrawn. Each answer is used by exactly one call.
//!
//! [`CALL_WAIT`]: baud_core::tuning::CALL_WAIT

use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use baud_core::tuning::{ASK_TEXT_CHARS, ASKS_WAITING, CONSOLE_GRANT};
use baud_core::{ConnectionId, ObjectRef};
use baud_engine::Seen;
use tokio::sync::watch;

use super::policy::{Key, Machine, Policy, Save, Scope, Value};

/// What a call gets when [`ASKS_WAITING`] asks wait already.
pub const TOO_MANY: &str = "Too many requests wait for the owner in baud; wait for an answer.";

/// Why nothing can be set for one machine: its identity couldn't be read.
pub const NO_MACHINE: &str = "Can't be set for this machine alone";

/// Which call an ask is for. The same tool, arguments and machine make the same call. A
/// machine made again under the same id, or edited since, is another, and so is a group with
/// other machines ([`Seen`]); and a snapshot's name can come to mean another snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    tool: String,
    args: u64,
    machine: Option<(ObjectRef, Option<u64>)>,
    seen: Seen,
    snapshot: Option<ObjectRef>,
}

impl Fingerprint {
    /// `canonical_args` is the call's arguments in one fixed form, such as JSON with its keys
    /// sorted, so the same arguments always read the same.
    pub fn new(tool: &str, canonical_args: &str, machine: Option<&Machine>) -> Self {
        // Keyed afresh each run, so no one can make other arguments with the same hash.
        static KEYS: OnceLock<RandomState> = OnceLock::new();
        Self {
            tool: tool.to_owned(),
            args: KEYS.get_or_init(RandomState::new).hash_one(canonical_args),
            machine: machine.map(|m| (m.r#ref.clone(), m.identity)),
            seen: Seen::default(),
            snapshot: None,
        }
    }

    /// The call on the machine or group as `seen`, and on `snapshot` if it acts on one.
    pub fn on(self, seen: Seen, snapshot: Option<ObjectRef>) -> Self {
        Self {
            seen,
            snapshot,
            ..self
        }
    }

    /// Whether `other` is the same request about what has since become something else.
    fn supersedes(&self, other: &Fingerprint) -> bool {
        let at = |f: &Fingerprint| f.machine.as_ref().map(|(vm, _)| vm.clone());
        self != other
            && (&self.tool, self.args) == (&other.tool, other.args)
            && at(self) == at(other)
    }
}

/// Where an ask stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskState {
    Pending,
    /// Answered; the next call uses it.
    Approved,
    /// With the owner's reason, which goes back to the agent word for word.
    Denied(Option<String>),
    /// A call used the answer, and the ask is gone.
    Consumed,
    /// Withdrawn unused, and gone.
    Withdrawn,
}

/// One ask, as the Agents window shows it.
#[derive(Clone, Debug)]
pub struct Ask {
    /// Random, and given when the ask is made ([`Asks::wait`]): never one an earlier ask had,
    /// so an answer meant for that one can't land on this.
    pub id: String,
    pub fingerprint: Fingerprint,
    /// The keys that asked: the call's key, `others`, or both.
    pub keys: Vec<Key>,
    /// What the client calls itself, on one line and cut to 80 characters.
    pub client: String,
    pub conn: ConnectionId,
    pub machine: Option<Machine>,
    /// What the call does, in the app's words: "Hard power off". It may ask about `others`
    /// alone.
    pub what: &'static str,
    /// Why it asks, when a rule made it: "A rule on agentbox asks first." (`permit::why`)
    pub why: Option<String>,
    /// What else the call takes with it, in a sentence (`permit::Need::also`).
    pub also: Option<String>,
}

impl Ask {
    /// An ask for the call `fingerprint` names, about `keys` (`Decision::asking`), to pass to
    /// [`Asks::wait`].
    pub fn new(
        fingerprint: Fingerprint,
        keys: Vec<Key>,
        client: &str,
        conn: ConnectionId,
        machine: Option<Machine>,
    ) -> Self {
        Self {
            id: String::new(),
            fingerprint,
            keys,
            client: plain(client),
            conn,
            machine,
            what: "",
            why: None,
            also: None,
        }
    }

    /// Whether "Allow ▾ this VM" can be offered ([`Machine::scope`]).
    pub fn offers_machine(&self) -> bool {
        self.machine.as_ref().and_then(Machine::scope).is_some()
    }
}

/// Text an agent passed, as an ask shows it: cut at 80 characters, and on one
/// line, since a line break in it would put lines of the agent's own on the card.
pub fn plain(text: &str) -> String {
    (text.chars().take(ASK_TEXT_CHARS))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// How a call's wait ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The owner approved: decide again with these keys in `Call::approved`, then run.
    Approved(Vec<Key>),
    Denied(Option<String>),
    /// No answer yet: the agent calls again with the same arguments. Not an error.
    WaitingForOwner {
        ask: String,
    },
    /// The owner stopped the call, or the server stopped.
    Withdrawn,
    /// [`ASKS_WAITING`] asks wait already, so this one wasn't made.
    TooMany,
}

/// The owner's answer to an ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// This call only; for a console, "Allow once".
    Approve,
    Deny(Option<String>),
    /// Console access to the machine for [`CONSOLE_GRANT`], and this call.
    ThirtyMinutes,
    /// Allow rules for the keys that asked, at this reach, and this call.
    Allow(Reach),
}

/// Where an "Allow ▾" answer's rules apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Machine,
    Connection,
    Everywhere,
}

struct Record {
    ask: Ask,
    state: watch::Sender<AskState>,
}

/// The asks waiting for the owner or for their call.
pub struct Asks {
    records: Mutex<Vec<Record>>,
    wait: Duration,
    /// Tells the window to draw again: an ask came, was answered, used or withdrawn.
    on_change: Box<dyn Fn() + Send + Sync>,
}

impl Asks {
    /// Calls wait `wait` for an answer ([`CALL_WAIT`] in the app). `on_change` runs after every
    /// change to the list, on whatever thread made it.
    ///
    /// [`CALL_WAIT`]: baud_core::tuning::CALL_WAIT
    pub fn new(wait: Duration, on_change: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            wait,
            on_change: Box::new(on_change),
        }
    }

    /// How long a call waits for an answer before telling the agent to call again.
    pub fn wait_time(&self) -> Duration {
        self.wait
    }

    fn records(&self) -> MutexGuard<'_, Vec<Record>> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The asks waiting for the owner, and those approved that no call has used yet.
    pub fn list(&self) -> Vec<(Ask, AskState)> {
        let records = self.records();
        let open = records
            .iter()
            .map(|r| (r.ask.clone(), r.state.borrow().clone()));
        open.filter(|(_, s)| matches!(s, AskState::Pending | AskState::Approved))
            .collect()
    }

    /// Waits for the answer to `ask`'s call, joining an ask already made for it. An answer
    /// already given is used at once. Dropping the wait (the agent canceled the call)
    /// withdraws the ask unless another call waits on it too.
    pub async fn wait(&self, ask: Ask) -> Outcome {
        let deadline = tokio::time::Instant::now() + self.wait;
        let mut waiting = Waiting {
            asks: self,
            on: None,
        };
        loop {
            let (id, state) = match self.join(ask.clone()) {
                Ok(outcome) => {
                    waiting.on = None;
                    return outcome;
                }
                Err(on) => waiting.on.insert(on),
            };
            let answered = state.wait_for(|s| *s != AskState::Pending);
            if tokio::time::timeout_at(deadline, answered).await.is_err() {
                let id = id.clone();
                waiting.on = None;
                return Outcome::WaitingForOwner { ask: id };
            }
            if *state.borrow() == AskState::Withdrawn {
                waiting.on = None;
                return Outcome::Withdrawn;
            }
            // Answered: take it, or ask again if another call took it first.
        }
    }

    /// Uses the answer to `ask`'s call, or else joins its ask or makes it, for [`Asks::wait`].
    fn join(&self, mut ask: Ask) -> Result<Outcome, (String, watch::Receiver<AskState>)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut records = self.records();
        // The same request for what is no longer there: no call can use its answer now.
        records.retain(|r| {
            let gone =
                ask.fingerprint.supersedes(&r.ask.fingerprint) && r.state.receiver_count() == 0;
            if gone {
                r.state.send_replace(AskState::Withdrawn);
            }
            !gone
        });
        let Some(i) = (records.iter()).position(|r| r.ask.fingerprint == ask.fingerprint) else {
            let pending = records
                .iter()
                .filter(|r| *r.state.borrow() == AskState::Pending);
            if pending.count() >= ASKS_WAITING {
                return Ok(Outcome::TooMany);
            }
            let (state, waiting) = watch::channel(AskState::Pending);
            // Each `RandomState` is keyed anew, so ids don't follow from one another.
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            ask.id = format!("{:016x}", RandomState::new().hash_one(n));
            let id = ask.id.clone();
            records.push(Record { ask, state });
            drop(records);
            (self.on_change)();
            return Err((id, waiting));
        };
        let r = &mut records[i];
        let state = r.state.borrow().clone();
        let outcome = match state {
            AskState::Approved => Outcome::Approved(r.ask.keys.clone()),
            AskState::Denied(why) => Outcome::Denied(why),
            // The card keeps the keys it showed, so an answer never covers more: a key the
            // same call needs now asks once this answer is used.
            _ => return Err((r.ask.id.clone(), r.state.subscribe())),
        };
        // Taken under the lock, so no other call can use the same answer.
        records.remove(i).state.send_replace(AskState::Consumed);
        drop(records);
        (self.on_change)();
        Ok(outcome)
    }

    /// Uses up an answer to `fingerprint`'s call that no call took, because the rule or grant
    /// it made allowed the call by itself. Left, it would let the same call run once more after
    /// that grant is revoked.
    pub fn used(&self, fingerprint: &Fingerprint) {
        let mut records = self.records();
        let unused = |r: &Record| {
            r.ask.fingerprint == *fingerprint && *r.state.borrow() == AskState::Approved
        };
        let Some(i) = records.iter().position(unused) else {
            return;
        };
        records.remove(i).state.send_replace(AskState::Consumed);
        drop(records);
        (self.on_change)();
    }

    /// Answers a pending ask. Answers that allow from now on change `policy` at once and
    /// return its write, whose failure the window shows as a notice.
    pub fn answer(
        &self,
        id: &str,
        answer: Answer,
        policy: &mut Policy,
        now: Instant,
    ) -> Result<Option<Save>, String> {
        let mut records = self.records();
        let pending = |r: &&mut Record| r.ask.id == id && *r.state.borrow() == AskState::Pending;
        let r = (records.iter_mut().find(pending)).ok_or("This request is no longer waiting.")?;
        let ask = &r.ask;
        let save = match &answer {
            Answer::Approve | Answer::Deny(_) => None,
            Answer::ThirtyMinutes => {
                let console = ask
                    .machine
                    .as_ref()
                    .filter(|_| ask.keys.contains(&Key::Console));
                let machine = console.ok_or("Only console access can be given for 30 minutes.")?;
                Some(
                    policy
                        .grant_console(machine, now + CONSOLE_GRANT)
                        .ok_or(NO_MACHINE)?,
                )
            }
            Answer::Allow(reach) => {
                let scope = match reach {
                    Reach::Machine => {
                        (ask.machine.as_ref().and_then(Machine::scope)).ok_or(NO_MACHINE)?
                    }
                    Reach::Connection => Scope::Connection(ask.conn),
                    Reach::Everywhere => Scope::All,
                };
                for &key in &ask.keys {
                    policy.put(key, scope.clone(), Some(Value::Allow), None);
                }
                Some(policy.save())
            }
        };
        // The grant alone gives the console: once it ends, before the agent calls again too,
        // the call asks anew. What else the owner approved with it stays approved.
        if answer == Answer::ThirtyMinutes {
            r.ask.keys.retain(|k| *k != Key::Console);
        }
        r.state.send_replace(match answer {
            Answer::Deny(why) => AskState::Denied(why),
            _ => AskState::Approved,
        });
        drop(records);
        (self.on_change)();
        Ok(save)
    }

    /// Wakes calls that no longer need the owner's approval.
    /// Clear the keys so the call relies on the updated policy alone.
    pub fn settle(&self, mut allowed: impl FnMut(&Ask) -> bool) {
        let mut records = self.records();
        let mut changed = false;
        records.retain_mut(|r| {
            if *r.state.borrow() != AskState::Pending || !allowed(&r.ask) {
                return true;
            }
            changed = true;
            r.ask.keys.clear();
            r.state.send_replace(AskState::Approved);
            r.state.receiver_count() > 0
        });
        drop(records);
        if changed {
            (self.on_change)();
        }
    }

    /// Withdraws ask `id`: the owner stopped its call, or the agent canceled it. Its waiting
    /// calls end with [`Outcome::Withdrawn`].
    pub fn withdraw(&self, id: &str) {
        self.remove(|r| r.ask.id == id);
    }

    /// Withdraws every ask: the server stopped, or its token was reset.
    pub fn withdraw_all(&self) {
        self.remove(|_| true);
    }

    fn remove(&self, which: impl Fn(&Record) -> bool) {
        let gone: Vec<Record> = self.records().extract_if(.., |r| which(r)).collect();
        for r in &gone {
            r.state.send_replace(AskState::Withdrawn);
        }
        if !gone.is_empty() {
            (self.on_change)();
        }
    }
}

/// The ask a call waits on; dropped mid-wait, the call was canceled.
struct Waiting<'a> {
    asks: &'a Asks,
    on: Option<(String, watch::Receiver<AskState>)>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let Some((id, state)) = self.on.take() else {
            return;
        };
        drop(state);
        let alone = |r: &Record| r.ask.id == id && r.state.receiver_count() == 0;
        self.asks.remove(alone);
    }
}

#[cfg(test)]
mod tests;
