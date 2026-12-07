//! Linux: `xdg-mime` and desktop files. baud's (`io.github.wegotomars.baud.desktop`) comes with
//! the .deb and .rpm packages; a bare binary has none, so it can't be a default app. An app is
//! named by its desktop file.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;

use super::{Holder, SCHEME, System};

/// baud's desktop file, as the packages install it.
const DESKTOP: &str = "io.github.wegotomars.baud.desktop";

/// The `xdg-mime` program to run.
pub struct Linux(pub &'static str);

fn mime() -> String {
    format!("x-scheme-handler/{SCHEME}")
}

/// Where desktop file `id` is installed, looked for as the XDG base directories say.
fn desktop_file(id: &str) -> Option<PathBuf> {
    let var = |name| std::env::var(name).ok().filter(|v: &String| !v.is_empty());
    let home = var("HOME").map(|h| format!("{h}/.local/share"));
    let data = var("XDG_DATA_HOME").or(home).into_iter();
    let system = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let dirs = data.chain(system.split(':').map(str::to_owned));
    dirs.map(|d| PathBuf::from(d).join("applications").join(id))
        .find(|f| f.is_file())
}

impl Linux {
    /// Runs `xdg-mime` with `args`; its output, or why it failed.
    fn xdg_mime(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new(self.0).args(args).output();
        let out = out.map_err(|e| match e.kind() {
            ErrorKind::NotFound => "xdg-mime isn't installed.".to_owned(),
            _ => format!("xdg-mime couldn't run: {e}"),
        })?;
        match out.status.success() {
            true => Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned()),
            false => Err(format!("xdg-mime failed ({}).", out.status)),
        }
    }
}

impl System for Linux {
    fn available(&self) -> bool {
        // Only an install from the .deb or .rpm package has baud's desktop file.
        desktop_file(DESKTOP).is_some()
    }

    fn holder(&self) -> Holder {
        let Ok(id) = self.xdg_mime(&["query", "default", &mime()]) else {
            return Holder::Unknown;
        };
        if id.is_empty() {
            return Holder::Nobody;
        }
        if id == DESKTOP {
            return Holder::Baud;
        }
        // The desktop file's Name, else its id.
        let text = desktop_file(&id).and_then(|f| std::fs::read_to_string(f).ok());
        let named = text.and_then(|t| {
            t.lines()
                .find_map(|l| Some(l.strip_prefix("Name=")?.to_owned()))
        });
        let name = named.unwrap_or_else(|| id.trim_end_matches(".desktop").to_owned());
        Holder::Other { name, id }
    }

    fn take(&self) -> Result<(), String> {
        self.xdg_mime(&["default", DESKTOP, &mime()]).map(drop)
    }

    fn give_back(&self, id: Option<&str>) -> Result<(), String> {
        let id = id.ok_or("No other app opens vmrc:// links.")?;
        self.xdg_mime(&["default", id, &mime()]).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty answer is nobody, which a launch takes the links from; no answer is unknown, and
    /// a launch leaves the links alone.
    #[test]
    fn a_failed_query_is_unknown_not_nobody() {
        assert_eq!(Linux("true").holder(), Holder::Nobody);
        assert_eq!(Linux("false").holder(), Holder::Unknown);
    }
}
