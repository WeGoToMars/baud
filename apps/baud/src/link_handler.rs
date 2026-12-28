//! Whether vmrc:// links open in baud: the system's default app for the scheme, the question
//! the first launches ask, and About baud's switch. The owner's answer lives in `[links]` of the
//! connections file (`config::links`).
//!
//! Until the owner has answered, each launch reads who opens the links. Nobody: baud takes them
//! without asking. Another app: a dialog asks, and only its buttons answer; closing it asks
//! again at the next launch. Rune reads and changes the system's default app
//! (`AppHandle::url_scheme_status`, `claim_url_scheme`, `restore_url_scheme`), and keeps one in
//! memory in headless runs and tests. Taking the links gives a token that gives them back; when
//! the owner asked for the change, it's saved once the system has made it. Tests stand another
//! app in with a fake [`System`].

#[cfg(target_os = "macos")]
mod macos;

use std::io::{ErrorKind, Read};
use std::path::Path;
use std::sync::Arc;

use futures::executor::block_on;
use rune::{AppHandle, El, UrlSchemeError, UrlSchemeHandler, UrlSchemeRestoreToken, row};
use rune_kit::{Button, ButtonVariant, Dialog, Kit, Switch};

use crate::config::links::{Decision, Settings};
use crate::{Modal, State};

/// The scheme.
pub const SCHEME: &str = "vmrc";

/// baud's app id, as `main` sets it: the bundle identifier on macOS, the desktop file's name on
/// Linux. Every build holds this text, which tells a copy of baud whatever its file is called.
pub const APP_ID: &str = "io.github.wegotomars.baud";

/// baud's program, as it's released.
const PROGRAM: &str = if cfg!(windows) { "baud.exe" } else { "baud" };

/// The largest program to search for baud's id; baud's own is far smaller.
const PROGRAM_BYTES: u64 = 256 << 20;

/// Who opens vmrc:// links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holder {
    Nobody,
    Baud,
    /// The system didn't say: a launch neither takes the links nor asks.
    Unknown,
    /// Another app, by name.
    Other(String),
}

/// The system's default app for vmrc:// links. Each call blocks (on the UI thread's answer, or
/// a confirmation macOS shows): call them off the UI thread.
pub trait System: Send + Sync {
    /// Who opens the links now; `None` where baud can't be their app.
    fn holder(&self, app: &AppHandle<State>) -> Option<Holder>;
    /// Makes baud their app, and returns what gives them back, to save as `vmrc_previous`.
    fn take(&self, app: &AppHandle<State>) -> Result<String, String>;
    /// Gives them back with what was saved.
    fn give_back(&self, app: &AppHandle<State>, previous: Option<&str>) -> Result<(), String>;
}

/// The system's default apps, through Rune.
struct Desktop;

impl System for Desktop {
    fn holder(&self, app: &AppHandle<State>) -> Option<Holder> {
        let status = match block_on(app.url_scheme_status(SCHEME)) {
            Ok(status) => status,
            Err(UrlSchemeError::Unsupported(_)) => return None,
            Err(e) => {
                tracing::warn!("couldn't read which app opens vmrc:// links ({})", why(e));
                return Some(Holder::Unknown);
            }
        };
        if !status.can_claim {
            return None;
        }
        Some(match status.handler {
            None => Holder::Nobody,
            Some(h) if h.is_current_app => Holder::Baud,
            // Another copy of baud (an older download, which may be gone): nothing to give the
            // links back to, so a launch takes them for this copy without asking.
            Some(h) if is_baud(&h) => Holder::Nobody,
            Some(h) => Holder::Other(name(h)),
        })
    }

    fn take(&self, app: &AppHandle<State>) -> Result<String, String> {
        let token = block_on(app.claim_url_scheme(SCHEME)).map_err(why)?;
        Ok(token.to_string())
    }

    fn give_back(&self, app: &AppHandle<State>, previous: Option<&str>) -> Result<(), String> {
        let previous = previous.filter(|p| !p.is_empty());
        let token = match previous.map(str::parse::<UrlSchemeRestoreToken>) {
            Some(Ok(token)) => Some(token),
            // What baud 0.2.0 saved: the app's bundle on macOS, which Rune can't give the links
            // to. Elsewhere it was the app's command or desktop file, and removing baud's own
            // registration hands the links to the system's next choice.
            #[cfg(target_os = "macos")]
            Some(Err(_)) => return macos::give_back(previous),
            _ => None,
        };
        match block_on(app.restore_url_scheme(SCHEME, token.as_ref())) {
            Ok(_) => Ok(()),
            // Nothing was saved, and macOS has no registration of baud's own to remove.
            #[cfg(target_os = "macos")]
            Err(UrlSchemeError::Unsupported(_)) => macos::give_back(None),
            Err(e) => Err(why(e)),
        }
    }
}

