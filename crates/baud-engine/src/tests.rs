use std::future::Future;
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use baud_core::mock::{Call, Gate, MockProvider};
use baud_core::{
    Change, ChangeHint, GroupChange, ImageKind, ObjectKind, Phase, PowerState, TaskInfo, TaskState,
    UsageRange,
};
use futures::StreamExt;

use super::*;
use crate::history::follow_task;

/// How long a test waits for what should happen. Waits end as soon as it does; this only
/// bounds a failing test, so a loaded machine never fails a passing one.
pub(crate) const WAIT: Duration = Duration::from_secs(30);

/// Waits for a snapshot satisfying `pred`.
pub(crate) fn wait_for(
    rx: &mpsc::Receiver<Arc<AppState>>,
    pred: impl Fn(&AppState) -> bool,
) -> Arc<AppState> {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let s = rx.recv_timeout(left).expect("timed out waiting for state");
        if pred(&s) {
            return s;
        }
    }
}

/// Waits until `done` holds, for what no snapshot shows.
pub(crate) fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + WAIT;
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn subscribed() -> (Engine, mpsc::Receiver<Arc<AppState>>) {
    let engine = Engine::new();
    let (tx, rx) = mpsc::channel();
    engine.subscribe(move |s| {
        let _ = tx.send(s);
    });
    (engine, rx)
}

/// An engine following `make`'s provider, which the test keeps a handle on.
fn subscribed_with(
    make: fn(ConnectionId) -> Arc<MockProvider>,
) -> (
    Engine,
    mpsc::Receiver<Arc<AppState>>,
    (ConnectionId, Arc<MockProvider>),
) {
    let (engine, rx) = subscribed();
    let conn = ConnectionId::new();
    let provider = make(conn);
    engine.add_provider(provider.clone());
    (engine, rx, (conn, provider))
}

/// The connection is listed.
pub(crate) fn settled(s: &AppState, conn: ConnectionId) -> bool {
    s.connection(conn)
        .is_some_and(|c| c.status == ConnStatus::Ready)
}

fn ready(rx: &mpsc::Receiver<Arc<AppState>>, conn: ConnectionId) -> Arc<AppState> {
    wait_for(rx, |s| settled(s, conn))
}

/// An engine following the demo provider, its VMs listed.
pub(crate) fn demo() -> (
    Engine,
    mpsc::Receiver<Arc<AppState>>,
    Arc<MockProvider>,
    ConnectionId,
) {
    let (engine, rx, (conn, mock)) = subscribed_with(MockProvider::demo);
    ready(&rx, conn);
    (engine, rx, mock, conn)
}

/// A queued snapshot may still carry the previous VM's permissions after its ID is reused.
fn load_permissions(engine: &Engine, vm: &ObjectRef) {
    engine.dispatch(Command::Load(vm.clone(), Facet::Permissions));
    until("the VM's permissions", || {
        engine.snapshot().actions(vm).is_some()
    });
}

/// A dialog's read that panics, or whose connection goes away meanwhile, still answers, with
/// an error, so the dialog never waits forever.
#[test]
fn ask_answers_a_panic_and_a_lost_session_with_an_error() {
    let (engine, _rx, mock, conn) = demo();
    let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    let (tx, done) = mpsc::channel();
    for gone in [false, true] {
        let held = gone.then(|| mock.hold(Call::BootGet, Some(&pve)));
        if !gone {
            mock.panic_on(Call::BootGet, Some(&pve));
        }
        let (vm, tx) = (pve.clone(), tx.clone());
        let call = |p: Arc<dyn Provider>| async move { p.boot().unwrap().get(&vm).await };
        engine.ask(conn, call, move |r| tx.send(r).unwrap());
        if let Some(held) = &held {
            held.wait_entered();
            engine.dispatch(Command::Disconnect(conn));
        }
        let why = done.recv_timeout(WAIT).expect("an answer").unwrap_err();
        assert_eq!(why == Error::Canceled.user_message(), gone, "{why}");
    }
}

/// A finished task on `vm` that started `mins_ago` minutes ago.
fn past_task(vm: &ObjectRef, n: u32, mins_ago: u64, failed: bool) -> TaskInfo {
    let at = std::time::SystemTime::now() - Duration::from_secs(mins_ago * 60);
    TaskInfo {
        r#ref: baud_core::TaskRef {
            conn: vm.conn,
            id: format!("past-{n}").into(),
        },
        operation: "Reboot".into(),
        target: Some(vm.clone()),
        target_name: None,
        state: if failed {
            TaskState::Failed
        } else {
            TaskState::Succeeded
        },
        progress: None,
        started_at: Some(at),
        finished_at: Some(at + Duration::from_secs(2)),
        cancellable: false,
        error: failed.then(|| baud_core::RemoteError {
            message: "The guest didn't answer".into(),
            code: None,
        }),
        noise: false,
        user: None,
    }
}

fn demo_iso(mock: &MockProvider, vm: &ObjectRef, prefix: &str) -> IsoImage {
    let isos = futures::executor::block_on(baud_core::Media::isos(mock, vm)).unwrap();
    isos.into_iter()
        .find(|i| i.name.starts_with(prefix))
        .unwrap()
}

