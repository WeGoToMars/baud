use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use baud_net::testing::{CERT_SHA256, Resp, tls_server};
use rune::a11y::Action;
use rune::credentials::Credentials;
use rune::{Ime, Key, KeyEvent, Mods, QuitCleanupStatus, QuitReason, QuitResponse, Runtime};
use serde_json::json;

use super::shows;
use crate::testing::{Rt, launch};
use crate::{Modal, State};

#[test]
fn trusts_reopens_and_removes_a_saved_proxmox_connection() {
    const CHILD: &str = "BAUD_TEST_CONNECTION_CHILD";
    const SIZE: (f32, f32) = (1240.0, 920.0);

    // Add Connection uses the process config path. Give this workflow its own file and
    // credential store, including when it runs alone from an IDE.
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "workflows::connections::trusts_reopens_and_removes_a_saved_proxmox_connection",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("BAUD_CONFIG_FILE", dir.path().join("connections.toml"))
            .env("RUNE_CREDENTIALS", "memory")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }

    let auth = Arc::new(Mutex::new(Vec::new()));
    let recorded = auth.clone();
    let pve = tls_server(move |req| {
        let path = req.path.split('?').next().unwrap();
        let data = match (req.method.as_str(), path) {
            ("GET", "/api2/json/version" | "/api2/json/cluster/resources") => {
                recorded
                    .lock()
                    .unwrap()
                    .push(req.headers.get("authorization").cloned());
                if path.ends_with("/version") {
                    json!({"version": "8.4.1"})
                } else {
                    json!([{"id": "qemu/100", "type": "qemu", "vmid": 100, "node": "pve", "name": "Local witness", "status": "stopped"}])
                }
            }
            ("GET", "/api2/json/cluster/tasks" | "/api2/json/nodes") => json!([]),
            _ => return Resp::new(404, "{}"),
        };
        Resp::new(200, json!({"data": data}).to_string())
    });

    let mut rt = launch(SIZE);
    rt.click("empty/add");
    rt.click("connect-kind/segment2");
    let invalid = pve
        .url
        .as_str()
        .replacen("https://", "https://user:placeholder@", 1);
    enter(&mut rt, "connect-address", &invalid);
    enter(&mut rt, "connect-token-id", "test@pve!baud");
    enter(&mut rt, "connect-token-secret", "local-test-token");
    rt.click("connect-submit");
    rt.wait_for("a warning about credentials in the address", |ui| {
        super::shows(
            ui,
            "Use a plain https://host/ URL without a user name or password.",
        )
    });
    assert!(auth.lock().unwrap().is_empty());
    rt.click("connect-address");
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.ime(Ime::Commit(pve.url.to_string()));
    rt.set_viewport((900.0, 520.0), 1.0);
    rt.settle_all();
    rt.frame(0.0);
    rt.click("connect-submit");
    rt.set_viewport(SIZE, 1.0);
    let message: Vec<_> = rt
        .elements()
        .into_iter()
        .filter_map(|e| e.text)
        .filter(|t| t.starts_with("Enter ") || t.starts_with("Token IDs"))
        .collect();
    assert!(message.is_empty(), "validation: {message:?}");

    rt.wait_for("the certificate prompt", |ui| {
        ui.find("connect-fingerprint").is_some() || ui.find("connect-failure").is_some()
    });
    assert!(
        rt.find("connect-fingerprint").is_some(),
        "{:?}",
        rt.elements()
            .iter()
            .filter(|e| e.path.contains("/connect-failure"))
            .filter_map(|e| e.text.as_deref())
            .collect::<Vec<_>>()
    );
    assert!(
        auth.lock().unwrap().is_empty(),
        "no provider request before Trust"
    );
    rt.click("connect-trust-ok");
    rt.wait_for("the provider's VM in the table", vm_shown);
    // The dialog closes once the connection is saved, which can be after the VM shows.
    rt.pump_until("the connection to be saved", |s| {
        matches!(s.ui.modal, Modal::None)
    });
    let path = PathBuf::from(std::env::var_os("BAUD_CONFIG_FILE").unwrap());
    let saved = || std::fs::read_to_string(&path).unwrap();
    let file = saved();
    let doc: toml_edit::DocumentMut = file.parse().unwrap();
    let entry = doc["connection"]
        .as_array_of_tables()
        .unwrap()
        .get(0)
        .unwrap();
    let pin = entry["fingerprint"]
        .as_str()
        .unwrap()
        .replace(':', "")
        .to_ascii_lowercase();
    assert_eq!(pin, CERT_SHA256);
    assert!(!file.contains("local-test-token"));
    let assert_authorized = || {
        let requests = auth.lock().unwrap();
        assert!(requests.len() >= 2);
        assert!(requests.iter().all(|header| {
            header.as_deref() == Some("PVEAPIToken=test@pve!baud=local-test-token")
        }));
    };
    assert_authorized();
    let loaded = crate::config::load();
    let [profile] = loaded.profiles.as_slice() else {
        panic!("expected one saved connection");
    };
    let connection = format!("conn/{}", profile.id.0);
    let service = profile.keychain_service();
    let store = Credentials::system();
    assert!(!store.is_persistent());
    assert_eq!(
        store.read(&service).unwrap().unwrap().account(),
        "test@pve!baud"
    );

    assert_eq!(rt.request_quit(QuitReason::User), QuitResponse::Quit);
    rt.wait_for("the first launch to quit", |ui| ui.window_closed());
    assert_eq!(rt.quit_cleanup_status(), QuitCleanupStatus::Completed);
    drop(rt);
    auth.lock().unwrap().clear();

    let mut reopened = launch(SIZE);
    reopened.frame(0.0);
    assert!(reopened.find(&connection).is_some());
    assert!(shows(&reopened, "Loading machines…"));
    assert!(!vm_shown(&reopened));
    assert!(auth.lock().unwrap().is_empty());
    reopened.wait_for("the saved connection's VM after relaunch", vm_shown);
    assert_authorized();

    let (x, y) = reopened.find(&connection).unwrap();
    reopened.pointer_move(x, y);
    reopened.frame(0.0);
    reopened.click(&format!("{connection}/status/close"));
    reopened.click("confirm-ok");
    reopened.wait_for("the empty inventory after removing the connection", |ui| {
        ui.find("empty/add").is_some() && !vm_shown(ui)
    });
    reopened.wait_for(
        "the saved connection and its credential to be removed",
        |_| !saved().contains("[[connection]]") && store.read(&service).unwrap().is_none(),
    );
}

