//! The agent server as clients see it: the real app, headless, on the demo provider, serving on
//! an ephemeral loopback port. rmcp's client plays the agent; requests a client wouldn't send
//! (a browser's Origin, a foreign Host, contradicting headers) are written by hand.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use baud_core::mock::{Call, MockProvider};
use baud_core::{ConnectionId, ObjectKind, ObjectRef, PowerOp};
use baud_engine::{AppState, Command, Engine, Seen};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    NumberOrString, ProgressNotificationParam, ProgressToken, ProtocolVersion, RequestMetaObject,
};
use rmcp::service::{
    ClientLifecycleMode, NotificationContext, RunningService, serve_client_with_lifecycle,
};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientHandler, RoleClient};
use rune::{QuitCleanupStatus, QuitReason, QuitResponse};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::asks::{Answer, AskState};
use super::bridge::{Bridge, Shared};
use super::policy::Mode;
use crate::testing::{Rt, SIZE, rt};

mod control;
pub(crate) mod lab;
mod provision;
mod read;

const TOKEN: &str = "test-token-5f1c0a9e";

/// How long a call waits for the owner here before telling the agent to call again.
const ASK_WAIT: Duration = Duration::from_millis(600);

/// The app serving the demo, and a runtime for clients.
pub(super) struct Served {
    pub(super) rt: Rt,
    pub(super) port: u16,
    pub(super) tokio: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

/// The app with a demo connection for each of `conns`, its agent server on `port` (0: any
/// free one), once their machines are listed.
fn serve_on(conns: &[ConnectionId], port: u16, token_file: Option<std::path::PathBuf>) -> Served {
    let engine = Engine::new();
    for &conn in conns {
        engine.add_provider(MockProvider::demo(conn));
    }
    serve_engine(engine, conns.len(), port, token_file)
}

/// The app on `engine`, serving once its `conns` connections are ready.
pub(super) fn serve_engine(
    engine: Engine,
    conns: usize,
    port: u16,
    token_file: Option<std::path::PathBuf>,
) -> Served {
    let mut rt = rt(Some(engine), SIZE);
    let dir = tempfile::tempdir().unwrap();
    let file = token_file.unwrap_or_else(|| private_file(dir.path().join("token"), TOKEN));
    rt.state.mcp.settings = crate::config::mcp::Settings {
        enabled: true,
        port,
        token_file: Some(file),
        ..Default::default()
    };
    let handle = rt.handle();
    // A call that asks the owner tells the agent to call again soon, not after 45 s.
    let redraw = handle.clone();
    let asks = super::asks::Asks::new(ASK_WAIT, move || redraw.update(|_, _| {}));
    rt.state.mcp.asks = Arc::new(asks);
    super::on_ready(&mut rt.state, handle);
    let listed = |s: &crate::State| {
        let ready = |c: &baud_engine::ConnectionView| c.status == baud_engine::ConnStatus::Ready;
        s.app.connections.len() == conns && s.app.connections.iter().all(ready)
    };
    rt.pump_until("the demo's machines", listed);
    let port = rt.state.mcp.port().expect("the server runs");
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    Served {
        rt,
        port,
        tokio,
        _dir: dir,
    }
}

fn serve(conns: &[ConnectionId]) -> Served {
    serve_on(conns, 0, None)
}

/// Writes `text` to `file`, which only its owner may read, as baud wants of a secret's file.
fn private_file(file: std::path::PathBuf, text: &str) -> std::path::PathBuf {
    std::fs::write(&file, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o600)).unwrap();
    }
    file
}

/// A client that records the progress it's sent.
#[derive(Clone, Default)]
pub(super) struct Progress(pub(super) Arc<Mutex<Vec<ProgressNotificationParam>>>);

impl ClientHandler for Progress {
    async fn on_progress(&self, p: ProgressNotificationParam, _: NotificationContext<RoleClient>) {
        self.0.lock().unwrap().push(p);
    }
}

pub(super) type Client<H = Progress> = RunningService<RoleClient, H>;

/// A client on 2026-07-28 (`server/discover`, no sessions).
pub(super) async fn client(port: u16, progress: Progress) -> Client {
    let lifecycle = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    connect(port, progress, lifecycle).await
}

async fn connect<H: ClientHandler>(port: u16, h: H, lifecycle: ClientLifecycleMode) -> Client<H> {
    let url = format!("http://127.0.0.1:{port}/mcp");
    let config = StreamableHttpClientTransportConfig::with_uri(url).auth_header(TOKEN);
    let transport = StreamableHttpClientTransport::from_config(config);
    let client = serve_client_with_lifecycle(h, transport, lifecycle);
    client.await.expect("the client connects")
}

pub(super) fn call_params(tool: &'static str, args: Value) -> CallToolRequestParams {
    CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone())
}

async fn call<H: ClientHandler>(
    client: &Client<H>,
    tool: &'static str,
    args: Value,
) -> CallToolResult {
    let result = client.call_tool(call_params(tool, args)).await;
    result.expect("the call is answered")
}

/// A result's answer: an object, as compact JSON in its only content block, with no
/// `structuredContent`.
#[track_caller]
pub(super) fn answer(result: &CallToolResult) -> Value {
    assert_eq!(result.is_error, Some(false), "{result:?}");
    assert_eq!(result.structured_content, None);
    let [block] = result.content.as_slice() else {
        panic!("one content block: {result:?}");
    };
    let text = &block.as_text().expect("a text block").text;
    assert!(!text.contains('\n'), "compact: {text}");
    let value: Value = serde_json::from_str(text).unwrap();
    assert!(value.is_object());
    value
}

/// A failed call's one sentence.
#[track_caller]
pub(super) fn error(result: &CallToolResult) -> String {
    assert_eq!(result.is_error, Some(true), "{result:?}");
    result.content[0]
        .as_text()
        .expect("a text block")
        .text
        .clone()
}

/// Posts `body` to `/mcp` by hand with the token, the loopback Host and `headers` (which may
/// replace them), and returns the status, the head and the body.
fn post(port: u16, headers: &[(&str, &str)], body: &str) -> (u16, String, String) {
    let auth = format!("Bearer {TOKEN}");
    let host = format!("127.0.0.1:{port}");
    let mut all = vec![("Authorization", auth.as_str()), ("Host", host.as_str())];
    all.retain(|(k, _)| !headers.iter().any(|(h, _)| h.eq_ignore_ascii_case(k)));
    all.extend(headers.iter().filter(|(_, v)| !v.is_empty()));
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nAccept: application/json, \
         text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in all {
        request += &format!("{k}: {v}\r\n");
    }
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(format!("{request}\r\n{body}").as_bytes())
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head.to_lowercase(), body.to_owned())
}