#[tokio::test]
async fn interrupted_watches_keep_following_the_task() {
    let vm = ObjectRef::new(ConnectionId::new(), ObjectKind::Vm, "vm");
    let mut submitted = past_task(&vm, 1, 0, false);
    submitted.state = TaskState::Queued;
    submitted.finished_at = None;
    submitted.target_name = Some("Test VM".into());
    let mut polled = submitted.clone();
    polled.operation = "provider label".into();
    polled.target = None;
    polled.target_name = None;
    polled.state = TaskState::Running;
    polled.progress = Some(42);
    let done = TaskInfo {
        state: TaskState::Succeeded,
        ..polled.clone()
    };

    // A failed poll on the way is retried, so the task is followed to its end.
    let mut replies = vec![
        Ok(done),
        Err(Error::Network("reset".into())),
        Ok(polled.clone()),
    ];
    let get = move || std::future::ready(replies.pop().unwrap());
    let watch = baud_core::poll_until_done(get, Duration::ZERO);
    let mut recorded = Vec::new();
    let result = follow_task(submitted.clone(), Some(watch), |info| recorded.push(info)).await;
    assert_eq!(result, None);
    let states: Vec<_> = recorded.iter().map(|t| t.state).collect();
    assert_eq!(
        states,
        [TaskState::Queued, TaskState::Running, TaskState::Succeeded]
    );
    let last = recorded.last().unwrap();
    assert_eq!(last.operation, submitted.operation);
    assert_eq!(last.target, submitted.target);
    assert_eq!(last.target_name, submitted.target_name);

    // A watch that ends early, or gives up (minutes of failed polls, or an error that lasts),
    // keeps what was known and reports that the outcome is unknown.
    for watch_error in [None, Some(Error::Canceled)] {
        let items = std::iter::once(Ok(polled.clone())).chain(watch_error.map(Err));
        let watch = futures::stream::iter(items).boxed();
        let mut recorded = Vec::new();
        let result = follow_task(submitted.clone(), Some(watch), |info| recorded.push(info)).await;
        assert_eq!(result.unwrap(), "Lost contact before the task finished.");
        let last = recorded.last().unwrap();
        assert_eq!(last.state, TaskState::Unknown);
        assert_eq!(last.operation, submitted.operation);
        assert_eq!(last.target, submitted.target);
        assert_eq!(last.target_name, submitted.target_name);
        assert_eq!((last.progress, last.finished_at), (Some(42), None));
        assert!(last.error.is_some());
    }

    // An error after the task finished isn't read.
    polled.state = TaskState::Succeeded;
    let watch = futures::stream::iter([Ok(polled), Err(Error::Canceled)]).boxed();
    assert!(follow_task(submitted, Some(watch), |_| {}).await.is_none());
}

/// Listeners see revisions in order and always get the newest, though a burst may skip some.
#[test]
fn concurrent_updates_publish_in_revision_order() {
    let (engine, rx) = subscribed();
    let start = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        let start = &start;
        for _ in 0..4 {
            let shared = &engine.shared;
            scope.spawn(move || {
                start.wait();
                for _ in 0..32 {
                    shared.update(|_| {});
                }
            });
        }
    });
    let seen: Vec<u64> = rx.try_iter().map(|s| s.revision).collect();
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
    assert_eq!(seen.last(), Some(&128));
}

