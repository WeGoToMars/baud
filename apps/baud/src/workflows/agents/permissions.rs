//! The owner sets what agents may do: rules by place in Permissions, Allow from now on ▾ and
//! Block ▾ on a call in Calls, a machine's Agents section, and a connection row's Agent access
//! menu, with YOLO over it; what couldn't be saved or read says so.

use baud_core::{ConnectionId, ObjectRef, PowerOp};
use rune::{Key as Press, KeyEvent};

use super::{
    Act, Key, Lab, Mode, POWER_ON, Scope, WAIT, allow_menu, click_text, failed, node, ran, reveal,
    shows, shows_part, states, type_in,
};
use crate::State;
use crate::mcp::policy::{Rule, Value};
use crate::testing::Rt;

/// Whether the element keyed `key`, or one inside it, shows exactly `text`.
fn row_shows(ui: &rune::Runtime<State>, key: &str, text: &str) -> bool {
    let key = key.replace('/', "%2F");
    (ui.elements().iter())
        .any(|e| !e.exiting && e.path.contains(&key) && e.text.as_deref() == Some(text))
}

/// Whether `rules` are exactly `want`, as `(key, value, scope)`, in any order.
fn rules_are(rules: &[Rule], want: &[&(Key, Value, Scope)]) -> bool {
    let lasting = |&&(k, v, ref s): &&(Key, Value, Scope)| {
        (rules.iter()).any(|r| r.key == k && r.value == v && r.scope.is(s) && r.until.is_none())
    };
    rules.len() == want.len() && want.iter().all(lasting)
}

/// The place of machine `vm`'s rules.
fn on(vm: ObjectRef) -> Scope {
    Scope::Machine {
        vm,
        identity: None,
        name: String::new(),
    }
}

/// Picks `mode` ("read-only", "full", "same", …) in connection `conn`'s row menu, Agent access ▸.
fn agent_access(rt: &mut Rt, conn: ConnectionId, mode: &str) {
    open_menu(rt, conn);
    rt.click(&format!("agent-access/{mode}"));
}

/// Opens connection `conn`'s row menu, and its Agent access.
fn open_menu(rt: &mut Rt, conn: ConnectionId) {
    let (x, y) = rt
        .find(&format!("conn/{}", conn.0))
        .expect("the connection's row");
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    rt.frame(0.0);
    rt.click("agent-access");
}

/// A rule set on a connection in Permissions blocks there, and the agent learns which. A
/// machine found by the search names that rule on its row, under one line per heading for
/// what Default does elsewhere, and its own rule beats it; it stays listed once it has one.
/// Set here shows only what's set at the place shown, and Clear the rules here clears only
/// those, in the file too.
#[test]
fn permissions_sets_rules_by_place_and_clears_them() {
    let mut lab = Lab::new(WAIT, "");
    let conn = lab.conn;
    lab.open_agents(1);
    lab.in_agents(|w| {
        w.click(&format!("place/{}", conn.0));
        w.click("rule-power_on/segment3");
    });
    let deny = (POWER_ON, Value::Deny, Scope::Connection(conn));
    lab.wait_saved("Deny on Demo lab", |m| rules_are(&m.policy.rules, &[&deny]));
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    let said = failed(&lab.result(agent)).to_owned();
    assert!(said.contains("a rule on Demo lab blocks it"), "{said}");

    let machine = format!("place/{}/vm-pfsense", conn.0);
    lab.in_agents(|w| type_in(w, "permissions-find", "pfsense"));
    lab.in_agents(|w| {
        w.click(&machine);
        assert!(row_shows(
            w,
            "perm/power_on",
            "A rule on Demo lab blocks it"
        ));
        // Ask every time gives every other row Ask: said once under each heading but the one
        // for uploads and new machines, whose rules are the connection's.
        let lines = w.elements().into_iter();
        let lines = lines.filter(|e| !e.exiting && e.text.as_deref() == Some("Default asks"));
        assert_eq!(lines.count(), 7);
        w.click("rule-power_on/segment1");
    });
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    ran(&lab.result(agent));
    let allow = (POWER_ON, Value::Allow, on(lab.vm("vm-pfsense")));
    lab.wait_saved("both", |m| rules_are(&m.policy.rules, &[&deny, &allow]));
    lab.in_agents(|w| {
        type_in(w, "permissions-find", "");
        w.key(KeyEvent::from(Press::Backspace));
        w.frame(0.0);
        assert!(w.find(&machine).is_some(), "listed: it has a rule");
        w.click("permissions-set-here");
    });
    lab.in_agents(|w| {
        assert!(w.find("perm/power_on").is_some());
        assert!(w.find("perm/power_off").is_none(), "not set here");
        w.click("permissions-clear");
    });
    lab.wait_saved("only Demo lab's", |m| rules_are(&m.policy.rules, &[&deny]));
}