/// A 2026-07-28 request for `method` with `params`, as the body of a POST.
fn request(method: &str, params: Value) -> String {
    let mut params = params;
    let meta = &mut params["_meta"];
    meta["io.modelcontextprotocol/protocolVersion"] = json!("2026-07-28");
    meta["io.modelcontextprotocol/clientInfo"] = json!({"name": "test", "version": "1"});
    meta["io.modelcontextprotocol/clientCapabilities"] = json!({});
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string()
}

/// The JSON in a response body, chunked or not.
fn json_in(body: &str) -> Value {
    let (start, end) = (body.find('{').unwrap(), body.rfind('}').unwrap());
    serde_json::from_str(&body[start..=end]).unwrap()
}

const V2026: (&str, &str) = ("MCP-Protocol-Version", "2026-07-28");

#[test]
fn discovery_then_tools_then_a_call_on_2026_07_28() {
    let s = serve(&[ConnectionId::new()]);
    // Discovery offers the three versions baud serves, for a day, with its instructions.
    let discover = [V2026, ("Mcp-Method", "server/discover")];
    let (status, _, body) = post(s.port, &discover, &request("server/discover", json!({})));
    assert_eq!(status, 200, "{body}");
    let result = &json_in(&body)["result"];
    let versions = json!(["2026-07-28", "2025-11-25", "2025-06-18"]);
    assert_eq!(result["supportedVersions"], versions);
    assert_eq!(result["ttlMs"], 24 * 3600 * 1000);
    assert_eq!(result["instructions"], super::INSTRUCTIONS);

    s.tokio.block_on(async {
        let client = client(s.port, Progress::default()).await;
        let version = client.peer_info().unwrap().protocol_version.clone();
        assert_eq!(version, ProtocolVersion::V_2026_07_28);
        let tools = client.list_all_tools().await.unwrap();
        let mut names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
        names.sort();
        let served = [
            "activity_cancel",
            "activity_list",
            "connection_list",
            "connection_refresh",
            "console_act",
            "console_close",
            "console_screenshot",
            "group_change",
            "group_get",
            "iso_list",
            "iso_upload",
            "vm_create",
            "vm_create_options",
            "vm_delete",
            "vm_get",
            "vm_list",
            "vm_media",
            "vm_nic",
            "vm_power",
            "vm_set_boot",
            "vm_set_hardware",
            "vm_set_notes",
            "vm_snapshot",
            "wait_for",
        ];
        assert_eq!(names, served);
        // The instructions name only tools that are served.
        let named = super::INSTRUCTIONS.split('`').skip(1).step_by(2);
        let tool = |n: &&str| n.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
        let named: Vec<_> = named.filter(tool).collect();
        assert!(!named.is_empty() && named.iter().all(|n| names.contains(&n.to_string())));
        for tool in &tools {
            assert_eq!(tool.output_schema, None, "{}: content only", tool.name);
            // No `["string","null"]` types and no `uint` formats, which some clients refuse.
            let schema = serde_json::to_string(tool.input_schema.as_ref()).unwrap();
            assert!(!schema.contains(r#""null""#), "{schema}");
            assert!(!schema.contains(r#""uint"#), "{schema}");
            assert_eq!(tool.input_schema["type"], "object", "{schema}");
        }
        let vm_list = tools.iter().find(|t| t.name == "vm_list").unwrap();
        let limit = &vm_list.input_schema["properties"]["limit"];
        assert_eq!(
            (&limit["type"], &limit["maximum"]),
            (&json!("integer"), &json!(200))
        );

        let listed = answer(&call(&client, "connection_list", json!({})).await);
        assert_eq!(listed["scope"], "mine");
        let demo = &listed["connections"][0];
        assert_eq!(
            (&demo["name"], &demo["status"]),
            (&json!("Demo lab"), &json!("ready"))
        );
        assert_eq!(demo["machines"], 5, "{demo}");
    });
}

/// What an agent carries in every request before its first call, the tools as `tools/list`
/// serves them and the instructions, stays under 8k tokens, estimated at four characters a token.
#[test]
fn the_tools_and_instructions_fit_in_8k_tokens() {
    let s = serve(&[ConnectionId::new()]);
    s.tokio.block_on(async {
        let client = client(s.port, Progress::default()).await;
        let tools = serde_json::to_string(&client.list_all_tools().await.unwrap()).unwrap();
        let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
        let chars = tools.chars().count() + instructions.chars().count();
        assert!(chars <= 8_000 * 4, "{chars} characters: over 8k tokens");
    });
}

/// A 2025-06-18 client still connects with `initialize`, in a session.
#[test]
fn a_legacy_client_initializes_and_calls() {
    let s = serve(&[ConnectionId::new()]);
    s.tokio.block_on(async {
        let info = ClientConfig::new(ClientCapabilities::default(), Implementation::new("t", "1"))
            .with_protocol_version(ProtocolVersion::V_2025_06_18);
        let client = connect(s.port, info, ClientLifecycleMode::Initialize).await;
        let version = client.peer_info().unwrap().protocol_version.clone();
        assert_eq!(version, ProtocolVersion::V_2025_06_18);
        let listed = answer(&call(&client, "vm_list", json!({"query": "agentbox"})).await);
        assert_eq!(listed["machines"][0]["name"], "agentbox");
    });
    // In a session, which rmcp's legacy mode keeps.
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "test", "version": "1"},
    }});
    let (status, head, body) = post(s.port, &[], &init.to_string());
    assert_eq!(status, 200, "{body}");
    assert!(head.contains("mcp-session-id:"), "{head}");
    assert_eq!(json_in(&body)["result"]["protocolVersion"], "2025-11-25");
}