#[test]
fn competing_mutations_get_one_reservation() {
    let (engine, _rx, _, conn) = demo();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    let provider = engine.shared.session(conn).unwrap();
    let (first, second) = std::thread::scope(|scope| {
        let reserve = || {
            engine.shared.reserve(&provider, &vm, Op::Reconfigure, |r| {
                if r.view().busy(Op::Reconfigure) {
                    Err("busy".into())
                } else {
                    Ok(())
                }
            })
        };
        let first = scope.spawn(reserve);
        let second = scope.spawn(reserve);
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_ne!(first.is_ok(), second.is_ok());
    assert!(engine.snapshot().busy(&vm, Op::Reconfigure));
    // The ticket lets go when dropped.
    drop((first, second));
    assert!(!engine.snapshot().busy(&vm, Op::Reconfigure));
}

fn row<'a>(s: &'a AppState, vm: &ObjectRef) -> Option<&'a VmRow> {
    s.vms().iter().find(|r| &r.vm.r#ref == vm)
}

#[test]
fn replies_from_a_replaced_session_change_nothing() {
    let (engine, rx, old, conn) = demo();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    let hold = |mock: &MockProvider| {
        [
            Call::MetricsHistory,
            Call::BootGet,
            Call::GuestStatus,
            Call::TaskHistory,
        ]
        .map(|call| mock.hold(call, Some(&vm)))
    };
    let ask = || {
        engine.dispatch(Command::WatchUsage(Some((vm.clone(), UsageRange::Hour))));
        engine.dispatch(Command::Load(vm.clone(), Facet::Boot));
        engine.dispatch(Command::Load(vm.clone(), Facet::Guest));
        engine.dispatch(Command::Load(vm.clone(), Facet::History));
    };
    let stale = hold(&old);
    ask();
    stale.iter().for_each(Gate::wait_entered);

    // Log in again under the same id; the new session's reads are on their way too.
    engine.dispatch(Command::Disconnect(conn));
    wait_for(&rx, |s| s.connection(conn).is_none());
    let new = MockProvider::demo(conn);
    let fresh = hold(&new);
    engine.add_provider(new.clone());
    ready(&rx, conn);
    ask();
    fresh.iter().for_each(Gate::wait_entered);
    let facets = [Facet::Usage, Facet::Boot, Facet::Guest, Facet::History];
    let waiting = |s: &AppState| {
        facets.iter().all(|f| s.loading(&vm, *f))
            && s.usage(&vm)
                .is_some_and(|v| v.series.is_empty() && v.current_at.is_none())
            && s.boot(&vm).is_none()
            && s.guest(&vm).is_none()
            && s.history(&vm).is_some_and(|h| h.read_at.is_none())
    };
    assert!(waiting(&engine.snapshot()));

    // The old session's replies land: neither the new caches nor their loading flags change.
    stale.into_iter().for_each(Gate::open);
    until("the old session's work ended", || {
        Arc::strong_count(&old) == 1
    });
    assert!(
        waiting(&engine.snapshot()),
        "a stale reply wrote into the new session's caches"
    );

    // The new session's replies do.
    fresh.into_iter().for_each(Gate::open);
    wait_for(&rx, |s| {
        s.usage(&vm).is_some_and(|v| v.history)
            && facets[1..].iter().all(|f| !s.loading(&vm, *f))
            && s.boot(&vm).is_some()
            && s.guest(&vm).is_some()
            && s.history(&vm).is_some_and(|h| h.read_at.is_some())
    });
}

#[test]
fn replacing_a_session_logs_it_out_and_stops_following_it() {
    let (engine, rx) = subscribed();
    let conn = ConnectionId::new();
    let first = MockProvider::demo(conn);
    engine.add_provider(first.clone());
    let second = MockProvider::demo(conn);
    engine.add_provider(second.clone());
    // The first session's list may have landed before it was replaced: the latest state is
    // the second's.
    until("the second list", || settled(&engine.snapshot(), conn));
    wait_logged_out(&first);
    // Only the current session's feed is followed: a change on the replaced one is ignored.
    let gone = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    first.remove_vm(&gone);
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    let mut renamed = row(&engine.snapshot(), &vm).unwrap().vm.clone();
    renamed.name = "renamed on the live session".into();
    second.put_vm(renamed);
    let s = wait_for(&rx, |s| {
        row(s, &vm).is_some_and(|r| r.vm.name == "renamed on the live session")
    });
    assert!(
        row(&s, &gone).is_some(),
        "the replaced session's feed is no longer followed"
    );
}

/// Waits for a background logout of `mock`.
fn wait_logged_out(mock: &MockProvider) {
    until("logged out", || mock.is_logged_out());
}

/// What a login hands the engine: the provider and a follow-up that does nothing.
type Login = Result<(Arc<dyn Provider>, std::future::Ready<()>), Error>;

/// A held login: the test decides when it returns.
fn held_login(
    provider: Arc<MockProvider>,
) -> (
    tokio::sync::oneshot::Sender<()>,
    impl Future<Output = Login> + Send + 'static,
) {
    let (release, wait) = tokio::sync::oneshot::channel();
    let login = async move {
        let _ = wait.await;
        Ok((provider as Arc<dyn Provider>, std::future::ready(())))
    };
    (release, login)
}

#[test]
fn a_sign_in_finishing_after_its_connection_was_removed_logs_out() {
    let (engine, rx) = subscribed();
    let conn = ConnectionId::new();
    let mock = MockProvider::demo(conn);
    let (release, login) = held_login(mock.clone());
    let (tx, done) = mpsc::channel();
    engine.try_connect_with(
        conn,
        "Saved".into(),
        login,
        || true,
        move |r: Result<(), Error>| {
            let _ = tx.send(r);
        },
    );
    engine.dispatch(Command::Disconnect(conn));
    release.send(()).unwrap();
    assert!(matches!(
        done.recv_timeout(WAIT).unwrap(),
        Err(Error::Canceled)
    ));
    wait_logged_out(&mock);
    assert!(engine.snapshot().connection(conn).is_none());
    assert!(
        rx.try_iter().all(|s| s.connection(conn).is_none()),
        "the row never came back"
    );

    // A newer sign-in to the same connection supersedes an older one the same way.
    let (older, newer) = (MockProvider::demo(conn), MockProvider::demo(conn));
    let (release_older, login_older) = held_login(older.clone());
    let (tx, done) = mpsc::channel();
    let tx2 = tx.clone();
    engine.try_connect_with(
        conn,
        "Saved".into(),
        login_older,
        || true,
        move |r: Result<(), Error>| {
            let _ = tx.send(r.is_ok());
        },
    );
    let (release_newer, login_newer) = held_login(newer.clone());
    engine.try_connect_with(
        conn,
        "Saved".into(),
        login_newer,
        || true,
        move |r: Result<(), Error>| {
            let _ = tx2.send(r.is_ok());
        },
    );
    release_newer.send(()).unwrap();
    assert!(done.recv_timeout(WAIT).unwrap());
    release_older.send(()).unwrap();
    assert!(!done.recv_timeout(WAIT).unwrap());
    wait_logged_out(&older);
    assert!(!newer.is_logged_out());
}

#[test]
fn shutdown_while_a_sign_in_is_saving_logs_it_out() {
    let (engine, rx) = subscribed();
    let conn = ConnectionId::new();
    let mock = MockProvider::demo(conn);
    let provider: Arc<dyn Provider> = mock.clone();
    // Saving takes a while (a keychain prompt, say); it starts once the engine has the provider.
    let (saving_tx, saving) = mpsc::channel();
    let (_finish, finish) = tokio::sync::oneshot::channel::<()>();
    let login = async move {
        let save = async move {
            let _ = saving_tx.send(());
            let _ = finish.await;
        };
        Ok::<_, Error>((provider, save))
    };
    engine.try_connect_with(
        conn,
        "New".into(),
        login,
        || true,
        |_: Result<(), Error>| {},
    );
    saving.recv_timeout(WAIT).expect("saving started");
    wait_for(&rx, |s| s.connection(conn).is_some());
    engine.shutdown();
    assert!(mock.is_logged_out());
}

/// The demo's VM `vm`, as the mock has it now.
fn summary_of(s: &AppState, vm: &ObjectRef) -> baud_core::VmSummary {
    row(s, vm).expect("listed").vm.clone()
}

/// A feed poll that read the VM before a power-on reports it after the engine's
/// reread. Its older summary changes nothing.
#[test]
fn a_feed_summary_older_than_the_shown_one_changes_nothing() {
    let (engine, rx, mock, conn) = demo();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    let mut stale = summary_of(&engine.snapshot(), &vm);
    assert_eq!(stale.power, PowerState::Off);
    stale.fetched_at -= Duration::from_secs(1);
    engine.dispatch(Command::Power(vm.clone(), PowerOp::On, Seen::default()));
    wait_for(&rx, |s| {
        row(s, &vm).is_some_and(|r| r.vm.power == PowerState::On) && s.pending_power(&vm).is_none()
    });
    mock.emit(Change::Upsert {
        obj: vm.clone(),
        hint: ChangeHint::Summary(Box::new(stale)),
    });
    // Feed events apply in order: once a later one shows, the stale one was applied.
    let other = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    let mut later = summary_of(&engine.snapshot(), &other);
    later.name = "Renamed after the stale poll".into();
    mock.put_vm(later.clone());
    let s = wait_for(&rx, |s| {
        row(s, &other).is_some_and(|r| r.vm.name == later.name)
    });
    assert_eq!(row(&s, &vm).unwrap().vm.power, PowerState::On);
}

/// A feed poll that read the VM before a power-on arrives while the engine's reread is on its
/// way. It's newer than the row shown but older than the reread, whose answer still counts.
#[test]
fn a_feed_summary_older_than_the_reread_on_its_way_doesnt_replace_it() {
    let (engine, rx, mock, conn) = demo();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    let mut stale = summary_of(&engine.snapshot(), &vm);
    assert_eq!(stale.power, PowerState::Off);
    stale.fetched_at = SystemTime::now();
    let gate = mock.hold(Call::GetVm, Some(&vm));
    engine.dispatch(Command::Power(vm.clone(), PowerOp::On, Seen::default()));
    gate.wait_entered();
    mock.emit(Change::Upsert {
        obj: vm.clone(),
        hint: ChangeHint::Summary(Box::new(stale)),
    });
    // Feed events apply in order: once a later one shows, the stale one was applied.
    let other = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    let mut later = summary_of(&engine.snapshot(), &other);
    later.name = "Renamed after the stale poll".into();
    mock.put_vm(later.clone());
    wait_for(&rx, |s| {
        row(s, &other).is_some_and(|r| r.vm.name == later.name)
    });
    gate.open();
    wait_for(&rx, |s| {
        row(s, &vm).is_some_and(|r| r.vm.power == PowerState::On) && s.pending_power(&vm).is_none()
    });
}

/// A connection's change feed runs within [`baud_core::SHOWN`], which follows
/// [`Command::Shown`]: a polled feed waits while it says no window shows.
#[test]
fn the_feed_hears_whether_a_window_shows() {
    let (engine, rx, mock, conn) = demo();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    for (n, shown) in [(1, false), (2, true)] {
        engine.dispatch(Command::Shown(shown));
        let task = past_task(&vm, n, 0, false);
        mock.emit(Change::Task(task.clone()));
        wait_for(&rx, |s| s.tasks.iter().any(|t| t.r#ref == task.r#ref));
        assert_eq!(mock.feed_shown(), Some(shown));
    }
}

#[test]
fn firmware_setup_doesnt_power_on_a_vm_found_again_under_the_same_ref() {
    let (engine, rx, mock, conn) = demo();
    let s = engine.snapshot();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    let original = summary_of(&s, &vm);
    let gate = mock.hold(Call::BootGet, Some(&vm));
    let (tx, done) = mpsc::channel();
    engine.power_on_into_setup(vm.clone(), Seen::default(), move |r| {
        let _ = tx.send(r);
    });
    gate.wait_entered();
    // Removed and recreated while arming read the boot options.
    mock.remove_vm(&vm);
    wait_for(&rx, |s| row(s, &vm).is_none());
    mock.put_vm(original);
    wait_for(&rx, |s| row(s, &vm).is_some());
    gate.open();
    assert!(done.recv_timeout(WAIT).unwrap().is_err());
    let s = engine.snapshot();
    assert!(
        s.tasks
            .iter()
            .all(|t| t.operation != "Power on" && t.operation != "Edit boot options"),
        "nothing was sent"
    );
    assert_eq!(row(&s, &vm).unwrap().vm.power, PowerState::Off);
    assert!(s.pending_power(&vm).is_none());
}

/// The app's follow and the feed both report a task's end. A repeat leaves the reread
/// the first one caused alone, but marks a list read since: Proxmox lists a task RUNNING until
/// `pvestatd` next looks, while the follow sees the end at once.
#[test]
fn a_repeat_report_of_a_task_end_rereads_a_list_read_too_early() {
    let (engine, rx, mock, conn) = demo();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    let history = |s: &AppState| s.history(&vm).cloned().unwrap_or_default();
    engine.dispatch(Command::Load(vm.clone(), Facet::History));
    wait_for(&rx, |s| {
        history(s).read_at.is_some() && !s.loading(&vm, Facet::History)
    });

    let ended = past_task(&vm, 99, 0, false);
    mock.add_past_task(TaskInfo {
        state: TaskState::Running,
        ..ended.clone()
    });
    // Reports of the end, told apart by `progress`.
    let report = |n: u8| {
        mock.emit(Change::Task(TaskInfo {
            progress: Some(n),
            ..ended.clone()
        }));
        wait_for(&rx, |s| {
            s.tasks
                .iter()
                .any(|t| t.r#ref == ended.r#ref && t.progress == Some(n))
        })
    };
    assert!(history(&report(1)).read_at.is_none());
    let gate = mock.hold(Call::TaskHistory, Some(&vm));
    engine.dispatch(Command::Load(vm.clone(), Facet::History));
    gate.wait_entered();
    assert!(report(2).loading(&vm, Facet::History), "the reread is kept");
    gate.open();
    let s = wait_for(&rx, |s| {
        history(s).read_at.is_some() && !s.loading(&vm, Facet::History)
    });
    assert_eq!(
        history(&s).tasks[0].state,
        TaskState::Running,
        "the list lags"
    );
    assert!(history(&report(3)).read_at.is_none(), "read again");
}

#[test]
fn a_subscriber_may_dispatch_and_one_that_panics_doesnt_stop_the_others() {
    let engine = Engine::new();
    let sh = engine.shared.clone();
    let once = std::sync::atomic::AtomicBool::new(false);
    engine.subscribe(move |_| {
        if !once.swap(true, std::sync::atomic::Ordering::SeqCst) {
            dispatch(
                &sh,
                Command::Notify(NoticeKind::Info, "from a subscriber".into()),
            );
        }
    });
    engine.subscribe(|_| panic!("a broken subscriber"));
    let (tx, rx) = mpsc::channel();
    engine.subscribe(move |s| {
        let _ = tx.send(s);
    });
    engine.dispatch(Command::Notify(NoticeKind::Info, "first".into()));
    let s = wait_for(&rx, |s| {
        s.notices.iter().any(|n| n.text == "from a subscriber")
    });
    assert!(s.notices.iter().any(|n| n.text == "first"));
}

#[test]
fn shutdown_waits_for_a_logout_on_its_way() {
    let (engine, _rx, mock, _) = demo();
    let gate = mock.hold(Call::Logout, None);
    let quitting = std::thread::spawn(move || engine.shutdown());
    gate.wait_entered();
    std::thread::sleep(Duration::from_millis(50));
    assert!(!quitting.is_finished(), "shutdown waits for the logout");
    gate.open();
    quitting.join().unwrap();
    assert!(mock.is_logged_out());
}

/// Work started with `spawn_sign_in` (a link's ticket sign-in) gets a sign-in's grace at
/// shutdown, so what it signed in to is logged out rather than dropped.
#[test]
fn shutdown_lets_a_spawned_sign_in_finish() {
    let (engine, _rx) = subscribed();
    let (tx, done) = mpsc::channel();
    engine.spawn_sign_in(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = tx.send(());
    });
    engine.shutdown();
    assert!(
        done.try_recv().is_ok(),
        "it finished before the engine stopped"
    );
}

#[test]
fn shutdown_logs_out_a_sign_in_that_authenticates_during_it() {
    let (engine, _rx) = subscribed();
    let conn = ConnectionId::new();
    let mock = MockProvider::demo(conn);
    let (release, login) = held_login(mock.clone());
    let (tx, done) = mpsc::channel();
    let ticket = engine.try_connect_with(
        conn,
        "Saved".into(),
        login,
        || true,
        move |r: Result<(), Error>| {
            let _ = tx.send(r);
        },
    );
    let shared = engine.shared.clone();
    let quitting = std::thread::spawn(move || engine.shutdown());
    until("shutdown closed the engine", || {
        !shared.core().attempt_current(conn, ticket)
    });
    release.send(()).unwrap();
    quitting.join().unwrap();
    assert!(mock.is_logged_out());
    assert!(matches!(done.try_recv(), Ok(Err(Error::Canceled))));
}

fn local_image(kind: baud_core::ImageKind, bytes: u64) -> baud_core::LocalImage {
    baud_core::LocalImage {
        path: "/nonexistent/image".into(),
        kind,
        compression: None,
        file_bytes: bytes,
        virtual_bytes: Some(bytes),
        appliance: None,
        unconvertible: None,
        warnings: Vec::new(),
    }
}

/// A panicking job fails its row, so quitting and Remove don't count it as running forever.
#[test]
fn a_panicking_job_fails_instead_of_running_forever() {
    let (engine, rx, provider, conn) = demo();
    provider.panic_on(Call::Upload, None);
    let upload = baud_core::Upload {
        image: local_image(baud_core::ImageKind::Iso, 4000),
        store: ObjectRef::new(conn, ObjectKind::Catalog, "catalog-uploads"),
        name: "x.iso".into(),
    };
    let id = engine.upload_iso(conn, upload);
    let s = wait_for(&rx, |s| s.transfer(id).is_some_and(|t| !t.is_running()));
    assert!(
        matches!(&s.transfer(id).unwrap().state, TransferState::Failed(why) if why.contains("Something went wrong")),
        "{:?}",
        s.transfer(id)
    );
    assert_eq!(s.running_transfers(), 0);
}

fn iso_upload(conn: ConnectionId, image: baud_core::LocalImage) -> baud_core::Upload {
    baud_core::Upload {
        image,
        store: ObjectRef::new(conn, ObjectKind::Catalog, "catalog-uploads"),
        name: "y.iso".into(),
    }
}

/// Disconnect returns at once and cancels the connection's upload, which removes what
/// it sent before the session logs out.
#[test]
fn disconnect_lets_a_running_upload_clean_up_before_it_signs_out() {
    let (engine, rx, mock, conn) = demo();
    let upload = mock.hold(Call::Upload, None);
    let id = engine.upload_iso(conn, iso_upload(conn, local_image(ImageKind::Iso, 10)));
    upload.wait_entered();
    let logout = mock.hold(Call::Logout, None);
    engine.dispatch(Command::Disconnect(conn));
    wait_for(&rx, |s| {
        s.connection(conn).is_none()
            && s.transfer(id)
                .is_some_and(|t| t.state == TransferState::Canceling)
    });
    upload.open();
    assert!(
        logout.entered_within(WAIT),
        "it signs out once the job ends"
    );
    let t = engine.snapshot().transfer(id).cloned().unwrap();
    assert_eq!(
        (t.state, t.step.map(|s| s.phase)),
        (TransferState::Canceled, Some(Phase::CleaningUp))
    );
    logout.open();
    until("signed out", || mock.is_logged_out());
}

/// A job that can't clean up within the grace is dropped, and the session still logs out.
#[test]
fn a_job_that_cannot_clean_up_in_time_is_cut_off() {
    let engine = Engine::with_cleanup_grace(Duration::ZERO);
    let (tx, rx) = mpsc::channel();
    engine.subscribe(move |s| {
        let _ = tx.send(s);
    });
    let conn = ConnectionId::new();
    let mock = MockProvider::demo(conn);
    engine.add_provider(mock.clone());
    ready(&rx, conn);
    let stuck = mock.hold(Call::Upload, None);
    let id = engine.upload_iso(conn, iso_upload(conn, local_image(ImageKind::Iso, 10)));
    stuck.wait_entered();
    engine.shutdown();
    assert!(mock.is_logged_out());
    let s = wait_for(&rx, |s| s.transfer(id).is_some_and(|t| !t.is_running()));
    assert!(
        matches!(&s.transfer(id).unwrap().state, TransferState::Failed(why) if why.contains("too long")),
        "{:?}",
        s.transfer(id)
    );
}

/// A conversion running on a blocking thread when its connection goes sees the cancel
/// at its next chunk; it isn't left running with nobody waiting for it.
#[cfg(unix)]
#[test]
fn disconnecting_stops_a_conversion_on_its_way() {
    use std::io::Write;
    let (engine, rx, _mock, conn) = demo();
    let dir = baud_image::scratch_dir("baud-test-").unwrap();
    let path = dir.path().join("y.iso.gz");
    let made = std::process::Command::new("mkfifo").arg(&path).status();
    assert!(made.unwrap().success());
    // A gzip file that arrives a megabyte at a time (stored blocks), so unpacking waits
    // between chunks.
    let (more, next) = mpsc::channel::<()>();
    let fifo = path.clone();
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).open(fifo)?;
        f.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff])?;
        while next.recv().is_ok() {
            for _ in 0..17 {
                f.write_all(&[0, 0xff, 0xff, 0, 0])?;
                f.write_all(&[1; 0xffff])?;
            }
        }
        Ok(())
    });
    more.send(()).unwrap();
    let image = baud_core::LocalImage {
        path,
        compression: Some(baud_core::Compression::Gzip),
        ..local_image(ImageKind::Iso, 0)
    };
    let id = engine.upload_iso(conn, iso_upload(conn, image));
    wait_for(&rx, |s| {
        s.transfer(id)
            .and_then(|t| t.step)
            .is_some_and(|st| st.phase == Phase::Preparing)
    });
    engine.dispatch(Command::Disconnect(conn));
    more.send(()).unwrap();
    let s = wait_for(&rx, |s| s.transfer(id).is_some_and(|t| !t.is_running()));
    assert_eq!(s.transfer(id).unwrap().state, TransferState::Canceled);
    drop(more);
    let _ = writer.join();
}

