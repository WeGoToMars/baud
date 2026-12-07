//! The read tools over loopback, with rmcp's client against the demo.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use baud_core::mock::{Call, Gate, MockProvider, demo_vms};
use baud_core::{ConnectionId, Error, ObjectKind, ObjectRef, PowerOp, PowerState, Provider};
use baud_engine::{Command, ConnStatus, Engine, Seen};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use super::{Client, Progress, Served, answer, call_params, client, error, serve, serve_engine};
use crate::mcp::details::PART_WAIT;
use crate::mcp::policy::{Key, Mode, Scope, Value as Setting};

/// Calls `tool` and runs the window meanwhile, as the app runs while a call hops to it,
/// until the answer comes.
fn run(s: &mut Served, client: &Arc<Client>, tool: &'static str, args: Value) -> CallToolResult {
    let c = client.clone();
    let call = s
        .tokio
        .spawn(async move { c.call_tool(call_params(tool, args)).await });
    s.rt.pump_until(tool, |_| call.is_finished());
    s.tokio
        .block_on(call)
        .unwrap()
        .expect("the call is answered")
}

/// Calls `tool` while `gate` holds a read it makes: the call is still waiting a while after the
/// read reaches the platform, and answers once the gate opens.
fn held(
    s: &mut Served,
    client: &Arc<Client>,
    tool: &'static str,
    args: Value,
    gate: Gate,
) -> CallToolResult {
    let c = client.clone();
    let call = s
        .tokio
        .spawn(async move { c.call_tool(call_params(tool, args)).await });
    s.rt.pump_until("the held read", |_| gate.entered_within(Duration::ZERO));
    let a_while = Instant::now() + Duration::from_millis(300);
    s.rt.pump_until("a while", |_| Instant::now() >= a_while);
    assert!(!call.is_finished(), "{tool} waits for the read");
    gate.open();
    s.rt.pump_until("the answer", |_| call.is_finished());
    s.tokio
        .block_on(call)
        .unwrap()
        .expect("the call is answered")
}

fn connect(s: &Served) -> Arc<Client> {
    Arc::new(s.tokio.block_on(client(s.port, Progress::default())))
}

/// The app serving `providers`, once they're listed.
fn serve_these(providers: &[Arc<MockProvider>]) -> Served {
    let engine = Engine::new();
    for p in providers {
        engine.add_provider(p.clone());
    }
    serve_engine(engine, providers.len(), 0, None)
}

/// The id `connection_list` gives the connection called `name`.
fn connection(s: &mut Served, client: &Arc<Client>, name: &str) -> String {
    let listed = answer(&run(s, client, "connection_list", json!({})));
    let all = listed["connections"].as_array().unwrap();
    let named = all.iter().find(|c| c["name"] == name).expect("listed");
    named["id"].as_str().unwrap().to_owned()
}

/// A refresh waits for the new lists and never signs a connection in: not even a saved one
/// whose sign-in failed for a reason that trying again could fix, which the window's Refresh
/// signs in again. Reading such a connection says that a person has to act.
#[test]
fn connection_refresh_waits_for_the_list_and_never_signs_in() {
    let conn = ConnectionId::new();
    let ours = MockProvider::demo(conn);
    let mut s = serve_these(std::slice::from_ref(&ours));
    let client = connect(&s);
    let saved = crate::config::vcd_profile(
        "Other lab".into(),
        crate::config::endpoint("https://lab.invalid").unwrap(),
        "org".into(),
        "alice".into(),
    );
    let other = saved.id;
    let unreachable: baud_core::Result<Arc<dyn Provider>> = Err(Error::Network("down".into()));
    let engine = s.rt.state.engine.as_ref().unwrap();
    engine.connect(saved.connecting(), async { unreachable });
    s.rt.state.profiles.push(saved);
    let status = |s: &crate::State| s.app.connection(other).map(|c| c.status.clone());
    let failed = |s: &crate::State| matches!(status(s), Some(ConnStatus::Failed(_)));
    s.rt.pump_until("the failed sign-in", failed);
    let before = status(&s.rt.state);
    // A machine the server's feed never announced.
    let mut late = demo_vms(conn, SystemTime::now()).pop().unwrap();
    (late.r#ref, late.name) = (
        ObjectRef::new(conn, ObjectKind::Vm, "vm-late"),
        "late".into(),
    );
    ours.set_vm(late);

    let only_other = json!({"connection": "Other lab"});
    let refused = error(&run(
        &mut s,
        &client,
        "connection_refresh",
        only_other.clone(),
    ));
    assert!(
        refused.contains("only a person can sign it in"),
        "{refused}"
    );
    let unread = error(&run(&mut s, &client, "vm_create_options", only_other));
    assert!(unread.contains("only a person can sign it in"), "{unread}");

    let gate = ours.hold(Call::ListVms, None);
    let refreshed = answer(&held(
        &mut s,
        &client,
        "connection_refresh",
        json!({}),
        gate,
    ));
    let note = refreshed["note"].as_str().unwrap();
    assert!(note.starts_with("Listed again."), "{note}");
    assert!(note.contains("not listed again: Other lab ("), "{note}");
    let found = answer(&run(&mut s, &client, "vm_list", json!({"query": "late"})));
    assert_eq!(
        found["total"], 1,
        "listed once the refresh answered: {found}"
    );
    assert_eq!(status(&s.rt.state), before, "nothing signed it in");
}