/// A call blocked by Read only is allowed from Calls in one pick: the rule covers only what
/// blocked it, at the place picked, and the agent's next call runs. On someone else's machine
/// that's `others` alone, as Power on is allowed already. Block ▾ on a call that ran blocks
/// its own key; a place wider than the rule that allows it is offered disabled.
#[test]
fn a_blocked_call_is_allowed_from_calls_in_one_click() {
    let mut lab = Lab::new(WAIT, "[mcp.connection_modes]\n\"{conn}\" = \"read-only\"\n");
    let conn = lab.conn;
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    failed(&lab.result(agent));
    lab.open_agents(0);
    lab.in_agents(|w| {
        click_text(w, "Power on · pfsense-edge");
        w.click("call-allow-trigger");
    });
    lab.in_agents(|w| w.click("call-allow/Connection"));
    let power_on = (POWER_ON, Value::Allow, Scope::Connection(conn));
    lab.wait_saved("the rule", |m| rules_are(&m.policy.rules, &[&power_on]));
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    ran(&lab.result(agent));

    let agent = lab.call("vm_power", POWER_ON, "vm-scoreboard", Act::Nothing);
    failed(&lab.result(agent));
    lab.in_agents(|w| {
        click_text(w, "Power on · ctf-scoreboard");
        w.click("call-allow-trigger");
    });
    lab.in_agents(|w| {
        let mine = node(w, "call-allow/Machine");
        assert_eq!(mine["name"].as_str(), Some("On ctf-scoreboard"), "{mine}");
        let item = node(w, "call-allow/Connection");
        let says = "Allows \"Act on someone else's machine\" from now on";
        assert_eq!(item["description"].as_str(), Some(says), "{item}");
        w.click("call-allow/Connection");
    });
    let others = (Key::Others, Value::Allow, Scope::Connection(conn));
    lab.wait_saved("others too", |m| {
        rules_are(&m.policy.rules, &[&power_on, &others])
    });
    let agent = lab.call("vm_power", POWER_ON, "vm-scoreboard", Act::Nothing);
    ran(&lab.result(agent));

    lab.in_agents(|w| {
        click_text(w, "Power on · ctf-scoreboard");
        w.click("call-block-trigger");
    });
    lab.in_agents(|w| {
        let everywhere = states(w, "call-block/Everywhere");
        assert!(everywhere.iter().any(|s| s == "disabled"), "{everywhere:?}");
        w.click("call-block/Machine");
    });
    let block = (POWER_ON, Value::Deny, on(lab.vm("vm-scoreboard")));
    lab.wait_saved("blocked there", |m| {
        rules_are(&m.policy.rules, &[&power_on, &others, &block])
    });
    let agent = lab.call("vm_power", POWER_ON, "vm-scoreboard", Act::Nothing);
    let said = failed(&lab.result(agent)).to_owned();
    assert!(
        said.contains("a rule on ctf-scoreboard blocks it"),
        "{said}"
    );
}