#[test]
fn delete_waits_for_a_change_on_its_way() {
    let (engine, rx, mock, conn) = demo();
    let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    // A power-on rereads the VM once its task ends; holding that read keeps the power
    // reservation.
    let gate = mock.hold(Call::GetVm, Some(&pve));
    engine.dispatch(Command::Power(pve.clone(), PowerOp::On, Seen::default()));
    gate.wait_entered();
    engine.delete_vm(pve.clone(), Seen::default(), |_| {});
    let s = wait_for(&rx, |s| !s.notices.is_empty());
    assert!(
        s.notices[0].text.contains("Another change to this VM"),
        "{:?}",
        s.notices
    );
    gate.open();
    wait_for(&rx, |s| {
        s.vms()
            .iter()
            .any(|r| r.vm.r#ref == pve && r.vm.power == PowerState::On)
    });
}

/// A provider call that panics ends the change: the user hears why, and the VM is no
/// longer busy.
#[test]
fn a_panicking_provider_call_still_ends_the_change() {
    let (engine, rx, mock, conn) = demo();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    mock.panic_on(Call::InstallTools, Some(&vm));
    engine.install_guest_tools(vm.clone(), Seen::default(), |_| {});
    let s = wait_for(&rx, |s| !s.notices.is_empty());
    assert!(
        s.notices[0].text.contains("Something went wrong"),
        "{:?}",
        s.notices
    );
    assert!(!s.busy(&vm, Op::Media));
    // The reservation went with it: the next media change goes through.
    let (tx, done) = mpsc::channel();
    let debian = demo_iso(&mock, &vm, "debian");
    engine.insert_media(vm, Seen::default(), "3000".into(), debian, move |r| {
        let _ = tx.send(r);
    });
    assert_eq!(done.recv_timeout(WAIT).expect("callback"), Ok(()));
}

/// A VM deleted by this app and made again under the same ref before the delete's task
/// is seen to end (Proxmox reuses VMIDs) keeps its row.
#[test]
fn a_finished_delete_leaves_a_vm_made_again_alone() {
    let (engine, rx, mock, conn) = demo();
    let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    let mut again = summary_of(&engine.snapshot(), &pve);
    let gate = mock.hold(Call::DeleteVmDone, Some(&pve));
    load_permissions(&engine, &pve);
    let seen = engine.snapshot().seen(&pve);
    // The delete's task holds the engine until it ends.
    let idle = Arc::strong_count(&engine.shared);
    engine.delete_vm(pve.clone(), seen, |_| {});
    gate.wait_entered();
    wait_for(&rx, |s| row(s, &pve).is_none());
    again.name = "new VM, same id".into();
    mock.put_vm(again);
    wait_for(&rx, |s| row(s, &pve).is_some());
    gate.open();
    wait_for(&rx, |s| {
        s.tasks
            .iter()
            .any(|t| t.target.as_ref() == Some(&pve) && t.state == TaskState::Succeeded)
    });
    until("the delete ends", || {
        Arc::strong_count(&engine.shared) <= idle
    });
    let s = engine.snapshot();
    assert_eq!(row(&s, &pve).unwrap().vm.name, "new VM, same id");
}

/// A confirmation for a machine whose identity can't be read now is refused, not risked.
#[test]
fn a_confirmed_change_needs_an_identity_it_can_read() {
    let (engine, rx, mock, conn) = demo();
    let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    load_permissions(&engine, &pve);
    let seen = engine.snapshot().seen(&pve);
    mock.hide_identity(&pve);
    engine.delete_vm(pve.clone(), seen, |_| {});
    let s = wait_for(&rx, |s| !s.notices.is_empty());
    let why = "Couldn't confirm this is still the same VM. Try again.";
    assert!(s.notices[0].text.ends_with(why), "{:?}", s.notices);
    assert!(row(&s, &pve).is_some());
}

/// As live Proxmox shows it, the delete and a VM made again under its id fall within
/// one poll, so the record stays the same and the delete still holds it when its task ends.
/// The new VM stays listed.
#[test]
fn a_vm_made_again_within_one_poll_survives_the_delete() {
    let (engine, rx, mock, conn) = demo();
    let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    mock.quiet_removals();
    let mut again = summary_of(&engine.snapshot(), &pve);
    let record = engine.snapshot().record(&pve);
    let gate = mock.hold(Call::DeleteVmDone, Some(&pve));
    load_permissions(&engine, &pve);
    let seen = engine.snapshot().seen(&pve);
    let idle = Arc::strong_count(&engine.shared);
    engine.delete_vm(pve.clone(), seen, |_| {});
    gate.wait_entered();
    again.name = "new VM, same id".into();
    mock.put_vm(again);
    wait_for(&rx, |s| {
        row(s, &pve).is_some_and(|r| r.vm.name == "new VM, same id")
    });
    assert_eq!(
        engine.snapshot().record(&pve),
        record,
        "one record throughout"
    );
    gate.open();
    until("the delete ends", || {
        Arc::strong_count(&engine.shared) <= idle
    });
    wait_for(&rx, |s| {
        !s.busy(&pve, Op::Delete) && row(s, &pve).is_some_and(|r| r.vm.name == "new VM, same id")
    });
}

/// 1.4: a snapshot taken, reverted or deleted for a VM made again under its id is refused,
/// and the caller hears why.
#[test]
fn a_confirmed_snapshot_change_skips_a_vm_made_again() {
    let (engine, rx, mock, conn) = demo();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    load_permissions(&engine, &vm);
    engine.dispatch(Command::Load(vm.clone(), Facet::Snapshots));
    let s = wait_for(&rx, |s| s.snapshots(&vm).is_some_and(|v| v.ok().is_some()));
    let snap = s.snapshots(&vm).unwrap().ok().unwrap()[0].r#ref.clone();
    let seen = s.seen(&vm);
    let again = mock.take_vm(&vm).unwrap();
    mock.set_vm(again);
    let spec = baud_core::SnapshotSpec {
        name: "before".into(),
        description: None,
        memory: false,
        quiesce: false,
    };
    let ops = [
        SnapshotOp::Create(spec),
        SnapshotOp::Revert(snap.clone()),
        SnapshotOp::Delete(snap),
    ];
    for op in ops {
        let (tx, done) = mpsc::channel();
        engine.change_snapshot(vm.clone(), seen, op.clone(), move |r| _ = tx.send(r));
        let heard = done.recv_timeout(WAIT).unwrap();
        assert_eq!(heard, Err(REPLACED.to_owned()), "{op:?}");
    }
}

/// A question about a machine, such as its console's ticket, isn't put to the platform once
/// the machine was made again under its id; for the machine it was meant for, it is.
#[test]
fn a_question_for_a_machine_made_again_isnt_asked() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (engine, _rx, mock, conn) = demo();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    load_permissions(&engine, &vm);
    let seen = engine.snapshot().seen(&vm);
    let again = mock.take_vm(&vm).unwrap();
    mock.set_vm(again);
    let ask = |seen| {
        let asked = Arc::new(AtomicBool::new(false));
        let (flag, (tx, done)) = (asked.clone(), mpsc::channel());
        let call = move |_| async move {
            flag.store(true, Ordering::SeqCst);
            Ok(())
        };
        engine.ask_about(vm.clone(), seen, call, move |r| _ = tx.send(r));
        let answer = done.recv_timeout(WAIT).unwrap();
        (answer, asked.load(Ordering::SeqCst))
    };
    assert_eq!(ask(seen), (Err(REPLACED.to_owned()), false));
    assert!(engine.snapshot().actions(&vm).is_none());
    load_permissions(&engine, &vm);
    let now = engine.snapshot().seen(&vm);
    assert!(now.identity.is_some());
    assert_ne!(now.identity, seen.identity);
    assert_eq!(ask(now), (Ok(()), true));
}