fn vm_shown(ui: &Runtime<State>) -> bool {
    shows(ui, "Local witness")
}

fn enter(rt: &mut Rt, key: &str, value: &str) {
    rt.click(key);
    for ch in value.chars() {
        rt.key(KeyEvent::from(Key::Text(ch.into())));
    }
    rt.frame(0.0);
}

/// The pencil turns the connections into name fields with grips: dragging a grip, or Alt+↑ on
/// it, moves a connection at once, a drag in a name field only selects text, and Return ends
/// editing with the new name.
#[test]
fn renames_and_reorders_connections() {
    use baud_core::ConnectionId;
    use baud_core::mock::MockProvider;

    let engine = baud_engine::Engine::new();
    let (a, b) = (ConnectionId::new(), ConnectionId::new());
    engine.add_provider(MockProvider::demo(a));
    engine.add_provider(MockProvider::demo(b));
    let mut rt = crate::testing::rt(Some(engine), crate::testing::SIZE);
    rt.pump_until("both connections", |s| s.app.connections.len() == 2);
    let order =
        |s: &State| -> Vec<ConnectionId> { s.app.connections.iter().map(|c| c.id).collect() };
    assert_eq!(order(&rt.state), [a, b]);

    rt.click("conn/edit");
    rt.frame(0.0);
    let grip = |id: ConnectionId| format!("conn/{}/grip", id.0);
    let (_, below) = rt.find(&grip(b)).expect("b's grip");
    let drag = |rt: &mut Rt, (x, y): (f32, f32)| {
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        for step in 1..=10 {
            let at = y + (below + 20.0 - y) * step as f32 / 10.0;
            rt.pointer_move(x, at);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(x, below + 20.0);
        rt.frame(0.0);
    };

    // Selecting the first name by dragging down past the second row leaves the order alone.
    let name = rt.find(&format!("conn/{}/name", a.0)).expect("a's name");
    drag(&mut rt, name);
    let (_, a_at) = rt.find(&grip(a)).expect("a's grip");
    assert!(a_at < below, "a selection doesn't move the row");
    assert_eq!(order(&rt.state), [a, b]);

    // Drag the first connection by its grip to below the second.
    let handle = rt.find(&grip(a)).expect("a's grip");
    drag(&mut rt, handle);
    rt.pump_until("the new order", |s| order(s) == [b, a]);

    // Alt+↑ on a focused grip moves its row up.
    assert!(rt.accessibility_action(&grip(a), Action::Focus, None));
    rt.frame(0.0);
    assert_eq!(rt.presented_focus_key(), Some(grip(a).as_str()));
    rt.key(KeyEvent {
        key: Key::Up,
        mods: Mods {
            alt: true,
            ..Mods::default()
        },
    });
    rt.pump_until("a back on top", |s| order(s) == [a, b]);

    // Rename the second connection and end with Return.
    let field = format!("conn/{}/name", b.0);
    rt.click(&field);
    let all = Mods {
        cmd: true,
        ..Mods::default()
    };
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: all,
    });
    for ch in "Lab".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.into())));
    }
    rt.key(KeyEvent::from(Key::Enter));
    rt.pump_until("the new name", |s| {
        s.app.connection(b).is_some_and(|c| c.name == "Lab")
    });
    assert!(rt.state.ui.conn_edit.is_none(), "editing ended");
    rt.frame(0.0);
    assert!(rt.find(&field).is_none(), "the rows are back");
    assert_eq!(order(&rt.state), [a, b]);
}
