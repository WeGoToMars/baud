//! Screenshots of a console: the guest's screen at its own resolution (no toolbar, no
//! scaling), from the toolbar's Screenshot button. A click saves a PNG in the capture folder
//! or copies it. The shared Capture options menu configures screenshots and recordings. The
//! settings are app-wide and saved in the connections file ([`crate::config::capture`]).
//!
//! The PNG is encoded off the UI thread. A saved file brings a message with Show; a failure,
//! one that says why. The message shows in the console's own window.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use baud_console::Capture;
use baud_core::ObjectRef;
use baud_engine::{Command, NoticeKind};
use rune::{
    ClipboardContent, ClipboardImage, El, FileDialogOptions, Icon, LocalTime, Tx, el, icon, row,
};
use rune_kit::{IconButton, IconButtonVariant, Kit, Menu, MenuItem, Toast};

use super::menu::MenuButton;
use super::{Console, Place, ToolMenu, at, at_mut, record};
use crate::config::capture::{self as settings, Settings, Shot};
use crate::{Popup, State};

/// Screenshot: a camera.
static CAMERA: Icon = Icon {
    name: "baud-console-screenshot",
    view: 16.0,
    body: r#"<path d="M2.5 5.5C2.5 4.95 2.95 4.5 3.5 4.5H5.25L6.25 3H9.75L10.75 4.5H12.5C13.05 4.5 13.5 4.95 13.5 5.5V12C13.5 12.55 13.05 13 12.5 13H3.5C2.95 13 2.5 12.55 2.5 12V5.5Z" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linejoin="round"/><circle cx="8" cy="8.6" r="2.3" fill="none" stroke="currentColor" stroke-width="1.1"/>"#,
};

/// The capture settings, and a screenshot waiting for `poll` to copy it.
#[derive(Default)]
pub struct CaptureUi {
    pub settings: Settings,
    /// Encoded off the UI thread, with the machine whose console it shows.
    clip: Option<(ObjectRef, ClipboardImage)>,
}

/// Feedback for a console action.
pub struct Note {
    title: &'static str,
    /// The file's name, or why it failed; nothing for a copy.
    text: String,
    /// The saved file, for Show.
    saved: Option<PathBuf>,
    failed: bool,
}

impl Note {
    /// A capture saved at `path`: its name, and Show.
    pub fn saved(title: &'static str, path: PathBuf) -> Note {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        Note {
            title,
            text: name.into_owned(),
            saved: Some(path),
            failed: false,
        }
    }

    /// A screenshot put on the clipboard.
    pub fn copied() -> Note {
        Self::message("Screenshot copied", "")
    }

    pub(super) fn message(title: &'static str, text: &str) -> Note {
        Note {
            title,
            text: text.into(),
            saved: None,
            failed: false,
        }
    }

    /// A capture that failed, and why.
    pub fn failed(title: &'static str, why: String) -> Note {
        Note {
            title,
            text: why,
            saved: None,
            failed: true,
        }
    }
}

/// Shows `note` in the window of `vm`'s console, or as a notice in the main window when that
/// console has closed since.
pub fn tell(s: &mut State, vm: &ObjectRef, note: Note) {
    if let Some(c) = super::find(s, vm).and_then(|p| at_mut(s, p)) {
        c.note = Some(note);
        return;
    }
    let kind = match note.failed {
        false => NoticeKind::Info,
        true => NoticeKind::Error,
    };
    s.dispatch(Command::Notify(
        kind,
        format!("{}\n{}", note.title, note.text),
    ));
}

/// A message in the console window's toast region.
pub fn note_toast(c: &Console, place: Place, k: &Kit) -> Option<El> {
    let note = c.note.as_ref()?;
    let clear = move |s: &mut State| {
        if let Some(c) = at_mut(s, place) {
            c.note = None;
        }
    };
    let mut toast = Toast::new("capture-note", note.title);
    if !note.text.is_empty() {
        toast = toast.description(note.text.clone());
    }
    toast = match note.failed {
        false => toast.lead(icon(k.glyph.check, 16.0).color(k.c.success.icon)),
        // A failure interrupts a screen reader; a saved file waits its turn.
        true => toast
            .lead(icon(k.glyph.circle_x, 16.0).color(k.c.danger.icon))
            .role("alert"),
    };
    if let Some(path) = note.saved.clone() {
        toast = toast.action(k, "Show", true, move |s: &mut State, tx: &mut Tx| {
            let _ = tx.reveal_path(&path);
            clear(s);
        });
    }
    Some(toast.on_close(clear).build(k))
}

