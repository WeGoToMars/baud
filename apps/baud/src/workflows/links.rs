//! `vmrc://` links handed to the app as the system hands them (`App::on_open_url`), at launch
//! and once it's ready: what each opens, and what it leaves out.

mod lab;

use std::sync::Arc;

use baud_core::mock::MockProvider;
use baud_core::{ConnectionId, ObjectKind, ObjectRef};
use baud_engine::Engine;
use baud_net::testing::{CERT_SHA1, Resp, tls_server};

use super::{select_vm, shows};
use crate::config::{Loaded, vsphere_profile};
use crate::testing::{Rt, SIZE, rt_with, shown_text};
use crate::{console_window, fake_console, links, row_key};

/// The app with saved connections as `load` reads them, signed in to the demo provider as
/// connection `conn`, and its handle where `on_ready` puts it.
fn app(conn: ConnectionId, load: impl FnOnce() -> Loaded + 'static) -> (Rt, Arc<MockProvider>) {
    let mut rt = rt_with(Some(Engine::new()), SIZE, load);
    let mock = MockProvider::demo(conn);
    rt.state.engine.as_ref().unwrap().add_provider(mock.clone());
    rt.state.ui.console_windows.app = Some(rt.handle());
    (rt, mock)
}

/// Hands the app `link`, as the system does when the portal launches it.
fn open_link(rt: &mut Rt, link: String) {
    rt.update(move |s, tx| links::on_open_url(s, &link, tx));
}

