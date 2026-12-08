//! About baud and vmrc:// links: the question the first launches ask while another app opens
//! the links, the update check against a loopback release server, and the switch. The system's
//! handlers are a fake; Rune records the request for the scheme instead of making it.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use baud_core::Trust;
use baud_engine::Engine;
use baud_net::testing::{CERT_SHA256, Resp, tls_server};
use rune::{Key, KeyEvent, Runtime};
use serde_json::json;

use super::shows;
use crate::State;
use crate::about_baud::{KEY, Releases, VERSION};
use crate::link_handler::{Holder, System};
use crate::testing::{Rt, SIZE, rt_with, states};

const VMRC: &str = "/Applications/VMware Remote Console.app";
const QUESTION: &str = "VMware Remote Console opens vmrc:// links now. Open them in baud instead?";

/// The system's handlers as a test sets them: `holder` (VMRC when `None`) has the links, and
/// baud can't take them when `unavailable`. Records what asks it.
#[derive(Default)]
struct Fake {
    unavailable: bool,
    holder: Option<Holder>,
    reads: Mutex<usize>,
    given_back: Mutex<Vec<Option<String>>>,
}

impl System for Fake {
    fn available(&self) -> bool {
        !self.unavailable
    }
    fn holder(&self) -> Holder {
        *self.reads.lock().unwrap() += 1;
        let (name, id) = ("VMware Remote Console".into(), VMRC.into());
        self.holder.clone().unwrap_or(Holder::Other { name, id })
    }
    fn give_back(&self, id: Option<&str>) -> Result<(), String> {
        self.given_back.lock().unwrap().push(id.map(str::to_owned));
        Ok(())
    }
}

/// The app on the connections file `file`, after its first frame as at launch, on `system`.
fn launch(file: &Path, engine: Option<Engine>, system: &Arc<Fake>) -> Rt {
    let path = file.to_owned();
    let mut rt = rt_with(engine, SIZE, move || crate::config::load_from(&path));
    rt.state.ui.links.system = system.clone();
    let handle = rt.handle();
    crate::link_handler::on_ready(&mut rt.state, handle);
    rt.frame(0.0);
    rt
}

/// What the file says under `[links]`.
fn saved(file: &Path) -> Option<(String, Option<String>)> {
    let doc: toml_edit::DocumentMut = std::fs::read_to_string(file).ok()?.parse().ok()?;
    let links = doc.get("links")?;
    let previous = links.get("vmrc_previous").and_then(|v| v.as_str());
    Some((
        links.get("vmrc")?.as_str()?.into(),
        previous.map(str::to_owned),
    ))
}

/// Opens About baud as its entry does: the app menu on macOS, the sidebar's link elsewhere.
fn open_about(rt: &mut Rt) {
    if cfg!(target_os = "macos") {
        rt.update(crate::about_baud::open);
    } else {
        rt.click("about-baud");
    }
}

/// Runs `f` in About baud, drawn before and after.
fn in_about<R>(rt: &mut Rt, f: impl FnOnce(&mut Runtime<State>) -> R) -> R {
    let done = rt.with_window(KEY, |w| {
        w.frame(0.0);
        let r = f(w);
        w.frame(0.0);
        r
    });
    done.expect("the About baud window")
}

/// Runs the app until About baud shows what `shown` looks for.
#[track_caller]
fn wait_in_about(rt: &mut Rt, what: &str, shown: impl Fn(&Runtime<State>) -> bool) {
    let deadline = std::time::Instant::now() + crate::testing::WAIT;
    while !in_about(rt, |w| shown(w)) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
        rt.frame(1.0 / 60.0);
    }
}

