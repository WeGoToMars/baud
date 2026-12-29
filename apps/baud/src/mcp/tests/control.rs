//! The tools that change a machine, over loopback with rmcp's client against the demo: what the
//! agent gets, what the owner is asked, and what reaches the platform.

use std::time::{Duration, Instant};

use baud_core::mock::Call;
use baud_core::{GuestAgentState, ObjectKind, ObjectRef, PowerOp, PowerState};
use baud_engine::{Command, Facet};
use serde_json::{Value, json};

use super::{answer, error};
use crate::mcp::asks::{Answer, AskState, Reach};
use crate::mcp::console::tests::{Lab, lab};
use crate::mcp::policy::{self, Key, Machine, Mode};

/// The owner answers the ask `waiting` names.
#[track_caller]
pub(super) fn decide(lab: &mut Lab, waiting: &Value, how: Answer) {
    assert_eq!(waiting["state"], "waiting_for_owner", "{waiting}");
    let asks = lab.rt().state.mcp.asks.clone();
    let policy = &mut lab.rt().state.mcp.settings.policy;
    let id = waiting["ask"].as_str().unwrap();
    asks.answer(id, how, policy, Instant::now()).unwrap();
}

/// Whether the window shows `part` somewhere.
pub(super) fn shows(ui: &rune::Runtime<crate::State>, part: &str) -> bool {
    (ui.elements().iter())
        .any(|e| !e.exiting && e.text.as_deref().is_some_and(|t| t.contains(part)))
}

/// Under "Approve most" a power-on runs and a hard power-off asks. Each answers once the list
/// shows the new state, with the machine as vm_list shows it. Firmware setup goes with a
/// power-on only, and what the platform says can't be done is refused in its words.
#[test]
fn vm_power_answers_with_the_new_state() {
    let mut lab = lab(Mode::ApproveMost, (1024, 768));
    let setup = json!({"vm": "pfsense-edge", "op": "on", "into_firmware_setup": true});
    let on = answer(&lab.call("vm_power", setup.clone()));
    assert_eq!(
        (&on["state"], &on["now"]["power"]),
        (&json!("done"), &json!("on")),
        "{on}"
    );
    assert_eq!(on["note"], "pfsense-edge is on.");
    let armed = |lab: &mut Lab| {
        let tasks = answer(&lab.call("activity_list", json!({})));
        tasks.to_string().matches("Edit boot options").count()
    };
    assert_eq!(armed(&mut lab), 1, "setup armed first");
    // Now that it's on, setup isn't armed for a power-on that can't happen.
    let why = error(&lab.call("vm_power", setup));
    assert_eq!(
        why,
        "Power on isn't possible on pfsense-edge: The VM is already running."
    );
    assert_eq!(armed(&mut lab), 1, "setup left alone");

    let off = json!({"vm": "agentbox", "op": "off"});
    let waiting = answer(&lab.call("vm_power", off.clone()));
    decide(&mut lab, &waiting, Answer::Approve);
    // baud lists it as off before it has read what may be done to it again: the answer waits
    // for that too, so nothing shows as changing. The engine's read before the change, which
    // checks it's still the same machine, goes through.
    let agentbox = lab.vm.clone();
    lab.mock.hold(Call::AllowedActions, Some(&agentbox)).open();
    let mut reread = Some(lab.mock.hold(Call::AllowedActions, Some(&agentbox)));
    let call = lab.start("vm_power", off);
    let done = answer(&lab.finish(call, |lab| {
        let row = lab.rt().state.app.row(&agentbox);
        if row.is_some_and(|r| r.vm.power == PowerState::Off)
            && let Some(gate) = reread.take()
        {
            gate.open();
        }
    }));
    assert_eq!(done["now"]["power"], "off", "{done}");
    assert_eq!(done["now"]["changing"], Value::Null, "{done}");

    let wrong = json!({"vm": "agentbox", "op": "off", "into_firmware_setup": true});
    let why = error(&lab.call("vm_power", wrong));
    assert!(
        why.starts_with("into_firmware_setup works only with op \"on\""),
        "{why}"
    );
    // Refused before the owner is asked, though a hard reset asks.
    let why = error(&lab.call("vm_power", json!({"vm": "pve-test", "op": "reset"})));
    assert_eq!(
        why,
        "Hard reset isn't possible on pve-test: The VM must be powered on."
    );
}