/// Draws the main window and the pop-out keyed `key` until `seen` holds in the pop-out.
fn wait_in_window(
    rt: &mut Rt,
    key: &str,
    what: &str,
    seen: impl Fn(&rune::Runtime<crate::State>) -> bool,
) {
    let deadline = std::time::Instant::now() + crate::testing::WAIT;
    loop {
        rt.frame(1.0 / 60.0);
        let shown = rt.with_window(key, |w| {
            w.frame(1.0 / 60.0);
            seen(w)
        });
        if shown == Some(true) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn a_cloud_director_link_opens_a_console_window_of_its_own() {
    let (mut rt, mock) = app(ConnectionId::new(), Default::default);
    // Handed over at launch, before `on_ready` gives the app its handle.
    let handle = rt.state.ui.console_windows.app.take();
    let network = rt.state.engine.as_ref().unwrap().runtime_handle();
    let (endpoint, guest) = fake_console::serve_recorded(&network, 640, 400);
    let wss = fake_console::over_tls(&network, &endpoint);
    // The portal's shape: the host with its port, `://` and `;` left raw, the proxy's SHA-1.
    let thumbprint = CERT_SHA1.replace(':', "%3A");
    let link = format!(
        "vmrc://127.0.0.1%3A443/?thumbprint={thumbprint}&path=&websocket={wss}443;%2Fcst-test--"
    );
    open_link(&mut rt, link);
    rt.frame(1.0 / 60.0);
    assert!(rt.shared_window_keys().is_empty(), "it waits for on_ready");
    rt.state.ui.console_windows.app = handle;
    rt.update(links::on_ready);

    // Titled with the name the server gives its screen, as Cloud Director's names the VM.
    wait_in_window(&mut rt, "console-popout-0", "the guest, named", |w| {
        shown_text(w, "stats/size").as_deref() == Some("640 × 400")
            && w.accessibility_json()["name"] == "baud test console"
    });
    assert_eq!(
        guest.connections(),
        1,
        "one connection, pinned to the link's thumbprint"
    );
    let to_main = rt.with_window("console-popout-0", |w| w.find("console-to-main").is_some());
    assert_eq!(
        to_main,
        Some(false),
        "no row to return to in the main window"
    );
    assert!(
        rt.state.ui.console.is_none(),
        "the main window shows the list"
    );

    // Beside the owner's console it's a tab, still with no way to the main window.
    let vm = select_vm(&mut rt, &*mock, "agentbox");
    let (endpoint, _) = fake_console::serve_recorded(&network, 640, 400);
    mock.set_console_endpoint(&vm, endpoint);
    rt.key(rune::KeyEvent::from(rune::Key::Enter));
    rt.wait_for("the owner's console", |ui| ui.find("console").is_some());
    rt.click("console-tab");
    let link = console_window::console(&rt.state, 0).map(|c| format!("t-{}", c.id));
    let link = link.expect("the link's console");
    rt.update(|s, tx| console_window::to_main(s, tx, 0));
    assert!(rt.state.ui.console.is_none(), "it stays in its window");
    wait_in_window(&mut rt, "console-popout-0", "its tab", |w| {
        w.find(&link).is_some()
    });
    let menu = rt.with_window("console-popout-0", |w| {
        let (x, y) = w.find(&link).unwrap();
        w.secondary_down(x, y);
        w.secondary_up(x, y);
        w.frame(1.0 / 60.0);
        let has = |key: &str| w.find(key).is_some();
        (has("console-tab/detach"), has("console-tab/to-main"))
    });
    assert_eq!(menu, Some((true, false)));
    assert_eq!(guest.connections(), 1);
}

#[test]
fn an_esxi_link_opens_the_vm_through_the_saved_connection_with_its_certificate() {
    // The saved connection's server presents the certificate the ticket names. So does one
    // that hasn't signed in, which lists nothing and so isn't asked.
    let server = tls_server(|_| Resp::new(200, ""));
    let idle = tls_server(|_| Resp::new(200, ""));
    let conn = ConnectionId::new();
    let mut saved = vsphere_profile("esxi".into(), server.url.clone(), "root".into());
    saved.id = conn;
    let signing_in = vsphere_profile("again".into(), idle.url.clone(), "root".into());
    let (mut rt, mock) = app(conn, move || Loaded {
        profiles: vec![saved, signing_in],
        ..Default::default()
    });
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    let network = rt.state.engine.as_ref().unwrap().runtime_handle();
    let (endpoint, guest) = fake_console::serve_recorded(&network, 640, 400);
    mock.set_console_endpoint(&vm, endpoint);
    select_vm(&mut rt, &*mock, "ubuntu-26");

    // A ticket naming another certificate isn't for this server, though it lists a VM of that
    // id: the ticket signs in by itself, pinned to its certificate, which this server's isn't.
    let port = server.url.port().unwrap();
    let other = ["00"; 20].join("-");
    open_link(
        &mut rt,
        format!("vmrc://clone:cst-test--tp-{other}--@127.0.0.1:{port}/?moid=vm-agentbox"),
    );
    wait_in_window(&mut rt, "console-popout-0", "the refused ticket", |w| {
        w.find("console-problem").is_some()
    });
    assert!(
        rt.state.ui.console.is_none(),
        "nothing opened from the list"
    );
    let retry = rt.with_window("console-popout-0", |w| w.find("console-retry").is_some());
    assert_eq!(retry, Some(false), "no fresh ticket to reconnect with");
    rt.with_window("console-popout-0", |w| w.click("console-problem-close"));

    // The Host Client's shape: no port, the certificate's SHA-1 inside the ticket.
    let tp = CERT_SHA1.replace(':', "-");
    open_link(
        &mut rt,
        format!("vmrc://clone:cst-test--tp-{tp}--@127.0.0.1/?moid=vm-agentbox"),
    );

    rt.wait_for("agentbox's console in the main window", |ui| {
        shown_text(ui, "stats/size").as_deref() == Some("640 × 400")
    });
    assert_eq!(guest.connections(), 1);
    assert_eq!(
        server.requests(),
        2,
        "a probe for each link, and nothing past the refused certificate"
    );
    assert_eq!(idle.requests(), 0);
    assert_eq!(
        rt.state.ui.table.selected().next(),
        Some(row_key(&vm).as_str()),
        "its row is selected beside it"
    );
    assert!(rt.shared_window_keys().is_empty(), "no window of its own");
}

#[test]
fn an_esxi_link_waits_for_a_saved_connection_still_signing_in() {
    let server = tls_server(|_| Resp::new(200, ""));
    let conn = ConnectionId::new();
    let mut saved = vsphere_profile("esxi".into(), server.url.clone(), "root".into());
    saved.id = conn;
    let view = saved.connecting();
    let mut rt = rt_with(Some(Engine::new()), SIZE, move || Loaded {
        profiles: vec![saved],
        ..Default::default()
    });
    rt.state.ui.console_windows.app = Some(rt.handle());
    let mock = MockProvider::demo(conn);
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    let network = rt.state.engine.as_ref().unwrap().runtime_handle();
    let (endpoint, guest) = fake_console::serve_recorded(&network, 640, 400);
    mock.set_console_endpoint(&vm, endpoint);
    let (signed_in, sign_in) = futures::channel::oneshot::channel::<()>();
    let provider: Arc<dyn baud_core::Provider> = mock;
    let engine = rt.state.engine.as_ref().unwrap();
    engine.connect(view, async move {
        let _ = sign_in.await;
        Ok(provider)
    });
    rt.pump_until("signing in", |s| s.app.connection(conn).is_some());

    let tp = CERT_SHA1.replace(':', "-");
    open_link(
        &mut rt,
        format!("vmrc://clone:cst-test--tp-{tp}--@127.0.0.1/?moid=vm-agentbox"),
    );
    for _ in 0..20 {
        rt.frame(1.0 / 60.0);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        rt.shared_window_keys().is_empty(),
        "no ticket console meanwhile"
    );
    assert_eq!(
        server.requests(),
        0,
        "nothing to ask before the VM is listed"
    );

    signed_in.send(()).unwrap();
    rt.wait_for("agentbox's console in the main window", |ui| {
        shown_text(ui, "stats/size").as_deref() == Some("640 × 400")
    });
    assert_eq!(guest.connections(), 1);
    assert_eq!(server.requests(), 1, "one probe, once the VM is listed");
    assert!(rt.shared_window_keys().is_empty(), "no window of its own");
}

#[test]
fn a_user_link_offers_to_add_the_host_and_an_unsupported_one_says_why() {
    let (mut rt, _) = app(ConnectionId::new(), Default::default);
    rt.frame(0.0);
    open_link(&mut rt, "vmrc://root@esxi.example:8443/".into());
    rt.wait_for("Add connection", |ui| ui.find("connect-form").is_some());
    let address = rt
        .elements()
        .into_iter()
        .any(|e| e.text.as_deref() == Some("esxi.example:8443"));
    assert!(address, "the link's host in the address field");
    rt.click("connect-cancel");

    open_link(&mut rt, "vmrc://mks:ticket@esxi.example/?moid=12".into());
    rt.wait_for("the notice", |ui| shows(ui, "Couldn't open the link"));
    assert!(rt.shared_window_keys().is_empty());
    assert!(rt.state.ui.console.is_none());
}
