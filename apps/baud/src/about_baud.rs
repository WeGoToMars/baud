//! About baud: the logo, the version, whether a newer release is out, the licence and the
//! switch for vmrc:// links (`crate::link_handler`). It is one shared window. On macOS it opens
//! from the app menu. baud has no menu bar on Windows and Linux, so there it opens from the foot
//! of the sidebar. `crate::about` is something else: a machine's About section.

use baud_core::Trust;
use rune::{
    Cx, El, MenuItem, Pixels, SharedWindowSpec, TextStyle, Tx, WindowHandle, WindowOptions, col,
    el, row, text,
};
use rune_kit::{Button, ButtonVariant, Divider, Kit, Link, LinkVariant};
use serde::Deserialize;

use crate::State;

/// The window's key, which tests and `--window` find it by.
pub const KEY: &str = "about-baud";

/// The running version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The app icon (`tools/render-icon.sh` makes it from `assets/baud.icon`).
pub static ICON: &[u8] = include_bytes!("../../../assets/icon.png");

/// GitHub's latest release of baud.
const LATEST: &str = "https://api.github.com/repos/WeGoToMars/baud/releases/latest";

/// What the window keeps while it's open.
#[derive(Default)]
pub struct Window {
    handle: Option<WindowHandle>,
    /// The logo, decoded while the window is open.
    logo: Option<Pixels>,
    update: Update,
    /// Where the update check asks; tests point it at a loopback server.
    pub releases: Releases,
}

/// Where the update check asks, and the certificate it accepts there.
#[derive(Clone)]
pub struct Releases {
    pub url: String,
    pub trust: Trust,
}

impl Default for Releases {
    fn default() -> Self {
        Self {
            url: LATEST.into(),
            trust: Trust::WebPki,
        }
    }
}

/// The update check's answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Update {
    #[default]
    Checking,
    UpToDate,
    /// A newer version, and its release page.
    Available(String, String),
    Failed,
}

/// The app menu's "About baud", in place of the standard About panel.
pub fn menu_item() -> MenuItem<State> {
    MenuItem::about("About baud", open)
}

/// The sidebar's quiet way in, on Windows and Linux.
pub fn entry(k: &Kit) -> El {
    let link = Link::new("About baud")
        .variant(LinkVariant::Muted)
        .font(k.ty.small)
        .on_press_tx(open);
    row().px(8.0).child(link.build(k).key("about-baud"))
}

/// Opens About baud, or brings it to the front. Each opening checks for an update and reads
/// who opens vmrc:// links.
pub fn open(s: &mut State, tx: &mut Tx) {
    if let Some(w) = &s.ui.about.handle {
        w.focus();
        return;
    }
    s.ui.about.handle = Some(tx.open_shared_window(spec()));
    s.ui.about.logo = logo();
    check(s);
    crate::link_handler::read(s, false);
}

/// The window, for [`open`] and the scenes.
fn spec() -> SharedWindowSpec<State> {
    SharedWindowSpec::new(KEY, "About baud", (300.0, 350.0), view)
        .options(WindowOptions {
            resizable: false,
            ..WindowOptions::default()
        })
        .on_close(|s: &mut State, _| {
            let w = &mut s.ui.about;
            w.handle = None;
            w.logo = None;
        })
}

/// The `about` scene (`--window about-baud`): a newer release is out, and VMware Remote
/// Console opens vmrc:// links.
#[cfg(any(test, debug_assertions, feature = "tooling"))]
pub fn scene(s: &mut State) {
    s.ui.about.logo = logo();
    s.ui.about.update = Update::Available("0.2.0".into(), String::new());
    let (name, id) = ("VMware Remote Console".into(), String::new());
    s.ui.links.holder = Some(crate::link_handler::Holder::Other { name, id });
    rune::scene_window(spec());
}

/// The app icon's pixels.
fn logo() -> Option<Pixels> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(ICON))
        .read_info()
        .ok()?;
    let mut rgba = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut rgba).ok()?;
    let rgba8 = (frame.color_type, frame.bit_depth) == (png::ColorType::Rgba, png::BitDepth::Eight);
    rgba8.then(|| Pixels::from_rgba(frame.width, frame.height, rgba))
}

/// What GitHub says of a release.
#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
}