/// Screenshot and Record share one toolbar group and an always-available options menu.
pub(super) fn controls(s: &State, c: &Console, place: Place, k: &Kit, layer: &mut Vec<El>) -> El {
    let more = MenuButton {
        key: "console-capture",
        icon: &rune_kit::glyphs::CHEVRON_DOWN,
        label: "Capture options",
        popup: Popup::ConsoleMenu(place, ToolMenu::Capture),
        off: None,
    };
    row()
        .key("console-capture-controls")
        .role("group")
        .label("Capture")
        .center_y()
        .px(3.0)
        .py(2.0)
        .radius(14.0)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_muted)
        .child(screenshot_button(s, c, place, k))
        .child(record::button(s, c, place, k))
        .child(
            el().size(1.0, 12.0)
                .mx(2.0)
                .fill(k.c.border_muted)
                .a11y_hidden(),
        )
        // A long folder or ffmpeg path truncates, shown in full on hover, instead of stretching
        // the menu across the window.
        .child(more.build(s, |menu| options(s, menu.max_width(320.0), place), k, layer))
}

/// Off until the console has a picture.
fn screenshot_button(s: &State, c: &Console, place: Place, k: &Kit) -> El {
    let ready = c.session().is_some_and(|x| x.frames() > 0);
    let label = match s.ui.capture.settings.screenshot {
        Shot::Save => "Save a screenshot",
        Shot::Copy => "Copy a screenshot",
    };
    IconButton::new(&CAMERA)
        .variant(IconButtonVariant::GhostMuted)
        .label(label)
        .help(if ready {
            label
        } else {
            "The console has no picture yet"
        })
        .disabled(!ready)
        .on_press(move |s: &mut State, tx: &mut rune::Tx| take(s, tx, place))
        .build(k)
        .key("console-shot")
        .keyboard_focus_only()
        .preserve_focus_on_press(true)
}

fn options(s: &State, menu: Menu, place: Place) -> Menu {
    let set = &s.ui.capture.settings;
    let folder = set.folder().map_or_else(
        || "Asks on the first capture".to_owned(),
        |f| f.display().to_string(),
    );
    let menu = menu
        .group_label("Screenshot")
        .item(
            MenuItem::new("Save to File")
                .key("console-capture/save")
                .checked(set.screenshot == Shot::Save)
                .close_on_select(false)
                .on_select(set_save),
        )
        .item(
            MenuItem::new("Copy to Clipboard")
                .key("console-capture/copy")
                .checked(set.screenshot == Shot::Copy)
                .close_on_select(false)
                .on_select(set_copy),
        )
        .separator()
        .group_label("All Captures")
        .item(
            MenuItem::new("Choose Folder…")
                .key("console-capture/folder")
                .description(folder.clone())
                .help(folder)
                .on_select_tx(move |s: &mut State, tx: &mut Tx| {
                    choose_folder(s, tx, place, |_, _| {});
                }),
        )
        .item(
            MenuItem::new("Include Pointer")
                .key("console-capture/pointer")
                .checked(set.include_pointer)
                .close_on_select(false)
                .on_select(toggle_pointer),
        );
    record::options(s, menu, place)
}

fn set_save(s: &mut State) {
    s.ui.capture.settings.screenshot = Shot::Save;
    save_setting(s, "screenshot", "save");
}

fn set_copy(s: &mut State) {
    s.ui.capture.settings.screenshot = Shot::Copy;
    save_setting(s, "screenshot", "copy");
}

fn toggle_pointer(s: &mut State) {
    let on = !s.ui.capture.settings.include_pointer;
    s.ui.capture.settings.include_pointer = on;
    save_setting(s, "include_pointer", on);
}

