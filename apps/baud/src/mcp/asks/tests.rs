use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use baud_core::{ObjectKind, PowerOp};

use super::*;

const OFF: Key = Key::Power(PowerOp::Off);
const SHORT: Duration = Duration::from_millis(50);

fn vm(id: &str, identity: Option<u64>) -> Machine {
    let conn = ConnectionId::stable("lab");
    Machine {
        r#ref: ObjectRef::new(conn, ObjectKind::Vm, id),
        name: id.into(),
        identity,
        reuses_ids: true,
    }
}

/// `vm_power off` on `m`: the same call each time it's made.
fn power_off(m: &Machine) -> Ask {
    let args = format!(r#"{{"op":"off","vm":"{}"}}"#, m.r#ref.id);
    let fingerprint = Fingerprint::new("vm_power", &args, Some(m));
    Ask::new(
        fingerprint,
        vec![OFF],
        "Claude Code",
        m.r#ref.conn,
        Some(m.clone()),
    )
}

fn waiting_for_owner(outcome: Outcome) -> String {
    match outcome {
        Outcome::WaitingForOwner { ask } => ask,
        other => panic!("expected waiting_for_owner, got {other:?}"),
    }
}

/// Asks that tell `rx` each time the list changes.
fn watched(wait: Duration) -> (Arc<Asks>, mpsc::Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let asks = Asks::new(wait, move || _ = tx.lock().unwrap().send(()));
    (Arc::new(asks), rx)
}

/// Two calls race for one Approve: exactly one runs, and the other asks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_calls_use_one_approval_once() {
    let (asks, changed) = watched(Duration::from_secs(30));
    let m = vm("qemu/100", Some(7));
    let racer = || {
        let (asks, m) = (asks.clone(), m.clone());
        tokio::spawn(async move { asks.wait(power_off(&m)).await })
    };
    let (a, b) = (racer(), racer());
    changed
        .recv_timeout(Duration::from_secs(5))
        .expect("the ask shows");
    let id = asks.list()[0].0.id.clone();
    asks.answer(&id, Answer::Approve, &mut Policy::default(), Instant::now())
        .unwrap();
    // The call that lost asks anew.
    loop {
        changed
            .recv_timeout(Duration::from_secs(5))
            .expect("a new ask");
        if asks
            .list()
            .iter()
            .any(|(ask, s)| ask.id != id && *s == AskState::Pending)
        {
            break;
        }
    }
    asks.withdraw_all();
    let outcomes = [a.await.unwrap(), b.await.unwrap()];
    let approved = Outcome::Approved(vec![OFF]);
    assert!(outcomes.contains(&approved), "{outcomes:?}");
    assert!(outcomes.contains(&Outcome::Withdrawn), "{outcomes:?}");
}

/// Stopping the server or resetting the token withdraws every ask, and their waiting calls
/// end; so does the agent canceling its call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn withdrawn_asks_end_their_calls() {
    let (asks, changed) = watched(Duration::from_secs(30));
    let (a, b) = (vm("qemu/100", Some(7)), vm("qemu/101", Some(8)));
    let waits = [a, b].map(|m| {
        let asks = asks.clone();
        tokio::spawn(async move { asks.wait(power_off(&m)).await })
    });
    for _ in 0..2 {
        changed
            .recv_timeout(Duration::from_secs(5))
            .expect("each ask shows");
    }
    // Stop in Calls withdraws that call's ask alone.
    let first = (asks.list().into_iter())
        .find(|(ask, _)| ask.fingerprint == power_off(&vm("qemu/100", Some(7))).fingerprint);
    asks.withdraw(&first.unwrap().0.id);
    let [a, b] = waits;
    assert_eq!(a.await.unwrap(), Outcome::Withdrawn);
    assert_eq!(asks.list().len(), 1);
    asks.withdraw_all();
    assert_eq!(b.await.unwrap(), Outcome::Withdrawn);
    assert!(asks.list().is_empty());
    while changed.try_recv().is_ok() {}

    // Canceled: the call's wait is dropped. The ask stays while the same call waits on it
    // again, and goes with the last.
    let call = || {
        let asks = asks.clone();
        tokio::spawn(async move { asks.wait(power_off(&vm("qemu/100", Some(7)))).await })
    };
    let canceled = call();
    changed
        .recv_timeout(Duration::from_secs(5))
        .expect("the ask shows");
    let again = call();
    let deadline = Instant::now() + Duration::from_secs(5);
    while asks.records()[0].state.receiver_count() < 2 {
        assert!(
            Instant::now() < deadline,
            "the second call waits on the ask"
        );
        tokio::task::yield_now().await;
    }
    canceled.abort();
    assert!(canceled.await.unwrap_err().is_cancelled());
    assert_eq!(asks.list().len(), 1, "another call still waits on it");
    again.abort();
    assert!(again.await.unwrap_err().is_cancelled());
    assert!(asks.list().is_empty(), "withdrawn with its last call");
}