/// The owner's answer goes only to the machine they were asked about. Here it's made again
/// while they answer, and baud reads its permissions again but can't tell which machine it
/// is: only the machine as the call saw it before asking tells them apart.
#[test]
fn an_answer_goes_only_to_the_machine_asked_about() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let pfsense = ObjectRef::new(lab.vm.conn, ObjectKind::Vm, "vm-pfsense");
    let asks = lab.rt().state.mcp.asks.clone();
    let call = lab.start("vm_power", json!({"vm": "pfsense-edge", "op": "on"}));
    let mut made_again = false;
    let result = lab.finish(call, |lab| {
        let Some((ask, _)) = (asks.list().into_iter()).find(|(_, s)| *s == AskState::Pending)
        else {
            return;
        };
        if !made_again {
            let mut again = lab.mock.take_vm(&pfsense).unwrap();
            lab.mock.hide_identity(&pfsense);
            // A new guest agent state has baud read what may be done to it again.
            again.agent = GuestAgentState::NotInstalled;
            lab.mock.put_vm(again);
            made_again = true;
        }
        let app = &lab.rt().state.app;
        if app.actions(&pfsense).is_some_and(|a| a.identity.is_none()) {
            let policy = &mut lab.rt().state.mcp.settings.policy;
            asks.answer(&ask.id, Answer::Approve, policy, Instant::now())
                .unwrap();
        } else {
            let load = Command::Load(pfsense.clone(), Facet::Permissions);
            lab.rt().state.dispatch(load);
        }
    });
    assert_eq!(
        error(&result),
        "Power on pfsense-edge failed: Couldn't confirm this is still the same VM. Try again."
    );
    let listed = answer(&lab.call("vm_list", json!({"query": "pfsense"})));
    assert_eq!(listed["machines"][0]["power"], "off", "{listed}");
}

/// A change whose platform task outlasts the wait, or one sent with `wait: false`, answers
/// that it's running and what to wait for; the machine is the handle.
#[test]
fn a_change_still_running_says_what_to_wait_for() {
    let mut lab = lab(Mode::Full, (1024, 768));
    let win = ObjectRef::new(lab.vm.conn, ObjectKind::Vm, "vm-win11");
    // Its permissions read, so the hold catches the engine's check that it's still the
    // machine, just before the platform's task.
    answer(&lab.call(
        "vm_get",
        json!({"vm": "win11-build", "include": ["actions"]}),
    ));
    let gate = lab.mock.hold(Call::AllowedActions, Some(&win));
    let resume = json!({"vm": "win11-build", "op": "resume", "wait": false});
    let start = Instant::now();
    let sent = answer(&lab.call("vm_power", resume));
    let took = start.elapsed();
    assert!(
        took < Duration::from_secs(2),
        "it didn't wait for the task: {took:?}"
    );
    assert_eq!(sent["state"], "running", "{sent}");
    assert_eq!(sent["hint"], "Call wait_for with until \"on\".");
    gate.open();
    let on = answer(&lab.call("wait_for", json!({"vm": "win11-build", "until": "on"})));
    assert_eq!(on["reached"], true, "{on}");

    let pve = ObjectRef::new(lab.vm.conn, ObjectKind::Vm, "vm-pve-test");
    let gate = lab.mock.hold(Call::DeleteVm, Some(&pve));
    let deleting = answer(&lab.call("vm_delete", json!({"vm": "pve-test"})));
    assert_eq!(deleting["state"], "running", "{deleting}");
    assert_eq!(deleting["hint"], "Call wait_for with until \"gone\".");
    gate.open();
    let gone = json!({"vm": deleting["vm"], "until": "gone"});
    let gone = answer(&lab.call("wait_for", gone));
    assert_eq!(gone["reached"], true, "{gone}");
}

/// vm_delete refuses a machine that's on before asking. The ask names the vApp that goes with
/// its last machine. A machine made again under its id while the owner answered isn't
/// deleted. A delete goes the window's way, so baud forgets the rules for the machine.
#[test]
fn vm_delete_deletes_only_the_machine_the_owner_was_asked_about() {
    let mut lab = lab(Mode::ApproveMost, (1024, 768));
    let on = error(&lab.call("vm_delete", json!({"vm": "agentbox"})));
    assert_eq!(
        on,
        "Delete isn't possible on agentbox: Power off the machine before deleting it."
    );

    let pve = json!({"vm": "pve-test"});
    let waiting = answer(&lab.call("vm_delete", pve.clone()));
    let vapp = "It's the last machine in the vApp pve-lab, so the vApp goes too.";
    lab.rt().wait_for("the vApp named", |ui| shows(ui, vapp));
    let vm = ObjectRef::new(lab.vm.conn, ObjectKind::Vm, "vm-pve-test");
    let again = lab.mock.take_vm(&vm).unwrap();
    lab.mock.set_vm(again);
    decide(&mut lab, &waiting, Answer::Approve);
    let why = error(&lab.call("vm_delete", pve.clone()));
    assert!(
        why.contains("was replaced. Check it and try again."),
        "{why}"
    );
    assert_eq!(lab.mock.calls(Call::DeleteVm), 0);

    // Allow ▾ this VM, for the machine it is now: the rule goes with the machine.
    let waiting = answer(&lab.call("vm_delete", pve.clone()));
    decide(&mut lab, &waiting, Answer::Allow(Reach::Machine));
    assert_eq!(lab.rt().state.mcp.settings.policy.rules.len(), 1);
    let deleted = answer(&lab.call("vm_delete", pve));
    assert_eq!(deleted["state"], "done", "{deleted}");
    assert_eq!(
        deleted["note"],
        "pve-test was deleted, and its vApp pve-lab with it."
    );
    assert_eq!(deleted.get("now"), None, "no longer listed");
    let forgot = |s: &crate::State| s.mcp.settings.policy.rules.is_empty();
    lab.rt().pump_until("its rule forgotten", forgot);
}