/// Saves one capture setting in the connections file, off the UI thread. A failure becomes a
/// notice.
pub fn save_setting(s: &State, key: &'static str, value: impl Into<toml_edit::Value>) {
    if let Some(file) = &s.ui.capture.settings.file {
        let why = "Couldn't save the capture settings";
        s.off_thread(why, settings::save(file, key, value));
    }
}

/// A screenshot taken and named, on its way to a file or the clipboard.
struct Job {
    vm: ObjectRef,
    stem: String,
    shot: Capture,
}

/// The Screenshot button: saves or copies what the console at `place` shows now.
fn take(s: &mut State, tx: &mut Tx, place: Place) {
    let set = &s.ui.capture.settings;
    let Some(c) = at(s, place) else { return };
    let Some(shot) = c
        .session()
        .and_then(|x| x.monitor().capture(set.include_pointer))
    else {
        return;
    };
    let connection = s.app.connection(c.vm.conn).map_or("", |v| v.name.as_str());
    let job = Job {
        vm: c.vm.clone(),
        stem: file_stem(connection, &c.name, crate::format::local(SystemTime::now())),
        shot,
    };
    match (set.screenshot, set.folder()) {
        (Shot::Copy, _) => finish(s, job, None),
        (Shot::Save, Some(dir)) => finish(s, job, Some(dir)),
        // No Downloads folder known: ask once, and keep the answer.
        (Shot::Save, None) => choose_folder(s, tx, place, |s, dir| finish(s, job, Some(dir))),
    }
}

/// Asks for the capture folder with the system's folder picker, keeps the choice, then runs
/// `then` with it (a capture that had no folder to go in). Failures show at `place`'s console.
pub fn choose_folder(
    s: &State,
    tx: &mut Tx,
    place: Place,
    then: impl FnOnce(&mut State, PathBuf) + 'static,
) {
    let Some(vm) = at(s, place).map(|c| c.vm.clone()) else {
        return;
    };
    let options = FileDialogOptions {
        title: "Choose capture folder".into(),
        directory: s.ui.capture.settings.folder(),
        ..Default::default()
    };
    tx.open_folder(options, move |s: &mut State, picked, _| match picked {
        Ok(Some(dir)) => {
            // TOML holds only Unicode: another name is kept for this session only.
            if let Some(d) = dir.to_str() {
                save_setting(s, "folder", d);
            }
            s.ui.capture.settings.folder = Some(dir.clone());
            then(s, dir);
        }
        Ok(None) => {}
        Err(e) => tell(s, &vm, Note::failed("Couldn't open the folder picker", e.0)),
    });
}

/// Encodes `job`'s PNG and saves it in `folder`, or with no folder readies it for the
/// clipboard, off the UI thread; the answer comes back to the console.
fn finish(s: &mut State, job: Job, folder: Option<PathBuf>) {
    let Job { vm, stem, shot } = job;
    let work = move || -> Result<Done, String> {
        let png = png(&shot).map_err(|e| e.to_string())?;
        match folder {
            Some(dir) => save(&dir, &stem, &png)
                .map(Done::Saved)
                .map_err(|e| format!("Couldn't save it in {}. {e}", dir.display())),
            None => ClipboardImage::from_png(png)
                .map(Done::Copy)
                .ok_or_else(|| "It is too large for the clipboard".into()),
        }
    };
    match s.post.clone() {
        Some(post) => {
            std::thread::spawn(move || {
                let done = work();
                post(Box::new(move |s: &mut State| answer(s, vm, done)));
            });
        }
        None => answer(s, vm, work()),
    }
}

enum Done {
    Saved(PathBuf),
    Copy(ClipboardImage),
}

fn answer(s: &mut State, vm: ObjectRef, done: Result<Done, String>) {
    match done {
        Ok(Done::Saved(path)) => tell(s, &vm, Note::saved("Screenshot saved", path)),
        Ok(Done::Copy(image)) => s.ui.capture.clip = Some((vm, image)),
        Err(why) => tell(s, &vm, Note::failed("Couldn't take the screenshot", why)),
    }
}

