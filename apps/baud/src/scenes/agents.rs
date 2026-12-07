//! The agent scenes: an ask, the Agents window's tabs (`--window agents`), a machine's Agents
//! section and a connection row's Agent access menu.

use std::time::{Duration, Instant};

use baud_core::{ObjectKind, ObjectRef, PowerOp};
use rune::{PointerPress, TextEdit};

use super::{fill, select};
use crate::State;
use crate::agents::{Shown, Tab};
use crate::mcp::policy::{CONSOLE_GRANT, Call, Key, Machine, Mode, Scope, Target, Value};

/// `agent-ask`: an agent asks to hard power off agentbox, in a dialog over the main window.
pub fn fill_agent_ask(s: &mut State) {
    fill(s);
    ask(s, "Claude Code", PowerOp::Off, "agentbox");
}

/// `agents-calls`: the Agents window (`--window agents`) with a console ask pinned over the
/// calls, a console call's details open.
pub fn fill_agents_calls(s: &mut State) {
    fill(s);
    agent_calls(s);
    s.mcp.window.selected = s.mcp.calls.list().last().map(|c| c.id);
    open_agents(s, Tab::Calls);
}

/// `agents-calls-allow`: Calls with a call Demo lab's Read only blocked, its Allow from now on
/// ▾ open.
pub fn fill_agents_calls_allow(s: &mut State) {
    fill(s);
    agent_calls(s);
    let conn = s.app.connections[0].id;
    s.mcp
        .settings
        .policy
        .connection_modes
        .insert(conn, Mode::ReadOnly);
    let blocked = s
        .mcp
        .calls
        .list()
        .into_iter()
        .find(|c| c.tool == "vm_delete");
    s.mcp.window.selected = blocked.map(|c| c.id);
    s.mcp.window.call_menu = Some(Value::Allow);
    open_agents(s, Tab::Calls);
}

/// `agents-calls-none`: Calls before the first call, the agent server off.
pub fn fill_agents_calls_none(s: &mut State) {
    fill(s);
    open_agents(s, Tab::Calls);
}

/// `agents-setup`: the Agents window's Setup tab (`--window agents`).
pub fn fill_agents_setup(s: &mut State) {
    fill(s);
    agent_calls(s);
    open_agents(s, Tab::Setup);
}

/// `agents-permissions`: Permissions on Demo lab, at Full access with other people's machines
/// included, hard power off blocked there, and delete asking everywhere.
pub fn fill_agents_permissions(s: &mut State) {
    fill(s);
    let conn = s.app.connections[0].id;
    let p = &mut s.mcp.settings.policy;
    p.connection_modes.insert(conn, Mode::Full);
    p.put(
        Key::Others,
        Scope::Connection(conn),
        Some(Value::Allow),
        None,
    );
    p.put(
        Key::Power(PowerOp::Off),
        Scope::Connection(conn),
        Some(Value::Deny),
        None,
    );
    p.put(Key::Delete, Scope::All, Some(Value::Ask), None);
    s.mcp.window.shown = Shown::Connection(conn);
    open_agents(s, Tab::Permissions);
}

/// `agents-permissions-vm`: Permissions on agentbox, with 23 minutes of console access left and
/// a rule that couldn't be saved, showing only what's set there.
pub fn fill_agents_permissions_vm(s: &mut State) {
    fill(s);
    let vm = select(s, "agentbox");
    let machine = Machine::of(&s.app, &vm);
    let until = Instant::now() + CONSOLE_GRANT - Duration::from_secs(7 * 60);
    let p = &mut s.mcp.settings.policy;
    _ = p.grant_console(&machine, until);
    s.mcp.settings.saved = p.clone();
    let scope = machine.scope().expect("agentbox's scope");
    p.put(Key::SnapshotRevert, scope, Some(Value::Allow), None);
    s.mcp.unsaved = true;
    s.mcp.window.set_here = true;
    s.mcp.window.shown = Shown::Machine(vm);
    open_agents(s, Tab::Permissions);
}

/// `agents-permissions-yolo`: Permissions everywhere, YOLO on.
pub fn fill_agents_permissions_yolo(s: &mut State) {
    fill(s);
    s.mcp.settings.policy.mode = Mode::ApproveMost;
    s.mcp.settings.policy.yolo = true;
    open_agents(s, Tab::Permissions);
}

/// `agents-inspector`: agentbox's Agents section, Always on its console, with its last calls.
pub fn fill_agents_inspector(s: &mut State) {
    fill(s);
    agent_calls(s);
    let vm = select(s, "agentbox");
    s.mcp.settings.enabled = true;
    let scope = Machine::of(&s.app, &vm).scope().expect("agentbox's scope");
    let p = &mut s.mcp.settings.policy;
    p.put(Key::Console, scope, Some(Value::Allow), None);
    use crate::view::Section;
    for closed in [Section::Details, Section::Snapshots, Section::Network] {
        s.ui.sections.insert(closed, false);
    }
}

