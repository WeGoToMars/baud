//! Setup's agents: each one's setup, copied with the token and shown with it masked, and the
//! copy button's check. A real client connecting with what it copies. Calls before the first,
//! and the header's link to the server.

use rune::{Key as Press, KeyEvent, Mods, Runtime};
use serde_json::json;

use super::{
    Act, Lab, POWER_ON, WAIT, call_tool, click_text, free_ports, ran, refused, shows, shows_part,
    type_in,
};
use crate::State;
use crate::testing::node;

/// The token as Setup's field shows it.
const MASK: &str = "••••••••";

/// Setup's copy buttons for each agent, in the picker's order.
const AGENTS: [&str; 5] = [
    "copy/ClaudeCode",
    "copy/Codex",
    "copy/Antigravity",
    "copy/OpenCode",
    "copy/Json",
];

/// Picks the agent whose copy button is `key` in Setup's picker, unless it's the token's.
pub(super) fn pick(lab: &mut Lab, key: &str) {
    if let Some(i) = AGENTS.iter().position(|a| *a == key) {
        lab.in_agents(|w| w.click(&format!("setup-agent/segment{i}")));
    }
}

/// What Setup's field shows.
fn field(w: &Runtime<State>) -> String {
    let shown = (w.elements().into_iter())
        .find(|e| !e.exiting && e.path.contains("setup-command") && e.text.is_some());
    shown.and_then(|e| e.text).expect("Setup's field")
}

/// What the button keyed `key` is called: Copy, or Copied while it shows its check.
fn called(w: &Runtime<State>, key: &str) -> String {
    node(w, key)["name"].as_str().unwrap_or_default().to_owned()
}

/// Presses ⌘ and `c`.
fn command(w: &mut Runtime<State>, c: char) {
    let mods = Mods {
        cmd: true,
        ..Mods::default()
    };
    w.key(KeyEvent {
        key: Press::Command(c),
        mods,
    });
}

/// Each agent picked in Setup copies its setup with the real token and the server's address,
/// and the field shows the same with the token masked: nothing in the window shows the token.
/// Its button turns into a check, which turns back, moving, after a while or when another
/// agent is picked. ⌘C in the field copies the real setup too, never the mask, and leaves the
/// selection as it was.
#[test]
fn each_agent_copies_its_setup_and_the_field_masks_the_token() {
    let [port, _] = free_ports();
    let mut lab = Lab::new(WAIT, &format!("[mcp]\nport = {port}\n"));
    let clipboard = rune::clipboard::memory();
    lab.open_agents(2);
    let token = lab.copy(&clipboard, "copy/Token");
    let url = format!("http://127.0.0.1:{port}/mcp");
    let bearer = format!("Bearer {token}");
    let mut copied = Vec::new();
    for key in AGENTS {
        pick(&mut lab, key);
        assert_eq!(lab.in_agents(|w| called(w, key)), "Copy", "{key}");
        let setup = lab.copy(&clipboard, key);
        assert!(setup.contains(&url) && setup.contains(&bearer), "{setup}");
        lab.in_agents(|w| {
            assert_eq!(called(w, key), "Copied");
            assert_eq!(field(w), setup.replace(&token, MASK).trim_end());
            assert!(!shows_part(w, &token), "{key} shows the token");
        });
        copied.push(setup);
    }
    let agy = format!("agy mcp add --header \"Authorization: {bearer}\" baud {url}");
    assert_eq!(copied[2], agy);
    let opencode =
        format!("opencode mcp add --global --url {url} --header \"Authorization={bearer}\" baud");
    assert_eq!(copied[3], opencode);

    lab.in_agents(|w| {
        // Frame by frame, so the return's motion is still running when it's seen.
        let mut waited = 0.0;
        while called(w, "copy/Json") == "Copied" && waited < 2.0 {
            w.frame(1.0 / 60.0);
            waited += 1.0 / 60.0;
        }
        assert_eq!(called(w, "copy/Json"), "Copy", "the check turned back");
        let copy = (w.elements().into_iter()).find(|e| e.key.as_deref() == Some("copy"));
        assert!(copy.is_some_and(|e| e.opacity < 1.0), "and moved as it did");
        clipboard.set_text("before");
        w.click("setup-command");
        command(w, 'a');
        command(w, 'c');
        w.frame(0.0);
        let edit = &w.state.mcp.window.setup;
        let selected = (edit.anchor.min(edit.focus), edit.anchor.max(edit.focus));
        assert_eq!(selected, (0, edit.text.len()), "the selection stays");
    });
    assert_eq!(*clipboard.text().unwrap(), copied[4], "the real setup");
    assert_eq!(lab.in_agents(|w| called(w, "copy/Json")), "Copied");
}