/// While an agent is connected, the change feeds run though no baud window shows; once the
/// last one leaves, they wait again. A socket that never sends an authorized request isn't an
/// agent, and a session counts between its client's connections.
#[test]
fn a_connected_agent_keeps_the_feeds_running_while_baud_is_hidden() {
    let mut s = serve(&[ConnectionId::new()]);
    s.rt.set_live_visible(false);
    s.rt.pump_until("baud hidden", |s| !crate::attention::awake(s));
    let silent = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    s.rt.frame(0.0);
    assert!(!crate::attention::awake(&s.rt.state), "a silent socket");

    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "test", "version": "1"},
    }});
    let (status, head, body) = post(s.port, &[], &init.to_string());
    assert_eq!(status, 200, "{body}");
    let session = head.split("mcp-session-id: ").nth(1).unwrap();
    let session = session.lines().next().unwrap().trim().to_owned();
    s.rt.pump_until("the agent connected", crate::attention::awake);
    std::thread::sleep(Duration::from_millis(100));
    s.rt.frame(0.0);
    assert!(
        crate::attention::awake(&s.rt.state),
        "its session outlives its connection"
    );

    let mut end = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    let request = format!(
        "DELETE /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Mcp-Session-Id: {session}\r\nMCP-Protocol-Version: 2025-11-25\r\n\
         Connection: close\r\n\r\n",
        s.port
    );
    end.write_all(request.as_bytes()).unwrap();
    end.read_to_string(&mut String::new()).unwrap();
    s.rt.pump_until("no agent connected", |s| !crate::attention::awake(s));
    drop(silent);
}

#[test]
fn a_missing_or_wrong_token_gets_401_saying_where_the_token_is() {
    let s = serve(&[ConnectionId::new()]);
    let discover = request("server/discover", json!({}));
    for auth in ["", "Bearer not-the-token", "Basic dGVzdA=="] {
        let headers = [
            V2026,
            ("Mcp-Method", "server/discover"),
            ("Authorization", auth),
        ];
        let (status, head, body) = post(s.port, &headers, &discover);
        assert_eq!(status, 401, "{auth:?}");
        assert!(head.contains("www-authenticate: bearer"), "{head}");
        assert!(body.contains("baud → Agents → Setup"), "{body}");
    }
}

/// What a web page's request looks like: an Origin, or the attacker's host name pointed at
/// 127.0.0.1. Both are refused, the right token or not.
#[test]
fn an_origin_or_a_foreign_host_gets_403() {
    let s = serve(&[ConnectionId::new()]);
    let discover = request("server/discover", json!({}));
    let origin = format!("http://127.0.0.1:{}", s.port);
    let evil = format!("evil.example:{}", s.port);
    let cases = [
        ("Origin", origin.as_str()),
        ("Origin", "null"),
        ("Host", evil.as_str()),
        // Hosts are checked with their port, so another server on this computer doesn't count.
        ("Host", "localhost:1"),
    ];
    for (header, value) in cases {
        let headers = [V2026, ("Mcp-Method", "server/discover"), (header, value)];
        let (status, _, body) = post(s.port, &headers, &discover);
        assert_eq!(status, 403, "{header}: {value}: {body}");
    }
    // The same request without them is served, as JSON.
    let localhost = format!("localhost:{}", s.port);
    let headers = [
        V2026,
        ("Mcp-Method", "server/discover"),
        ("Host", localhost.as_str()),
    ];
    let (status, head, _) = post(s.port, &headers, &discover);
    assert_eq!(status, 200);
    assert!(head.contains("content-type: application/json"), "{head}");
}

/// The server listens on 127.0.0.1 only: this computer's address on its network doesn't reach
/// it. The address is the one a packet would leave from; nothing is sent.
#[test]
fn only_loopback_reaches_the_server() {
    let s = serve(&[ConnectionId::new()]);
    let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let ip = udp.connect("192.0.2.1:9").and_then(|()| udp.local_addr());
    let Some(ip) = ip.ok().map(|a| a.ip()).filter(|ip| !ip.is_loopback()) else {
        return; // No network: nothing to check.
    };
    assert!(TcpStream::connect((ip, s.port)).is_err(), "{ip} reaches it");
}

#[test]
fn a_body_over_1_mib_gets_413() {
    let s = serve(&[ConnectionId::new()]);
    let padding = "x".repeat((1 << 20) + 1024);
    let params = json!({"name": "connection_list", "arguments": {}, "padding": padding});
    let headers = [
        V2026,
        ("Mcp-Method", "tools/call"),
        ("Mcp-Name", "connection_list"),
    ];
    let (status, _, body) = post(s.port, &headers, &request("tools/call", params));
    assert_eq!(status, 413, "{body}");
}

/// rmcp checks `Mcp-Method` and `Mcp-Name` against the body, as 2026-07-28 asks: one that
/// contradicts it or is missing is refused.
#[test]
fn a_header_contradicting_the_body_or_missing_gets_400_with_32020() {
    let s = serve(&[ConnectionId::new()]);
    let list = request("tools/list", json!({}));
    let call = request("tools/call", json!({"name": "vm_list", "arguments": {}}));
    let cases: [(&[_], &str); 3] = [
        (&[V2026, ("Mcp-Method", "tools/call")], &list),
        (&[V2026], &list),
        (&[V2026, ("Mcp-Method", "tools/call")], &call),
    ];
    for (headers, body) in cases {
        let (status, _, answer) = post(s.port, headers, body);
        assert_eq!(status, 400, "{headers:?}: {answer}");
        assert_eq!(json_in(&answer)["error"]["code"], -32020);
    }
}

#[test]
fn vm_list_pages_with_a_cursor_tied_to_its_query() {
    let s = serve(&[ConnectionId::new(), ConnectionId::new()]);
    s.tokio.block_on(async {
        let client = client(s.port, Progress::default()).await;
        let mut seen = Vec::new();
        let mut cursor = Value::Null;
        for (page, rows) in [(1, 4), (2, 4), (3, 2)] {
            let args = json!({"limit": 4, "cursor": cursor});
            let listed = answer(&call(&client, "vm_list", args).await);
            let machines = listed["machines"].as_array().unwrap();
            assert_eq!((page, machines.len()), (page, rows), "{listed}");
            assert_eq!(listed["total"], 10);
            seen.extend(
                machines
                    .iter()
                    .map(|m| m["id"].as_str().unwrap().to_owned()),
            );
            cursor = listed["next_cursor"].clone();
            assert_eq!(cursor.is_null(), page == 3, "{listed}");
            assert_eq!(
                listed["left"],
                if page == 3 {
                    json!(null)
                } else {
                    json!(10 - 4 * page)
                }
            );
        }
        let unique: std::collections::HashSet<_> = seen.iter().collect();
        assert_eq!(unique.len(), 10, "every machine once: {seen:?}");

        // The cursor belongs to the query it came from.
        let first = answer(&call(&client, "vm_list", json!({"limit": 4})).await);
        let args = json!({"limit": 4, "power": "on", "cursor": first["next_cursor"]});
        let refused = error(&call(&client, "vm_list", args).await);
        assert!(refused.contains("another query"), "{refused}");

        // Concise rows leave out the hardware that full ones give.
        let one = |detail| json!({"query": "pve-test", "limit": 1, "detail": detail});
        let concise = answer(&call(&client, "vm_list", one("concise")).await);
        let full = answer(&call(&client, "vm_list", one("full")).await);
        let (concise, full) = (&concise["machines"][0], &full["machines"][0]);
        assert!(concise.get("memory_mib").is_none(), "{concise}");
        assert_eq!(full["memory_mib"], 8192, "{full}");
        assert!(
            full["lease"]["ends"].as_str().unwrap().ends_with('Z'),
            "{full}"
        );
    });
}