/// The keys the ask that `waiting` names is about.
#[track_caller]
pub(super) fn asked(lab: &mut Lab, waiting: &Value) -> Vec<Key> {
    assert_eq!(waiting["state"], "waiting_for_owner", "{waiting}");
    let asks = lab.rt().state.mcp.asks.list();
    let ask = asks.iter().find(|(a, _)| a.id == waiting["ask"]);
    ask.expect("the ask").0.keys.clone()
}

/// Lists everyone's machines, so someone else's (ctf-scoreboard) can be named.
pub(super) fn everyones(lab: &mut Lab) {
    lab.rt()
        .state
        .dispatch(baud_engine::Command::ShowAllVms(true));
    lab.rt().pump_until("everyone's machines", |s| {
        s.app.vms().iter().any(|r| r.vm.name == "ctf-scoreboard")
    });
}

/// The owner hasn't been asked anything yet.
pub(super) fn unasked(lab: &mut Lab) -> bool {
    lab.rt().state.mcp.asks.list().is_empty()
}

/// Asks about `key` with the card saying `line`; once approved, the same call runs.
#[track_caller]
fn approved(lab: &mut Lab, tool: &'static str, args: &Value, key: Key, line: &str) -> Value {
    let waiting = answer(&lab.call(tool, args.clone()));
    assert_eq!(asked(lab, &waiting), [key]);
    lab.rt().wait_for("the card's line", |ui| shows(ui, line));
    decide(lab, &waiting, Answer::Approve);
    let done = answer(&lab.call(tool, args.clone()));
    assert_eq!(done["state"], "done", "{done}");
    done
}

/// What the platform says can't be done comes back in its words before anyone is asked, from
/// each tool that changes a machine's settings, snapshots or drives: here, someone else's.
#[test]
fn what_the_platform_refuses_comes_back_before_anyone_is_asked() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    everyones(&mut lab);
    let theirs = "You don't have permission (owned by someone else)";
    let calls = [
        (
            "vm_snapshot",
            json!({"action": "revert", "snapshot": "base"}),
            "Revert to a snapshot",
            theirs,
        ),
        (
            "vm_set_hardware",
            json!({"cpus": 4}),
            "Change hardware",
            theirs,
        ),
        (
            "vm_set_boot",
            json!({"delay_ms": 3000}),
            "Change boot options",
            theirs,
        ),
        (
            "vm_set_notes",
            json!({"notes": "mine", "expected_current": ""}),
            "Edit notes",
            theirs,
        ),
        (
            "vm_nic",
            json!({"action": "add", "network": "lab-isolated"}),
            "Change network adapters",
            "Owned by someone else",
        ),
        (
            "vm_media",
            json!({"action": "eject"}),
            "Eject an ISO",
            theirs,
        ),
    ];
    for (tool, mut args, what, why) in calls {
        args["vm"] = json!("ctf-scoreboard");
        let result = lab.call(tool, args);
        assert_eq!(result.is_error, Some(true), "{tool}: {result:?}");
        let said = format!("{what} isn't possible on ctf-scoreboard: {why}.");
        assert_eq!(error(&result), said, "{tool}");
    }
    assert!(unasked(&mut lab));
}

