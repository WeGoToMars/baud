//! The capture settings: the `[capture]` table of the connections file. They are app-wide and
//! shared by every console's screenshots (and recordings); the console toolbar's menus change
//! them.
//!
//! ```toml
//! [capture]
//! folder = "~/Pictures/baud"   # optional: else the Downloads folder
//! include_pointer = true       # draw the guest's pointer into captures
//! screenshot = "save"          # what the Screenshot button does: "save" or "copy"
//! video_size = "native"        # recordings: "native" (the guest's size) or one such as "1920x1080"
//! ffmpeg = "/opt/ffmpeg/bin/ffmpeg"  # optional: else ffmpeg is looked for on PATH and the usual folders
//! keep_awake = true            # recordings keep the computer from sleeping (the display may); off by default
//! ```
//!
//! A missing value takes its default. A wrong one does too, and is reported at launch. A change
//! writes only its own value, keeping the rest of the file and its comments.

use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Value};

/// What the Screenshot button does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shot {
    /// A PNG file in the capture folder.
    #[default]
    Save,
    /// An image on the clipboard.
    Copy,
}

/// A recording's video size, fixed for the whole file. A guest that changes resolution while
/// it records is scaled to fit, with black bars.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoSize {
    /// The guest's resolution when the recording starts.
    #[default]
    Native,
    /// Width and height, even numbers (H.264's 4:2:0 color wants them).
    Fixed(u32, u32),
}

/// The sizes a video can be: H.264 encoders take no more than 8192 a side.
pub const VIDEO_SIDE: std::ops::RangeInclusive<u32> = 16..=8192;

/// `n` rounded up to an even number.
pub fn even(n: u32) -> u32 {
    n + (n & 1)
}

impl VideoSize {
    /// `"native"`, or a size such as `"1920x1080"`, rounded up to even numbers.
    pub fn parse(v: &str) -> Option<VideoSize> {
        if v == "native" {
            return Some(VideoSize::Native);
        }
        let (w, h) = v.split_once('x')?;
        let side = |n: &str| n.trim().parse().ok().filter(|n| VIDEO_SIDE.contains(n));
        Some(VideoSize::Fixed(even(side(w)?), even(side(h)?)))
    }

    /// What [`VideoSize::parse`] reads back.
    pub fn saved(self) -> String {
        match self {
            VideoSize::Native => "native".into(),
            VideoSize::Fixed(w, h) => format!("{w}x{h}"),
        }
    }
}

/// The capture settings, as read at launch and changed since. `Default` knows no Downloads
/// folder (headless runs); reading the file looks it up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The folder the user chose; `None` follows the Downloads folder ([`Settings::folder`]).
    pub folder: Option<PathBuf>,
    /// The user's Downloads folder, if the system has one.
    pub downloads: Option<PathBuf>,
    /// Draw the guest's pointer into captures (never into the live view).
    pub include_pointer: bool,
    pub screenshot: Shot,
    pub video_size: VideoSize,
    /// The ffmpeg the user chose for recordings; `None` looks for one.
    pub ffmpeg: Option<PathBuf>,
    /// Keep the computer from sleeping while a recording runs. The display may still sleep, and
    /// the screen may lock.
    pub keep_awake: bool,
    /// The file they were read from and are saved to. `None` saves nothing: headless runs, and
    /// a system with no config folder.
    pub file: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            folder: None,
            downloads: None,
            include_pointer: true,
            screenshot: Shot::Save,
            video_size: VideoSize::Native,
            ffmpeg: None,
            keep_awake: false,
            file: None,
        }
    }
}

impl Settings {
    /// Where captures go: the chosen folder, else Downloads. `None` when neither is known, and
    /// then the first capture asks.
    pub fn folder(&self) -> Option<PathBuf> {
        self.folder.clone().or_else(|| self.downloads.clone())
    }
}

/// The `[capture]` settings of `doc`, the file at `path`. Each wrong value is a problem and
/// leaves its default; a relative folder or ffmpeg is taken from the file's folder, as profiles'
/// paths are.
pub(super) fn read(doc: &DocumentMut, path: &Path, problems: &mut Vec<String>) -> Settings {
    let dirs = rune::dirs::AppDirs::new("baud");
    let mut s = Settings {
        file: Some(path.to_owned()),
        downloads: dirs
            .as_ref()
            .and_then(|d| d.downloads())
            .map(Path::to_owned),
        ..Settings::default()
    };
    let Some(item) = doc.get("capture") else {
        return s;
    };
    let Some(table) = item.as_table_like() else {
        problems.push("[capture] should be a table; using the default capture settings".into());
        return s;
    };
    let shot = |v: &str| match v {
        "save" => Some(Shot::Save),
        "copy" => Some(Shot::Copy),
        _ => None,
    };
    let file = |item: &Item| {
        let f = item.as_str().filter(|f| !f.trim().is_empty());
        f.map(|f| super::resolve(Path::new(f), path.parent()))
    };
    for (key, item) in table.iter() {
        let (read, what) = match key {
            "folder" => (file(item).map(|f| s.folder = Some(f)), "a folder"),
            "ffmpeg" => (file(item).map(|f| s.ffmpeg = Some(f)), "a path to ffmpeg"),
            "video_size" => {
                let read = item.as_str().and_then(VideoSize::parse);
                let what = r#""native" or a size such as "1920x1080", 16 to 8192 a side"#;
                (read.map(|v| s.video_size = v), what)
            }
            "include_pointer" => (
                item.as_bool().map(|on| s.include_pointer = on),
                "true or false",
            ),
            "keep_awake" => (item.as_bool().map(|on| s.keep_awake = on), "true or false"),
            "screenshot" => {
                let read = item.as_str().and_then(shot);
                (read.map(|v| s.screenshot = v), r#""save" or "copy""#)
            }
            _ => {
                problems.push(format!("In [capture], {key} isn't a capture setting"));
                continue;
            }
        };
        if read.is_none() {
            problems.push(format!(
                "In [capture], {key} should be {what}; using the default"
            ));
        }
    }
    s
}

/// Sets `key = value` in the `[capture]` table of `file`; the returned work writes it, off the
/// UI thread ([`super::write::save`]).
pub fn save(
    file: &Path,
    key: &'static str,
    value: impl Into<Value>,
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    super::write::save(file, "capture", key.into(), Some(value.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_text(text: &str, path: &Path) -> (Settings, Vec<String>) {
        let doc: DocumentMut = text.parse().unwrap();
        let mut problems = Vec::new();
        (read(&doc, path, &mut problems), problems)
    }

    /// Two changes whose writes run in the other order: the file ends with the newest values.
    #[test]
    fn writes_out_of_order_leave_the_newest_value() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("connections.toml");
        let older = save(&file, "screenshot", "copy");
        let newer = save(&file, "screenshot", "save");
        newer().unwrap();
        older().unwrap();
        let (s, _) = read_text(&std::fs::read_to_string(&file).unwrap(), &file);
        assert_eq!(s.screenshot, Shot::Save);
    }
}