/// Lists show everyone's machines when the window does, and only someone else's machine names
/// its owner.
#[test]
fn only_someone_elses_machine_names_its_owner() {
    let mut s = serve(&[ConnectionId::new()]);
    s.rt.state.dispatch(Command::ShowAllVms(true));
    s.rt.pump_until("everyone's machines", |s| {
        s.app.vms().iter().any(|r| r.vm.name == "ctf-scoreboard")
    });
    s.tokio.block_on(async {
        let client = client(s.port, Progress::default()).await;
        let listed = answer(&call(&client, "connection_list", json!({})).await);
        assert_eq!(listed["scope"], "everyone's");
        let theirs = answer(&call(&client, "vm_list", json!({"query": "ctf-scoreboard"})).await);
        let mine = answer(&call(&client, "vm_list", json!({"query": "agentbox"})).await);
        assert_eq!(theirs["machines"][0]["owner"], "instructor", "{theirs}");
        assert!(mine["machines"][0].get("owner").is_none(), "{mine}");
    });
}

/// Two connections whose ids share their first 8 hex digits, both with a machine called
/// agentbox: names that fit both get an error that lists them.
#[test]
fn an_ambiguous_name_gets_an_error_listing_the_matches() {
    let id = |s: &str| serde_json::from_value::<ConnectionId>(json!(s)).unwrap();
    let a = id("3f2a9c1d-1000-4000-8000-000000000001");
    let b = id("3f2a9c1d-2000-4000-8000-000000000002");
    let s = serve(&[a, b]);
    s.tokio.block_on(async {
        let client = client(s.port, Progress::default()).await;
        let listed = answer(&call(&client, "connection_list", json!({})).await);
        let ids = listed["connections"].as_array().unwrap().iter();
        let mut ids: Vec<_> = ids.map(|c| c["id"].as_str().unwrap().to_owned()).collect();
        ids.sort();
        assert_eq!(ids, ["3f2a9c1d1", "3f2a9c1d2"]);

        let wait = json!({"vm": "agentbox", "until": "on", "timeout_s": 0});
        let refused = error(&call(&client, "wait_for", wait).await);
        assert!(refused.contains("3f2a9c1d1/vm-agentbox"), "{refused}");
        assert!(refused.contains("3f2a9c1d2/vm-agentbox"), "{refused}");

        let by_prefix = json!({"connection": "3f2a9c1d"});
        let refused = error(&call(&client, "vm_list", by_prefix).await);
        assert!(
            refused.contains("3f2a9c1d1") && refused.contains("3f2a9c1d2"),
            "{refused}"
        );

        // Their shared name too; a name nothing has (names match case and all) is refused with
        // where to look.
        let by_name = json!({"connection": "demo lab"});
        let refused = error(&call(&client, "vm_list", by_name).await);
        assert!(
            refused.contains("3f2a9c1d1") && refused.contains("3f2a9c1d2"),
            "{refused}"
        );
        let unknown = json!({"vm": "AgentBox", "until": "on"});
        assert!(error(&call(&client, "wait_for", unknown).await).contains("vm_list"));

        // Either full id works.
        let wait = json!({"vm": "3f2a9c1d2/vm-agentbox", "until": "on", "timeout_s": 0});
        let waited = answer(&call(&client, "wait_for", wait).await);
        assert_eq!(waited["reached"], true, "{waited}");
    });
}

/// A wait that runs out returns the machine as it is, not an error, with progress on the way.
#[test]
fn wait_for_times_out_with_the_current_state() {
    let s = serve(&[ConnectionId::new()]);
    let args = json!({"vm": "pfsense-edge", "until": "on", "timeout_s": 1});
    s.tokio.block_on(async {
        // rmcp's client asks for progress on every call.
        let progress = Progress::default();
        let client = client(s.port, progress.clone()).await;
        let waited = answer(&call(&client, "wait_for", args.clone()).await);
        assert_eq!(waited["reached"], false);
        assert_eq!(waited["now"]["power"], "off");
        assert_eq!(waited["waited_s"], 1);
        assert!(
            waited["note"]
                .as_str()
                .unwrap()
                .contains("Call wait_for again")
        );
        let sent = progress.0.lock().unwrap().clone();
        assert!(!sent.is_empty(), "progress while it waits");
        assert!(
            sent.windows(2).all(|w| w[0].progress < w[1].progress),
            "progress only grows: {sent:?}"
        );
    });
    // On the wire: progress only for a request with a token.
    let headers = [
        V2026,
        ("Mcp-Method", "tools/call"),
        ("Mcp-Name", "wait_for"),
    ];
    let call = |meta: Value| {
        let params = json!({"name": "wait_for", "arguments": args, "_meta": meta});
        post(s.port, &headers, &request("tools/call", params)).2
    };
    let asked = call(json!({"progressToken": "p1"}));
    assert!(
        asked.contains("notifications/progress") && asked.contains("p1"),
        "{asked}"
    );
    let unasked = call(json!({}));
    assert!(!unasked.contains("notifications/progress"), "{unasked}");
    let result = &json_in(&unasked)["result"];
    assert_eq!(result.get("structuredContent"), None, "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(text).unwrap()["reached"],
        false
    );
}

#[test]
fn wait_for_returns_once_the_machine_gets_there() {
    let conn = ConnectionId::new();
    let mut s = serve(&[conn]);
    let progress = Progress::default();
    let client = s.tokio.block_on(client(s.port, progress.clone()));
    let client = Arc::new(client);
    let args = json!({"vm": "pfsense-edge", "until": "on", "timeout_s": 30});
    let mut asked = call_params("wait_for", args);
    asked.meta = Some(RequestMetaObject::with_progress_token(ProgressToken(
        NumberOrString::Number(1),
    )));
    let waiting = s.tokio.spawn({
        let client = client.clone();
        async move { client.call_tool(asked).await }
    });
    // Once it waits, the machine powers on.
    s.rt.pump_until("the first progress", |_| {
        !progress.0.lock().unwrap().is_empty()
    });
    // The time waited so far, a fraction of a second, of the 30 s it may wait.
    let first = progress.0.lock().unwrap()[0].clone();
    assert_eq!(first.total, Some(30.0));
    assert!(first.progress < 30.0, "{first:?}");
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-pfsense");
    let on = Command::Power(vm, PowerOp::On, Seen::default());
    s.rt.state.dispatch(on);
    let waited = s.tokio.block_on(waiting).unwrap().unwrap();
    let waited = answer(&waited);
    assert_eq!(waited["reached"], true, "{waited}");
    assert_eq!(waited["now"]["power"], "on");
    assert!(waited["waited_s"].as_u64().unwrap() < 30);
}