/// Whether `handler` is a copy of baud: by its app id or by its program.
fn is_baud(handler: &UrlSchemeHandler) -> bool {
    let id = handler
        .id
        .as_deref()
        .map(|id| id.trim_end_matches(".desktop"));
    id == Some(APP_ID) || handler.path.as_deref().is_some_and(is_baud_program)
}

/// Whether the program at `path` is baud: it has baud's name, as "baud-0.3.0 (1).exe" does, and
/// holds its id. Of one that's gone, only the exact name is left to go by. When in doubt it isn't
/// baud, and the owner is asked.
fn is_baud_program(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if !name.to_ascii_lowercase().starts_with("baud") {
        return false;
    }
    match std::fs::metadata(path) {
        Ok(file) if file.is_file() && file.len() <= PROGRAM_BYTES => {
            let mut program = Vec::new();
            let read = std::fs::File::open(path)
                .and_then(|f| f.take(PROGRAM_BYTES).read_to_end(&mut program));
            read.is_ok() && memchr::memmem::find(&program, APP_ID.as_bytes()).is_some()
        }
        Err(e) if e.kind() == ErrorKind::NotFound => name.eq_ignore_ascii_case(PROGRAM),
        _ => false,
    }
}

/// What to call the app `handler` names.
fn name(handler: UrlSchemeHandler) -> String {
    let stem = handler.path.as_deref().and_then(|p| p.file_stem());
    let stem = stem.map(|s| s.to_string_lossy().into_owned());
    handler
        .name
        .or(stem)
        .or(handler.id)
        .unwrap_or_else(|| "Another app".into())
}

/// Why Rune's request failed, in its own words.
fn why(e: UrlSchemeError) -> String {
    match e {
        UrlSchemeError::Unsupported(why) | UrlSchemeError::Failed(why) => why,
        e => e.to_string(),
    }
}

/// What baud knows about vmrc:// links.
pub struct Links {
    /// The system's default apps; tests put a fake here.
    pub system: Arc<dyn System>,
    /// The owner's answer.
    pub settings: Settings,
    /// Who opens them, as last read; `None` before the first read and where baud can't be
    /// their app.
    pub holder: Option<Holder>,
    /// Whether baud can be their app here, as last read.
    pub available: bool,
    /// A change is on its way.
    pub busy: bool,
    /// Brings answers back to the UI thread and asks Rune for the scheme; from `on_ready` on.
    handle: Option<AppHandle<State>>,
}

impl Default for Links {
    fn default() -> Self {
        Self {
            system: Arc::new(Desktop),
            settings: Settings::default(),
            holder: None,
            available: true,
            busy: false,
            handle: None,
        }
    }
}

/// At launch, after the first frame: until the owner has answered, reads who opens the links
/// and takes them or asks.
pub fn on_ready(s: &mut State, handle: AppHandle<State>) {
    s.ui.links.handle = Some(handle);
    // A build made with `cargo build` leaves the links alone until they're switched on in About
    // baud. CI and the Nix package set `BAUD_OFFICIAL_BUILD`.
    let from_source = option_env!("BAUD_OFFICIAL_BUILD").is_none() && !cfg!(test);
    if s.ui.links.settings.vmrc.is_none() && !from_source {
        read(s, true);
    }
}

/// Reads who opens the links, off the UI thread; at `launch`, acts on it.
pub fn read(s: &State, launch: bool) {
    let system = s.ui.links.system.clone();
    off_thread(
        s,
        move |app| system.holder(app),
        move |s, holder| {
            seen(s, holder.clone());
            match holder.filter(|_| launch) {
                Some(Holder::Nobody) => take(s, false),
                Some(Holder::Other(name)) => _ = s.ui.open(Modal::LinkHandler(name)),
                _ => {}
            }
        },
    );
}

/// Runs `work` off the UI thread and hands its answer to `land` on it.
fn off_thread<T: Send + 'static>(
    s: &State,
    work: impl FnOnce(&AppHandle<State>) -> T + Send + 'static,
    land: impl FnOnce(&mut State, T) + Send + 'static,
) {
    let Some(handle) = s.ui.links.handle.clone() else {
        return;
    };
    std::thread::spawn(move || {
        let answer = work(&handle);
        handle.update(move |s: &mut State, _| land(s, answer));
    });
}

/// "Keep `<App>`": the app that has the links keeps them.
fn keep(s: &mut State) {
    crate::dialog::close(s);
    let previous = s.ui.links.settings.previous.clone();
    decide(s, Decision::Keep, previous);
}

/// "Use baud", or the switch turned on: makes baud the default app. When the owner asked for it
/// (`asked`), the answer and what gives the links back are saved once the system has made the
/// change, and a failure shows a notice.
fn take(s: &mut State, asked: bool) {
    s.ui.links.busy = true;
    let system = s.ui.links.system.clone();
    let work = move |app: &AppHandle<State>| (system.take(app), system.holder(app));
    off_thread(s, work, move |s, (taken, holder)| {
        match taken {
            Ok(previous) if asked => decide(s, Decision::Baud, Some(previous)),
            Ok(_) => {}
            Err(why) => failed(s, &why, asked),
        }
        landed(s, holder);
    });
}