/// A change goes out only while the record it reserved is still there, and says why
/// not. A VM that left the list (or left and was found again) while a delete or power-on
/// confirmed the machine is left alone.
#[test]
fn a_change_for_a_vm_that_left_the_list_isnt_sent() {
    for (what, again) in [("Delete", false), ("Power on", false), ("Power on", true)] {
        let (engine, rx, mock, conn) = demo();
        let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
        load_permissions(&engine, &pve);
        let seen = engine.snapshot().seen(&pve);
        let gate = mock.hold(Call::AllowedActions, Some(&pve));
        match what {
            "Delete" => engine.delete_vm(pve.clone(), seen, |_| {}),
            _ => engine.dispatch(Command::Power(pve.clone(), PowerOp::On, seen)),
        }
        gate.wait_entered();
        // The feed says it's gone; the platform still has the same machine.
        mock.emit(Change::Removed(pve.clone()));
        wait_for(&rx, |s| row(s, &pve).is_none());
        let why = if again {
            let summary = futures::executor::block_on(mock.get_vm(&pve))
                .unwrap()
                .summary;
            mock.emit(Change::Upsert {
                obj: pve.clone(),
                hint: ChangeHint::Summary(Box::new(summary)),
            });
            wait_for(&rx, |s| row(s, &pve).is_some());
            REPLACED.to_owned()
        } else {
            Error::Canceled.user_message()
        };
        gate.open();
        let s = wait_for(&rx, |s| !s.notices.is_empty());
        assert_eq!(s.notices[0].text, format!("{what} pve-test failed\n{why}"));
        let vm = futures::executor::block_on(mock.get_vm(&pve)).expect("not deleted");
        assert_eq!(vm.summary.power, PowerState::Off, "{what}");
    }
}