/// While another app opens vmrc:// links, each launch asks until the owner answers. Closing
/// the question saves nothing and it comes back; "Use baud" asks the system for the scheme and
/// "Keep" doesn't; either answer is saved, with the app to give the links back to, and the
/// launches after it don't look again.
#[test]
fn launches_ask_who_opens_vmrc_links_until_answered() {
    let dir = tempfile::tempdir().unwrap();
    let system = Arc::new(Fake::default());

    let file = dir.path().join("use.toml");
    let mut rt = launch(&file, None, &system);
    rt.wait_for("the question", |ui| shows(ui, QUESTION));
    rt.key(KeyEvent::from(Key::Escape));
    rt.wait_for("the question to close", |ui| !shows(ui, QUESTION));
    assert_eq!(saved(&file), None);
    drop(rt);

    let mut rt = launch(&file, None, &system);
    rt.wait_for("the question again", |ui| shows(ui, QUESTION));
    rt.click("links-use-baud");
    rt.pump_until("baud to open the links", |s| {
        s.ui.links.holder == Some(Holder::Baud)
    });
    assert_eq!(rt.take_url_scheme_requests(), ["vmrc"]);
    let answer = ("baud".to_owned(), Some(VMRC.to_owned()));
    assert_eq!(saved(&file), Some(answer));
    drop(rt);

    let file = dir.path().join("keep.toml");
    let mut rt = launch(&file, None, &system);
    rt.wait_for("the question", |ui| shows(ui, QUESTION));
    rt.click("links-keep");
    rt.wait_for("the question to close", |ui| !shows(ui, QUESTION));
    rt.settle_all();
    assert!(rt.take_url_scheme_requests().is_empty());
    assert_eq!(saved(&file).map(|s| s.0).as_deref(), Some("keep"));
    drop(rt);

    let reads = *system.reads.lock().unwrap();
    for file in ["use.toml", "keep.toml"] {
        let mut rt = launch(&dir.path().join(file), None, &system);
        rt.settle_all();
        assert!(!shows(&rt, QUESTION), "{file}");
        assert!(rt.take_url_scheme_requests().is_empty(), "{file}");
    }
    assert_eq!(
        *system.reads.lock().unwrap(),
        reads,
        "answered launches don't look"
    );
}

/// While no app opens vmrc:// links, a launch makes baud their app without asking or saving an
/// answer, so a later VMRC is still asked about; while baud opens them, it does nothing.
#[test]
fn launches_take_vmrc_links_no_app_opens() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("c.toml");
    for (holder, requests) in [(Holder::Nobody, vec!["vmrc"]), (Holder::Baud, vec![])] {
        let system = Arc::new(Fake {
            holder: Some(holder.clone()),
            ..Fake::default()
        });
        let mut rt = launch(&file, None, &system);
        rt.pump_until("baud to open the links", |s| {
            s.ui.links.holder == Some(Holder::Baud)
        });
        rt.settle_all();
        assert_eq!(rt.take_url_scheme_requests(), requests, "{holder:?}");
        assert!(!shows(&rt, QUESTION), "{holder:?}");
        assert_eq!(saved(&file), None, "{holder:?}");
    }
}

