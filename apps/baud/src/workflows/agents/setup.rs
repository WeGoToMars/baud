//! Setup's agents: each one's setup, copied with the token and shown with it masked, and the
//! copy button's check. Calls before the first, and the header's link to the server.

use rune::{Key as Press, KeyEvent, Mods, Runtime};

use super::{Act, Lab, POWER_ON, WAIT, free_ports, ran, shows, shows_part, type_in};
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
/// agent is picked. ⌘C in the field copies the real setup too, never the mask.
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
