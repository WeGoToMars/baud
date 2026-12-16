//! Whether vmrc:// links open in baud: the `[links]` table of the connections file. The first
//! launch's question and About baud's switch write it (`crate::link_handler`).
//!
//! ```toml
//! [links]
//! vmrc = "baud"   # who opens vmrc:// links: "baud", or "keep" for the app that had them
//! vmrc_previous = "rune-url-scheme-restore:v1:…"  # what turning it off gives them back with
//! ```
//!
//! `vmrc_previous` is the token Rune gave when baud took the links. baud 0.2.0 saved what the
//! system called the app before instead: its bundle on macOS, its command on Windows, its
//! desktop file on Linux.

use std::path::{Path, PathBuf};

use toml_edit::DocumentMut;

/// What the owner chose for vmrc:// links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// baud opens them.
    Baud,
    /// The app that had them keeps them.
    Keep,
}

impl Decision {
    fn name(self) -> &'static str {
        match self {
            Decision::Baud => "baud",
            Decision::Keep => "keep",
        }
    }
}

/// The `[links]` table as read at launch and changed since.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// `None` until the owner chose: each launch checks who opens the links until then.
    pub vmrc: Option<Decision>,
    /// What gives the links back when baud stops opening them: Rune's restore token, or what
    /// baud 0.2.0 saved.
    pub previous: Option<String>,
    /// The file they were read from and are saved to. `None` saves nothing.
    pub file: Option<PathBuf>,
}

/// The `[links]` of `doc`, the file at `path`. A value baud can't read is a problem and is
/// skipped.
pub(super) fn read(doc: &DocumentMut, path: &Path, problems: &mut Vec<String>) -> Settings {
    let mut s = Settings {
        file: Some(path.to_owned()),
        ..Settings::default()
    };
    let Some(table) = doc.get("links").and_then(|t| t.as_table_like()) else {
        return s;
    };
    for (key, item) in table.iter() {
        match (key, item.as_str()) {
            ("vmrc", Some("baud")) => s.vmrc = Some(Decision::Baud),
            ("vmrc", Some("keep")) => s.vmrc = Some(Decision::Keep),
            ("vmrc_previous", Some(p)) => s.previous = Some(p.to_owned()),
            _ => problems.push(format!(
                "In [links], {key} = {} isn't something baud reads",
                item.to_string().trim()
            )),
        }
    }
    s
}

/// Saves `vmrc` and what links go back to; the returned work writes it, off the UI thread.
pub fn save(
    file: &Path,
    vmrc: Decision,
    previous: Option<String>,
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    super::write::edit(file, move |doc| {
        let table = super::write::table_mut(doc.as_table_mut(), "links")?;
        super::write::set(table, "vmrc", vmrc.name());
        match previous {
            Some(p) => super::write::set(table, "vmrc_previous", p),
            None => drop(table.remove("vmrc_previous")),
        }
        Ok(())
    })
}