/// About baud shows the running version and what the release server says of the latest
/// release: a newer one with a button to its page, the same one, or no answer. The request
/// carries only its host, `Accept` and baud's user agent: no cookie or other header.
#[test]
fn about_shows_the_version_and_the_latest_release() {
    let page = "https://github.com/WeGoToMars/baud/releases/tag/v99.0.0";
    let latest = Arc::new(Mutex::new(Some(
        json!({"tag_name": "v99.0.0", "html_url": page}),
    )));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (answer, seen) = (latest.clone(), requests.clone());
    let server = tls_server(move |req| {
        seen.lock()
            .unwrap()
            .push((req.path.clone(), req.headers.clone()));
        match answer.lock().unwrap().clone() {
            Some(release) => Resp::new(200, release.to_string()),
            None => Resp::new(503, "{}"),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let system = Arc::new(Fake::default());
    std::fs::write(dir.path().join("c.toml"), "[links]\nvmrc = \"keep\"\n").unwrap();
    let mut rt = launch(&dir.path().join("c.toml"), Some(Engine::new()), &system);
    rt.state.ui.about.releases = Releases {
        url: server
            .url
            .join("repos/WeGoToMars/baud/releases/latest")
            .unwrap()
            .into(),
        trust: Trust::PinSha256(CERT_SHA256.into()),
    };

    open_about(&mut rt);
    wait_in_about(&mut rt, "the newer release", |w| {
        shows(w, "baud 99.0.0 is available!")
    });
    assert!(in_about(&mut rt, |w| shows(
        w,
        &format!("Version {VERSION}")
    )));
    in_about(&mut rt, |w| w.click("about-release"));
    assert_eq!(in_about(&mut rt, |w| w.take_url_requests()), [page]);
    let (host, ua) = (server.url.port().unwrap(), format!("baud/{VERSION}"));
    let host = format!("127.0.0.1:{host}");
    let headers = [("accept", "*/*"), ("host", &*host), ("user-agent", &*ua)];
    let headers: HashMap<_, _> = headers.map(|(k, v)| (k.to_owned(), v.to_owned())).into();
    let path = "/repos/WeGoToMars/baud/releases/latest".to_owned();
    assert_eq!(*requests.lock().unwrap(), [(path, headers)]);

    let tag = format!("v{VERSION}");
    *latest.lock().unwrap() = Some(json!({"tag_name": tag, "html_url": page}));
    assert!(rt.request_close_window(KEY));
    open_about(&mut rt);
    wait_in_about(&mut rt, "up to date", |w| shows(w, "baud is up to date"));

    *latest.lock().unwrap() = None;
    assert!(rt.request_close_window(KEY));
    open_about(&mut rt);
    wait_in_about(&mut rt, "the failed check", |w| {
        shows(w, "Couldn't check for updates")
    });
}

/// About baud's switch shows whether baud opens vmrc:// links. On asks the system for the
/// scheme, off gives the links back to the app that had them, and each is saved. Where baud
/// can't be the default app, the switch is disabled.
#[test]
fn about_switches_vmrc_links_between_baud_and_the_app_before() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("c.toml");
    std::fs::write(&file, "[links]\nvmrc = \"keep\"\n").unwrap();
    let system = Arc::new(Fake::default());
    let mut rt = launch(&file, None, &system);
    open_about(&mut rt);
    let checked = |w: &Runtime<State>| states(w, "links-switch").contains(&"checked".to_owned());
    wait_in_about(&mut rt, "the switch to read", |w| {
        !states(w, "links-switch").contains(&"disabled".to_owned())
    });
    assert!(!in_about(&mut rt, |w| checked(w)));
    rt.settle_all();
    assert!(!shows(&rt, QUESTION), "only launches ask");

    in_about(&mut rt, |w| w.click("links-switch"));
    wait_in_about(&mut rt, "the switch on", checked);
    assert_eq!(rt.take_url_scheme_requests(), ["vmrc"]);
    let on = ("baud".to_owned(), Some(VMRC.to_owned()));
    assert_eq!(saved(&file), Some(on));

    in_about(&mut rt, |w| w.click("links-switch"));
    wait_in_about(&mut rt, "the switch off", |w| !checked(w));
    let given = system.given_back.lock().unwrap().clone();
    assert_eq!(given, [Some(VMRC.to_owned())]);
    let off = ("keep".to_owned(), Some(VMRC.to_owned()));
    assert_eq!(saved(&file), Some(off));
    drop(rt);

    let unbundled = Arc::new(Fake {
        unavailable: true,
        ..Fake::default()
    });
    let mut rt = launch(&file, None, &unbundled);
    open_about(&mut rt);
    rt.pump_until("the read", |s| !s.ui.links.available);
    let switch = in_about(&mut rt, |w| states(w, "links-switch"));
    assert!(switch.contains(&"disabled".to_owned()), "{switch:?}");
    in_about(&mut rt, |w| w.click("links-switch"));
    rt.settle_all();
    assert!(rt.take_url_scheme_requests().is_empty());
    assert_eq!(*unbundled.reads.lock().unwrap(), 0);
}
