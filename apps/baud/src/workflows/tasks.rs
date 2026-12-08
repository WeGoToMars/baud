use std::time::{Duration, Instant, SystemTime};

use baud_core::mock::{Call, DEMO_USER, MockProvider, demo_vms};
use baud_core::{ConnectionId, ObjectKind, ObjectRef, RemoteError, TaskInfo, TaskRef, TaskState};
use baud_engine::Engine;

use super::shows;
use crate::testing::{Rt, node, rt, shown_text};

#[test]
fn follows_a_server_task_to_its_vm_and_pages_through_history() {
    let engine = Engine::new();
    let (source, other) = (ConnectionId::new(), ConnectionId::new());
    let now = SystemTime::now();
    let lab = MockProvider::new(source, "Build lab", demo_vms(source, now));
    let sibling = MockProvider::new(other, "Other lab", demo_vms(other, now));
    engine.add_provider(lab.clone());
    engine.add_provider(sibling.clone());

    let vm = ObjectRef::new(source, ObjectKind::Vm, "vm-pve-test");
    for n in 0..25 {
        let mut reboot = task(&vm, &format!("past-{n}"), "Reboot", TaskState::Succeeded);
        let at = now - Duration::from_secs((100 - n) * 60);
        reboot.started_at = Some(at);
        reboot.finished_at = Some(at + Duration::from_secs(2));
        lab.add_past_task(reboot);
    }
    let failure = "Unable to create a snapshot.\nThe datastore is full.";
    let mut failed = task(&vm, "remote", "Create snapshot", TaskState::Failed);
    failed.error = Some(RemoteError {
        message: failure.into(),
        code: None,
    });
    lab.add_past_task(failed.clone());
    let vapp = ObjectRef::new(source, ObjectKind::VmGroup, "vapp-desktop-lab");
    let deploy = task(&vapp, "deploy", "Power on", TaskState::Succeeded);
    lab.add_past_task(deploy.clone());
    let other_vm = ObjectRef::new(other, ObjectKind::Vm, "vm-pve-test");
    sibling.add_past_task(task(&other_vm, "remote", "Clone", TaskState::Running));

    let mut ui = rt(Some(engine), (1240.0, 2200.0));
    let other_conn = format!("conn/{}", other.0);
    // Activity starts collapsed on every launch, yet reads the servers' tasks: its heading
    // shows without rows, and expanding it shows them at once.
    ui.wait_for("both connections' tasks and the other connection", |rt| {
        let read =
            |c: &ConnectionId| (rt.state.app.activity.get(c)).is_some_and(|a| a.read_at.is_some());
        rt.find(&other_conn).is_some() && [source, other].iter().all(read)
    });
    let rows = |ui: &Rt| ["Running · Other lab", "Failed · Build lab"].map(|r| shows(ui, r));
    assert_eq!(rows(&ui), [false; 2], "no rows while collapsed");
    ui.click("activity/trigger");
    assert_eq!(rows(&ui), [true; 2], "both connections' rows");
    ui.click(&other_conn);
    assert_eq!(
        shown_text(&ui, "machines-title").as_deref(),
        Some("Other lab")
    );
    assert!(!shows(&ui, failure));

    let failed_row = crate::activity::key(&failed.r#ref);
    ui.click(&failed_row);
    assert!(shows(&ui, failure));
    for label in ["Started", "Ended", DEMO_USER] {
        assert!(shows(&ui, label), "{label} on the task");
    }
    ui.click("activity/trigger");
    assert!(!shows(&ui, failure));
    ui.click("activity/trigger");
    assert!(shows(&ui, failure));
    ui.click("task-show-vm");
    ui.wait_for("the failing task's VM in its connection", |rt| {
        shown_text(rt, "machines-title").as_deref() == Some("Build lab")
            && shown_text(rt, "details-name").as_deref() == Some("pve-test")
    });

    ui.click(&failed_row);
    assert!(!shows(&ui, failure));
    assert_eq!(lab.calls(Call::TaskHistory), 0);
    ui.click("section/Details/trigger");
    ui.click("section/History/trigger");
    ui.wait_for("the first page of VM history", |rt| {
        rt.find("history/remote").is_some() && rt.find("history-more").is_some()
    });
    assert!(shows(&ui, failure));
    assert!(ui.find("history/past-6").is_some());
    assert!(ui.find("history/past-5").is_none());
    ui.click("history-more");
    ui.wait_for("the older history", |rt| {
        rt.find("history/past-0").is_some() && rt.find("history-more").is_none()
    });

    ui.click(&crate::activity::key(&deploy.r#ref));
    assert!(shows(&ui, "Show vApp"));
    ui.click("task-show-vm");
    ui.wait_for("the vApp inspector", |rt| {
        shown_text(rt, "group-name").as_deref() == Some("desktop-lab")
    });
}

#[test]
fn cancelling_a_task_only_stops_the_confirmed_connections_task() {
    let engine = Engine::new();
    let (a, b) = (ConnectionId::new(), ConnectionId::new());
    let primary = MockProvider::new(a, "Build lab", demo_vms(a, SystemTime::now()));
    let sibling = MockProvider::new(b, "Other lab", demo_vms(b, SystemTime::now()));
    for (conn, provider) in [(a, &primary), (b, &sibling)] {
        let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
        provider.add_past_task(task(&vm, "clone", "Clone", TaskState::Running));
        engine.add_provider(provider.clone());
    }
    let mut ui = rt(Some(engine), (1240.0, 1000.0));
    let row = crate::activity::key(&TaskRef {
        conn: a,
        id: "clone".into(),
    });
    ui.wait_for("Activity", |rt| rt.find("activity/trigger").is_some());
    ui.click("activity/trigger");
    ui.wait_for("both running tasks", |rt| {
        shows(rt, "Running · Build lab") && shows(rt, "Running · Other lab")
    });
    ui.click(&row);
    ui.click("task-cancel");
    assert!(shows(&ui, "Cancel Clone on pve-test?"));
    assert_eq!(node(&ui, "confirm-cancel")["name"], "Keep running");
    ui.click("confirm-cancel");
    assert_eq!(primary.calls(Call::CancelTask), 0);
    assert!(shows(&ui, "Running · Build lab"));

    ui.click("task-cancel");
    ui.click("confirm-ok");
    ui.wait_for("only the confirmed task to be cancelled", |rt| {
        shows(rt, "Cancelled · Build lab") && shows(rt, "Running · Other lab")
    });
    assert!(ui.find("task-cancel").is_none());
    assert_eq!(primary.calls(Call::CancelTask), 1);
    assert_eq!(sibling.calls(Call::CancelTask), 0);
}

/// Activity reads at sign-in, as it's expanded and as a window shows again, which also retries
/// a read that failed. While it lists a task baud doesn't follow that hasn't ended (one started
/// elsewhere, or only cancelled from baud), it reads every `FEED_POLL` until none is left; then
/// not again.
#[test]
fn activity_reads_again_while_a_task_baud_doesnt_follow_runs() {
    let engine = Engine::new();
    let conn = ConnectionId::new();
    let lab = MockProvider::new(conn, "Build lab", demo_vms(conn, SystemTime::now()));
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    lab.add_past_task(task(&vm, "clone", "Clone", TaskState::Running));
    engine.add_provider(lab.clone());
    let mut ui = rt(Some(engine), (1240.0, 1000.0));
    ui.wait_for("Activity", |rt| rt.find("activity/trigger").is_some());

    let at = crate::activity::due(&ui.state.app, conn, Instant::now());
    let at = at.expect("a reread while Clone runs");
    // Had baud started it, its row would move with what baud hears.
    let mut followed = (*ui.state.app).clone();
    followed
        .tasks
        .push(task(&vm, "clone", "Clone", TaskState::Running));
    assert_eq!(crate::activity::due(&followed, conn, Instant::now()), None);
    lab.add_past_task(task(&vm, "clone", "Clone", TaskState::Succeeded));
    crate::activity::sync(&ui.state, at);
    let ended = |s: &crate::State| {
        s.app.activity[&conn]
            .tasks
            .iter()
            .all(|t| t.state.is_terminal())
    };
    ui.pump_until("Clone's end", ended);
    let later = at + Duration::from_secs(3600);
    assert_eq!(
        crate::activity::sync(&ui.state, later),
        None,
        "nothing runs"
    );
    let reads = lab.calls(Call::RecentTasks);

    let remote = task(&vm, "remote", "Reboot", TaskState::Succeeded);
    lab.add_past_task(remote.clone());
    ui.click("activity/trigger");
    let row = crate::activity::key(&remote.r#ref);
    ui.wait_for("the task started elsewhere", |rt| rt.find(&row).is_some());

    lab.panic_on(Call::RecentTasks, None);
    ui.click("activity/trigger");
    ui.click("activity/trigger");
    let failed = |s: &crate::State| s.app.activity[&conn].error.is_some();
    ui.pump_until("the failed read", failed);
    let due = crate::activity::due(&ui.state.app, conn, later);
    assert_eq!(due, None, "not tried again by itself");
    assert_eq!(lab.calls(Call::RecentTasks), reads + 2);
    hide_and_show(&mut ui);
    ui.pump_until("the read tried again", |s| !failed(s));
}

/// Hides the window and shows it again, as minimising it and back does.
fn hide_and_show(ui: &mut Rt) {
    ui.set_live_visible(false);
    ui.pump_until("baud hidden", |s| !crate::attention::awake(s));
    ui.set_live_visible(true);
    ui.pump_until("baud shown", crate::attention::awake);
}

fn task(target: &ObjectRef, id: &str, operation: &str, state: TaskState) -> TaskInfo {
    let started = SystemTime::now() - Duration::from_secs(60);
    TaskInfo {
        r#ref: TaskRef {
            conn: target.conn,
            id: id.into(),
        },
        operation: operation.into(),
        target: Some(target.clone()),
        target_name: Some(
            match target.kind {
                ObjectKind::VmGroup => "desktop-lab",
                _ => "pve-test",
            }
            .into(),
        ),
        state,
        progress: None,
        started_at: Some(started),
        finished_at: state
            .is_terminal()
            .then(|| started + Duration::from_secs(2)),
        cancellable: !state.is_terminal(),
        error: None,
        noise: false,
        user: Some(DEMO_USER.into()),
    }
}