/// A machine's Agents section says what applies there. Always lets its console run unasked
/// and is saved; 30 minutes shows its time left and isn't; ✕ ends it, so the next console call
/// asks. Edit in Agents… opens Permissions on the machine, and the section lists its calls.
/// Off over a Deny set there leaves the Deny.
#[test]
fn a_machines_agents_section_sets_its_console_access() {
    let mut lab = Lab::new(WAIT, "");
    lab.rt.state.mcp.settings.enabled = true;
    crate::workflows::select_vm(&mut lab.rt, &*lab.mock, "agentbox");
    lab.rt
        .wait_for("the section", |ui| ui.find("agents-section").is_some());
    assert!(row_shows(
        &lab.rt,
        "agents-section",
        "Ask every time (everywhere)"
    ));
    reveal(&mut lab.rt, "inspector-scroll", "console-access-choice");
    lab.rt.click("console-access-choice/segment2");
    let always = (Key::Console, Value::Allow, on(lab.vm("vm-agentbox")));
    lab.wait_saved("Always", |m| rules_are(&m.policy.rules, &[&always]));
    let console = |lab: &Lab| {
        lab.call(
            "console_screenshot",
            Key::Console,
            "vm-agentbox",
            Act::Nothing,
        )
    };
    ran(&lab.result(console(&lab)));
    lab.rt
        .wait_for("its call", |ui| shows_part(ui, "Look at the screen · Done"));

    reveal(&mut lab.rt, "inspector-scroll", "console-access-choice");
    lab.rt.click("console-access-choice/segment1");
    lab.rt
        .wait_for("the time left", |ui| shows(ui, "30 min left"));
    lab.wait_saved("nothing kept", |m| m.policy.rules.is_empty());
    ran(&lab.result(console(&lab)));
    reveal(&mut lab.rt, "inspector-scroll", "console-grant-end");
    lab.rt.click("console-grant-end");
    let agent = console(&lab);
    lab.asked();
    lab.rt.click("ask-deny-open");
    lab.rt.click("ask-deny");
    failed(&lab.result(agent));

    reveal(&mut lab.rt, "inspector-scroll", "agents-edit");
    lab.rt.click("agents-edit");
    lab.in_agents(|w| {
        assert!(row_shows(w, "permissions-top", "agentbox"));
        reveal(w, "permissions-settings", "rule-console");
        w.click("rule-console/segment3");
    });
    let deny = (Key::Console, Value::Deny, on(lab.vm("vm-agentbox")));
    lab.wait_saved("Deny", |m| rules_are(&m.policy.rules, &[&deny]));
    reveal(&mut lab.rt, "inspector-scroll", "console-access-choice");
    lab.rt.click("console-access-choice/segment0");
    let said = failed(&lab.result(console(&lab))).to_owned();
    assert!(said.contains("a rule on agentbox blocks it"), "{said}");
}

/// A connection row's menu sets its Agent access. Read only there blocks; YOLO beats it until
/// turned off, and the menu and Permissions both say so. Under Full access its consoles run
/// unasked, unless a machine's console access is Off, which asks. Same as everywhere drops
/// the connection's own mode.
#[test]
fn a_connections_menu_sets_its_agent_access_and_yolo_overrides_it() {
    let mut lab = Lab::new(WAIT, "");
    let conn = lab.conn;
    agent_access(&mut lab.rt, conn, "read-only");
    let mode =
        move |m: &crate::config::mcp::Settings| m.policy.connection_modes.get(&conn).copied();
    lab.wait_saved("Read only", |m| mode(m) == Some(Mode::ReadOnly));
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    let said = failed(&lab.result(agent)).to_owned();
    assert!(said.contains("Demo lab's mode is Read only"), "{said}");

    lab.open_agents(1);
    lab.in_agents(|w| w.click("perm-yolo"));
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    ran(&lab.result(agent));
    lab.in_agents(|w| {
        w.click(&format!("place/{}", conn.0));
        assert!(w.find("yolo-overrides").is_some());
    });
    open_menu(&mut lab.rt, conn);
    assert!(shows(&lab.rt, "YOLO overrides these until baud quits"));
    lab.rt.click("agent-access/full");
    lab.wait_saved("Full access", |m| mode(m) == Some(Mode::Full));
    lab.in_agents(|w| {
        w.click("place/everywhere");
        w.click("perm-yolo");
    });

    let console = |lab: &Lab| {
        lab.call(
            "console_screenshot",
            Key::Console,
            "vm-agentbox",
            Act::Nothing,
        )
    };
    ran(&lab.result(console(&lab)));
    lab.rt.state.mcp.settings.enabled = true;
    crate::workflows::select_vm(&mut lab.rt, &*lab.mock, "agentbox");
    lab.rt
        .wait_for("the section", |ui| ui.find("agents-section").is_some());
    assert!(row_shows(
        &lab.rt,
        "agents-section",
        "Full access (Demo lab)"
    ));
    reveal(&mut lab.rt, "inspector-scroll", "console-access-choice");
    lab.rt.click("console-access-choice/segment0");
    let off = (Key::Console, Value::Ask, on(lab.vm("vm-agentbox")));
    lab.wait_saved("Off: asks", |m| rules_are(&m.policy.rules, &[&off]));
    // Agents is in front: the ask is its card there.
    let agent = console(&lab);
    lab.in_agents(|w| w.click("agents-tab/segment0"));
    lab.wait_in_agents("its card", |w| w.find("ask-deny-open").is_some());
    lab.in_agents(|w| {
        assert!(
            shows(w, "A rule on agentbox asks first."),
            "the rule, not the mode"
        );
        w.click("ask-deny-open");
        w.click("ask-deny");
    });
    failed(&lab.result(agent));

    agent_access(&mut lab.rt, conn, "same");
    lab.wait_saved("its own mode gone", |m| mode(m).is_none());
}

