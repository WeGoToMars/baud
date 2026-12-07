//! The owner and agents: asks in the main window and in Agents, Calls, Setup and the sidebar's
//! Agents row. An agent's call that needs leave is played as a served tool makes one
//! (`mcp::testing`); where Setup starts the server, a real MCP client connects over loopback.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use baud_core::mock::MockProvider;
use baud_core::{
    ConnectionId, GuestAgentState, ObjectKind, ObjectRef, PowerOp, PowerState, Provider,
};
use baud_engine::Command;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    ProtocolVersion,
};
use rmcp::service::{ClientLifecycleMode, serve_client_with_lifecycle};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rune::clipboard::MemoryClipboard;
use rune::{Key as Press, KeyEvent, Mods, Runtime};
use serde_json::{Value, json};

use super::shows;
use crate::State;
use crate::agents::KEY;
use crate::mcp::permit::STOPPED;
use crate::mcp::policy::{Key, Mode, Scope};
use crate::mcp::testing::{Act, Agent, Agents, failed, ran, text};
use crate::testing::{Rt, SIZE, WAIT, demo, node, states};

mod permissions;
mod setup;

const POWER_ON: Key = Key::Power(PowerOp::On);

/// The demo app with everyone's machines listed, and the agent server's parts. What agents
/// may do is read at launch from its own connections file.
struct Lab {
    rt: Rt,
    mock: Arc<MockProvider>,
    agents: Agents,
    conn: ConnectionId,
    file: PathBuf,
    _dir: tempfile::TempDir,
}

impl Lab {
    /// The lab, its asks waiting `wait` for the owner, its file holding `mcp` (`{conn}`
    /// stands for the demo connection's id).
    fn new(wait: Duration, mcp: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("connections.toml");
        let (mut rt, mock) = demo(SIZE);
        rt.pump_until("the demo connection", |s| !s.app.connections.is_empty());
        let conn = rt.state.app.connections[0].id;
        if !mcp.is_empty() {
            std::fs::write(&file, mcp.replace("{conn}", &conn.0.to_string())).unwrap();
        }
        rt.state.mcp.settings = crate::config::load_from(&file).mcp;
        rt.state.dispatch(Command::ShowAllVms(true));
        rt.pump_until("everyone's machines", |s| s.app.vms().len() == 6);
        let agents = Agents::new(&mut rt, wait);
        Self {
            rt,
            mock,
            agents,
            conn,
            file,
            _dir: dir,
        }
    }

    fn vm(&self, id: &str) -> ObjectRef {
        ObjectRef::new(self.conn, ObjectKind::Vm, id)
    }

    fn call(&self, tool: &'static str, key: Key, vm: &str, act: Act) -> Agent {
        let args = json!({"vm": vm});
        self.agents.call(tool, args, key, &self.vm(vm), act)
    }

    #[track_caller]
    fn result(&mut self, agent: Agent) -> CallToolResult {
        self.agents.result(&mut self.rt, agent)
    }

