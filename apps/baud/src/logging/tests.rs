use baud_core::{PlatformKind, Trust};
use baud_net::testing::{CERT_SHA256, Resp, tls_server};
use tracing::instrument::WithSubscriber;

use super::*;

#[test]
fn two_writers_rotate_whole_records() {
    let dir = tempfile::tempdir().unwrap();
    let active = dir.path().join("baud.log");
    let old = dir.path().join("baud.log.1");
    fs::write(&old, b"older log").unwrap();
    let (mut first, _) = start(dir.path().into()).unwrap();
    first.write_all(b"first\n").unwrap();
    first.flush().unwrap();

    let (mut second, _) = start(dir.path().into()).unwrap();
    second
        .write_all(&vec![b'x'; LOG_FILE_BYTES as usize])
        .unwrap();
    second.flush().unwrap();

    first.write_all(b"last\n").unwrap();
    first.flush().unwrap();
    let previous = fs::read(old).unwrap();
    assert_eq!(previous.len(), LOG_FILE_BYTES as usize);
    assert!(previous.iter().all(|&b| b == b'x'));
    assert_eq!(fs::read(active).unwrap(), b"last\n");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_event_contains_only_safe_request_metadata() {
    const ID: &str = "bf884ddb-4f9a-4619-8a23-eeeeefef8461";
    let dir = tempfile::tempdir().unwrap();
    let (mut writer, _) = start(dir.path().into()).unwrap();
    let server = tls_server(|req| {
        assert_eq!(req.headers["authorization"], "Bearer HEADER_MARKER");
        assert_eq!(req.body, "REQUEST_MARKER");
        let id = match req.path.as_str() {
            "/good?ticket=QUERY_MARKER" => ID,
            "/bad?ticket=QUERY_MARKER" => "HEADER_MARKER",
            path => panic!("unexpected test fixture path: {path}"),
        };
        Resp::new(201, "RESPONSE_MARKER")
            .header("set-cookie", "COOKIE_MARKER")
            .header(baud_net::VCLOUD_REQUEST_ID, id)
    });
    let client = baud_net::http_client(&Trust::PinSha256(CERT_SHA256.into()))
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();
    async {
        tracing::debug!(target: "hyper::proto", "FOREIGN_MARKER");
        for path in ["good?ticket=QUERY_MARKER", "bad?ticket=QUERY_MARKER"] {
            let req = client
                .post(server.url.join(path).unwrap())
                .bearer_auth("HEADER_MARKER")
                .body("REQUEST_MARKER");
            baud_net::send(req, "create fixture", PlatformKind::Vcd)
                .await
                .unwrap();
        }
    }
    .with_subscriber(subscriber(writer.clone(), "trace".parse().unwrap()))
    .await;
    writer.flush().unwrap();

    let log = fs::read_to_string(dir.path().join("baud.log")).unwrap();
    assert_eq!(log.lines().count(), 2);
    for line in log.lines() {
        assert!(line.contains("create fixture") && line.contains("status=201"));
        assert!(line.contains("elapsed_ms="));
    }
    assert_eq!(log.matches("request_id=").count(), 1);
    assert!(log.contains(ID));
    for private in ["MARKER", "ticket=", "127.0.0.1"] {
        assert!(!log.contains(private), "logged {private}");
    }
}

#[test]
fn panic_hook_flushes_without_logging_the_payload() {
    const TEST_DIR: &str = "BAUD_PANIC_TEST_DIR";
    if let Some(dir) = std::env::var_os(TEST_DIR) {
        let dir = PathBuf::from(dir);
        let (writer, worker) = start(dir.clone()).unwrap();
        install_panic_hook(writer, worker);
        let dummy = "PRIVATE_PANIC_MARKER";
        assert!(std::panic::catch_unwind(|| panic!("diagnostic: {dummy:?}")).is_err());
        assert!(
            fs::read_to_string(dir.join("baud.log"))
                .is_ok_and(|log| log.contains(file!()) && !log.contains(dummy))
        );
        std::process::exit(0);
    }

    let dir = tempfile::tempdir().unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "logging::tests::panic_hook_flushes_without_logging_the_payload",
            "--nocapture",
        ])
        .env(TEST_DIR, dir.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    assert!(stderr.contains("PRIVATE_PANIC_MARKER"));
    let log = fs::read_to_string(dir.path().join("baud.log")).unwrap();
    assert!(log.contains("panic_hook_flushes_without_logging_the_payload"));
}

/// A script picks each item by its title, as the menu would. With no such item the run fails
/// with an error that names it; so do Agents… and About baud if their windows don't show.
#[test]
#[ignore = "requires a Rune graphics adapter"]
fn the_app_menu_has_its_items() {
    let dir = tempfile::tempdir().expect("a temp folder");
    let script = dir.path().join("script.json");
    let events = r#"[{"t": 0.2, "menu": "Open Log Folder"}, {"t": 0.3, "menu": "Agents…"},
        {"t": 0.4, "type": "move", "key": "agents-tab", "wait_s": 5},
        {"t": 0.5, "menu": "About baud"},
        {"t": 0.6, "type": "move", "key": "about-version", "wait_s": 5},
        {"t": 0.7, "type": "mark", "name": "end"}]"#;
    fs::write(&script, events).unwrap();
    let args = ["--script", script.to_str().unwrap()].map(str::to_owned);
    crate::app(|| None, Default::default)
        .args(args)
        .try_run()
        .expect("the headless run");
}