/// Asks for the latest release, off the UI thread. Only baud's user agent goes with it.
fn check(s: &mut State) {
    s.ui.about.update = Update::Checking;
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return;
    };
    let releases = s.ui.about.releases.clone();
    engine.runtime_handle().spawn(async move {
        let update = match latest(&releases).await {
            Ok(r) => match newer(&r.tag_name, VERSION) {
                Some(true) if r.html_url.starts_with("https://") => {
                    Update::Available(r.tag_name.trim_start_matches('v').into(), r.html_url)
                }
                Some(false) => Update::UpToDate,
                _ => Update::Failed,
            },
            Err(why) => {
                tracing::info!("update check failed ({why})");
                Update::Failed
            }
        };
        post(Box::new(move |s: &mut State| s.ui.about.update = update));
    });
}

async fn latest(releases: &Releases) -> Result<Release, String> {
    let client = baud_net::http_client(&releases.trust).map_err(|e| e.to_string())?;
    let client = client.build().map_err(|e| e.to_string())?;
    let resp = client.get(&releases.url).send().await;
    let resp = resp.map_err(|e| baud_net::error(e).to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let release = baud_net::json(resp, "latest release").await;
    release.map_err(|e| e.to_string())
}

/// Whether the release tagged `tag` (`v0.2.0`) is newer than `current` (`0.1.1`), by SemVer
/// precedence: build metadata doesn't count. `None` when either isn't a version.
fn newer(tag: &str, current: &str) -> Option<bool> {
    let version = |v: &str| semver::Version::parse(v.strip_prefix('v').unwrap_or(v)).ok();
    Some(version(tag)?.cmp_precedence(&version(current)?).is_gt())
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = crate::view::kit(cx, cx.system_dark());
    cx.foreground(k.c.text_base);
    let w = &s.ui.about;
    let mut top = col().key("about-top").w_full().gap(4.0).items_center();
    if let Some(logo) = &w.logo {
        top = top.child(el().key("about-logo").size(96.0, 96.0).pixels(logo).mb(8.0));
    }
    let muted = |words: String| text(words).font(k.ty.small).color(k.c.text_muted);
    top = top
        .child(text("baud").font(TextStyle::new(22.0, 600.0)))
        .child(muted(format!("Version {VERSION}")).key("about-version"))
        .child(update(&w.update, &k).mt(8.0));
    col()
        .key("about")
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .padding(24.0)
        .gap(16.0)
        .child(top)
        .child(Divider::horizontal().build(&k))
        .child(crate::link_handler::switch(s, &k))
        .child(el().grow(1.0))
        .child(muted("© 2026 Ihor Makhynia · MIT License".into()).key("about-legal"))
}

/// The update check's line, with a button to the release page when one is out.
fn update(update: &Update, k: &Kit) -> El {
    let line = |words: String| {
        let words = text(words).font(k.ty.small).color(k.c.text_muted);
        col()
            .w_full()
            .items_center()
            .child(words.key("about-update"))
    };
    match update {
        Update::Checking => line("Checking for updates…".into()),
        Update::UpToDate => line("baud is up to date".into()),
        Update::Failed => line("Couldn't check for updates".into()),
        Update::Available(version, page) => {
            let page = page.clone();
            let button = Button::new("Open release page")
                .variant(ButtonVariant::Submit)
                .on_press_tx(move |_: &mut State, tx| _ = tx.open_url(&page));
            line(format!("baud {version} is available!"))
                .gap(8.0)
                .child(button.build(k).key("about-release"))
        }
    }
}

#[cfg(test)]
mod tests {
    /// Tags compare by SemVer precedence, with or without a leading `v`: by their numbers, not
    /// as text, pre-releases in order and before their release, build metadata not counted;
    /// anything but a version isn't read.
    #[test]
    fn a_tag_is_newer_by_semver_precedence() {
        assert_eq!(super::newer("v0.2.0", "0.1.1"), Some(true));
        assert_eq!(super::newer("0.10.0", "0.9.3"), Some(true));
        assert_eq!(super::newer("v0.1.1", "0.1.1"), Some(false));
        assert_eq!(super::newer("v0.1.0", "0.1.1"), Some(false));
        assert_eq!(super::newer("v0.2.0-rc.2", "0.2.0-rc.1"), Some(true));
        assert_eq!(super::newer("v0.2.0", "0.2.0-rc.2"), Some(true));
        assert_eq!(super::newer("v0.2.0-rc.2", "0.2.0"), Some(false));
        assert_eq!(super::newer("v0.2.0+build.7", "0.2.0"), Some(false));
        assert_eq!(super::newer("nightly", "0.1.1"), None);
        assert_eq!(super::newer("v1.2", "0.1.1"), None);
    }
}