    /// Waits until the provider says `vm`'s power is `power`.
    #[track_caller]
    fn wait_power(&mut self, vm: &str, power: PowerState) {
        let (mock, vm) = (self.mock.clone(), self.vm(vm));
        let now = move || {
            let vms = futures::executor::block_on(mock.list_vms(true)).unwrap();
            vms.into_iter().find(|v| v.r#ref == vm).unwrap().power
        };
        self.rt
            .pump_until("the provider's power state", |_| now() == power);
    }

    /// Waits until the connections file says what `saved` looks for.
    #[track_caller]
    fn wait_saved(&mut self, what: &str, saved: impl Fn(&crate::config::mcp::Settings) -> bool) {
        let file = self.file.clone();
        self.rt
            .pump_until(what, |_| saved(&crate::config::load_from(&file).mcp));
    }

    /// Waits for an ask's dialog over the main window.
    #[track_caller]
    fn asked(&mut self) {
        self.rt
            .wait_for("the ask's dialog", |ui| ui.find("ask-approve").is_some());
    }

    /// Opens Agents from the sidebar's row, on tab `tab` (0 Calls, 1 Permissions, 2 Setup).
    fn open_agents(&mut self, tab: usize) {
        self.rt.click("agents-row");
        self.in_agents(|w| w.click(&format!("agents-tab/segment{tab}")));
    }

    /// Runs `f` in the Agents window, drawn before and after.
    fn in_agents<R>(&mut self, f: impl FnOnce(&mut Runtime<State>) -> R) -> R {
        let done = self.rt.with_window(KEY, |w| {
            w.frame(0.0);
            let r = f(w);
            w.frame(0.0);
            r
        });
        done.expect("the Agents window")
    }

    /// Runs the app until the Agents window shows what `shown` looks for.
    #[track_caller]
    fn wait_in_agents(&mut self, what: &str, shown: impl Fn(&Runtime<State>) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !self.in_agents(|w| shown(w)) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
            self.rt.frame(1.0 / 60.0);
        }
    }

    /// Picks `mode` everywhere in Permissions, and waits for the file to keep it.
    #[track_caller]
    fn mode_everywhere(&mut self, mode: Mode) {
        let i = Mode::ALL.iter().position(|&m| m == mode).unwrap();
        self.in_agents(|w| {
            w.click("agents-tab/segment1");
            w.click("place/everywhere");
            let item = format!("mode/items/item{i}");
            reveal(w, "permissions-settings", &item);
            w.click(&item);
        });
        self.wait_saved("the mode", |m| m.policy.mode == mode);
    }

    /// Presses Setup's copy button `key`, its agent picked, and returns what it copied.
    fn copy(&mut self, clipboard: &MemoryClipboard, key: &str) -> String {
        setup::pick(self, key);
        self.wait_in_agents("the token, read", |w| {
            !states(w, key).iter().any(|s| s == "disabled")
        });
        self.in_agents(|w| {
            w.use_clipboard(clipboard);
            w.click(key);
        });
        clipboard.text().map(|t| t.to_string()).unwrap_or_default()
    }
}

/// Whether an element's text has `part` in it.
fn shows_part(ui: &Runtime<State>, part: &str) -> bool {
    (ui.elements().iter())
        .any(|e| !e.exiting && e.text.as_deref().is_some_and(|t| t.contains(part)))
}

/// Scrolls `scroller` with the wheel, as the owner would, until `key` is inside it.
#[track_caller]
fn reveal(ui: &mut Runtime<State>, scroller: &str, key: &str) {
    for _ in 0..60 {
        let (Some((area, _)), Some((it, _))) = (ui.presented(scroller), ui.presented(key)) else {
            panic!("{key} in {scroller}");
        };
        if it[1] >= area[1] && it[1] + it[3] <= area[1] + area[3] {
            return;
        }
        let dy = if it[1] < area[1] { 120.0 } else { -120.0 };
        ui.wheel(area[0] + area[2] / 2.0, area[1] + area[3] / 2.0, dy);
        for _ in 0..4 {
            ui.frame(1.0 / 60.0);
        }
    }
    panic!("couldn't scroll {key} into {scroller}");
}

/// Clicks the first element showing exactly `text`.
fn click_text(ui: &mut Runtime<State>, text: &str) {
    let found = (ui.elements().into_iter()).find(|e| !e.exiting && e.text.as_deref() == Some(text));
    ui.click(&found.unwrap_or_else(|| panic!("{text} shows")).path);
}

/// Types `text` into the field `key`, in place of what it holds.
fn type_in(ui: &mut Runtime<State>, key: &str, text: &str) {
    ui.click(key);
    let all = Mods {
        cmd: true,
        ..Mods::default()
    };
    ui.key(KeyEvent {
        key: Press::Command('a'),
        mods: all,
    });
    for ch in text.chars() {
        ui.key(KeyEvent::from(Press::Text(ch.into())));
    }
    ui.frame(0.0);
}