/// Taking a snapshot is a write, so "Approve most" runs it; a revert is dangerous and asks,
/// naming the snapshot and what's lost. The owner's answer is for the machine they were asked
/// about: one made again under its id meanwhile isn't reverted.
#[test]
fn vm_snapshot_takes_at_once_and_asks_before_a_revert() {
    let mut lab = lab(Mode::ApproveMost, (1024, 768));
    let take = json!({"vm": "agentbox", "action": "take", "name": "before-upgrade"});
    let took = answer(&lab.call("vm_snapshot", take));
    assert_eq!(took["state"], "done", "{took}");
    let names: Vec<&Value> = (took["snapshots"].as_array().unwrap().iter())
        .map(|s| &s["name"])
        .collect();
    assert!(names.contains(&&json!("before-upgrade")), "{took}");
    assert!(unasked(&mut lab), "a write runs under Approve most");

    let revert = json!({"vm": "agentbox", "action": "revert", "snapshot": "clean install"});
    let waiting = answer(&lab.call("vm_snapshot", revert.clone()));
    let again = lab.mock.take_vm(&lab.vm).unwrap();
    lab.mock.set_vm(again);
    decide(&mut lab, &waiting, Answer::Approve);
    let why = error(&lab.call("vm_snapshot", revert.clone()));
    assert!(
        why.contains("was replaced. Check it and try again."),
        "{why}"
    );
    let agentbox = lab.vm.clone();
    let power = lab.rt().state.app.row(&agentbox).unwrap().vm.power;
    assert_eq!(power, PowerState::On, "not reverted");

    let lost = "Revert agentbox to “clean install”: changes since then are lost, and the \
                machine will be off.";
    let done = approved(&mut lab, "vm_snapshot", &revert, Key::SnapshotRevert, lost);
    assert_eq!(done["now"]["power"], "off", "{done}");
}

/// Hardware is checked with the platform's rules before anyone is asked, and each problem
/// names its parameter; a change that passes asks about `reconfigure` and reaches the
/// platform.
#[test]
fn vm_set_hardware_says_what_is_wrong_per_parameter() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let wrong = json!({
        "vm": "agentbox",
        "cpus": 40,
        "memory_mib": 8191,
        "grow_disks": [{"disk": "Hard disk 1", "size_gib": 32}],
        "video_memory_mib": 16,
        "guest_os": "vmkernel8Guest",
        "nested_virtualization": true,
    });
    let why = error(&lab.call("vm_set_hardware", wrong));
    assert_eq!(
        why,
        "Change hardware isn't possible on agentbox: cpus: Pick between 1 and 32 CPUs; \
         memory_mib: Memory comes in steps of 4 MB; grow_disks Hard disk 1: Disks can only \
         grow; video_memory_mib: Shut the VM down to change this; guest_os: Shut the VM down \
         to change this; nested_virtualization: Shut the VM down to change this."
    );
    assert!(unasked(&mut lab));

    let more = json!({"vm": "agentbox", "cpus": 6, "memory_mib": 12288});
    approved(
        &mut lab,
        "vm_set_hardware",
        &more,
        Key::Reconfigure,
        "CPUs 4 to 6",
    );
    let hw = json!({"vm": "agentbox", "include": ["hardware"]});
    let hw = answer(&lab.call("vm_get", hw));
    assert_eq!(
        (&hw["hardware"]["cpus"], &hw["hardware"]["memory_mib"]),
        (&json!(6), &json!(12288)),
        "{hw}"
    );
}

/// Boot options are checked per parameter before anyone is asked; the order takes devices by
/// id or label, and a change asks about `edit_boot`.
#[test]
fn vm_set_boot_checks_each_option_then_asks_about_edit_boot() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let wrong = json!({"vm": "pfsense-edge", "secure_boot": true, "order": ["Hard disk 1"]});
    let why = error(&lab.call("vm_set_boot", wrong));
    assert_eq!(
        why,
        "Change boot options isn't possible on pfsense-edge: order: Name every device of the \
         boot part's order once, first tried first; secure_boot: Secure Boot needs EFI firmware."
    );
    assert!(unasked(&mut lab));

    let order = json!(["CD/DVD drive", "disk-2000", "Network adapter 1"]);
    let edit = json!({"vm": "agentbox", "delay_ms": 3000, "order": order});
    let delay = "Boot delay 0 s to 3 s";
    approved(&mut lab, "vm_set_boot", &edit, Key::EditBoot, delay);
    let boot = answer(&lab.call("vm_get", json!({"vm": "agentbox", "include": ["boot"]})));
    let boot = &boot["boot"];
    assert_eq!(
        (&boot["delay_ms"], &boot["order"][0]["id"]),
        (&json!(3000), &json!("cd-3000")),
        "{boot}"
    );
}