/// An ask the owner's settings now allow by themselves is settled: its waiting call decides
/// again with nothing approved, so a grant revoked meanwhile asks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settled_ask_approves_nothing() {
    let (asks, changed) = watched(Duration::from_secs(30));
    let waiting = {
        let asks = asks.clone();
        tokio::spawn(async move { asks.wait(power_off(&vm("qemu/100", Some(7)))).await })
    };
    changed
        .recv_timeout(Duration::from_secs(5))
        .expect("the ask shows");
    asks.settle(|_| true);
    assert_eq!(waiting.await.unwrap(), Outcome::Approved(vec![]));
    assert!(asks.list().is_empty());
}

/// An Approve for one machine isn't used on another made since under its id (Proxmox hands a
/// deleted VMID out again): that call asks anew, and the old answer is gone.
#[tokio::test]
async fn an_answer_stays_with_its_machine() {
    let asks = Asks::new(SHORT, || {});
    let old = vm("qemu/100", Some(7));
    let id = waiting_for_owner(asks.wait(power_off(&old)).await);
    let approved = asks.answer(&id, Answer::Approve, &mut Policy::default(), Instant::now());
    approved.unwrap();
    let made_again = vm("qemu/100", Some(9));
    assert_ne!(
        waiting_for_owner(asks.wait(power_off(&made_again)).await),
        id
    );
    assert_eq!(asks.list().len(), 1, "the old answer is gone");
    waiting_for_owner(asks.wait(power_off(&old)).await);
}

/// The same call is another once the machine's record or configuration, or the snapshot its
/// name finds, is another: an Approve for the first isn't used on it.
#[tokio::test]
async fn an_answer_stays_with_what_it_was_for() {
    let m = vm("lxc/100", None);
    let snapshot = |id: &str| Some(ObjectRef::new(m.r#ref.conn, ObjectKind::Snapshot, id));
    let on = |record, revision, snapshot| {
        let seen = Seen {
            record: Some(record),
            identity: None,
            revision: Some(revision),
            ..Seen::default()
        };
        let ask = power_off(&m);
        Ask {
            fingerprint: ask.fingerprint.clone().on(seen, snapshot),
            ..ask
        }
    };
    let first = || on(1, 1, snapshot("a"));
    for other in [
        on(2, 1, snapshot("a")),
        on(1, 2, snapshot("a")),
        on(1, 1, snapshot("b")),
    ] {
        let asks = Asks::new(SHORT, || {});
        let id = waiting_for_owner(asks.wait(first()).await);
        asks.answer(&id, Answer::Approve, &mut Policy::default(), Instant::now())
            .unwrap();
        assert_ne!(waiting_for_owner(asks.wait(other).await), id);
    }
    let asks = Asks::new(SHORT, || {});
    let id = waiting_for_owner(asks.wait(first()).await);
    asks.answer(&id, Answer::Approve, &mut Policy::default(), Instant::now())
        .unwrap();
    assert_eq!(asks.wait(first()).await, Outcome::Approved(vec![OFF]));
}

/// An answer covers the keys its card showed: "Allow ▾" writes Allow for each of them,
/// `others` included, at the reach picked, and a key the same call needs since asks after it.
#[tokio::test]
async fn an_answer_covers_the_keys_its_card_showed() {
    let asks = Asks::new(SHORT, || {});
    let m = vm("qemu/100", Some(7));
    let with = |keys: Vec<Key>| Ask {
        keys,
        ..power_off(&m)
    };
    let mut policy = Policy::default();
    let id = waiting_for_owner(asks.wait(with(vec![OFF])).await);
    // The machine changed owner while the card showed: the same call needs `others` now.
    let both = vec![OFF, Key::Others];
    assert_eq!(waiting_for_owner(asks.wait(with(both.clone())).await), id);
    let everywhere = Answer::Allow(Reach::Everywhere);
    asks.answer(&id, everywhere, &mut policy, Instant::now())
        .unwrap();
    let rules: Vec<_> = (policy.rules.iter())
        .map(|r| (r.key, r.value, &r.scope))
        .collect();
    assert_eq!(rules, [(OFF, Value::Allow, &Scope::All)]);
    assert_eq!(
        asks.wait(with(both.clone())).await,
        Outcome::Approved(vec![OFF])
    );

    let id = waiting_for_owner(asks.wait(with(both.clone())).await);
    let connection = Answer::Allow(Reach::Connection);
    asks.answer(&id, connection, &mut policy, Instant::now())
        .unwrap();
    let there = Scope::Connection(m.r#ref.conn);
    let written: Vec<_> = (policy.rules.iter().filter(|r| r.scope == there))
        .map(|r| (r.key, r.value))
        .collect();
    assert_eq!(written, [(OFF, Value::Allow), (Key::Others, Value::Allow)]);
}

/// The client names itself, and its name goes on the owner's card on one line: a line break or
/// an escape in it can't add lines or styling of the agent's own.
#[test]
fn a_clients_name_stays_on_one_line() {
    let m = vm("qemu/100", Some(7));
    let fingerprint = Fingerprint::new("vm_power", "{}", Some(&m));
    let named = "Claude\nCode\u{1b}[2J\tx";
    let ask = Ask::new(fingerprint, vec![OFF], named, m.r#ref.conn, Some(m));
    assert_eq!(ask.client, "Claude Code [2J x");
}