/// A call waiting for the owner sends progress meanwhile, of the time it may wait, and gets
/// their answer when it comes.
#[test]
fn a_call_waiting_for_the_owner_sends_progress_until_the_answer() {
    let mut s = serve(&[ConnectionId::new()]);
    // Asks that wait long enough to be answered: the server takes them as it starts.
    super::stop(&mut s.rt.state);
    let redraw = s.rt.handle();
    let asks = super::asks::Asks::new(Duration::from_secs(30), move || redraw.update(|_, _| {}));
    s.rt.state.mcp.asks = Arc::new(asks);
    super::start(&mut s.rt.state);
    let port = s.rt.state.mcp.port().expect("the server runs");
    s.rt.state.mcp.settings.policy.mode = Mode::Ask;
    let progress = Progress::default();
    let client = Arc::new(s.tokio.block_on(client(port, progress.clone())));
    let waiting = s.tokio.spawn({
        let client = client.clone();
        let look = call_params("console_screenshot", json!({"vm": "agentbox"}));
        async move { client.call_tool(look).await }
    });
    let owner =
        |p: &ProgressNotificationParam| p.message.as_ref().is_some_and(|m| m.contains("owner"));
    s.rt.pump_until("progress while it waits for the owner", |_| {
        progress.0.lock().unwrap().iter().any(owner)
    });
    let sent = progress
        .0
        .lock()
        .unwrap()
        .iter()
        .find(|p| owner(p))
        .cloned();
    let sent = sent.unwrap();
    assert_eq!(sent.total, Some(30.0));
    assert!(sent.progress < 30.0, "{sent:?}");

    let asks = s.rt.state.mcp.asks.clone();
    let (ask, _) = asks.list().pop().expect("the ask");
    let no = Answer::Deny(Some("not now".into()));
    let policy = &mut s.rt.state.mcp.settings.policy;
    asks.answer(&ask.id, no, policy, Instant::now()).unwrap();
    s.rt.pump_until("the answer", |_| waiting.is_finished());
    let denied = s.tokio.block_on(waiting).unwrap().unwrap();
    assert_eq!(error(&denied), "The owner denied this and said “not now”");
}

/// `gone` holds once the machine leaves the list, and says when that's because its connection
/// went rather than the machine.
#[test]
fn wait_for_gone_says_when_the_connection_went() {
    let conn = ConnectionId::new();
    let mut s = serve(&[conn]);
    let progress = Progress::default();
    let client = Arc::new(s.tokio.block_on(client(s.port, progress.clone())));
    let args = json!({"vm": "pfsense-edge", "until": "gone", "timeout_s": 30});
    let waiting = s.tokio.spawn({
        let client = client.clone();
        async move { client.call_tool(call_params("wait_for", args)).await }
    });
    s.rt.pump_until("the call to wait", |_| {
        !progress.0.lock().unwrap().is_empty()
    });
    s.rt.state.dispatch(Command::Disconnect(conn));
    let waited = answer(&s.tokio.block_on(waiting).unwrap().unwrap());
    assert_eq!(waited["reached"], true, "{waited}");
    let note = waited["note"].as_str().unwrap();
    assert!(note.contains("connection was removed"), "{note}");
}

#[test]
fn quitting_stops_the_agent_server_and_its_calls_before_sign_out_finishes() {
    let engine = Engine::new();
    let provider = MockProvider::demo(ConnectionId::new());
    engine.add_provider(provider.clone());
    let mut s = serve_engine(engine, 1, 0, None);
    let progress = Progress::default();
    let client = Arc::new(s.tokio.block_on(client(s.port, progress.clone())));
    let args = json!({"vm": "pfsense-edge", "until": "on", "timeout_s": 60});
    let mut asked = call_params("wait_for", args);
    asked.meta = Some(RequestMetaObject::with_progress_token(ProgressToken(
        NumberOrString::Number(1),
    )));
    let waiting = s.tokio.spawn({
        let client = client.clone();
        async move { client.call_tool(asked).await }
    });
    s.rt.pump_until("the call to wait", |_| {
        !progress.0.lock().unwrap().is_empty()
    });

    let logout = provider.hold(Call::Logout, None);
    assert_eq!(s.rt.request_quit(QuitReason::User), QuitResponse::Quit);
    assert_eq!(s.rt.quit_cleanup_status(), QuitCleanupStatus::Waiting);
    logout.wait_entered();
    let ended = s
        .tokio
        .block_on(async { tokio::time::timeout(Duration::from_secs(10), waiting).await });
    let ended = ended.expect("the call ends well before its 60 s").unwrap();
    assert!(ended.is_err() || ended.unwrap().is_error == Some(true));
    let port = s.port;
    s.rt.wait_for("the agent listener to close", |_| {
        TcpStream::connect(("127.0.0.1", port)).is_err()
    });
    assert!(!logout.dropped(), "logout is still in flight");
    logout.open();
    s.rt.wait_for("quit cleanup to finish", |ui| ui.window_closed());
    assert_eq!(s.rt.quit_cleanup_status(), QuitCleanupStatus::Completed);
    assert!(provider.is_logged_out());
}

/// An action's hop runs on the UI thread with the app's state; one whose call was canceled
/// while it was queued never runs.
#[test]
fn a_hop_runs_on_the_ui_thread_unless_its_call_was_canceled() {
    let mut rt = rt(None, SIZE);
    rt.state.ui.type_delay_ms = 123;
    let (_feed, feed) = watch::channel(Arc::new(AppState::default()));
    let shared = Arc::new(Shared::new(feed, rt.handle(), CancellationToken::new()));
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let hop = |cancel: bool, ran: Arc<AtomicBool>| {
        let shared = shared.clone();
        tokio.spawn(async move {
            let ct = CancellationToken::new();
            let bridge = Bridge::new(shared, ct.clone(), None).await.unwrap();
            if cancel {
                ct.cancel();
            }
            let hop = bridge.on_ui(move |s, _| {
                ran.store(true, Ordering::SeqCst);
                s.ui.type_delay_ms
            });
            hop.await
        })
    };
    // The call gives up at once; its hop stays queued for the UI thread.
    let skipped = Arc::new(AtomicBool::new(false));
    assert!(tokio.block_on(hop(true, skipped.clone())).unwrap().is_err());
    let second = hop(false, Arc::default());
    // Hops run in order, so once the second has run the first has had its turn.
    rt.pump_until("the second hop", |_| second.is_finished());
    assert_eq!(tokio.block_on(second).unwrap(), Ok(123));
    assert!(
        !skipped.load(Ordering::SeqCst),
        "the canceled hop didn't run"
    );
}