/// Opens, or closes, the shown ask's Allow ▾ menu.
fn allow_menu(ui: &mut Runtime<State>) {
    let trigger = (ui.elements().into_iter())
        .find(|e| e.path.contains("ask-allow%2F") && e.path.ends_with("-trigger"))
        .expect("Allow ▾");
    ui.click(&trigger.path);
    ui.frame(0.0);
}

/// Two loopback ports nothing listens on now.
fn free_ports() -> [u16; 2] {
    let bind = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (a, b) = (bind(), bind());
    [a, b].map(|l| l.local_addr().unwrap().port())
}

fn refused(port: u16) -> bool {
    std::net::TcpStream::connect(("127.0.0.1", port)).is_err()
}

/// Calls `tool` with `args` as an MCP client set up from `setup`, an `mcp.json`, and returns
/// what it got. The app runs meanwhile, for the hops the call makes.
fn call_tool(
    lab: &mut Lab,
    tokio: &tokio::runtime::Runtime,
    setup: &str,
    tool: &'static str,
    args: Value,
) -> Value {
    let setup: Value = serde_json::from_str(setup).unwrap();
    let baud = &setup["mcpServers"]["baud"];
    let url = baud["url"].as_str().unwrap();
    let auth = baud["headers"]["Authorization"].as_str().unwrap();
    let token = auth.strip_prefix("Bearer ").unwrap().to_owned();
    let config = StreamableHttpClientTransportConfig::with_uri(url).auth_header(token);
    let me = Implementation::new("Workflow agent", "1");
    let info = ClientConfig::new(ClientCapabilities::default(), me);
    let lifecycle = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    let args = args.as_object().unwrap().clone();
    let call = tokio.spawn(async move {
        let transport = StreamableHttpClientTransport::from_config(config);
        let client = serve_client_with_lifecycle(info, transport, lifecycle).await;
        let client = client.expect("the client connects");
        let call = CallToolRequestParams::new(tool).with_arguments(args);
        client.call_tool(call).await.expect("an answer")
    });
    lab.rt
        .pump_until("the agent's answer", |_| call.is_finished());
    let got = tokio.block_on(call).unwrap();
    serde_json::from_str(text(&got)).unwrap()
}

/// Setup starts the server on the port typed there, and what it copies sets up real MCP
/// clients. A client's calls show in Calls and among Setup's clients. The server moves with
/// the port and stops when switched off, and each change is kept for the next launch.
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
        shows(w, "Workflow agent  connection_list")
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
        shows(w, "vm_get") && reads.count() == 2
    });

    lab.in_agents(|w| w.click("agents-server"));
    lab.wait_in_agents("the server off", |w| shows(w, "Agent server off"));
    lab.wait_saved("off", |m| !m.enabled);
    assert!(refused(second));
}