/// Notes are replaced only while they're what the agent read: a stale copy is refused before
/// anyone is asked, and a person's edit while the owner decides is caught by the engine and
/// not overwritten.
#[test]
fn vm_set_notes_replaces_only_the_notes_the_agent_read() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let changed = "agentbox's notes weren't replaced because they changed since you read them. \
                   Read them again with vm_get (include \"about\") and pass them as expected_current.";
    let stale = json!({"vm": "agentbox", "notes": "mine", "expected_current": "old"});
    assert_eq!(error(&lab.call("vm_set_notes", stale)), changed);
    assert!(unasked(&mut lab));

    let about = json!({"vm": "agentbox", "include": ["about"]});
    let read = answer(&lab.call("vm_get", about.clone()));
    let read = read["about"]["notes"].clone();
    let mine = json!({"vm": "agentbox", "notes": "mine", "expected_current": read});
    let waiting = answer(&lab.call("vm_set_notes", mine.clone()));
    assert_eq!(asked(&mut lab, &waiting), [Key::EditNotes]);
    lab.mock.put_notes(&lab.vm, "Dana's");
    decide(&mut lab, &waiting, Answer::Approve);
    assert_eq!(error(&lab.call("vm_set_notes", mine)), changed);
    assert_eq!(lab.mock.calls(Call::SetNotes), 0);

    let again = json!({"vm": "agentbox", "notes": "mine", "expected_current": "Dana's"});
    let waiting = answer(&lab.call("vm_set_notes", again.clone()));
    decide(&mut lab, &waiting, Answer::Approve);
    let done = answer(&lab.call("vm_set_notes", again));
    assert_eq!(done["state"], "done", "{done}");
    let now = answer(&lab.call("vm_get", about.clone()));
    assert_eq!(now["about"]["notes"], "mine", "{now}");

    // Notes longer than vm_get shows can't be replaced: the agent never read their end.
    lab.rt().state.mcp.settings.policy.mode = Mode::Full;
    let long = json!({"vm": "agentbox", "notes": "x".repeat(2001), "expected_current": "mine"});
    answer(&lab.call("vm_set_notes", long));
    let shown = answer(&lab.call("vm_get", about))["about"]["notes"].clone();
    let short = json!({"vm": "agentbox", "notes": "short", "expected_current": shown});
    let why = error(&lab.call("vm_set_notes", short));
    assert!(why.contains("longer than vm_get shows"), "{why}");
}

/// Adapters are one key, `network`. What their rules refuse comes back per parameter before
/// anyone is asked; the ask names the network an adapter goes on.
#[test]
fn vm_nic_asks_about_network_after_the_adapter_rules() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let remove = json!({"vm": "agentbox", "action": "remove", "nic": "NIC 0"});
    assert_eq!(
        error(&lab.call("vm_nic", remove)),
        "Change network adapters isn't possible on agentbox: action: Shut the VM down to \
         change this."
    );
    assert!(unasked(&mut lab));

    let add = json!({"vm": "agentbox", "action": "add", "network": "lab-isolated"});
    let line = "Add a network adapter to agentbox, on “lab-isolated”.";
    let done = approved(&mut lab, "vm_nic", &add, Key::Network, line);
    let nics = done["network"]["nics"].as_array().unwrap();
    assert_eq!(nics.len(), 2, "{done}");
    assert_eq!(nics[1]["network"], "lab-isolated", "{done}");
}

/// Media keys are the drive's own: an insert asks about `insert_media` and names the ISO;
/// mounting Tools on a machine that's off is refused before anyone is asked.
#[test]
fn vm_media_inserts_and_ejects_through_the_drive() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let tools = json!({"vm": "pfsense-edge", "action": "install_tools"});
    assert_eq!(
        error(&lab.call("vm_media", tools)),
        "Install VMware Tools isn't possible on pfsense-edge: The VM must be powered on."
    );
    assert!(unasked(&mut lab));

    let iso = "debian-12.7.0-amd64-netinst.iso";
    let insert = json!({"vm": "agentbox", "action": "insert", "iso": iso});
    let line = format!("Insert {iso} into agentbox.");
    let done = approved(&mut lab, "vm_media", &insert, Key::InsertMedia, &line);
    assert_eq!(done["media"][0]["iso"], iso, "{done}");

    lab.rt().state.mcp.settings.policy.mode = Mode::ApproveMost;
    let eject = json!({"vm": "agentbox", "action": "eject"});
    let out = answer(&lab.call("vm_media", eject));
    assert_eq!(out["media"][0]["iso"], Value::Null, "{out}");
}