/// `vm_get` reads a part the window hasn't and answers once it has come. It doesn't read again
/// what is still fresh, but does what the window would read again: boot options read while the
/// machine was off, once it's on. A part that can't be read says why under `errors`.
#[test]
fn vm_get_reads_what_it_lacks_and_waits_for_it() {
    let conn = ConnectionId::new();
    let demo = MockProvider::demo(conn);
    let mut s = serve_these(std::slice::from_ref(&demo));
    let client = connect(&s);
    // The window reads its selected machine's boot options too: let that read land first.
    let selected = s.rt.state.selected().map(|r| r.vm.r#ref.clone()).unwrap();
    s.rt.pump_until("the window's reads", |s| s.app.boot(&selected).is_some());
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pve-test");
    let args = json!({"vm": "pve-test", "include": ["boot", "hardware", "usage"]});
    let gate = demo.hold(Call::BootGet, Some(&vm));
    let got = answer(&held(&mut s, &client, "vm_get", args, gate));
    assert!(
        got["id"].as_str().unwrap().ends_with("/vm-pve-test"),
        "{got}"
    );
    assert!(got["boot"]["firmware"].is_string(), "{got}");
    assert_eq!(got["hardware"]["cpus"], 4, "{got}");
    // pve-test is off: the platform has no usage for it, and says so in its own words.
    assert!(got["usage"].is_null(), "{got}");
    assert!(
        got["errors"]["usage"].as_str().unwrap().contains("running"),
        "{got}"
    );

    let reads = demo.calls(Call::BootGet);
    let boot = json!({"vm": "pve-test", "include": ["boot"]});
    let again = answer(&run(&mut s, &client, "vm_get", boot.clone()));
    assert_eq!(again["boot"], got["boot"]);
    assert_eq!(
        demo.calls(Call::BootGet),
        reads,
        "boot options this fresh aren't read again"
    );

    s.rt.state
        .dispatch(Command::Power(vm.clone(), PowerOp::On, Seen::default()));
    let on = |s: &crate::State| s.app.row(&vm).is_some_and(|r| r.vm.power == PowerState::On);
    s.rt.pump_until("pve-test on", on);
    let gate = demo.hold(Call::BootGet, Some(&vm));
    answer(&held(&mut s, &client, "vm_get", boot, gate));
}

/// `vm_get` waits for all its parts together, within one budget: a part still on its way then
/// says so under `errors`, and the rest is answered.
#[test]
fn vm_get_waits_for_all_its_parts_within_one_budget() {
    let conn = ConnectionId::new();
    let demo = MockProvider::demo(conn);
    let mut s = serve_these(std::slice::from_ref(&demo));
    let client = connect(&s);
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-ubuntu-26");
    let _held = [Call::BootGet, Call::MetricsCurrent].map(|c| demo.hold(c, Some(&vm)));
    let args = json!({"vm": "ubuntu-26", "include": ["boot", "usage", "hardware"]});
    let asked = Instant::now();
    let got = answer(&run(&mut s, &client, "vm_get", args));
    let took = asked.elapsed();
    assert!(
        took < PART_WAIT * 3 / 2,
        "one budget, not one each: {took:?}"
    );
    for part in ["boot", "usage"] {
        let why = got["errors"][part].as_str().unwrap_or_default();
        assert!(why.contains("call again"), "{part}: {got}");
    }
    assert!(got["hardware"]["cpus"].is_u64(), "{got}");
}

/// `actions` gives each action's verdict, with why when it's denied, its class, and what the
/// owner's settings would do with it, rules and someone else's machine included.
#[test]
fn vm_get_actions_say_what_the_platform_and_the_settings_allow() {
    let conn = ConnectionId::new();
    let mut s = serve(&[conn]);
    let client = connect(&s);
    s.rt.state.dispatch(Command::ShowAllVms(true));
    let everyone = |s: &crate::State| s.app.vms().iter().any(|r| r.vm.name == "ctf-scoreboard");
    s.rt.pump_until("everyone's machines", everyone);
    let actions = |s: &mut Served, vm: &str| {
        let got = answer(&run(
            s,
            &client,
            "vm_get",
            json!({"vm": vm, "include": ["actions"]}),
        ));
        assert_eq!(got.get("errors"), None, "{got}");
        got["actions"].clone()
    };

    // Asking first is the first mode. A 30-minute grant that has run out counts for nothing,
    // and reading leaves the owner's settings as they were.
    let policy = &mut s.rt.state.mcp.settings.policy;
    let ended = Some(Instant::now() - Duration::from_secs(1));
    policy.put(
        Key::Console,
        Scope::Connection(conn),
        Some(Setting::Allow),
        ended,
    );
    let settings = policy.clone();
    let off = actions(&mut s, "pve-test");
    assert_eq!(s.rt.state.mcp.settings.policy, settings);
    assert_eq!(
        off["console"],
        json!({"verdict": "denied", "why": "The VM must be powered on", "class": "console", "settings": "asks"})
    );
    assert_eq!(
        off["power_on"],
        json!({"verdict": "allowed", "class": "write", "settings": "asks"})
    );
    assert_eq!(off["power_off"]["class"], "dangerous");
    assert_eq!(off["network"]["class"], "write");

    let policy = &mut s.rt.state.mcp.settings.policy;
    policy.mode = Mode::Full;
    _ = policy.set_rule(
        Key::Power(PowerOp::Off),
        Scope::Connection(conn),
        Some(Setting::Deny),
    );
    let on = actions(&mut s, "agentbox");
    assert_eq!(
        (&on["power_on"]["verdict"], &on["power_on"]["settings"]),
        (&json!("denied"), &json!("runs"))
    );
    assert_eq!(
        on["console"]["settings"], "runs",
        "Full access includes consoles"
    );
    assert_eq!(
        on["power_off"]["settings"], "blocked",
        "a rule beats the mode"
    );
    let theirs = actions(&mut s, "ctf-scoreboard");
    assert_eq!(
        theirs["console"]["settings"], "asks",
        "someone else's machine still asks"
    );
}

/// A group is found by its id or its exact name, one name on two connections is refused with
/// both ids, and members outside the window's scope are counted, not named.
#[test]
fn group_get_names_its_listed_machines_and_counts_the_rest() {
    let (a, b) = (ConnectionId::new(), ConnectionId::new());
    let mut vms = demo_vms(a, SystemTime::now());
    let desktop = vms[1].group.clone();
    vms.iter_mut()
        .find(|v| v.name == "ctf-scoreboard")
        .unwrap()
        .group = desktop;
    let class = MockProvider::new(a, "Class lab", vms);
    let mut s = serve_these(&[class, MockProvider::demo(b)]);
    let client = connect(&s);
    let ours = connection(&mut s, &client, "Class lab");
    let theirs = connection(&mut s, &client, "Demo lab");

    let refused = error(&run(
        &mut s,
        &client,
        "group_get",
        json!({"group": "desktop-lab"}),
    ));
    assert!(
        refused.contains(&format!("{ours}/vapp-desktop-lab")),
        "{refused}"
    );
    assert!(
        refused.contains(&format!("{theirs}/vapp-desktop-lab")),
        "{refused}"
    );
    let unknown = error(&run(
        &mut s,
        &client,
        "group_get",
        json!({"group": "nowhere"}),
    ));
    assert!(unknown.contains("vm_list"), "{unknown}");

    let id = format!("{ours}/vapp-desktop-lab");
    let got = answer(&run(&mut s, &client, "group_get", json!({"group": id})));
    assert_eq!(got["name"], "desktop-lab");
    let names: Vec<&str> = got["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["ubuntu-26", "win11-build"], "{got}");
    assert_eq!(got["machines"][0]["id"], format!("{ours}/vm-ubuntu-26"));
    assert_eq!(got["power"], json!({"on": 1, "suspended": 1}));
    assert_eq!(
        got["unlisted"], 1,
        "ctf-scoreboard is someone else's: {got}"
    );
    assert!(got["leases"]["runtime_ends"].is_string(), "{got}");
    assert_eq!(got["actions"]["power_on"]["verdict"], "denied", "{got}");
    assert_eq!(got.get("errors"), None, "{got}");
}

/// `iso_list` names what a drive can take or a connection's stores hold, a page at a time, and
/// narrows by name or store.
#[test]
fn iso_list_pages_and_narrows() {
    let mut s = serve(&[ConnectionId::new()]);
    let client = connect(&s);
    let paged = answer(&run(
        &mut s,
        &client,
        "iso_list",
        json!({"vm": "pve-test", "limit": 3}),
    ));
    let isos = paged["isos"].as_array().unwrap();
    assert_eq!(isos.len(), 3);
    let left = paged["left"].as_u64().unwrap();
    assert_eq!(paged["total"].as_u64().unwrap(), 3 + left);
    assert!(paged["hint"].as_str().unwrap().contains("query"), "{paged}");
    let names: Vec<&str> = isos.iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert!(names.is_sorted_by_key(|n| n.to_lowercase()), "{names:?}");

    let args = json!({"connection": "Demo lab", "query": "UBUNTU"});
    let found = answer(&run(&mut s, &client, "iso_list", args));
    let found = found["isos"].as_array().unwrap();
    assert!(!found.is_empty() && found.len() < 3 + left as usize);
    for iso in found {
        assert!(iso["name"].as_str().unwrap().contains("ubuntu"), "{iso}");
        assert!(iso["id"].is_string() && iso["store"].is_string() && iso["size_bytes"].is_u64());
    }
    let neither = error(&run(&mut s, &client, "iso_list", json!({})));
    assert!(
        neither.contains("vm") && neither.contains("connection"),
        "{neither}"
    );
}

/// `activity_list` waits for the servers' tasks that are being read, finds one again by its id,
/// and leaves it out of what's still running once it's done.
#[test]
fn activity_list_finds_an_entry_by_its_id() {
    let conn = ConnectionId::new();
    let demo = MockProvider::demo(conn);
    let mut s = serve_these(std::slice::from_ref(&demo));
    let client = connect(&s);
    // With the sidebar hidden, the Activity list reads no tasks.
    s.rt.state.ui.sidebar.set_open(false);
    for id in ["vm-pfsense", "vm-pve-test"] {
        let vm = ObjectRef::new(conn, ObjectKind::Vm, id);
        s.rt.state
            .dispatch(Command::Power(vm.clone(), PowerOp::On, Seen::default()));
        let on = |s: &crate::State| s.app.row(&vm).is_some_and(|r| r.vm.power == PowerState::On);
        s.rt.pump_until(id, on);
    }
    // A read the list started, still on its way: the answer waits for it.
    let gate = demo.hold(Call::RecentTasks, None);
    s.rt.state.dispatch(Command::LoadActivity(conn));
    let listed = answer(&held(&mut s, &client, "activity_list", json!({}), gate));
    let all = listed["activity"].as_array().unwrap();
    let ours = all
        .iter()
        .find(|e| e["what"].as_str().unwrap().contains("pfsense-edge"));
    let ours = ours.unwrap_or_else(|| panic!("the power task: {listed}"));
    assert_eq!(
        (&ours["kind"], &ours["state"]),
        (&json!("task"), &json!("done")),
        "{ours}"
    );
    assert!(ours["started_rel"].is_string(), "{ours}");

    let by_id = answer(&run(
        &mut s,
        &client,
        "activity_list",
        json!({"id": ours["id"]}),
    ));
    assert_eq!(
        (&by_id["total"], &by_id["activity"][0]["id"]),
        (&json!(1), &ours["id"])
    );
    let running = answer(&run(
        &mut s,
        &client,
        "activity_list",
        json!({"running_only": true}),
    ));
    let running = running["activity"].as_array().unwrap();
    assert!(
        !running.iter().any(|e| e["id"] == ours["id"]),
        "{running:?}"
    );
}

/// `vm_create_options` lists the places, narrows to one, refuses one that isn't there with the
/// ones that are, and finds guest OS types by name.
#[test]
fn vm_create_options_narrows_to_a_place_and_an_os() {
    let mut s = serve(&[ConnectionId::new()]);
    let client = connect(&s);
    let all = answer(&run(
        &mut s,
        &client,
        "vm_create_options",
        json!({"connection": "Demo lab"}),
    ));
    let place = &all["places"][0];
    assert!(place["storages"][0]["id"].is_string() && place["networks"][0]["id"].is_string());
    assert!(
        all["names"].as_str().unwrap().contains("kept as given"),
        "{all}"
    );

    let args = json!({"connection": "Demo lab", "place": place["name"], "os_query": "windows"});
    let narrowed = answer(&run(&mut s, &client, "vm_create_options", args));
    assert_eq!(narrowed["places"], json!([place]));
    let os = narrowed["guest_os"].as_array().unwrap();
    assert!(!os.is_empty() && os.len() < all["guest_os"].as_array().unwrap().len());
    assert!(os.iter().all(|o| o["family"] == "windows"), "{os:?}");

    let args = json!({"connection": "Demo lab", "place": "Elsewhere"});
    let refused = error(&run(&mut s, &client, "vm_create_options", args));
    assert!(
        refused.contains(place["name"].as_str().unwrap()),
        "{refused}"
    );
}