/// A rename and a new order show at once, and a sign-in that was under way when the
/// connection was renamed keeps the new name.
#[test]
fn connections_take_a_new_name_and_order() {
    let (engine, rx, _, a) = demo();
    let b = ConnectionId::new();
    engine.add_provider(MockProvider::demo(b));
    ready(&rx, b);
    let names = |s: &AppState| -> Vec<(ConnectionId, String)> {
        s.connections
            .iter()
            .map(|c| (c.id, c.name.clone()))
            .collect()
    };
    let before = names(&engine.snapshot());
    engine.dispatch(Command::RenameConnection(a, "Lab".into()));
    engine.dispatch(Command::ArrangeConnections(vec![b]));
    let s = wait_for(&rx, |s| s.connections.first().is_some_and(|c| c.id == b));
    assert_eq!(names(&s), vec![before[1].clone(), (a, "Lab".into())]);

    // Signing in again, as Retry does, with the name the sign-in began with.
    let provider = MockProvider::demo(a);
    let core = &mut *engine.shared.core();
    core.register(provider, Some(before[0].1.clone()), None);
    assert_eq!(core.app.connection(a).unwrap().name, "Lab");
}

/// Where the platform gives ids out again, a change that can't be undone goes only to the exact
/// VM it was confirmed for: not to one made again under the id, nor to one it couldn't tell,
/// then or now.
#[test]
fn a_delete_only_goes_to_the_vm_it_was_confirmed_for() {
    for (known_then, known_now, again) in [
        (true, true, true),
        (false, true, false),
        (true, false, false),
        (false, false, false),
        (true, true, false),
    ] {
        let (engine, _rx, mock, conn) = demo();
        mock.reuse_ids();
        let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
        if !known_then {
            mock.hide_identity(&pve);
        }
        load_permissions(&engine, &pve);
        let seen = engine.snapshot().seen(&pve);
        match (known_now, again) {
            (false, _) => mock.hide_identity(&pve),
            (true, true) => {
                let vm = mock.take_vm(&pve).unwrap();
                mock.set_vm(vm);
            }
            (true, false) if !known_then => mock.show_identity(&pve),
            _ => {}
        }
        let (tx, done) = mpsc::channel();
        engine.delete_vm(pve.clone(), seen, move |r| _ = tx.send(r));
        let heard = done.recv_timeout(WAIT).unwrap();
        let same = known_then && known_now && !again;
        assert_eq!(
            heard.is_ok(),
            same,
            "{known_then} {known_now} {again}: {heard:?}"
        );
        assert_eq!(mock.calls(Call::DeleteVm) > 0, same);
    }
}