/// activity_cancel stops baud's own upload and waits for it to clean up; a server's task is
/// never sent a cancel.
#[test]
fn activity_cancel_stops_only_bauds_own_uploads() {
    use baud_core::{ImageKind, LocalImage, Upload};
    use baud_engine::TransferState;

    let mut lab = lab(Mode::ApproveMost, (1024, 768));
    let take = json!({"vm": "agentbox", "action": "take", "name": "task-maker"});
    answer(&lab.call("vm_snapshot", take));
    let listed = answer(&lab.call("activity_list", json!({})));
    let entries = listed["activity"].as_array().unwrap();
    let task = entries
        .iter()
        .find(|e| e["kind"] == "task")
        .expect("a task");
    let why = error(&lab.call("activity_cancel", json!({"id": task["id"]})));
    assert!(why.contains("only a person can"), "{why}");
    assert_eq!(lab.mock.calls(Call::CancelTask), 0);

    let gate = lab.mock.hold(Call::Upload, None);
    let image = LocalImage {
        path: "/nonexistent/x.iso".into(),
        kind: ImageKind::Iso,
        compression: None,
        file_bytes: 10,
        virtual_bytes: None,
        appliance: None,
        unconvertible: None,
        warnings: Vec::new(),
    };
    let conn = lab.vm.conn;
    let store = ObjectRef::new(conn, ObjectKind::Catalog, "catalog-uploads");
    let upload = Upload {
        image,
        store,
        name: "x.iso".into(),
    };
    let id = lab
        .rt()
        .state
        .engine
        .as_ref()
        .unwrap()
        .upload_iso(conn, upload);
    gate.wait_entered();
    // Only "transfer/<n>" names one: a task's id that ends in its number doesn't.
    let crafted = json!({"id": format!("task/{id}")});
    let why = error(&lab.call("activity_cancel", crafted));
    assert!(why.contains("only a person can"), "{why}");
    // The owner started it, or another agent's session, whatever its name: an agent needs the
    // owner's leave. Refused, it goes on.
    lab.rt().state.mcp.started.insert(id, u64::MAX);
    let engine_id = format!("transfer/{id}");
    let policy = &mut lab.rt().state.mcp.settings.policy;
    _ = policy.set_rule(
        Key::CancelTransfer,
        policy::Scope::All,
        Some(policy::Value::Deny),
    );
    let why = error(&lab.call("activity_cancel", json!({"id": engine_id})));
    assert!(why.contains("Blocked by the owner"), "{why}");
    let running = |lab: &mut Lab| {
        lab.rt()
            .state
            .app
            .transfer(id)
            .is_some_and(|t| t.is_running())
    };
    assert!(running(&mut lab));
    let policy = &mut lab.rt().state.mcp.settings.policy;
    _ = policy.set_rule(
        Key::CancelTransfer,
        policy::Scope::All,
        Some(policy::Value::Allow),
    );
    let call = lab.start("activity_cancel", json!({"id": format!("transfer/{id}")}));
    // The held upload goes on once it's been told to stop, and then cleans up.
    let mut gate = Some(gate);
    let stopped = lab.finish(call, |lab| {
        let t = lab.rt().state.app.transfer(id);
        if t.is_some_and(|t| t.state == TransferState::Canceling) {
            gate.take();
        }
    });
    let stopped = answer(&stopped);
    assert_eq!(stopped["state"], "canceled", "{stopped}");
}

/// The last machine of a vApp takes the vApp with it, so a rule that blocks deleting the vApp
/// blocks deleting the machine too.
#[test]
fn a_vapps_deny_covers_deleting_its_last_machine() {
    let mut lab = lab(Mode::Full, (1024, 768));
    let group = (lab.rt().state.app.vms().iter())
        .find(|r| r.vm.name == "pve-test")
        .and_then(|r| r.vm.group.clone())
        .expect("in a vApp");
    let scope = policy::Scope::Machine {
        vm: group.r#ref,
        identity: None,
        name: group.name,
    };
    let policy = &mut lab.rt().state.mcp.settings.policy;
    _ = policy.set_rule(Key::Delete, scope, Some(policy::Value::Deny));
    let why = error(&lab.call("vm_delete", json!({"vm": "pve-test"})));
    assert!(why.contains("a rule on pve-lab blocks it"), "{why}");
    assert_eq!(lab.mock.calls(Call::DeleteVm), 0);
}