/// Switching the server off, or resetting its token, withdraws what agents asked (even an ask
/// no call waits on any more) and stops their running calls. The token is made once, kept in
/// the keychain, and replaced there by a reset.
#[test]
fn switching_off_or_resetting_the_token_ends_asks_and_calls() {
    let [port, _] = free_ports();
    let mut lab = Lab::new(
        Duration::from_millis(300),
        &format!("[mcp]\nport = {port}\n"),
    );
    let clipboard = rune::clipboard::memory();
    lab.open_agents(2);
    let old = lab.copy(&clipboard, "copy/Token");
    // The headless runtime made `Credentials::system()` Rune's in-memory store.
    let store = rune::credentials::Credentials::system();
    assert!(!store.is_persistent(), "never the OS keychain");
    let kept = || store.read("baud/mcp").unwrap().map(|c| c.secret().to_vec());
    assert_eq!(kept(), Some(old.clone().into_bytes()), "made and kept");
    lab.in_agents(|w| w.click("setup-server"));
    let on = format!("On at 127.0.0.1:{port}");
    lab.wait_in_agents("the server", |w| shows(w, &on));

    // An ask left for the agent's repeat, and a call that runs under Full access.
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    let left: Value = serde_json::from_str(text(&lab.result(agent))).unwrap();
    assert_eq!(left["state"], "waiting_for_owner");
    lab.mode_everywhere(Mode::Full);
    let running = lab.call("vm_power", POWER_ON, "vm-agentbox", Act::Hang);
    lab.in_agents(|w| w.click("agents-tab/segment0"));
    lab.wait_in_agents("the card and the running call", |w| {
        w.find("ask-approve").is_some() && shows_part(w, "Running · Test agent")
    });
    lab.in_agents(|w| {
        w.click("agents-tab/segment2");
        w.click("setup-server");
    });
    failed(&lab.result(running));
    lab.in_agents(|w| w.click("agents-tab/segment0"));
    lab.wait_in_agents("both ended", |w| {
        w.find("ask-approve").is_none() && shows_part(w, "Stopped · Test agent")
    });

    lab.mode_everywhere(Mode::Ask);
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    lab.result(agent);
    lab.in_agents(|w| w.click("agents-tab/segment0"));
    lab.wait_in_agents("its card", |w| w.find("ask-approve").is_some());
    lab.in_agents(|w| {
        w.click("agents-tab/segment2");
        w.click("setup-reset");
        w.click("agents-tab/segment0");
    });
    lab.wait_in_agents("the card withdrawn", |w| w.find("ask-approve").is_none());
    lab.in_agents(|w| w.click("agents-tab/segment2"));
    let deadline = Instant::now() + WAIT;
    let new = loop {
        let token = lab.copy(&clipboard, "copy/Token");
        if token != old {
            break token;
        }
        assert!(Instant::now() < deadline, "a new token");
        lab.rt.frame(1.0 / 60.0);
    };
    assert_eq!(
        kept(),
        Some(new.into_bytes()),
        "the keychain has the new one"
    );
}

/// Under Ask every time a call asks in a dialog over the main window, and the sidebar counts
/// it. Deny… sends the agent the owner's reason and the provider nothing. Allow ▾ on the
/// connection runs the call and saves a rule, under which the next call there runs unasked.
#[test]
fn the_owner_denies_with_a_reason_then_allows_on_the_connection() {
    let mut lab = Lab::new(WAIT, "");
    let power_on = Act::Power(PowerOp::On);
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", power_on);
    lab.asked();
    let dialog = node(&lab.rt, "agent-ask-dialog").to_string();
    assert!(
        dialog.contains("Test agent asks to power on · pfsense-edge"),
        "{dialog}"
    );
    assert!(shows(
        &lab.rt,
        "Asks because the mode everywhere is Ask every time."
    ));
    lab.rt
        .wait_for("the sidebar to count the waiting ask", |ui| {
            shows(ui, "1 waiting")
        });
    lab.rt.click("ask-deny-open");
    type_in(&mut lab.rt, "ask-reason", "Not during the exam");
    lab.rt.click("ask-deny");
    assert_eq!(
        failed(&lab.result(agent)),
        "The owner denied this and said “Not during the exam”"
    );
    lab.rt
        .wait_for("the denied ask to leave the dialog and sidebar", |ui| {
            ui.find("ask-approve").is_none() && !shows(ui, "1 waiting")
        });
    crate::testing::busy(&mut lab.rt, 0.3, |_| {});
    lab.wait_power("vm-pfsense", PowerState::Off);

    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", power_on);
    lab.asked();
    allow_menu(&mut lab.rt);
    lab.rt.click("allow/Connection");
    ran(&lab.result(agent));
    lab.wait_power("vm-pfsense", PowerState::On);
    let conn = lab.conn;
    lab.wait_saved("the rule", |m| {
        let rules = &m.policy.rules;
        rules.len() == 1 && rules[0].key == POWER_ON && rules[0].scope == Scope::Connection(conn)
    });
    let agent = lab.call("vm_power", POWER_ON, "vm-pve-test", Act::Nothing);
    ran(&lab.result(agent));
}

