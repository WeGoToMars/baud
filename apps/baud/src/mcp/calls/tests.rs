//! The call log on its own: its line in baud's log folder, and what an owner's Stop reports.

use std::sync::Arc;
use std::time::SystemTime;

use baud_core::{ConnectionId, ObjectKind, ObjectRef};
use baud_engine::{AppState, Inventory, VmRow};
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{Calls, Status};
use crate::mcp::policy::{self, Key, Machine};

/// Machine `id` with `identity`, on a platform that hands ids out again.
fn machine(id: &str, identity: u64) -> Machine {
    Machine {
        r#ref: ObjectRef::new(ConnectionId::stable("lab"), ObjectKind::Vm, id),
        name: id.into(),
        identity: Some(identity),
        reuses_ids: true,
    }
}

/// A console call on `machine`, as the policy decides it.
fn on(machine: Option<Machine>) -> policy::Call {
    policy::Call {
        key: Key::Console,
        conn: machine
            .as_ref()
            .map_or(ConnectionId::new(), |m| m.r#ref.conn),
        machine,
        local: false,
        others_affected: false,
        members: Vec::new(),
        approved: Vec::new(),
    }
}

/// Each call's log line names its tool, its machine, how it was permitted and how it ended,
/// never its arguments.
#[test]
fn a_calls_log_line_has_no_arguments() {
    let calls = Arc::new(Calls::new(|| {}));
    let typed = json!([{"action": "type", "text": "hunter2"}]);
    let args = json!({"vm": "agentbox", "screen": "1024x768", "actions": typed});
    let call = calls.start(
        "console_act",
        args.as_object(),
        "Test agent",
        &Default::default(),
    );
    call.acts_on(
        "See and use the console · agentbox".into(),
        "3f2a9c1d/vm-1".into(),
        &on(None),
    );
    call.permitted("Rule: agentbox".into(), Status::Running, None);
    call.ending().end("sent", false);
    let line = calls.list()[0].log_line();
    for part in ["console_act", "3f2a9c1d/vm-1", "Rule: agentbox", "done"] {
        assert!(line.contains(part), "{part} in {line}");
    }
    assert!(
        !line.contains("hunter2") && !line.contains("agentbox\""),
        "{line}"
    );
}

/// A Stop that came after the call did its work leaves the agent its result: it isn't told it
/// was stopped.
#[test]
fn a_stop_after_the_work_is_done_reports_the_work() {
    let log = Arc::new(Calls::new(|| {}));
    let stops = log.clone();
    let run = |call: super::Handle| async move {
        stops.stop(call.id);
        let done = CallToolResult::success(vec![ContentBlock::text("done")]);
        Ok(CallToolResponse::Complete(done))
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let ct = CancellationToken::new();
    let got = rt.block_on(crate::mcp::tracked(
        &log,
        ("vm_power", None),
        "agent",
        &ct,
        run,
    ));
    let Ok(CallToolResponse::Complete(r)) = got else {
        panic!("a result: {got:?}")
    };
    assert_eq!(r.is_error, Some(false), "{r:?}");
    assert_eq!(log.list()[0].status, Status::Done);
}

/// The 50 newest calls that hold a screenshot keep theirs, an act's one before counting: the
/// oldest drop theirs, and a call that holds none doesn't count.
#[test]
fn screenshots_stay_with_the_50_newest_calls_that_returned_one() {
    let calls = Arc::new(Calls::new(|| {}));
    let ct = CancellationToken::new();
    let mut ids = Vec::new();
    for n in 0..52u8 {
        let call = calls.start("console_act", None, "agent", &ct);
        call.acts_on(String::new(), String::new(), &on(Some(machine("vm-1", 1))));
        match n {
            // It returned none, and holds the one before it.
            1 => call.before(),
            _ => call.returned(Arc::from([n])),
        }
        call.ending().end("{}", false);
        ids.push(call.id);
        if n == 25 {
            let read = calls.start("vm_list", None, "agent", &ct);
            read.ending().end("{}", false);
        }
    }
    let shots = |i: usize| calls.shots(ids[i]);
    assert_eq!(shots(0), [None, None], "the oldest dropped its");
    assert_eq!(shots(1), [None, None], "an act's one before counts");
    assert_eq!(shots(2)[1].as_deref(), Some(&[2][..]));
    assert_eq!(shots(51)[1].as_deref(), Some(&[51][..]));
}

/// console_act's screenshot before is the newest one Calls holds of the machine it acts on:
/// never another machine's, nor one of the machine its id named before.
#[test]
fn the_screenshot_before_is_of_the_same_machine() {
    let calls = Arc::new(Calls::new(|| {}));
    let act = |m: &Machine, png: Option<u8>| {
        let call = calls.start("console_act", None, "agent", &Default::default());
        call.acts_on(String::new(), String::new(), &on(Some(m.clone())));
        call.before();
        if let Some(n) = png {
            call.returned(Arc::from([n]));
        }
        call.ending().end("{}", false);
        calls.shots(call.id)[0].clone()
    };
    let (a, b) = (machine("vm-a", 1), machine("vm-b", 1));
    for (vm, png) in [(&a, 1), (&a, 2), (&b, 3)] {
        act(vm, Some(png));
    }
    let before = act(&a, None);
    assert_eq!(before.as_deref(), Some(&[2][..]), "a's newest, not b's");
    let again = act(&machine("vm-a", 2), None);
    assert_eq!(again, None, "a machine made again under a's id");
}

/// Text an agent chose reaches Calls and its log line on one line, cut at 80: its client's
/// name, a tool name it made up, and a machine's name, which it may have set.
#[test]
fn an_agents_own_text_stays_on_one_line() {
    let made_up = "vm_list\nagent call vm_delete on -: YOLO; done ".repeat(3);
    let calls = Arc::new(Calls::new(|| {}));
    calls
        .start(&made_up, None, "Test\nagent", &Default::default())
        .ending()
        .end("{}", true);
    let call = &calls.list()[0];
    let conn = ConnectionId::new();
    let mut vm = baud_core::mock::demo_vms(conn, SystemTime::now())[0].clone();
    vm.name = "agent\nbox".into();
    let r#ref = vm.r#ref.clone();
    let mut app = AppState::default();
    app.inventory = Arc::new(Inventory::new(vec![VmRow { vm }]));
    let name = Machine::of(&app, &r#ref).name;
    for text in [&call.tool, &call.client, &call.log_line(), &name] {
        assert!(!text.contains('\n'), "{text:?}");
    }
    assert!(call.tool.chars().count() <= 80, "{:?}", call.tool);
}
