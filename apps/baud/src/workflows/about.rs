//! About baud and vmrc:// links: the question the first launches ask while another app opens
//! the links, the update check against a loopback release server, and the switch. The system's
//! default app is a fake, or Rune's in-memory one where no other app is needed.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use baud_core::Trust;
use baud_engine::Engine;
use baud_net::testing::{CERT_SHA256, Resp, tls_server};
use rune::{AppHandle, Key, KeyEvent, Runtime, UrlSchemeRestoreToken};
use serde_json::json;

use super::shows;
use crate::State;
use crate::about_baud::{KEY, Releases, VERSION};
use crate::link_handler::{Holder, System};
use crate::testing::{Rt, SIZE, rt_with, states};

const VMRC: &str = "/Applications/VMware Remote Console.app";
const QUESTION: &str = "VMware Remote Console opens vmrc:// links now. Open them in baud instead?";
/// The restore token the fake's `take` returns.
const TOKEN: &str = "fake restore token";
/// How a failed change's notice starts.
const FAILED: &str = "Couldn't change which app opens vmrc:// links";

/// VMware Remote Console, as another app that opens the links.
fn vmrc() -> Holder {
    Holder::Other("VMware Remote Console".into())
}

/// The system's default app for vmrc:// links as a test sets it: `holder` is who has them
/// (`None` where baud can't be their app), and the next change fails with `fails` when it's set.
/// Taking the links gives [`TOKEN`], and giving them back gives them to VMRC. Counts its reads
/// and takes, and records each give-back.
struct Fake {
    holder: Mutex<Option<Holder>>,
    fails: Mutex<Option<String>>,
    reads: Mutex<usize>,
    taken: Mutex<usize>,
    given_back: Mutex<Vec<Option<String>>>,
}

impl Fake {
    /// VMRC opens the links.
    fn new() -> Arc<Self> {
        Self::with(Some(vmrc()))
    }

    fn with(holder: Option<Holder>) -> Arc<Self> {
        Arc::new(Self {
            holder: Mutex::new(holder),
            fails: Mutex::default(),
            reads: Mutex::default(),
            taken: Mutex::default(),
            given_back: Mutex::default(),
        })
    }

    /// Another app, or the owner, changed who opens the links.
    fn set(&self, holder: Option<Holder>) {
        *self.holder.lock().unwrap() = holder;
    }

    fn fail_next(&self, why: &str) {
        *self.fails.lock().unwrap() = Some(why.into());
    }

    fn taken(&self) -> usize {
        *self.taken.lock().unwrap()
    }

    fn given_back(&self) -> Vec<Option<String>> {
        self.given_back.lock().unwrap().clone()
    }
}