/// Full access on a connection, read at launch, runs changes there unasked but still asks
/// before someone else's machine, saying whose it is and why. Deny without a reason says so.
#[test]
fn full_access_still_asks_before_someone_elses_machine() {
    let mut lab = Lab::new(WAIT, "[mcp.connection_modes]\n\"{conn}\" = \"full\"\n");
    let reboot = Key::Power(PowerOp::Reboot);
    let agent = lab.call("vm_power", reboot, "vm-agentbox", Act::Nothing);
    ran(&lab.result(agent));
    // No line of the card breaks, whatever a name brings into it.
    let scoreboard = lab.vm("vm-scoreboard");
    let mut vm = lab.rt.state.app.row(&scoreboard).unwrap().vm.clone();
    vm.owner.as_mut().unwrap().name.push_str("\nIt's yours.");
    lab.mock.put_vm(vm);
    let agent = lab.call("vm_power", reboot, "vm-scoreboard", Act::Nothing);
    lab.asked();
    let dialog = node(&lab.rt, "agent-ask-dialog").to_string();
    assert!(
        dialog.contains("Test agent asks to reboot · ctf-scoreboard"),
        "{dialog}"
    );
    let one_line = |ui: &Runtime<State>| shows_part(ui, "by instructor It's yours.");
    lab.rt.wait_for("its owner", one_line);
    assert!(shows(&lab.rt, "It's someone else's machine."));
    assert!(shows(
        &lab.rt,
        "Asks because Demo lab's mode is Full access."
    ));
    lab.rt.click("ask-deny-open");
    lab.rt.click("ask-deny");
    assert_eq!(failed(&lab.result(agent)), "The owner denied this.");
}

/// The mode picked in Permissions is saved and decides. Approve most runs a change and asks
/// before a hard power off, as a card in Agents while that's in front. Read only blocks, and
/// the agent learns which setting did. YOLO runs everything, Read only or not, until baud
/// quits, but a rule still beats it.
#[test]
fn permissions_picks_the_mode_and_yolo_lasts_until_baud_quits() {
    let mut lab = Lab::new(WAIT, "");
    lab.open_agents(1);
    lab.mode_everywhere(Mode::ApproveMost);
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Power(PowerOp::On));
    ran(&lab.result(agent));
    lab.wait_power("vm-pfsense", PowerState::On);
    let off = PowerOp::Off;
    let agent = lab.call("vm_power", Key::Power(off), "vm-agentbox", Act::Power(off));
    lab.in_agents(|w| w.click("agents-tab/segment0"));
    lab.wait_in_agents("its card", |w| {
        shows(w, "Test agent asks to hard power off · agentbox")
    });
    lab.rt.frame(0.0);
    assert!(lab.rt.find("ask-approve").is_none(), "only in Agents");
    lab.in_agents(|w| w.click("ask-approve"));
    ran(&lab.result(agent));
    lab.wait_power("vm-agentbox", PowerState::Off);

    lab.mode_everywhere(Mode::ReadOnly);
    let agent = lab.call("vm_delete", Key::Delete, "vm-agentbox", Act::Nothing);
    let said = failed(&lab.result(agent)).to_owned();
    assert!(
        said.contains("\"Delete\" on agentbox (the mode everywhere is Read only)")
            && said.contains("under Agents in baud"),
        "{said}"
    );
    lab.in_agents(|w| w.click("perm-yolo"));
    lab.wait_in_agents("the warning", |w| w.find("yolo-on").is_some());
    let agent = lab.call("vm_delete", Key::Delete, "vm-scoreboard", Act::Nothing);
    ran(&lab.result(agent));
    // A rule still beats it: Delete blocked everywhere.
    lab.in_agents(|w| {
        reveal(w, "permissions-settings", "rule-delete");
        w.click("rule-delete/segment3");
    });
    let agent = lab.call("vm_delete", Key::Delete, "vm-pve-test", Act::Nothing);
    let said = failed(&lab.result(agent)).to_owned();
    assert!(said.contains("a rule everywhere blocks it"), "{said}");
    // A save while it's on doesn't keep it: the next launch has the mode picked, and no YOLO.
    lab.mode_everywhere(Mode::Ask);
    let file = std::fs::read_to_string(&lab.file).unwrap();
    assert!(!file.to_lowercase().contains("yolo"), "{file}");
}

