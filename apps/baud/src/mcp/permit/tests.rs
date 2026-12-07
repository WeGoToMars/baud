//! What `permit` does before and while it asks, beyond what the owner sees (that's in
//! `workflows::agents`): an agent's call as a served tool makes one, on the demo app.

use std::time::{Duration, Instant};

use baud_core::{ObjectKind, ObjectRef, PowerOp};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use crate::mcp::asks::Answer;
use crate::mcp::calls::Status;
use crate::mcp::policy::{Key, Mode};
use crate::mcp::testing::{Act, Agent, Agents, failed, ran, text};
use crate::testing::{SIZE, WAIT, demo};

const POWER_ON: Key = Key::Power(PowerOp::On);

/// The demo app with its machines listed, and the server's parts, whose asks wait `wait` for
/// the owner.
fn lab(wait: Duration) -> (crate::testing::Rt, Agents) {
    let (mut rt, _) = demo(SIZE);
    rt.pump_until("the demo's machines", |s| !s.app.vms().is_empty());
    let agents = Agents::new(&mut rt, wait);
    (rt, agents)
}

fn vm(rt: &crate::testing::Rt, id: &str) -> ObjectRef {
    ObjectRef::new(rt.state.app.connections[0].id, ObjectKind::Vm, id)
}

/// A call that waits, for the owner or for a machine, gives back its place among the running
/// calls, and cancelling it ends the wait: eight waiting calls don't hold up a ninth.
#[test]
fn calls_that_wait_leave_room_for_others() {
    let (mut rt, agents) = lab(WAIT);
    let pfsense = vm(&rt, "vm-pfsense");
    // Its permissions read first: reading them waits too, which also leaves room.
    rt.state.mcp.settings.policy.mode = Mode::Full;
    let agent = agents.call("vm_power", json!({}), POWER_ON, &pfsense, Act::Nothing);
    ran(&agents.result(&mut rt, agent));
    for (mode, act, status) in [
        (Mode::Ask, Act::Nothing, Status::Waiting),
        (Mode::Full, Act::Hang, Status::Running),
    ] {
        rt.state.mcp.settings.policy.mode = mode;
        let waiting: Vec<Agent> = (0..8)
            .map(|n| agents.call("vm_power", json!({"n": n}), POWER_ON, &pfsense, act))
            .collect();
        let eight = |s: &crate::State| {
            let calls = s.mcp.calls.list();
            calls.iter().filter(|c| c.status == status).count() == 8
        };
        rt.pump_until("eight waiting", eight);
        rt.state.mcp.settings.policy.mode = Mode::Full;
        let agent = agents.call("vm_power", json!({}), POWER_ON, &pfsense, Act::Nothing);
        ran(&agents.result(&mut rt, agent));
        for agent in waiting {
            agent.ct.cancel();
            failed(&agents.result(&mut rt, agent));
        }
    }
}

/// A block uses up an approval the call hadn't taken yet: once the owner goes back to asking,
/// the call asks again instead of running on the answer from before the block.
#[test]
fn a_block_uses_up_an_approval_not_yet_taken() {
    let (mut rt, agents) = lab(Duration::from_millis(100));
    let pfsense = vm(&rt, "vm-pfsense");
    let call = || agents.call("vm_power", json!({}), POWER_ON, &pfsense, Act::Nothing);
    let asked = |r: &CallToolResult| {
        let answer: Value = serde_json::from_str(text(r)).expect("waiting_for_owner");
        assert_eq!(answer["state"], "waiting_for_owner", "{answer}");
        answer["ask"].as_str().unwrap().to_owned()
    };
    let id = asked(&agents.result(&mut rt, call()));
    let asks = rt.state.mcp.asks.clone();
    let policy = &mut rt.state.mcp.settings.policy;
    asks.answer(&id, Answer::Approve, policy, Instant::now())
        .unwrap();
    rt.state.mcp.settings.policy.mode = Mode::ReadOnly;
    failed(&agents.result(&mut rt, call()));
    rt.state.mcp.settings.policy.mode = Mode::Ask;
    asked(&agents.result(&mut rt, call()));
}
