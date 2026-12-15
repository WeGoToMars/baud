//! Windows: the registry. `HKEY_CLASSES_ROOT\vmrc` is the merged view: the user's
//! `HKEY_CURRENT_USER\Software\Classes\vmrc` over the machine's, where VMRC's installer writes.
//! Rune makes baud the default by writing the user's key, and gives it back with its token. baud
//! 0.2.0 saved the command the user's key held before instead, and giving links back writes that
//! command again. When the user's key had none, it is empty and giving links back just removes
//! baud's key.

use std::path::Path;

use rune::{AppHandle, UrlSchemeRestoreToken};
use windows_registry::{CLASSES_ROOT, CURRENT_USER};

use super::{Desktop, Holder, SCHEME, System};
use crate::State;

pub struct Windows;

/// The program a `shell\open\command` runs: the quoted path, or the first word.
fn program(command: &str) -> &str {
    match command.trim_start().strip_prefix('"') {
        Some(quoted) => quoted.split('"').next().unwrap_or_default(),
        None => command.split_whitespace().next().unwrap_or_default(),
    }
}

/// The user's own key for the scheme.
fn user_key() -> String {
    format!(r"Software\Classes\{SCHEME}")
}

impl System for Windows {
    fn holder(&self, _: &AppHandle<State>) -> Option<Holder> {
        Some(holder())
    }

    fn take(&self, app: &AppHandle<State>) -> Result<String, String> {
        Desktop.take(app)
    }

    fn give_back(&self, app: &AppHandle<State>, previous: Option<&str>) -> Result<(), String> {
        match previous.map(str::parse::<UrlSchemeRestoreToken>) {
            Some(Ok(_)) => Desktop.give_back(app, previous),
            _ => give_back(previous),
        }
    }
}

/// Who opens vmrc:// links, as the merged view says.
fn holder() -> Holder {
    let command = |root: &windows_registry::Key, path: String| {
        let key = root.open(format!(r"{path}\shell\open\command")).ok()?;
        key.get_string("").ok().filter(|c| !c.trim().is_empty())
    };
    let Some(merged) = command(CLASSES_ROOT, SCHEME.into()) else {
        return Holder::Nobody;
    };
    let exe = std::env::current_exe().unwrap_or_default();
    let program = Path::new(program(&merged));
    if program.as_os_str().eq_ignore_ascii_case(&exe) {
        return Holder::Baud;
    }
    // Another copy of baud (an older download, which may be gone): nothing to give the
    // links back to, so a launch takes them for this copy without asking.
    if let (Some(a), Some(b)) = (program.file_name(), exe.file_name())
        && a.eq_ignore_ascii_case(b)
    {
        return Holder::Nobody;
    }
    let name = program.file_stem();
    let name = name.map_or_else(|| merged.clone(), |n| n.to_string_lossy().into_owned());
    Holder::Other(name)
}

/// Gives the links back to the command baud 0.2.0 saved (`id`), or with none removes baud's key.
fn give_back(id: Option<&str>) -> Result<(), String> {
    let failed = |e: windows_registry::Result<()>| e.map_err(|e| e.message());
    // A key that isn't there is already gone.
    if CURRENT_USER.open(user_key()).is_ok() {
        failed(CURRENT_USER.remove_tree(user_key()))?;
    }
    let Some(command) = id.filter(|c| !c.is_empty()) else {
        return Ok(());
    };
    let key = CURRENT_USER.create(user_key()).map_err(|e| e.message())?;
    failed(key.set_string("", format!("URL:{SCHEME}")))?;
    failed(key.set_string("URL Protocol", ""))?;
    let open = key.create(r"shell\open\command").map_err(|e| e.message())?;
    failed(open.set_string("", command))
}