/// From `poll`, which has the `Tx` a copy needs: puts the screenshot encoded off the UI thread
/// on the clipboard. True when there was one.
pub fn poll(s: &mut State, tx: &mut Tx) -> bool {
    let Some((vm, image)) = s.ui.capture.clip.take() else {
        return false;
    };
    let content = ClipboardContent::default().with_image(image);
    tx.copy_rich_then(content, move |s: &mut State, copied, _| {
        let note = match copied {
            Ok(_) => Note::copied(),
            Err(e) => Note::failed("Couldn't take the screenshot", e.to_string()),
        };
        tell(s, &vm, note);
    });
    true
}

/// `shot` as a PNG file.
pub fn png(shot: &Capture) -> Result<Vec<u8>, rune::image::ImageError> {
    rune::encode_png_rgba8(shot.width, shot.height, &shot.rgba)
}

/// Writes `bytes` to a new file named for `stem` in `folder` ([`create_file`]).
fn save(folder: &Path, stem: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let (mut file, path) = create_file(folder, stem, "png")?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    if let Err(e) = written {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

/// A capture's file name without its extension: `<connection> <VM> <local date time>`, such as
/// `Lab pfsense-edge 2026-12-04 21.15.03`, safe on every platform: what Windows refuses in a
/// name (`<>:"/\|?*` and control characters) becomes `_`. The time ends it, so it never ends
/// in a dot or space (Windows drops them) and is never a device name such as `CON`.
pub fn file_stem(connection: &str, vm: &str, at: LocalTime) -> String {
    let time = format!(
        "{:04}-{:02}-{:02} {:02}.{:02}.{:02}",
        at.year, at.month, at.day, at.hour, at.minute, at.second
    );
    let parts = [connection.trim(), vm.trim(), &time];
    let name = parts.into_iter().filter(|p| !p.is_empty());
    let bad = |c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c);
    name.collect::<Vec<_>>().join(" ").replace(bad, "_")
}

/// Creates the file a capture goes in: `<stem>.<ext>` in `folder`, or `<stem> (2).<ext>`,
/// `(3)`… while that name is taken. Creating the file claims its name, so two captures in the
/// same second never share a file.
pub fn create_file(folder: &Path, stem: &str, ext: &str) -> io::Result<(File, PathBuf)> {
    for n in 1..1000 {
        let path = match n {
            1 => folder.join(format!("{stem}.{ext}")),
            n => folder.join(format!("{stem} ({n}).{ext}")),
        };
        match File::options().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "every name is taken",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_on_every_platform_and_never_reused() {
        let at = LocalTime::at_offset(1_796_418_903_000, 0);
        assert_eq!(
            file_stem(" Acme: lab ", "web/01 <test>?", at),
            "Acme_ lab web_01 _test__ 2026-12-04 21.15.03"
        );
        assert_eq!(
            file_stem("", "a\tb|c\\d*e\"f.", at),
            "a_b_c_d_e_f. 2026-12-04 21.15.03"
        );

        let dir = tempfile::tempdir().unwrap();
        let names: Vec<_> = (0..3)
            .map(|_| create_file(dir.path(), "x", "png").unwrap().1)
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["x.png", "x (2).png", "x (3).png"]);
    }

    /// A screenshot is an 8-bit RGBA PNG of its size, with its pixels as they were.
    #[test]
    fn a_screenshot_png_decodes_to_the_same_pixels() {
        let rgba: Vec<u8> = (0..5 * 3 * 4).map(|i| (i * 7) as u8).collect();
        let shot = Capture {
            width: 5,
            height: 3,
            rgba: rgba.clone(),
        };
        let png = png(&shot).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR: width and height, then bit depth 8 and color type 6, RGBA.
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(png[16..24], [0, 0, 0, 5, 0, 0, 0, 3]);
        assert_eq!((png[24], png[25]), (8, 6));
        assert_eq!(rune::image::png_rgba_bytes(&png), Some((5, 3, rgba)));
    }
}