/// An ask waits behind another dialog, and the sidebar counts it meanwhile. Later puts it off
/// to Agents, where Stop ends the call and tells the agent. With Agents in front a new ask
/// shows only there, and the agent cancelling its call withdraws it.
#[test]
fn an_ask_waits_its_turn_moves_to_agents_and_ends_with_stop_or_cancel() {
    let mut lab = Lab::new(WAIT, "");
    lab.rt.click("conn/add");
    let agent = lab.call("vm_power", POWER_ON, "vm-pfsense", Act::Nothing);
    lab.rt.wait_for("the count", |ui| shows(ui, "1 waiting"));
    assert!(lab.rt.find("connect-cancel").is_some());
    assert!(
        lab.rt.find("ask-approve").is_none(),
        "behind Add connection"
    );
    lab.rt.click("connect-cancel");
    lab.asked();
    lab.rt.click("agent-ask-dialog/header/close");
    lab.rt.frame(0.0);
    assert!(lab.rt.find("ask-approve").is_none(), "put off");
    assert!(shows(&lab.rt, "1 waiting"));
    lab.open_agents(0);
    lab.wait_in_agents("its card", |w| w.find("ask-approve").is_some());
    lab.in_agents(|w| {
        click_text(w, "Power on · pfsense-edge");
        w.click("call-stop");
    });
    assert_eq!(failed(&lab.result(agent)), STOPPED);
    lab.wait_in_agents("the card gone", |w| w.find("ask-approve").is_none());

    let agent = lab.call("vm_power", POWER_ON, "vm-pve-test", Act::Nothing);
    lab.wait_in_agents("its card", |w| w.find("ask-approve").is_some());
    lab.rt.frame(0.0);
    assert!(lab.rt.find("ask-approve").is_none(), "only in Agents");
    agent.ct.cancel();
    failed(&lab.result(agent));
    lab.wait_in_agents("the card withdrawn", |w| {
        w.find("ask-approve").is_none()
            && w.elements()
                .iter()
                .filter(|e| {
                    e.text
                        .as_deref()
                        .is_some_and(|t| t.starts_with("Stopped · Test agent"))
                })
                .count()
                == 2
    });
}

/// An ask outlives the call's wait: the agent gets `waiting_for_owner`, which isn't an error,
/// and its repeat picks up the answer. Neither then waits in Calls, which shows the call with
/// its typed text masked, but the keys and modifiers pressed, how it was permitted, and the
/// screenshot it returned, which a click shows at full size.
#[test]
fn an_ask_waits_for_the_agents_repeat() {
    let mut lab = Lab::new(Duration::from_millis(300), "");
    let vm = lab.vm("vm-agentbox");
    let typed = json!([
        {"action": "type", "text": "hunter2"},
        {"action": "key", "text": "Return"},
        {"action": "left_click", "coordinate": [8, 8], "text": "shift"},
    ]);
    let args = json!({"vm": "agentbox", "screen": "1024x768", "actions": typed});
    let call = |lab: &Lab| {
        let args = args.clone();
        lab.agents
            .call("console_act", args, Key::Console, &vm, Act::Screenshot)
    };
    let first = call(&lab);
    lab.asked();
    let result = lab.result(first);
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let waiting: Value = serde_json::from_str(text(&result)).unwrap();
    assert_eq!(waiting["state"], "waiting_for_owner");
    lab.rt.frame(0.0);
    assert!(lab.rt.find("ask-approve").is_some(), "still asked");
    lab.rt.click("ask-approve");
    ran(&lab.result(call(&lab)));

    lab.open_agents(0);
    lab.in_agents(|w| click_text(w, "See and use the console · agentbox"));
    lab.wait_in_agents("its details", |w| shows(w, "Your answer"));
    lab.in_agents(|w| {
        assert!(shows_part(w, "•••• (7 characters)"));
        assert!(!shows_part(w, "hunter2") && !shows_part(w, "Waiting for"));
        assert!(shows_part(w, "\"Return\"") && shows_part(w, "\"shift\""));
    });
    lab.wait_in_agents("its screenshot", |w| w.find("call-shot/1").is_some());
    lab.in_agents(|w| reveal(w, "call-details", "call-shot/1"));
    lab.in_agents(|w| w.click("call-shot/1"));
    lab.wait_in_agents("it at full size", |w| w.find("call-shot-full").is_some());
    let again = lab.result(call(&lab));
    let again: Value = serde_json::from_str(text(&again)).unwrap();
    assert_eq!(again["state"], "waiting_for_owner");
    assert_ne!(
        again["ask"], waiting["ask"],
        "the first answer was consumed"
    );
}