/// What the platform or the window's dialog refuses on a vApp comes back before anyone is
/// asked: deleting one whose machine runs, an empty name, a lease past the org's limit, and an
/// owner who isn't in its org or already owns it.
#[test]
fn group_change_refuses_before_anyone_is_asked() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let calls = [
        (json!("delete"), "Delete", "Power off the vApp first"),
        (json!({"rename": {"name": " "}}), "Rename", "Name the vApp"),
        (
            json!({"leases": {"runtime_days": 30}}),
            "Change lease lengths",
            "The runtime lease can be at most 14 d",
        ),
        (
            json!({"leases": {"storage_days": -1}}),
            "Change lease lengths",
            "storage_days: 0 (never ends) or more",
        ),
        (
            json!({"owner": "nobody"}),
            "Change the owner",
            "its org has no user \"nobody\"; its users: demo, instructor, dana",
        ),
        (
            json!({"owner": "Demo"}),
            "Change the owner",
            "Pick someone other than demo",
        ),
    ];
    for (change, what, why) in calls {
        let args = json!({"group": "agent-lab", "change": change});
        let said = format!("{what} isn't possible on agent-lab: {why}.");
        assert_eq!(error(&lab.call("group_change", args)), said);
    }
    assert!(unasked(&mut lab));
}

/// A vApp's hard power off asks as a machine's does, the card naming its machines, and runs
/// on them once approved; a rule that blocks it on one of them blocks it on the vApp. A
/// rename is a write, so "Approve most" runs it at once.
#[test]
fn group_change_asks_as_for_one_of_its_machines() {
    let mut lab = lab(Mode::ApproveMost, (1024, 768));
    let off = json!({"group": "agent-lab", "change": {"power": "off"}});
    let agentbox = lab.vm.clone();
    let this_vm = Machine::of(&lab.rt().state.app, &agentbox).scope().unwrap();
    let p = &mut lab.rt().state.mcp.settings.policy;
    _ = p.set_rule(Key::Power(PowerOp::Off), this_vm, Some(policy::Value::Deny));
    assert_eq!(
        error(&lab.call("group_change", off.clone())),
        "Blocked by the owner's setting for \"Hard power off\" on agent-lab (a rule on agentbox \
         blocks it). Ask them to allow it under Agents in baud."
    );
    lab.rt().state.mcp.settings.policy.rules.clear();
    let line = "Affects agentbox.";
    let done = approved(
        &mut lab,
        "group_change",
        &off,
        Key::Power(PowerOp::Off),
        line,
    );
    assert_eq!(done["machines"][0]["power"], "off", "{done}");

    let rename = json!({"group": "agent-lab", "change": {"rename": {"name": "agent-lab-2"}}});
    let done = answer(&lab.call("group_change", rename));
    assert_eq!(done["state"], "done", "{done}");
    assert!(unasked(&mut lab));
    lab.rt().pump_until("the new name", |s| {
        let row = s.app.row(&agentbox).and_then(|r| r.vm.group.as_ref());
        row.is_some_and(|g| g.name == "agent-lab-2")
    });

    // New lease lengths or a new owner can lose the vApp, so they ask.
    let dangerous = [
        (json!({"leases": {"runtime_days": 7}}), Key::EditLease),
        (json!({"owner": "dana"}), Key::ChangeOwner),
    ];
    for (change, key) in dangerous {
        let args = json!({"group": "agent-lab-2", "change": change});
        let waiting = answer(&lab.call("group_change", args));
        assert_eq!(asked(&mut lab, &waiting), [key]);
    }
}

/// A vApp is someone else's when a machine in it is: here one whose owner baud doesn't know
/// joins agent-lab, and a rename, which "Approve most" otherwise runs, asks about `others`.
#[test]
fn a_group_with_someone_elses_machine_asks_about_others() {
    let mut lab = lab(Mode::ApproveMost, (1024, 768));
    let pfsense = ObjectRef::new(lab.vm.conn, ObjectKind::Vm, "vm-pfsense");
    let agentbox = lab.vm.clone();
    let mut joining = lab.mock.take_vm(&pfsense).unwrap();
    joining.group = lab.rt().state.app.row(&agentbox).unwrap().vm.group.clone();
    (joining.owner, joining.owned_by_me) = (None, None);
    lab.mock.put_vm(joining);
    lab.rt().pump_until("pfsense-edge in agent-lab", |s| {
        s.app.row(&pfsense).is_some_and(|r| r.vm.group.is_some())
    });
    let rename = json!({"group": "agent-lab", "change": {"rename": {"name": "mine"}}});
    let waiting = answer(&lab.call("group_change", rename));
    assert_eq!(asked(&mut lab, &waiting), [Key::Others]);
}