/// `connection-menu`: Demo lab's row menu, its Agent access open, while YOLO is on.
pub fn fill_connection_menu(s: &mut State) {
    fill(s);
    let conn = s.app.connections[0].id;
    s.mcp
        .settings
        .policy
        .connection_modes
        .insert(conn, Mode::Full);
    s.mcp.settings.policy.yolo = true;
    let at = PointerPress { x: 120.0, y: 184.0 };
    s.mcp.window.connection_menu = Some((conn, at, true));
}

fn open_agents(s: &mut State, tab: Tab) {
    s.mcp.window.tab = tab;
    s.mcp.window.focused = true;
    s.mcp.window.port = TextEdit::new(s.mcp.settings.port.to_string());
    rune::scene_window(crate::agents::spec());
}

/// An ask from `client` for `op` (or the console, with `None`) on `name`, waiting on a call
/// that a runtime of the scene's own holds open.
fn ask(s: &mut State, client: &str, op: impl Into<Option<PowerOp>>, name: &str) {
    use crate::mcp::{asks, permit, policy};
    use std::sync::OnceLock;
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = RT.get_or_init(|| tokio::runtime::Runtime::new().expect("tokio runtime"));
    let vm = select(s, name);
    let key = op.into().map_or(policy::Key::Console, policy::Key::Power);
    let call = policy::Call::on(&s.app, key, policy::Target::Vm(&vm), Vec::new());
    let decision = policy::decide(&call, &mut s.mcp.settings.policy, Instant::now());
    let conn = s.app.connections[0].name.clone();
    let fingerprint = asks::Fingerprint::new("scene", name, call.machine.as_ref());
    let ask = asks::Ask {
        what: permit::key_label(key),
        why: permit::why(&decision, &conn),
        ..asks::Ask::new(
            fingerprint,
            decision.asking(),
            client,
            vm.conn,
            call.machine,
        )
    };
    let all = s.mcp.asks.clone();
    let before = all.list().len();
    rt.spawn(async move { all.wait(ask).await });
    while s.mcp.asks.list().len() == before {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// A few calls from two clients: a read, a change, a block, a console call still running, and
/// one waiting for the owner.
fn agent_calls(s: &mut State) {
    use crate::mcp::calls::Status;
    use serde_json::json;
    let ct = tokio_util::sync::CancellationToken::new();
    let ids = crate::mcp::bridge::short_ids(&s.app);
    let conn = s.app.connections[0].id;
    let vm = |vm: &str| ObjectRef::new(conn, ObjectKind::Vm, vm);
    let console = Key::Console;
    let calls = [
        (
            "Claude Code",
            "connection_list",
            json!({}),
            None,
            "Always runs",
            Status::Done,
            Some("{\"connections\":[{\"name\":\"Demo lab\",\"status\":\"ready\"}]}"),
        ),
        (
            "Claude Code",
            "vm_power",
            json!({"vm": "pfsense-edge", "op": "on"}),
            Some((
                "Power on · pfsense-edge",
                "vm-pfsense",
                Key::Power(PowerOp::On),
            )),
            "Approve most (everywhere)",
            Status::Done,
            Some("{\"power\":\"on\"}"),
        ),
        (
            "Codex",
            "vm_delete",
            json!({"vm": "ctf-scoreboard"}),
            Some(("Delete · ctf-scoreboard", "vm-scoreboard", Key::Delete)),
            "Read only (Demo lab)",
            Status::Blocked,
            Some(
                "Blocked by the owner's setting for \"Delete\" on ctf-scoreboard (Demo lab's mode is Read only). Ask them to allow it under Agents in baud.",
            ),
        ),
        (
            "Codex",
            "console_screenshot",
            json!({"vm": "pfsense-edge"}),
            Some((
                "See and use the console · pfsense-edge",
                "vm-pfsense",
                console,
            )),
            "Ask every time (everywhere)",
            Status::Waiting,
            None,
        ),
        (
            "Claude Code",
            "console_act",
            json!({"vm": "agentbox", "screen": "1280x800", "actions": [
                {"action": "type", "text": "sudo apt upgrade -y\n"}
            ]}),
            Some(("See and use the console · agentbox", "vm-agentbox", console)),
            "agentbox rule",
            Status::Running,
            None,
        ),
    ];
    for (client, tool, args, acts, how, status, result) in calls {
        let call = s.mcp.calls.start(tool, args.as_object(), client, &ct);
        if let Some((action, id, key)) = acts {
            let vm = vm(id);
            let mut on = Call::on(&s.app, key, Target::Vm(&vm), Vec::new());
            // The demo's inventory holds only the owner's machines: name the others here.
            if let Some(m) = on.machine.as_mut() {
                m.name = action.rsplit(" · ").next().unwrap_or(id).into();
            }
            call.acts_on(
                action.into(),
                crate::mcp::bridge::machine_id(&ids, &vm),
                &on,
            );
        }
        call.permitted(how.into(), status, None);
        if let Some(result) = result {
            call.ending().end(result, status == Status::Blocked);
        }
    }
    ask(s, "Codex", None, "pfsense-edge");
}