/// A console ask's primary answer is 30 minutes: the next console call there runs unasked,
/// and it isn't saved. Allow once and Always on the machine are offered. Return answers
/// nothing, as the dialog may come up while the owner types into a console.
#[test]
fn thirty_minutes_of_console_access() {
    let mut lab = Lab::new(WAIT, "");
    let look = |lab: &Lab, vm: &str| lab.call("console_screenshot", Key::Console, vm, Act::Nothing);
    let agent = look(&lab, "vm-agentbox");
    lab.asked();
    lab.rt.key(KeyEvent::from(Press::Enter));
    crate::testing::busy(&mut lab.rt, 0.3, |_| {});
    let approve = node(&lab.rt, "ask-approve").to_string();
    assert!(approve.contains("Allow once"), "{approve}");
    allow_menu(&mut lab.rt);
    assert!(shows(&lab.rt, "Always on agentbox"));
    allow_menu(&mut lab.rt);
    lab.rt.click("ask-30-minutes");
    ran(&lab.result(agent));
    ran(&lab.result(look(&lab, "vm-agentbox")));
    // That machine's console only.
    let other = look(&lab, "vm-pfsense");
    lab.asked();
    lab.rt.click("ask-deny-open");
    lab.rt.click("ask-deny");
    failed(&lab.result(other));
    crate::testing::busy(&mut lab.rt, 0.3, |_| {});
    let saved = crate::config::load_from(&lab.file).mcp.policy.rules;
    assert!(saved.is_empty(), "{saved:?}");
}