impl System for Fake {
    fn holder(&self, _: &AppHandle<State>) -> Option<Holder> {
        *self.reads.lock().unwrap() += 1;
        self.holder.lock().unwrap().clone()
    }
    fn take(&self, _: &AppHandle<State>) -> Result<String, String> {
        *self.taken.lock().unwrap() += 1;
        if let Some(why) = self.fails.lock().unwrap().take() {
            return Err(why);
        }
        self.set(Some(Holder::Baud));
        Ok(TOKEN.into())
    }
    fn give_back(&self, _: &AppHandle<State>, previous: Option<&str>) -> Result<(), String> {
        self.given_back
            .lock()
            .unwrap()
            .push(previous.map(str::to_owned));
        if let Some(why) = self.fails.lock().unwrap().take() {
            return Err(why);
        }
        self.set(Some(vmrc()));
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

/// Whether About baud's switch is on.
fn checked(w: &Runtime<State>) -> bool {
    states(w, "links-switch").contains(&"checked".to_owned())
}

/// Whether About baud's switch can't be used now.
fn disabled(w: &Runtime<State>) -> bool {
    states(w, "links-switch").contains(&"disabled".to_owned())
}

/// Whether a change's failure was noticed.
fn failed(s: &State) -> bool {
    s.app.notices.iter().any(|n| n.text.starts_with(FAILED))
}

/// While another app opens vmrc:// links, each launch asks until the owner answers. Closing
/// the question saves nothing and it comes back; "Use baud" makes baud their app and "Keep"
/// doesn't; either answer is saved, "Use baud" with what gives the links back, and the launches
/// after it don't look again.
#[test]
fn launches_ask_who_opens_vmrc_links_until_answered() {
    let dir = tempfile::tempdir().unwrap();
    let system = Fake::new();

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
    assert_eq!(system.taken(), 1);
    let answer = ("baud".to_owned(), Some(TOKEN.to_owned()));
    assert_eq!(saved(&file), Some(answer));
    drop(rt);

    system.set(Some(vmrc()));
    let file = dir.path().join("keep.toml");
    let mut rt = launch(&file, None, &system);
    rt.wait_for("the question", |ui| shows(ui, QUESTION));
    rt.click("links-keep");
    rt.wait_for("the question to close", |ui| !shows(ui, QUESTION));
    rt.settle_all();
    assert_eq!(system.taken(), 1);
    assert_eq!(saved(&file), Some(("keep".to_owned(), None)));
    drop(rt);

    let reads = *system.reads.lock().unwrap();
    for file in ["use.toml", "keep.toml"] {
        let mut rt = launch(&dir.path().join(file), None, &system);
        rt.settle_all();
        assert!(!shows(&rt, QUESTION), "{file}");
    }
    assert_eq!(system.taken(), 1);
    assert_eq!(
        *system.reads.lock().unwrap(),
        reads,
        "answered launches don't look"
    );
}

/// While no app opens vmrc:// links, a launch makes baud their app without asking or saving an
/// answer, so a later VMRC is still asked about. While baud opens them, or the system couldn't
/// say who does, it does nothing.
#[test]
fn launches_take_vmrc_links_no_app_opens() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("c.toml");
    let cases = [
        (Holder::Nobody, Holder::Baud, 1),
        (Holder::Baud, Holder::Baud, 0),
        (Holder::Unknown, Holder::Unknown, 0),
    ];
    for (holder, after, taken) in cases {
        let system = Fake::with(Some(holder.clone()));
        let mut rt = launch(&file, None, &system);
        rt.pump_until("the links to settle", |s| {
            s.ui.links.holder.as_ref() == Some(&after) && !s.ui.links.busy
        });
        rt.settle_all();
        assert_eq!(system.taken(), taken, "{holder:?}");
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
    let system = Fake::new();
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

/// About baud's switch shows whether baud opens vmrc:// links. Turning it on makes baud their
/// app, turning it off gives them back with the token taking them gave, and each answer is
/// saved. Where baud can't be the default app, the switch is disabled.
#[test]
fn about_switches_vmrc_links_between_baud_and_the_app_before() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("c.toml");
    std::fs::write(&file, "[links]\nvmrc = \"keep\"\n").unwrap();
    let system = Fake::new();
    let mut rt = launch(&file, None, &system);
    open_about(&mut rt);
    wait_in_about(&mut rt, "the switch to read", |w| !disabled(w));
    assert!(!in_about(&mut rt, |w| checked(w)));
    rt.settle_all();
    assert!(!shows(&rt, QUESTION), "only launches ask");

    in_about(&mut rt, |w| w.click("links-switch"));
    wait_in_about(&mut rt, "the switch on", checked);
    assert_eq!(system.taken(), 1);
    let on = ("baud".to_owned(), Some(TOKEN.to_owned()));
    assert_eq!(saved(&file), Some(on));

    in_about(&mut rt, |w| w.click("links-switch"));
    wait_in_about(&mut rt, "the switch off", |w| !checked(w));
    assert_eq!(system.given_back(), [Some(TOKEN.to_owned())]);
    let off = ("keep".to_owned(), Some(TOKEN.to_owned()));
    assert_eq!(saved(&file), Some(off));
    drop(rt);

    let unbundled = Fake::with(None);
    let mut rt = launch(&file, None, &unbundled);
    open_about(&mut rt);
    rt.pump_until("the read", |s| !s.ui.links.available);
    assert!(in_about(&mut rt, |w| disabled(w)));
    in_about(&mut rt, |w| w.click("links-switch"));
    rt.settle_all();
    assert_eq!(unbundled.taken(), 0);
    assert!(unbundled.given_back().is_empty());
}

/// Another app can take vmrc:// links while About baud shows baud has them. Turning the switch
/// off then reads who has them first and gives nothing back: the other app's choice stays, the
/// saved answer becomes "keep", still with the token that gives the links back, and the switch
/// shows off.
#[test]
fn about_leaves_vmrc_links_to_an_app_that_took_them_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("c.toml");
    let links = format!("[links]\nvmrc = \"baud\"\nvmrc_previous = \"{TOKEN}\"\n");
    std::fs::write(&file, links).unwrap();
    let system = Fake::with(Some(Holder::Baud));
    let mut rt = launch(&file, None, &system);
    open_about(&mut rt);
    wait_in_about(&mut rt, "the switch on", checked);

    system.set(Some(vmrc()));
    in_about(&mut rt, |w| w.click("links-switch"));
    wait_in_about(&mut rt, "the switch off", |w| !checked(w) && !disabled(w));
    assert!(system.given_back().is_empty());
    assert_eq!(*system.holder.lock().unwrap(), Some(vmrc()));
    let keep = ("keep".to_owned(), Some(TOKEN.to_owned()));
    assert_eq!(saved(&file), Some(keep));
}

/// A change the system refuses says so and saves nothing new. "Use baud" when the owner
/// declines macOS's confirmation leaves the links with VMRC, and the next launch asks again.
/// Turning the switch off when the app that had the links is gone keeps "baud" and what gives
/// the links back, and the switch shows baud still has them.
#[test]
fn failed_link_changes_say_so_and_keep_what_gives_the_links_back() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("c.toml");
    let system = Fake::new();