/// Until the first call, Calls says what it takes for one to show, as the server is off or
/// on, and links to Setup. The header's link turns the server on. Once a call came, the list
/// says when the search matches none, and the details to pick one.
#[test]
fn calls_say_what_to_do_until_the_first() {
    let [port, _] = free_ports();
    let full = "\n[mcp.connection_modes]\n\"{conn}\" = \"full\"\n";
    let mut lab = Lab::new(WAIT, &format!("[mcp]\nport = {port}\n{full}"));
    lab.open_agents(0);
    lab.wait_in_agents("Calls while the server is off", |w| {
        shows(w, "No calls yet")
            && shows(w, "Turn the agent server on, then connect an agent.")
            && shows(w, "Agent server off")
    });
    lab.in_agents(|w| w.click("agents-server"));
    lab.wait_in_agents("Calls while the server is on", |w| {
        shows(w, "When an agent calls baud, its calls show here.")
            && shows(w, &format!("On at 127.0.0.1:{port}"))
    });
    lab.wait_saved("on", |m| m.enabled);
    lab.in_agents(|w| w.click("calls-setup"));
    lab.in_agents(|w| assert!(w.find("setup-server").is_some(), "Setup"));

    lab.in_agents(|w| w.click("agents-tab/segment0"));
    let agent = lab.call("vm_power", POWER_ON, "vm-agentbox", Act::Nothing);
    ran(&lab.result(agent));
    lab.wait_in_agents("the call", |w| {
        !shows(w, "No calls yet") && shows(w, "Select a call to see what it did.")
    });
    lab.in_agents(|w| type_in(w, "calls-search", "nothing like it"));
    lab.in_agents(|w| assert!(shows(w, "No calls match.")));
}

/// Setup starts the server on the port typed there, and what it copies sets up real MCP
/// clients. A client's calls show in Calls and among Setup's clients, a read titled by what it
/// did and the machine it read, never the tool's name. The server moves with the port and stops
/// when switched off, and each change is kept for the next launch.
#[test]
fn an_agent_connects_with_what_setup_copies() {
    let [first, second] = free_ports();
    let mut lab = Lab::new(WAIT, "");
    let clipboard = rune::clipboard::memory();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    lab.open_agents(2);
    lab.in_agents(|w| {
        type_in(w, "setup-port", &first.to_string());
        w.key(KeyEvent::from(Press::Enter));
        w.click("setup-server");
    });
    let listening = |port: u16| format!("On at 127.0.0.1:{port}");
    lab.wait_in_agents("the server", |w| shows(w, &listening(first)));
    lab.wait_saved("on, and its port", |m| m.enabled && m.port == first);

    let setup = lab.copy(&clipboard, "copy/Json");
    let listed = call_tool(&mut lab, &tokio, &setup, "connection_list", json!({}));
    assert_eq!(listed["connections"][0]["name"], "Demo lab");
    lab.wait_in_agents("the client", |w| {
        shows(w, "Workflow agent  List connections")
    });

    // Each client's setup names the same server and token.
    let url = format!("http://127.0.0.1:{first}/mcp");
    let token = lab.copy(&clipboard, "copy/Token");
    let bearer = format!("Bearer {token}");
    assert!(setup.contains(&bearer), "{setup}");
    let claude = lab.copy(&clipboard, "copy/ClaudeCode");
    assert_eq!(
        claude,
        format!("claude mcp add --transport http baud {url} --header \"Authorization: {bearer}\"")
    );
    let codex: toml_edit::DocumentMut = lab.copy(&clipboard, "copy/Codex").parse().unwrap();
    let codex = &codex["mcp_servers"]["baud"];
    assert_eq!(codex["url"].as_str(), Some(url.as_str()));
    assert_eq!(
        codex["http_headers"]["Authorization"].as_str(),
        Some(bearer.as_str())
    );
    let approval = codex["default_tools_approval_mode"].as_str();
    assert_eq!(approval, Some("approve"), "baud asks the owner");

    lab.in_agents(|w| w.click("agents-tab/segment0"));
    lab.wait_in_agents("the call", |w| {
        shows(w, "Done · Workflow agent · Always runs")
    });
    lab.in_agents(|w| {
        w.click("agents-tab/segment2");
        type_in(w, "setup-port", &second.to_string());
        w.key(KeyEvent::from(Press::Enter));
    });
    lab.wait_in_agents("the server moved", |w| shows(w, &listening(second)));
    lab.wait_saved("the new port", |m| m.port == second);
    assert!(refused(first));
    let setup = lab.copy(&clipboard, "copy/Json");
    let got = call_tool(
        &mut lab,
        &tokio,
        &setup,
        "vm_get",
        json!({"vm": "agentbox"}),
    );
    assert_eq!(got.get("errors"), None, "{got}");
    lab.in_agents(|w| w.click("agents-tab/segment0"));
    lab.wait_in_agents("both calls, each a read", |w| {
        let reads = w
            .elements()
            .into_iter()
            .filter(|e| e.text.as_deref() == Some("Done · Workflow agent · Always runs"));
        shows(w, "Read details · agentbox") && reads.count() == 2
    });
    lab.in_agents(|w| click_text(w, "Read details · agentbox"));
    lab.in_agents(|w| {
        assert!(w.find("call-more").is_some(), "its details");
        assert!(!shows_part(w, "vm_get") && !shows_part(w, "connection_list"));
    });

    lab.in_agents(|w| w.click("agents-server"));
    lab.wait_in_agents("the server off", |w| shows(w, "Agent server off"));
    lab.wait_saved("off", |m| !m.enabled);
    assert!(refused(second));
}