/// Eight calls run at once; a ninth waits its turn, unless one of them is only waiting.
#[test]
fn eight_calls_run_at_once_and_waits_make_room() {
    let rt = rt(None, SIZE);
    let (_feed, feed) = watch::channel(Arc::new(AppState::default()));
    let shared = Arc::new(Shared::new(feed, rt.handle(), CancellationToken::new()));
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio.block_on(async {
        let new = || Bridge::new(shared.clone(), CancellationToken::new(), None);
        let mut running = Vec::new();
        for _ in 0..8 {
            running.push(new().await.unwrap());
        }
        let short = Duration::from_millis(100);
        assert!(tokio::time::timeout(short, new()).await.is_err(), "the ninth waits");
        let waiting = running.pop().unwrap();
        let wait = waiting.wait(Duration::from_secs(5), |_| false, |_| String::new());
        tokio::select! {
            _ = wait => panic!("the wait ends first"),
            ninth = tokio::time::timeout(short, new()) => assert!(ninth.is_ok(), "a wait makes room"),
        }
    });
}

/// Serves the demo on 127.0.0.1:22831 for `BAUD_MCP_SERVE_SECS` seconds (600 unless set),
/// with the token in the file `BAUD_MCP_TOKEN_FILE` names, for checking real clients by hand.
#[test]
#[ignore = "serves real clients; run by hand"]
fn serve_the_demo_to_real_clients() {
    let (file, secs) = for_real_clients();
    let mut s = serve_on(&[ConnectionId::new()], 22831, Some(file));
    eprintln!("serving the demo on 127.0.0.1:{} for {secs} s", s.port);
    crate::testing::busy(&mut s.rt, secs, |_| {});
}

/// For a server real clients use: the token's file, `BAUD_MCP_TOKEN_FILE`, and how long to
/// serve, `BAUD_MCP_SERVE_SECS` (600 unless set). The server's requests are logged to stderr.
fn for_real_clients() -> (std::path::PathBuf, f64) {
    let file = std::env::var_os("BAUD_MCP_TOKEN_FILE").expect("BAUD_MCP_TOKEN_FILE");
    let secs = std::env::var("BAUD_MCP_SERVE_SECS").ok();
    let secs = secs.and_then(|s| s.parse().ok()).unwrap_or(600.0);
    log_requests();
    (file.into(), secs)
}

/// Logs the server's requests to stderr.
fn log_requests() {
    use tracing_subscriber::prelude::*;
    let requests =
        tracing_subscriber::filter::Targets::new().with_target("baud::mcp", tracing::Level::DEBUG);
    let log = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    let _ = tracing_subscriber::registry()
        .with(log.with_filter(requests))
        .try_init();
}

/// The connection to the lab `lab` ("pve", "vcd" or "esxi"). Secrets come from the files its
/// env variables name and are never printed; Proxmox's secret is copied to a file in
/// `dir` that only its owner may read.
pub(crate) fn lab_profile(lab: &str, dir: &std::path::Path) -> crate::config::Profile {
    use crate::config::{Login, SecretSource, endpoint};
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let user = |k: &str| {
        let name = std::fs::read_to_string(var(k)).expect("the lab's user");
        name.trim().to_owned()
    };
    let fingerprint = |k: &str| baud_net::normalize_fingerprint(&var(k));
    let (mut p, secret) = match lab {
        "pve" => {
            // The token or, with `BAUD_PVE_AUTH=password`, the account, as the live Proxmox
            // tests read them.
            let creds =
                std::fs::read_to_string(var("BAUD_PVE_ENV")).expect("the lab's credentials");
            let get = |k: &str| {
                let mut lines = creds.lines().filter_map(|l| l.split_once('='));
                let found = lines.find(|(name, _)| name.trim() == k);
                let (_, v) = found.unwrap_or_else(|| panic!("{k} in the lab's credentials"));
                v.trim().trim_matches(['"', '\'']).to_owned()
            };
            let url = endpoint(&var("BAUD_PVE_URL")).unwrap();
            let password = std::env::var("BAUD_PVE_AUTH").is_ok_and(|a| a == "password");
            let (login, user, secret) = match password {
                true => (Login::Password, "PVE_BAUD_USER", "PVE_BAUD_PASSWORD"),
                false => (Login::ApiToken, "PVE_TOKEN_ID", "PVE_TOKEN_SECRET"),
            };
            let mut p = crate::config::proxmox_profile("PVE lab".into(), url, login, get(user));
            p.fingerprint = fingerprint("BAUD_PVE_FINGERPRINT");
            (p, private_file(dir.join("pve"), &get(secret)))
        }
        "vcd" => {
            let url = endpoint(&var("BAUD_VCD_ENDPOINT")).unwrap();
            let (org, name) = (var("BAUD_VCD_ORG"), user("BAUD_VCD_USER_FILE"));
            let mut p = crate::config::vcd_profile("VCD lab".into(), url, org, name);
            p.vdc = std::env::var("BAUD_VCD_VDC").ok();
            (p, var("BAUD_VCD_PASSWORD_FILE").into())
        }
        "esxi" => {
            let url = endpoint(&var("BAUD_VSPHERE_URL")).unwrap();
            let name = user("BAUD_VSPHERE_USER_FILE");
            let mut p = crate::config::vsphere_profile("ESXi lab".into(), url, name);
            p.fingerprint = fingerprint("BAUD_VSPHERE_FINGERPRINT");
            (p, var("BAUD_VSPHERE_PASSWORD_FILE").into())
        }
        _ => panic!("the lab is pve, vcd or esxi"),
    };
    p.password = SecretSource::File(secret);
    p
}