/// The list and a machine's permissions are read apart: a delete confirmed under the name of
/// a machine another has replaced, unseen by the list, deletes nothing.
#[test]
fn a_delete_is_refused_when_the_list_names_another_machine() {
    let (engine, _rx, mock, conn) = demo();
    mock.reuse_ids();
    let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    let mut vm = mock.take_vm(&pve).unwrap();
    vm.name = "other people's database".into();
    mock.set_vm(vm);
    load_permissions(&engine, &pve);
    let app = engine.snapshot();
    assert_eq!(app.row(&pve).unwrap().vm.name, "pve-test");
    let (tx, done) = mpsc::channel();
    engine.delete_vm(pve.clone(), app.seen(&pve), move |r| _ = tx.send(r));
    assert_eq!(
        done.recv_timeout(WAIT).unwrap(),
        Err(baud_core::VM_CHANGED.into())
    );
    assert_eq!(mock.calls(Call::DeleteVm), 0);
}

/// A machine replaced after the engine's own check, before the platform is asked to delete it,
/// stays: the provider checks what was confirmed again.
#[test]
fn a_delete_is_refused_when_the_vm_is_replaced_during_the_check() {
    let (engine, _rx, mock, conn) = demo();
    mock.reuse_ids();
    let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    load_permissions(&engine, &pve);
    let seen = engine.snapshot().seen(&pve);
    let gate = mock.hold(Call::AllowedActions, Some(&pve));
    let (tx, done) = mpsc::channel();
    engine.delete_vm(pve.clone(), seen, move |r| _ = tx.send(r));
    gate.wait_entered();
    let vm = mock.take_vm(&pve).unwrap();
    mock.set_vm(vm);
    gate.open();
    assert_eq!(
        done.recv_timeout(WAIT).unwrap(),
        Err(baud_core::VM_CHANGED.into())
    );
    futures::executor::block_on(mock.get_vm(&pve)).expect("not deleted");
}