/// An Allow ▾ rule that can't be written holds until baud quits: a notice says so, and
/// Permissions marks it "Not saved". Saving the port works but doesn't keep the rule, so the
/// mark stays.
#[test]
fn a_rule_that_cant_be_saved_holds_and_says_so() {
    // baud reads an inline table here but can't write a mode into it; the port it can.
    let mut lab = Lab::new(WAIT, "[mcp]\nconnection_modes = {}\n");
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    lab.asked();
    allow_menu(&mut lab.rt);
    lab.rt.click("allow/Everywhere");
    ran(&lab.result(agent));
    lab.rt.wait_for("the notice", |ui| {
        shows_part(ui, "Couldn't save the settings for agents")
    });
    let agent = lab.call("vm_power", POWER_ON, "vm-pve-test", Act::Nothing);
    ran(&lab.result(agent));
    lab.open_agents(1);
    lab.wait_in_agents("the mark", |w| row_shows(w, "perm/power_on", "Not saved"));
    lab.in_agents(|w| assert!(!row_shows(w, "perm/power_off", "Not saved")));

    lab.in_agents(|w| {
        w.click("agents-tab/segment2");
        type_in(w, "setup-port", "2290");
        w.key(KeyEvent::from(Press::Enter));
        w.click("agents-tab/segment1");
    });
    lab.wait_saved("the port", |m| m.port == 2290);
    lab.in_agents(|w| {
        reveal(w, "permissions-settings", "rule-power_off");
        w.click("rule-power_off/segment3");
    });
    lab.wait_in_agents("its mark", |w| row_shows(w, "perm/power_off", "Not saved"));
    lab.in_agents(|w| assert!(row_shows(w, "perm/power_on", "Not saved")));
}

/// A setting for agents baud can't read starts them at Read only everywhere, though the file
/// gives the connection Full access and allows power-ons everywhere: a mistyped Deny never
/// lets them do more. Setup says what it couldn't read, until the file is fixed.
#[test]
fn an_unreadable_setting_starts_agents_at_read_only_and_setup_says_why() {
    let mcp = "[mcp.connection_modes]\n\"{conn}\" = \"full\"\n\n[[mcp.rule]]\nkey = \"power_onn\"\nvalue = \"deny\"\nscope = \"all\"\n\n[[mcp.rule]]\nkey = \"power_on\"\nvalue = \"allow\"\nscope = \"all\"\n";
    let mut lab = Lab::new(WAIT, mcp);
    lab.open_agents(2);
    lab.wait_in_agents("the note", |w| {
        shows_part(w, "Agents are Read only until")
            && shows_part(
                w,
                "mcp.rule 1: its key, value or scope isn't one baud knows",
            )
    });
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Power(PowerOp::On));
    let said = failed(&lab.result(agent)).to_owned();
    assert!(said.contains("the mode everywhere is Read only"), "{said}");
}