/// Signs in to `lab` on the served app, its window listing only `stars` (under Favorites)
/// before the lab's machines load, so no row it selects reads someone else's machine.
fn sign_in(s: &mut Served, lab: crate::config::Profile, stars: Option<ObjectRef>) {
    let state = &mut s.rt.state;
    state.ui.favorites.stars.extend(stars);
    state.set_filter(crate::rows::Filter::Favorites);
    state.profiles.push(lab);
    let post = state.post.clone().expect("a poster");
    state.start(post);
}

/// Clicks Approve on the ask waiting for the owner, where it shows: the main window's dialog,
/// or its card in Agents while that is in front. What it approved.
fn approve(rt: &mut rune::Runtime<crate::State>) -> Option<String> {
    let asks = rt.state.mcp.asks.list();
    let (ask, _) = asks
        .into_iter()
        .find(|(_, state)| *state == AskState::Pending)?;
    let on = ask.machine.as_ref().map_or("", |m| m.name.as_str());
    let what = format!("{} asks: {} · {on}", ask.client, ask.what);
    if rt.find("ask-approve").is_some() {
        rt.click("ask-approve");
    } else {
        let card = rt.with_window(crate::agents::KEY, |w| {
            w.frame(0.0);
            let shown = w.find("ask-approve").is_some();
            if shown {
                w.click("ask-approve");
            }
            shown
        });
        card.filter(|&shown| shown)?;
    }
    eprintln!("the owner approves: {what}");
    Some(what)
}

/// Every call as Calls shows it: the title, then status · client · permission · duration,
/// then the masked parameters and the result.
fn calls_shown(s: &crate::State) -> String {
    let calls = s.mcp.calls.list().into_iter().map(|c| {
        let title = c.action;
        let how = c.permitted.unwrap_or_default();
        let result = c.result.unwrap_or_default();
        let (status, client, took) = (c.status.label(), c.client, c.took);
        format!(
            "{title}\n{status} · {client} · {how} · {took:?}\n{}\n{result}\n\n",
            c.params
        )
    });
    calls.collect()
}

/// Serves one machine of a Proxmox lab (`BAUD_PVE_URL`, `BAUD_PVE_FINGERPRINT`, and the API
/// token in the file `BAUD_PVE_ENV` names) to real clients on 127.0.0.1:28477, as
/// [`serve_the_demo_to_real_clients`] serves the demo; `BAUD_CONFIG_FILE` must name a
/// ("qemu/<vmid>"), a scratch VM of the run's own: the window lists only it (starred, under
/// Favorites) before the lab's machines load, so the row it selects reads no one else's.
/// Agents' mode stays the default, so the first console call asks, and the owner's Approve
/// answers it. At the end the calls, as Calls shows them, go to the file `BAUD_MCP_CALLS`, and
/// the connection signs out; `<BAUD_MCP_CALLS>.stop` ends it early.
#[test]
#[ignore = "needs the Proxmox lab and serves real clients; run by hand"]
fn serve_a_lab_machine_to_real_clients() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    assert!(
        !var("BAUD_CONFIG_FILE").is_empty(),
        "a temporary connections file"
    );
    let (file, secs) = for_real_clients();
    let mut s = serve_engine(Engine::new(), 0, 28477, Some(file));
    let lab = lab_profile("pve", s._dir.path());
    let vm = ObjectRef::new(lab.id, ObjectKind::Vm, var("BAUD_MCP_VM"));
    sign_in(&mut s, lab, Some(vm.clone()));
    s.rt.pump_until("the scratch machine, selected", |s| {
        s.selected().is_some_and(|r| r.vm.r#ref == vm)
    });
    eprintln!("serving {} on 127.0.0.1:{} for {secs} s", vm.id, s.port);
    // Until the time is up, or a file `<BAUD_MCP_CALLS>.stop` says the clients are done.
    let calls_file = std::path::PathBuf::from(var("BAUD_MCP_CALLS"));
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end && !calls_file.with_extension("stop").exists() {
        crate::testing::busy(&mut s.rt, 1.0, |rt| _ = approve(rt));
    }
    std::fs::write(calls_file, calls_shown(&s.rt.state)).unwrap();
    super::stop(&mut s.rt.state);
    s.rt.state.engine.take().expect("an engine").shutdown();
}

/// The buttons on [`serve_buttons_to_real_clients`]'s screen: label, left, top, width and
/// height, in pixels of the guest's 1280 × 800 screen.
const BUTTONS: [(&str, u32, u32, u32, u32); 6] = [
    ("SAVE", 80, 80, 160, 48),
    ("CANCEL", 300, 88, 112, 32),
    ("DELETE", 980, 700, 96, 28),
    ("X", 1236, 20, 24, 24),
    ("?", 628, 388, 24, 24),
    ("+", 40, 744, 24, 24),
];