/// A delete confirmed for one machine doesn't take its vApp once that machine is the last in
/// it; confirmed again as the last one, it does.
#[test]
fn a_delete_never_grows_to_the_vapp() {
    let (engine, _rx, mock, _) = demo();
    let app = engine.snapshot();
    let rows = || app.vms().iter().filter(|r| r.vm.group.is_some());
    let of = |g: &ObjectRef| -> Vec<ObjectRef> {
        let its = rows().filter(|r| r.vm.group.as_ref().unwrap().r#ref == *g);
        its.map(|r| r.vm.r#ref.clone()).collect()
    };
    let vm = rows()
        .find(|r| {
            let group = &r.vm.group.as_ref().unwrap().r#ref;
            of(group).len() > 1 && r.vm.owned_by_me != Some(false)
        })
        .expect("a vApp with two machines")
        .vm
        .clone();
    let mut off = vm.clone();
    off.power = PowerState::Off;
    mock.set_vm(off);
    load_permissions(&engine, &vm.r#ref);
    let seen = engine.snapshot().seen(&vm.r#ref);
    assert_eq!(seen.group, None);
    for other in of(&vm.group.as_ref().unwrap().r#ref) {
        if other != vm.r#ref {
            mock.take_vm(&other).unwrap();
        }
    }
    let (tx, done) = mpsc::channel();
    engine.delete_vm(vm.r#ref.clone(), seen, move |r| _ = tx.send(r));
    assert_eq!(
        done.recv_timeout(WAIT).unwrap(),
        Err(baud_core::VAPP_GOES_TOO.into())
    );
    futures::executor::block_on(mock.get_vm(&vm.r#ref)).expect("not deleted");
}

/// Deleting a vApp from its confirmation deletes the machines it named, or nothing.
#[test]
fn a_vapp_delete_is_refused_once_it_has_other_machines() {
    let (engine, rx, mock, _) = demo();
    let first = (engine.snapshot().vms().iter())
        .find(|r| r.vm.group.is_some())
        .unwrap()
        .vm
        .clone();
    let group = first.group.clone().unwrap().r#ref;
    let delete = |seen| {
        let before = engine.snapshot().notices.len();
        let command = Command::ChangeGroup(group.clone(), GroupChange::Delete, seen);
        engine.dispatch(command);
        let s = wait_for(&rx, |s| s.notices.len() > before);
        s.notices.last().unwrap().text.clone()
    };
    let why = delete(Seen::default());
    assert!(why.contains("haven't been read"), "{why}");
    engine.dispatch(Command::LoadGroup(group.clone()));
    until("the vApp's details", || {
        engine.snapshot().seen(&group).record.is_some()
    });
    let seen = engine.snapshot().seen(&group);
    let mut added = first.clone();
    added.r#ref = ObjectRef::new(first.r#ref.conn, ObjectKind::Vm, "vm-added-since");
    let new = added.r#ref.clone();
    // Added once the engine has checked, before the platform is asked.
    let gate = mock.hold(Call::GroupGet, Some(&group));
    let (tx, done) = mpsc::channel();
    let sent = move |r| _ = tx.send(r);
    engine.change_group(group.clone(), seen, GroupChange::Delete, sent);
    gate.wait_entered();
    mock.set_vm(added);
    gate.open();
    assert_eq!(
        done.recv_timeout(WAIT).unwrap(),
        Err(baud_core::GROUP_CHANGED.into())
    );
    futures::executor::block_on(mock.get_vm(&new)).expect("not deleted");
    let why = delete(seen);
    assert!(why.contains("VMs changed"), "{why}");
}