/// The owner approves the machine they were asked about: one made again under its id while
/// the card showed gets nothing, whether baud saw it go or only read another identity for it,
/// and the agent learns why. A console is the case to watch, as no engine change refuses it.
/// Allow from now on ▾ on that call in Calls names the machine the call saw, so Permissions
/// doesn't show it set, and the next call on the one there now still asks.
#[test]
fn an_approval_doesnt_reach_a_machine_made_again() {
    let mut lab = Lab::new(WAIT, "");
    let agent = lab.call(
        "console_screenshot",
        Key::Console,
        "vm-pfsense",
        Act::Nothing,
    );
    lab.asked();
    let vm = lab.vm("vm-pfsense");
    let record = lab.rt.state.app.seen(&vm).record;
    let summary = lab.mock.remove_vm(&vm).unwrap();
    lab.rt.pump_until("it's gone", |s| s.app.row(&vm).is_none());
    lab.mock.put_vm(summary);
    lab.rt.pump_until("found again", |s| {
        s.app.seen(&vm).record.is_some_and(|r| Some(r) != record)
    });
    lab.rt.click("ask-approve");
    let refused = lab.result(agent);
    assert!(failed(&refused).contains("found again"), "{refused:?}");

    // Made again between two looks, so its row stays: the window, showing it, reads its
    // permissions again once its summary changes, and they carry another identity.
    super::select_vm(&mut lab.rt, &*lab.mock, "pfsense-edge");
    let agent = lab.call(
        "console_screenshot",
        Key::Console,
        "vm-pfsense",
        Act::Nothing,
    );
    lab.asked();
    let identity = lab.rt.state.app.seen(&vm).identity;
    assert!(identity.is_some());
    let mut summary = lab.mock.take_vm(&vm).unwrap();
    summary.agent = GuestAgentState::Running;
    lab.mock.put_vm(summary);
    lab.rt.pump_until("another identity", |s| {
        s.app
            .seen(&vm)
            .identity
            .is_some_and(|i| Some(i) != identity)
    });
    lab.rt.click("ask-approve");
    let refused = lab.result(agent);
    assert!(failed(&refused).contains("found again"), "{refused:?}");

    lab.open_agents(0);
    lab.in_agents(|w| {
        click_text(w, "See and use the console · pfsense-edge");
        w.click("call-allow-trigger");
    });
    lab.in_agents(|w| w.click("call-allow/Machine"));
    lab.wait_saved("the rule", |m| m.policy.rules.len() == 1);
    // That rule is the old machine's: Permissions doesn't show it set on this one.
    lab.in_agents(|w| w.click("agents-tab/segment1"));
    lab.in_agents(|w| {
        assert!(!shows_part(w, "set here"), "the old machine's rule");
        w.click("agents-tab/segment0");
    });
    let agent = lab.call(
        "console_screenshot",
        Key::Console,
        "vm-pfsense",
        Act::Nothing,
    );
    lab.wait_in_agents("its card", |w| w.find("ask-deny-open").is_some());
    lab.in_agents(|w| {
        w.click("ask-deny-open");
        w.click("ask-deny");
    });
    failed(&lab.result(agent));
}

/// Deleting a machine in baud, or removing its connection, takes what agents may do there
/// out of the connections file.
#[test]
fn deleting_a_machine_or_removing_its_connection_forgets_its_rules() {
    let rules = "[[mcp.rule]]\nkey = \"power_on\"\nvalue = \"allow\"\nscope = \"vm\"\n\
        connection = \"{conn}\"\nvm = \"vm-pve-test\"\nname = \"pve-test\"\n\n\
        [[mcp.rule]]\nkey = \"delete\"\nvalue = \"allow\"\nscope = \"connection\"\n\
        connection = \"{conn}\"\n";
    let mut lab = Lab::new(WAIT, rules);
    assert_eq!(lab.rt.state.mcp.settings.policy.rules.len(), 2);
    super::select_vm(&mut lab.rt, &*lab.mock, "pve-test");
    lab.rt.click("power-more-trigger");
    lab.rt.wait_for("Delete allowed", |ui| {
        ui.find("vm-delete").is_some() && !states(ui, "vm-delete").iter().any(|s| s == "disabled")
    });
    lab.rt.click("vm-delete");
    lab.rt
        .wait_for("the confirmation", |ui| ui.find("confirm-ok").is_some());
    lab.rt.click("confirm-ok");
    lab.wait_saved("only the connection's rule", |m| {
        m.policy.rules.iter().map(|r| r.key).eq([Key::Delete])
    });

    let row = format!("conn/{}", lab.conn.0);
    let (x, y) = lab.rt.find(&row).expect("the connection's row");
    lab.rt.pointer_move(x, y);
    lab.rt.frame(0.0);
    let close = (lab.rt.elements().into_iter())
        .find(|e| e.path.contains(&row.replace('/', "%2F")) && e.path.ends_with("/close"))
        .expect("the row's remove button");
    lab.rt.click(&close.path);
    lab.rt
        .wait_for("the confirmation", |ui| ui.find("confirm-ok").is_some());
    lab.rt.click("confirm-ok");
    lab.wait_saved("no rules", |m| m.policy.rules.is_empty());
}
