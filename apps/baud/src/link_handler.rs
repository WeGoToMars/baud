//! Whether vmrc:// links open in baud: the system's default app for the scheme, the question
//! the first launches ask, and About baud's switch. The owner's answer lives in `[links]` of the
//! connections file (`config::links`).
//!
//! Until the owner has answered, each launch reads who opens the links. Nobody: baud takes them
//! without asking. Another app: a dialog asks, and only its buttons answer; closing it asks
//! again at the next launch. Rune makes baud the default (`AppHandle::register_url_scheme`,
//! macOS and Windows), and records the request instead in headless runs; Linux has `xdg-mime`.
//! Reading who has the links and giving them back is each OS's own ([`System`]), and tests use
//! a fake.

// Its tests run on any Unix.
#[cfg(all(unix, any(test, not(target_os = "macos"))))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::sync::Arc;

use rune::{AppHandle, El, UrlSchemeError, row};
use rune_kit::{Button, ButtonVariant, Dialog, Kit, Switch};

use crate::config::links::{Decision, Settings};
use crate::{Modal, State};

/// The scheme.
pub const SCHEME: &str = "vmrc";

/// Who opens vmrc:// links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holder {
    Nobody,
    Baud,
    /// The system didn't say: a launch neither takes the links nor asks.
    Unknown,
    /// Another app: its name, and what gives the links back to it ([`System::give_back`]).
    Other {
        name: String,
        id: String,
    },
}

/// How this OS keeps its default app for vmrc:// links. Each call may block (a process, the
/// registry, a confirmation macOS shows): call them off the UI thread.
pub trait System: Send + Sync {
    /// Whether baud can be the default app in this build.
    fn available(&self) -> bool {
        true
    }
    /// Who opens vmrc:// links now.
    fn holder(&self) -> Holder;
    /// Makes baud the default where Rune can't (Linux).
    fn take(&self) -> Result<(), String> {
        Err("This system didn't let baud open vmrc:// links.".into())
    }
    /// Gives the links to the app `id` names (a [`Holder::Other`]'s), or with `None` to another
    /// app the system knows for them.
    fn give_back(&self, id: Option<&str>) -> Result<(), String>;
}

/// A build that can't be the default app: tests and headless runs, which never touch the
/// system's handlers, and systems baud has no code for.
struct Never(&'static str);

impl System for Never {
    fn available(&self) -> bool {
        false
    }
    fn holder(&self) -> Holder {
        Holder::Nobody
    }
    fn give_back(&self, _: Option<&str>) -> Result<(), String> {
        Err(self.0.into())
    }
}

/// This OS's handlers, or none in tests and headless runs.
fn system() -> Arc<dyn System> {
    if cfg!(test) || rune::is_headless() {
        return Arc::new(Never("This run doesn't change the system's apps."));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    let os = linux::Linux("xdg-mime");
    #[cfg(target_os = "macos")]
    let os = macos::Mac;
    #[cfg(windows)]
    let os = windows::Windows;
    Arc::new(os)
}

/// What baud knows about vmrc:// links.
pub struct Links {
    /// This OS's handlers; tests put a fake here.
    pub system: Arc<dyn System>,
    /// The owner's answer.
    pub settings: Settings,
    /// Who opens them, as last read; `None` before the first read.
    pub holder: Option<Holder>,
    /// Whether baud can be the default app here, as last read.
    pub available: bool,
    /// A change is on its way.
    pub busy: bool,
    /// Brings answers back to the UI thread and asks Rune for the scheme; from `on_ready` on.
    handle: Option<AppHandle<State>>,
}

impl Default for Links {
    fn default() -> Self {
        Self {
            system: system(),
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
    if s.ui.links.settings.vmrc.is_none() {
        read(s, true);
    }
}

/// Reads who opens the links, off the UI thread; at `launch`, acts on it.
pub fn read(s: &State, launch: bool) {
    let system = s.ui.links.system.clone();
    let work = move || {
        let available = system.available();
        let holder = available.then(|| system.holder());
        (available, holder)
    };
    off_thread(s, work, move |s, (available, holder)| {
        let links = &mut s.ui.links;
        links.available = available;
        links.holder = holder.clone();
        match holder.filter(|_| launch) {
            Some(Holder::Nobody) => take(s, false),
            Some(Holder::Other { name, .. }) => _ = s.ui.open(Modal::LinkHandler(name)),
            _ => {}
        }
    });
}

/// Runs `work` off the UI thread and hands its answer to `land` on it.
fn off_thread<T: Send + 'static>(
    s: &State,
    work: impl FnOnce() -> T + Send + 'static,
    land: impl FnOnce(&mut State, T) + Send + 'static,
) {
    let Some(handle) = s.ui.links.handle.clone() else {
        return;
    };
    std::thread::spawn(move || {
        let answer = work();
        handle.update(move |s: &mut State, _| land(s, answer));
    });
}

/// "Use baud", or the switch turned on: remembers what had the links and takes them.
pub fn use_baud(s: &mut State) {
    let links = &s.ui.links;
    let previous = match &links.holder {
        Some(Holder::Other { id, .. }) => Some(id.clone()),
        _ => links.settings.previous.clone(),
    };
    decide(s, Decision::Baud, previous);
    take(s, true);
}

/// "Keep `<App>`": the app that has the links keeps them.
fn keep(s: &mut State) {
    crate::dialog::close(s);
    let previous = s.ui.links.settings.previous.clone();
    decide(s, Decision::Keep, previous);
}

/// The switch turned off: gives the links back to the app that had them.
pub fn give_back(s: &mut State) {
    let previous = s.ui.links.settings.previous.clone();
    decide(s, Decision::Keep, previous.clone());
    s.ui.links.busy = true;
    let system = s.ui.links.system.clone();
    let work = move || {
        let given = system.give_back(previous.as_deref());
        given.map(|()| system.holder())
    };
    off_thread(s, work, |s, given| landed(s, given, true));
}

/// Makes baud the default app. A change the owner asked for (`asked`) says when it fails.
fn take(s: &mut State, asked: bool) {
    let Some(handle) = s.ui.links.handle.clone() else {
        return;
    };
    s.ui.links.busy = true;
    let system = s.ui.links.system.clone();
    let work = move || match futures::executor::block_on(handle.register_url_scheme(SCHEME)) {
        Ok(()) => Ok(Holder::Baud),
        Err(UrlSchemeError::Unsupported(_)) => system.take().map(|()| Holder::Baud),
        Err(UrlSchemeError::Failed(why)) => Err(why),
        Err(e) => Err(e.to_string()),
    };
    off_thread(s, work, move |s, taken| landed(s, taken, asked));
}

/// Where a change ended: who has the links now, or why it failed.
fn landed(s: &mut State, result: Result<Holder, String>, asked: bool) {
    s.ui.links.busy = false;
    match result {
        Ok(holder) => s.ui.links.holder = Some(holder),
        Err(why) if asked => {
            let notice = format!("Couldn't change which app opens vmrc:// links\n{why}");
            s.dispatch(baud_engine::Command::Notify(
                baud_engine::NoticeKind::Error,
                notice,
            ));
        }
        Err(why) => tracing::warn!("vmrc:// links stay with no app ({why})"),
    }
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
                    use_baud(s);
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
            false => use_baud(s),
        })
        .build(k)
        .key("links-switch")
}