/// Serves the demo as [`serve_the_demo_to_real_clients`] does, on 127.0.0.1:28477 with
/// consoles allowed, and agentbox's screen still [`BUTTONS`]: a screenshot-to-click evaluation.
/// Each click the guest gets is added to the file `BAUD_MCP_CLICKS`, when set, as `x y`, to
/// score against the buttons. With `BAUD_MCP_BUTTONS_SCALE` k (1 unless set), the guest's
/// screen is k times as large, so screenshots show it scaled down and clicks are in its
/// pixels, k times the buttons'.
///
/// For the evaluation set: `BAUD_MCP_MODE` names agents' mode as the connections file
/// does (full unless set); `BAUD_MCP_ANSWER` is how the owner answers each ask, `approve` or
/// `deny:` and a reason (unset, asks wait); `BAUD_MCP_UPLOADING` names an ISO whose upload to
/// Uploads runs, held until it's canceled; and the calls, as Calls shows them, go to the file
/// `BAUD_MCP_CALLS` at the end, which `<BAUD_MCP_CALLS>.stop` brings early.
#[test]
#[ignore = "serves real clients; run by hand"]
fn serve_buttons_to_real_clients() {
    let (file, secs) = for_real_clients();
    let var = |k: &str| std::env::var(k).ok();
    let clicks = var("BAUD_MCP_CLICKS");
    let k = var("BAUD_MCP_BUTTONS_SCALE").map_or(1, |k| k.parse().unwrap());
    let mode = var("BAUD_MCP_MODE").map_or(Mode::Full, |m| Mode::named(&m).expect("a mode"));
    let owner = var("BAUD_MCP_ANSWER");
    let (engine, conn) = (Engine::new(), ConnectionId::new());
    let mock = MockProvider::demo(conn);
    engine.add_provider(mock.clone());
    let fake = tokio::runtime::Runtime::new().unwrap();
    let (endpoint, guest) = crate::fake_console::serve_still(fake.handle(), buttons(k));
    mock.set_console_endpoint(
        &ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox"),
        endpoint,
    );
    let mut s = serve_engine(engine, 1, 28477, Some(file));
    s.rt.state.mcp.settings.policy.mode = mode;
    s.rt.state.ui.console_fit = false;
    let mut held = var("BAUD_MCP_UPLOADING").map(|name| {
        let gate = mock.hold(baud_core::mock::Call::Upload, None);
        let path = crate::testing::iso_file(s._dir.path(), &name);
        let image = baud_core::LocalImage {
            file_bytes: std::fs::metadata(&path).unwrap().len(),
            path,
            kind: baud_core::ImageKind::Iso,
            compression: None,
            virtual_bytes: None,
            appliance: None,
            unconvertible: None,
            warnings: Vec::new(),
        };
        let store = ObjectRef::new(conn, ObjectKind::Catalog, "catalog-uploads");
        let upload = baud_core::Upload { image, store, name };
        let engine = s.rt.state.engine.as_ref().expect("an engine");
        (engine.upload_iso(conn, upload), gate)
    });
    let calls_file = var("BAUD_MCP_CALLS").map(std::path::PathBuf::from);
    let stop = calls_file.as_ref().map(|f| f.with_extension("stop"));
    eprintln!("serving the buttons on 127.0.0.1:{} for {secs} s", s.port);
    let (mut seen, mut down) = (0, false);
    let mut each = |rt: &mut rune::Runtime<crate::State>| {
        // A canceled upload goes on to clean up.
        let canceling = |&(n, _): &(u64, _)| {
            let t = rt.state.app.transfer(n);
            t.is_some_and(|t| t.state == baud_engine::TransferState::Canceling)
        };
        if held.as_ref().is_some_and(canceling) {
            held.take().unwrap().1.open();
        }
        match owner.as_deref().map(|a| a.strip_prefix("deny:")) {
            Some(None) => _ = approve(rt),
            Some(Some(why)) => deny(rt, why),
            None => {}
        }
        let events = guest.events();
        for e in &events[seen..] {
            let crate::fake_console::Received::Pointer { x, y, buttons } = *e else {
                continue;
            };
            if buttons & 1 == 1
                && !down
                && let Some(clicks) = &clicks
            {
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(clicks);
                writeln!(f.unwrap(), "{x} {y}").unwrap();
            }
            down = buttons & 1 == 1;
        }
        seen = events.len();
    };
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end && !stop.as_ref().is_some_and(|f| f.exists()) {
        crate::testing::busy(&mut s.rt, 1.0, &mut each);
    }
    if let Some(file) = calls_file {
        std::fs::write(file, calls_shown(&s.rt.state)).unwrap();
    }
}

/// Denies the asks waiting for the owner, giving `why`.
fn deny(rt: &mut rune::Runtime<crate::State>, why: &str) {
    let asks = rt.state.mcp.asks.clone();
    for (ask, state) in asks.list() {
        if state == AskState::Pending {
            let policy = &mut rt.state.mcp.settings.policy;
            let answer = Answer::Deny(Some(why.into()));
            asks.answer(&ask.id, answer, policy, Instant::now())
                .unwrap();
            eprintln!("the owner denies: {} asks: {}", ask.client, ask.what);
        }
    }
}

/// A screen of [`BUTTONS`], each labeled in a 5 × 7 pixel font drawn twice as large, all `k`
/// times as large.
fn buttons(k: u32) -> image::RgbImage {
    const FONT: [(char, [u8; 7]); 12] = [
        ('S', [14, 17, 16, 14, 1, 17, 14]),
        ('A', [14, 17, 17, 31, 17, 17, 17]),
        ('V', [17, 17, 17, 17, 17, 10, 4]),
        ('E', [31, 16, 16, 30, 16, 16, 31]),
        ('C', [14, 17, 16, 16, 16, 17, 14]),
        ('N', [17, 25, 21, 19, 17, 17, 17]),
        ('L', [16, 16, 16, 16, 16, 16, 31]),
        ('D', [30, 17, 17, 17, 17, 17, 30]),
        ('T', [31, 4, 4, 4, 4, 4, 4]),
        ('X', [17, 17, 10, 4, 10, 17, 17]),
        ('?', [14, 17, 1, 2, 4, 0, 4]),
        ('+', [0, 4, 4, 31, 4, 4, 0]),
    ];
    let mut screen = image::RgbImage::from_pixel(1280 * k, 800 * k, image::Rgb([38, 50, 64]));
    let mut fill = |(x, y, w, h): (u32, u32, u32, u32), rgb| {
        let (xs, ys) = (x * k..(x + w) * k, y * k..(y + h) * k);
        for (px, py) in xs.flat_map(|px| ys.clone().map(move |py| (px, py))) {
            screen.put_pixel(px, py, image::Rgb(rgb));
        }
    };
    for (label, x, y, w, h) in BUTTONS {
        fill((x, y, w, h), [96, 104, 116]);
        fill((x + 1, y + 1, w - 2, h - 2), [222, 226, 232]);
        let width = label.len() as u32 * 12 - 2;
        let (left, top) = (x + (w - width) / 2, y + (h - 14) / 2);
        for (i, ch) in label.chars().enumerate() {
            let rows = FONT.iter().find(|(c, _)| *c == ch).expect("in the font").1;
            for (row, col) in (0..7).flat_map(|r| (0..5).map(move |c| (r, c))) {
                if rows[row as usize] >> (4 - col) & 1 == 1 {
                    let at = (left + i as u32 * 12 + col * 2, top + row * 2);
                    fill((at.0, at.1, 2, 2), [20, 20, 24]);
                }
            }
        }
    }
    screen
}

/// A new token takes over on the running server, which keeps its port (rebinding at once could
/// find the old listener there): the old token gets 401, and the asks made with it go.
#[test]
fn a_new_token_takes_over_without_a_restart() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let mut s = serve_on(&[ConnectionId::new()], port, None);
    let file = s.rt.state.mcp.settings.token_file.clone().unwrap();
    std::fs::write(&file, "new-token-9d2e").unwrap();
    super::start(&mut s.rt.state);
    assert_eq!(s.rt.state.mcp.port(), Some(s.port));
    let discover = request("server/discover", json!({}));
    let ask = |auth: &str| {
        let headers = [
            V2026,
            ("Mcp-Method", "server/discover"),
            ("Authorization", auth),
        ];
        post(s.port, &headers, &discover).0
    };
    assert_eq!(ask(&format!("Bearer {TOKEN}")), 401);
    assert_eq!(ask("Bearer new-token-9d2e"), 200);
}