/// The switch turned off: gives the links back to the app that had them, unless another app
/// took them since or no app has them. The answer is saved once that's done; on failure, the
/// answer and what gives the links back stay as they were.
pub fn give_back(s: &mut State) {
    s.ui.links.busy = true;
    let system = s.ui.links.system.clone();
    let previous = s.ui.links.settings.previous.clone();
    let work = move |app: &AppHandle<State>| {
        let given = match system.holder(app) {
            Some(Holder::Nobody | Holder::Other(_)) => Ok(()),
            _ => system.give_back(app, previous.as_deref()),
        };
        (given, system.holder(app))
    };
    off_thread(s, work, |s, (given, holder)| {
        match given {
            Ok(()) => {
                let previous = s.ui.links.settings.previous.clone();
                decide(s, Decision::Keep, previous);
            }
            Err(why) => failed(s, &why, true),
        }
        landed(s, holder);
    });
}

/// Where a change ended: who has the links now.
fn landed(s: &mut State, holder: Option<Holder>) {
    s.ui.links.busy = false;
    seen(s, holder);
}

/// Who has the links, as just read.
fn seen(s: &mut State, holder: Option<Holder>) {
    let links = &mut s.ui.links;
    links.available = holder.is_some();
    links.holder = holder;
}

/// Why a change failed: a notice when the owner `asked` for it.
fn failed(s: &mut State, why: &str, asked: bool) {
    if !asked {
        tracing::warn!("vmrc:// links stay with no app ({why})");
        return;
    }
    let notice = format!("Couldn't change which app opens vmrc:// links\n{why}");
    s.dispatch(baud_engine::Command::Notify(
        baud_engine::NoticeKind::Error,
        notice,
    ));
}

/// Stores the owner's answer.
fn decide(s: &mut State, vmrc: Decision, previous: Option<String>) {
    let settings = &mut s.ui.links.settings;
    settings.vmrc = Some(vmrc);
    settings.previous = previous.clone();
    if let Some(file) = &settings.file {
        let work = crate::config::links::save(file, vmrc, previous);
        s.off_thread("Couldn't save which app opens vmrc:// links", work);
    }
}

/// The first launches' question, while another app (`name`) opens the links.
pub fn dialog(name: &str, k: &Kit, layer: &mut Vec<El>) {
    let buttons = row()
        .key("links-buttons")
        .gap(8.0)
        .child(
            Button::new(format!("Keep {name}"))
                .variant(ButtonVariant::Ghost)
                .on_press(keep)
                .build(k)
                .key("links-keep"),
        )
        .child(
            Button::new("Use baud")
                .variant(ButtonVariant::Submit)
                .on_press(|s: &mut State| {
                    crate::dialog::close(s);
                    take(s, true);
                })
                .build(k)
                .key("links-use-baud"),
        );
    let title = format!("{name} opens vmrc:// links now. Open them in baud instead?");
    Dialog::new("links", title)
        .description("You can change this later in About baud.")
        .open(true)
        .fit()
        .width(420.0)
        .on_close(crate::dialog::close)
        .footer(buttons)
        .build(k, layer);
}

/// About baud's switch, disabled where baud can't be the default app.
pub fn switch(s: &State, k: &Kit) -> El {
    let links = &s.ui.links;
    let on = links.holder == Some(Holder::Baud);
    let read = links.holder.is_some() || !links.available;
    Switch::new(on)
        .label("Open vmrc:// links in baud")
        .disabled(!read || links.busy || !links.available)
        .on_toggle(move |s: &mut State| match on {
            true => give_back(s),
            false => take(s, true),
        })
        .build(k)
        .key("links-switch")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of baud has its name and holds its id: an app with only one of them isn't baud. Of
    /// a program that's gone, only the name is left to go by.
    #[test]
    fn a_copy_of_baud_is_known_by_its_name_and_the_id_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let program = |name: &str, holds: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("MZ\0\u{1}{holds}\0rest")).unwrap();
            path
        };
        assert!(is_baud_program(&program("baud-0.2.0 (1).exe", APP_ID)));
        assert!(!is_baud_program(&program(PROGRAM, "com.example.other")));
        assert!(!is_baud_program(&program("vmrc.exe", "VMware")));
        assert!(!is_baud_program(&program("launcher.exe", APP_ID)));
        // It's there, but can't be read as a program.
        let folder = dir.path().join("folder").join(PROGRAM);
        std::fs::create_dir_all(&folder).unwrap();
        assert!(!is_baud_program(&folder));
        let gone = dir.path().join("gone");
        assert!(is_baud_program(&gone.join(PROGRAM)));
        assert!(!is_baud_program(&gone.join("vmrc.exe")));
        // This build holds it too.
        assert!(is_baud_program(&std::env::current_exe().unwrap()));
    }
}