/// The owner's answer about a vApp covers the machines its card named. Here pfsense-edge
/// joins it, and baud's list shows it, while the call reads the org's users after making the
/// card: the change is refused, though the platform has the machines baud read by then.
#[test]
fn a_group_change_covers_only_the_machines_its_card_named() {
    let mut lab = lab(Mode::ApproveMost, (1024, 768));
    let pfsense = ObjectRef::new(lab.vm.conn, ObjectKind::Vm, "vm-pfsense");
    let agentbox = lab.vm.clone();
    let agent_lab = lab.rt().state.app.row(&agentbox).unwrap().vm.group.clone();
    let asks = lab.rt().state.mcp.asks.clone();
    let mut read = Some(lab.mock.hold(Call::GroupUsers, None));
    let dana = json!({"group": "agent-lab", "change": {"owner": "dana"}});
    let call = lab.start("group_change", dana);
    let (mut joined, mut card) = (false, None);
    let result = lab.finish(call, |lab| {
        if !joined
            && read
                .as_ref()
                .is_some_and(|g| g.entered_within(Duration::ZERO))
        {
            let mut moved = lab.mock.take_vm(&pfsense).unwrap();
            moved.group = agent_lab.clone();
            lab.mock.put_vm(moved);
            joined = true;
        }
        let listed = lab.rt().state.app.row(&pfsense);
        if joined
            && listed.is_some_and(|r| r.vm.group.is_some())
            && let Some(g) = read.take()
        {
            g.open();
        }
        let pending = (asks.list().into_iter()).find(|(_, s)| *s == AskState::Pending);
        if let Some((ask, _)) = pending {
            card = ask.also.clone();
            let policy = &mut lab.rt().state.mcp.settings.policy;
            (asks.answer(&ask.id, Answer::Approve, policy, Instant::now())).unwrap();
        }
    });
    assert_eq!(card.as_deref(), Some("Affects agentbox."));
    let why = error(&result);
    assert!(
        why.ends_with("machines changed while baud checked them; call again."),
        "{why}"
    );
    assert_eq!(lab.mock.calls(Call::GroupApply), 0);
}

/// The owner's answer about a vApp is for the machines it had when they were asked. One that
/// joins it unseen while the call waits stops the change at the platform; once the list shows
/// one leave before the agent calls again, the owner is asked again.
#[test]
fn an_answer_about_a_group_covers_only_the_machines_it_had() {
    let mut lab = lab(Mode::ApproveMost, (1024, 768));
    let pfsense = ObjectRef::new(lab.vm.conn, ObjectKind::Vm, "vm-pfsense");
    let agentbox = lab.vm.clone();
    let agent_lab = lab.rt().state.app.row(&agentbox).unwrap().vm.group.clone();
    // pfsense-edge goes into `to`, where baud's list sees it only when `shown`.
    let goes = |lab: &Lab, to, shown: bool| {
        let mut moved = lab.mock.take_vm(&pfsense).unwrap();
        moved.group = to;
        match shown {
            true => lab.mock.put_vm(moved),
            false => lab.mock.set_vm(moved),
        }
    };
    let off = json!({"group": "agent-lab", "change": {"power": "off"}});
    let asks = lab.rt().state.mcp.asks.clone();
    let call = lab.start("group_change", off.clone());
    let mut joined = false;
    let result = lab.finish(call, |lab| {
        let pending = (asks.list().into_iter()).find(|(_, s)| *s == AskState::Pending);
        if let Some((ask, _)) = pending.filter(|_| !joined) {
            goes(lab, agent_lab.clone(), false);
            joined = true;
            let policy = &mut lab.rt().state.mcp.settings.policy;
            asks.answer(&ask.id, Answer::Approve, policy, Instant::now())
                .unwrap();
        }
    });
    let why = error(&result);
    assert!(
        why.ends_with("This vApp's VMs changed. Check the vApp and try again."),
        "{why}"
    );
    assert_eq!(lab.mock.calls(Call::GroupApply), 0);

    // The list catches up, and the next ask names pfsense-edge.
    goes(&lab, agent_lab.clone(), true);
    lab.rt()
        .pump_until("pfsense-edge in the list's agent-lab", |s| {
            s.app.row(&pfsense).is_some_and(|r| r.vm.group.is_some())
        });
    let waiting = answer(&lab.call("group_change", off.clone()));
    lab.rt().wait_for("the card's machines", |ui| {
        shows(ui, "Affects agentbox and pfsense-edge.")
    });
    goes(&lab, None, true);
    lab.rt()
        .pump_until("pfsense-edge gone from the list's agent-lab", |s| {
            s.app.row(&pfsense).is_some_and(|r| r.vm.group.is_none())
        });
    decide(&mut lab, &waiting, Answer::Approve);
    let again = answer(&lab.call("group_change", off));
    assert_eq!(asked(&mut lab, &again), [Key::Power(PowerOp::Off)]);
    assert_ne!(again["ask"], waiting["ask"]);
    assert_eq!(lab.mock.calls(Call::GroupApply), 0);
}