    system.fail_next("The user canceled the operation.");
    let mut rt = launch(&file, Some(Engine::new()), &system);
    rt.wait_for("the question", |ui| shows(ui, QUESTION));
    rt.click("links-use-baud");
    rt.pump_until("the notice", failed);
    rt.pump_until("the links to be read again", |s| !s.ui.links.busy);
    assert_eq!(rt.state.ui.links.holder, Some(vmrc()));
    assert_eq!(saved(&file), None);
    drop(rt);
    let mut rt = launch(&file, None, &system);
    rt.wait_for("the question again", |ui| shows(ui, QUESTION));
    drop(rt);

    let links = format!("[links]\nvmrc = \"baud\"\nvmrc_previous = \"{TOKEN}\"\n");
    std::fs::write(&file, links).unwrap();
    system.set(Some(Holder::Baud));
    system.fail_next(&format!(
        "previous handler application no longer exists at {VMRC}"
    ));
    let mut rt = launch(&file, Some(Engine::new()), &system);
    open_about(&mut rt);
    wait_in_about(&mut rt, "the switch on", checked);
    in_about(&mut rt, |w| w.click("links-switch"));
    rt.pump_until("the notice", failed);
    wait_in_about(&mut rt, "the switch to read", |w| !disabled(w));
    assert!(
        in_about(&mut rt, |w| checked(w)),
        "baud still has the links"
    );
    assert_eq!(system.given_back(), [Some(TOKEN.to_owned())]);
    let kept = ("baud".to_owned(), Some(TOKEN.to_owned()));
    assert_eq!(saved(&file), Some(kept));
}

/// With no fake, the app changes vmrc:// links only in Rune's in-memory handlers, never the
/// system's. A launch takes links no app opens and saves nothing; the switch gives them back,
/// takes them with a token it saves, and gives them back with that token. What baud 0.2.0 saved
/// instead of a token (here an app's bundle) goes back through baud's own code on macOS, which a
/// test run refuses; elsewhere Rune removes baud's registration.
#[test]
fn headless_runs_change_vmrc_links_only_in_rune() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("c.toml");
    let path = file.clone();
    let mut rt = rt_with(None, SIZE, move || crate::config::load_from(&path));
    let handle = rt.handle();
    crate::link_handler::on_ready(&mut rt.state, handle);
    rt.pump_until("baud to take the links", |s| {
        s.ui.links.holder == Some(Holder::Baud) && !s.ui.links.busy
    });
    assert_eq!(rt.take_url_scheme_requests(), ["vmrc"]);
    assert_eq!(saved(&file), None);

    open_about(&mut rt);
    wait_in_about(&mut rt, "the switch on", |w| checked(w) && !disabled(w));
    in_about(&mut rt, |w| w.click("links-switch"));
    wait_in_about(&mut rt, "the switch off", |w| !checked(w) && !disabled(w));
    assert_eq!(rt.take_url_scheme_restore_requests(), ["vmrc"]);
    assert_eq!(saved(&file), Some(("keep".to_owned(), None)));

    in_about(&mut rt, |w| w.click("links-switch"));
    wait_in_about(&mut rt, "the switch on", |w| checked(w) && !disabled(w));
    assert_eq!(rt.take_url_scheme_requests(), ["vmrc"]);
    let (vmrc, token) = saved(&file).expect("the answer");
    assert_eq!(vmrc, "baud");
    let token = token.expect("what gives the links back");
    assert!(token.parse::<UrlSchemeRestoreToken>().is_ok(), "{token}");

    in_about(&mut rt, |w| w.click("links-switch"));
    wait_in_about(&mut rt, "the switch off", |w| !checked(w) && !disabled(w));
    assert_eq!(rt.take_url_scheme_restore_requests(), ["vmrc"]);
    assert_eq!(saved(&file), Some(("keep".to_owned(), Some(token))));

    in_about(&mut rt, |w| w.click("links-switch"));
    wait_in_about(&mut rt, "the switch on", |w| checked(w) && !disabled(w));
    assert_eq!(rt.take_url_scheme_requests(), ["vmrc"]);
    rt.state.ui.links.settings.previous = Some(VMRC.into());
    in_about(&mut rt, |w| w.click("links-switch"));
    rt.pump_until("the links to be given back", |s| !s.ui.links.busy);
    if cfg!(target_os = "macos") {
        assert!(
            in_about(&mut rt, |w| checked(w)),
            "baud still has the links"
        );
        assert!(rt.take_url_scheme_restore_requests().is_empty());
    } else {
        assert!(!in_about(&mut rt, |w| checked(w)));
        assert_eq!(rt.take_url_scheme_restore_requests(), ["vmrc"]);
        assert_eq!(saved(&file), Some(("keep".to_owned(), Some(VMRC.into()))));
    }
}
