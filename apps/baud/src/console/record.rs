//! Recording a console: the toolbar's Record button and its options, what a console shows
//! while it records, and finding ffmpeg. [`crate::ffmpeg`] does the recording itself.
//!
//! A click starts a recording with the saved settings and the button becomes Stop. The Capture
//! options menu sets the folder and pointer inclusion for both screenshots and recordings,
//! along with video size and ffmpeg. Changes apply to the next recording. Each
//! console records on its own, into its own file, until Stop, its window closes, it
//! disconnects or reconnects, or the app quits; then the file is finished and its window says
//! so. While any recording runs, wherever its console is, the computer can be kept from
//! sleeping ([`KeepAwake`]), if the owner turned that on.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use baud_console::ConsoleSession;
use baud_core::ObjectRef;
use rune::machine::Attempt;
use rune::{El, FileDialogOptions, Icon, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, Dialog, IconButton, IconButtonVariant, Kit, Menu, MenuItem, NumberField,
    NumberFieldState,
};

use super::capture::{Note, choose_folder, file_stem, save_setting, tell};
use super::{Console, Place, at, at_mut, find};
use crate::config::capture::{VIDEO_SIDE, VideoSize, even};
use crate::ffmpeg::{self, Ffmpeg, Job, Recorder};
use crate::{Modal, State};

/// Record: a filled circle.
static RECORD: Icon = Icon {
    name: "baud-console-record",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="4.5" fill="currentColor"/>"#,
};

/// The video sizes the menu offers between Native and Custom.
const PRESETS: [(&str, (u32, u32)); 4] = [
    ("720p", (1280, 720)),
    ("1080p", (1920, 1080)),
    ("1440p", (2560, 1440)),
    ("2160p", (3840, 2160)),
];

/// The ffmpeg recordings use, the recordings' threads and the hold that keeps the computer
/// awake.
#[derive(Default)]
pub struct RecordUi {
    pub ffmpeg: Probe,
    /// Set at launch. The first console to open looks for ffmpeg, so ffmpeg never runs in a
    /// session that opens no console.
    pub look_on_open: bool,
    /// The latest look for ffmpeg: an older one's answer is dropped.
    looking: Attempt,
    /// The main pane's "● REC" time as last shown, in whole seconds.
    shown: Option<u64>,
    /// Every recording's thread that may still be finishing its file, for quitting to wait on.
    threads: Vec<JoinHandle<()>>,
    /// Recordings started whose files aren't finished yet, across all windows.
    pub(crate) running: usize,
    pub keep_awake: KeepAwake,
}

/// The one hold, shared by all recordings, that keeps the computer from sleeping while any runs
/// (`[capture] keep_awake`). The display may still sleep, and the screen may lock.
pub struct KeepAwake {
    /// Takes the hold, a Rune `KeepAwakeGuard` that lets go when dropped. Tests put a fake here.
    pub take: Box<dyn Fn() -> Result<Box<dyn Send>, String> + Send>,
    held: Option<Box<dyn Send>>,
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self {
            take: Box::new(|| {
                if cfg!(test) {
                    return Err("Tests don't keep the computer awake.".into());
                }
                let guard = rune::KeepAwakeGuard::system("baud is recording a console");
                guard
                    .map(|g| Box::new(g) as Box<dyn Send>)
                    .map_err(|e| e.to_string())
            }),
            held: None,
        }
    }
}

/// Takes the hold while the setting is on and a recording runs, and lets go otherwise. A system
/// that won't hold the computer awake doesn't stop the recording.
fn keep_awake(s: &mut State) {
    let want = s.ui.capture.settings.keep_awake && s.ui.record.running > 0;
    let a = &mut s.ui.record.keep_awake;
    if want == a.held.is_some() {
        return;
    }
    a.held = None;
    if want {
        match (a.take)() {
            Ok(hold) => a.held = Some(hold),
            Err(why) => tracing::warn!("the computer may sleep while recording ({why})"),
        }
    }
}

/// Toggles the Capture options' "Keep Computer Awake".
fn toggle_keep_awake(s: &mut State) {
    let on = !s.ui.capture.settings.keep_awake;
    s.ui.capture.settings.keep_awake = on;
    save_setting(s, "keep_awake", on);
    keep_awake(s);
}

/// Whether there's an ffmpeg to record with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Probe {
    #[default]
    Looking,
    Missing,
    Found(Ffmpeg),
}

/// At launch: the first console to open looks for ffmpeg
/// ([`crate::console::look_for_ffmpeg_once`]), so ffmpeg never runs in a session that opens no
/// console.
pub fn look_for_ffmpeg(s: &mut State) {
    s.ui.record.look_on_open = true;
}

/// Looks for ffmpeg off the UI thread: the one the user chose, else on PATH and in the usual
/// folders. When the first console opens, and after "Choose ffmpeg…".
pub fn find_ffmpeg(s: &mut State) {
    let attempt = s.ui.seq.next();
    s.ui.record.looking = attempt;
    s.ui.record.ffmpeg = Probe::Looking;
    let chosen = s.ui.capture.settings.ffmpeg.clone();
    let Some(post) = s.post.clone() else { return };
    std::thread::spawn(move || {
        let found = ffmpeg::find(chosen.as_deref());
        post(Box::new(move |s: &mut State| {
            if s.ui.record.looking == attempt {
                s.ui.record.ffmpeg = found.map_or(Probe::Missing, Probe::Found);
            }
        }));
    });
}

/// Why the console can't start recording now, if it can't.
fn unready(s: &State, c: &Console) -> Option<&'static str> {
    match &s.ui.record.ffmpeg {
        Probe::Looking => Some("Looking for ffmpeg…"),
        Probe::Missing => Some("ffmpeg not found"),
        Probe::Found(f) if f.encoders.is_empty() => Some("This ffmpeg has no H.264 encoder"),
        _ if !c.live() => Some("The console isn't connected"),
        _ if c.session().is_none_or(|x| x.frames() == 0) => Some("The console has no picture yet"),
        Probe::Found(_) => None,
    }
}

/// The toolbar's Record button for the console at `place`: Stop while it records.
pub(super) fn button(s: &State, c: &Console, place: Place, k: &Kit) -> El {
    let button = match &c.recording {
        Some(_) => IconButton::new(&super::toolbar::STOP)
            .variant(IconButtonVariant::Danger)
            .help("Stop recording")
            .on_press(move |s: &mut State| stop(s, place)),
        None => {
            let off = unready(s, c);
            IconButton::new(&RECORD)
                .variant(IconButtonVariant::GhostMuted)
                .label("Start recording")
                .help(off.unwrap_or("Start recording"))
                .disabled(off.is_some())
                .on_press(move |s: &mut State, tx: &mut rune::Tx| start(s, tx, place))
        }
    };
    button
        .build(k)
        .key("console-rec")
        .keyboard_focus_only()
        .preserve_focus_on_press(true)
}

/// The video settings in the shared Capture options menu.
pub(super) fn options(s: &State, menu: Menu, place: Place) -> Menu {
    let item = |label: &str, key: &str| MenuItem::new(label).key(format!("console-capture/{key}"));
    let size = s.ui.capture.settings.video_size;
    let custom = match size {
        VideoSize::Fixed(w, h) if !PRESETS.iter().any(|(_, p)| *p == (w, h)) => Some((w, h)),
        _ => None,
    };
    let ffmpeg = match &s.ui.record.ffmpeg {
        Probe::Looking => "Looking for ffmpeg…".to_owned(),
        Probe::Missing => "ffmpeg not found".to_owned(),
        Probe::Found(f) => f.path.display().to_string(),
    };
    let mut menu = menu.separator().group_label("Video Size").item(
        item("Native", "native")
            .description("The guest's size when recording starts")
            .checked(size == VideoSize::Native)
            .close_on_select(false)
            .on_select(|s: &mut State| set_size(s, VideoSize::Native)),
    );
    for (label, (w, h)) in PRESETS {
        let fixed = VideoSize::Fixed(w, h);
        menu = menu.item(
            item(label, label)
                .checked(size == fixed)
                .close_on_select(false)
                .on_select(move |s: &mut State| set_size(s, fixed)),
        );
    }
    let keep_awake = s.ui.capture.settings.keep_awake;
    menu.item(
        item("Custom…", "custom")
            .description(custom.map_or_else(String::new, |(w, h)| format!("{w} × {h}")))
            .checked(custom.is_some())
            .on_select(move |s: &mut State| open_custom(s, place)),
    )
    .separator()
    .item(
        item("Choose ffmpeg…", "ffmpeg")
            .description(ffmpeg.clone())
            .help(ffmpeg)
            .on_select_tx(move |s: &mut State, tx: &mut Tx| choose_ffmpeg(s, tx, place)),
    )
    .item(
        item("Keep Computer Awake", "keep-awake")
            .description("While recording; the display can still sleep")
            .checked(keep_awake)
            .close_on_select(false)
            .on_select(toggle_keep_awake),
    )
}

fn set_size(s: &mut State, size: VideoSize) {
    s.ui.capture.settings.video_size = size;
    save_setting(s, "video_size", size.saved());
}

/// Asks for the ffmpeg to use with the system's file picker, keeps it, and checks it.
fn choose_ffmpeg(s: &State, tx: &mut Tx, place: Place) {
    let Some(vm) = at(s, place).map(|c| c.vm.clone()) else {
        return;
    };
    let current = match &s.ui.record.ffmpeg {
        Probe::Found(f) => f.path.parent().map(Path::to_owned),
        _ => None,
    };
    let options = FileDialogOptions {
        title: "Choose ffmpeg".into(),
        directory: current,
        ..Default::default()
    };
    tx.open_file(options, move |s: &mut State, picked, _| match picked {
        Ok(Some(path)) => {
            // TOML holds only Unicode: another name is kept for this session only.
            if let Some(p) = path.to_str() {
                save_setting(s, "ffmpeg", p);
            }
            s.ui.capture.settings.ffmpeg = Some(path);
            find_ffmpeg(s);
        }
        Ok(None) => {}
        Err(e) => tell(s, &vm, Note::failed("Couldn't open the file picker", e.0)),
    });
}

/// The "Custom video size" dialog's fields.
pub struct CustomSize {
    width: NumberFieldState,
    height: NumberFieldState,
}

/// Opens the "Custom video size" dialog, filled with the size set now (or the console's). Only
/// the main window draws it, so it comes forward too.
fn open_custom(s: &mut State, place: Place) {
    let native = at(s, place).and_then(|c| c.session()?.size());
    let (w, h) = match (s.ui.capture.settings.video_size, native) {
        (VideoSize::Fixed(w, h), _) => (w, h),
        (VideoSize::Native, Some((w, h))) => (w.into(), h.into()),
        (VideoSize::Native, None) => (1920, 1080),
    };
    let field = |v: u32| NumberFieldState::new(Some(f64::from(v)));
    let form = CustomSize {
        width: field(w),
        height: field(h),
    };
    if s.ui.open(Modal::VideoSize(form)) && place != Place::Main {
        s.ui.console_windows
            .app
            .iter()
            .for_each(rune::AppHandle::focus);
    }
}

/// The dialog's size, rounded up to even numbers, when both sides are in range.
fn custom_size(f: &CustomSize) -> Option<(u32, u32)> {
    let side = |n: &NumberFieldState| {
        let v = u32::try_from(n.as_i64().filter(|_| !n.is_invalid())?).ok()?;
        VIDEO_SIDE.contains(&v).then(|| even(v))
    };
    Some((side(&f.width)?, side(&f.height)?))
}

fn custom(s: &mut State) -> &mut CustomSize {
    crate::dialog::form!(s, VideoSize)
}

fn use_custom(s: &mut State) {
    let Modal::VideoSize(f) = &s.ui.modal else {
        return;
    };
    if let Some((w, h)) = custom_size(f) {
        s.ui.modal = Modal::None;
        set_size(s, VideoSize::Fixed(w, h));
    }
}

/// The "Custom video size" dialog.
pub fn custom_dialog(f: &CustomSize, k: &Kit, layer: &mut Vec<El>) {
    let size = custom_size(f);
    let (lo, hi) = (*VIDEO_SIDE.start(), *VIDEO_SIDE.end());
    let field = |state, label: &str, key: &str, edit: fn(&mut State) -> &mut NumberFieldState| {
        NumberField::new(state)
            .label(label)
            .select_all_on_focus(true)
            .integer()
            .range(f64::from(lo)..=f64::from(hi))
            .allow_empty(false)
            .width(Some(96.0))
            .on_edit(edit)
            .build(k)
            .key(key)
    };
    let sides = row()
        .gap(8.0)
        .center_y()
        .child(field(&f.width, "Width", "video-size-width", |s| {
            &mut custom(s).width
        }))
        .child(text("×").color(k.c.text_muted))
        .child(field(&f.height, "Height", "video-size-height", |s| {
            &mut custom(s).height
        }));
    let buttons = row()
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .on_press(crate::dialog::close)
                .build(k)
                .key("video-size-cancel"),
        )
        .child(
            Button::new("Use")
                .disabled(size.is_none())
                .on_press(use_custom)
                .build(k)
                .key("video-size-ok"),
        );
    let body = col().w_full().gap(10.0).child(sides);
    Dialog::new("video-size", "Custom video size")
        .description(format!("{lo}–{hi} px a side"))
        .open(true)
        .fit()
        .width(360.0)
        .on_close(crate::dialog::close)
        .body_padded(true)
        .body_scrollable(true)
        .child(body)
        .footer(buttons)
        .build(k, layer);
}

/// The Record button: records the console at `place` with the saved settings, into the
/// capture folder (asked for first when there's none).
fn start(s: &mut State, tx: &mut Tx, place: Place) {
    let Some(c) = at(s, place) else { return };
    let vm = c.vm.clone();
    let connection = s.app.connection(c.vm.conn).map_or("", |v| v.name.as_str());
    let stem = file_stem(connection, &c.name, crate::format::local(SystemTime::now()));
    match s.ui.capture.settings.folder() {
        Some(dir) => begin(s, &vm, dir, stem),
        None => choose_folder(s, tx, place, move |s, dir| begin(s, &vm, dir, stem)),
    }
}

/// Starts recording `vm`'s console into `folder`, if it can still record. The video is the
/// guest's size now (rounded up to even numbers) or the size set.
fn begin(s: &mut State, vm: &ObjectRef, folder: PathBuf, stem: String) {
    let Some(place) = find(s, vm) else { return };
    let ready = at(s, place).is_some_and(|c| c.recording.is_none() && unready(s, c).is_none());
    let (Probe::Found(ffmpeg), true) = (&s.ui.record.ffmpeg, ready) else {
        return;
    };
    let ffmpeg = ffmpeg.clone();
    let set = &s.ui.capture.settings;
    let (pointer, size) = (set.include_pointer, set.video_size);
    let post = s.post.clone();
    let Some(c) = at_mut(s, place) else { return };
    let Some(monitor) = c.session().map(ConsoleSession::monitor) else {
        return;
    };
    let Some(native) = monitor.size() else { return };
    let job = Job {
        ffmpeg,
        size: video_size(size, native),
        folder,
        stem,
        changes: monitor.changes(),
        capture: Box::new(move || monitor.capture(pointer)),
        pointer,
    };
    let vm = vm.clone();
    let (rec, thread) = Recorder::start(job, move |result| match post {
        Some(post) => post(Box::new(move |s: &mut State| ended(s, &vm, result))),
        None => tracing::info!("a recording ended: {result:?}"),
    });
    c.recording = Some(rec);
    let record = &mut s.ui.record;
    record.threads.retain(|t| !t.is_finished());
    record.threads.push(thread);
    record.running += 1;
    keep_awake(s);
}

/// The video's size: the set one, or the guest's `native` size rounded up to even numbers.
fn video_size(set: VideoSize, (w, h): (u16, u16)) -> (u32, u32) {
    match set {
        VideoSize::Native => (even(w.into()), even(h.into())),
        VideoSize::Fixed(w, h) => (w, h),
    }
}

/// The Stop button. Dropping the recording stops it; its message follows once the file is
/// finished.
fn stop(s: &mut State, place: Place) {
    if let Some(c) = at_mut(s, place) {
        c.recording = None;
    }
}

/// A recording's file is finished, or the recording failed: its console's window says so. While
/// the app runs, every recording ends here, however it stopped.
fn ended(s: &mut State, vm: &ObjectRef, result: Result<PathBuf, String>) {
    s.ui.record.running = s.ui.record.running.saturating_sub(1);
    keep_awake(s);
    // The console ended (disconnected, powered off) while it recorded.
    if let Some(c) = find(s, vm).and_then(|p| at_mut(s, p))
        && c.recording.as_ref().is_some_and(Recorder::finished)
    {
        c.recording = None;
    }
    let note = match result {
        Ok(path) => Note::saved("Recording saved", path),
        Err(why) => Note::failed("Recording failed", why),
    };
    tell(s, vm, note);
}

/// Stops every recording's ffmpeg input (the app is quitting) and hands over their threads, to
/// wait for them to finish their files ([`ffmpeg::wait`]). The computer may sleep again.
pub fn stop_all(s: &mut State) -> Vec<JoinHandle<()>> {
    super::close_all(s);
    s.ui.record.running = 0;
    keep_awake(s);
    std::mem::take(&mut s.ui.record.threads)
}

/// `d` as the "● REC" clock shows it: 02:13, 1:02:13.
fn clock(d: Duration) -> String {
    let t = d.as_secs();
    let (h, m, sec) = (t / 3600, t / 60 % 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m:02}:{sec:02}")
    }
}

/// "● REC 02:13" while the console records.
pub fn badge(c: &Console) -> Option<String> {
    let r = c.recording.as_ref()?;
    Some(format!("● REC {}", clock(r.started.elapsed())))
}

/// How long until the "● REC" clock of `c` next changes, while it records.
pub fn next_tick(c: &Console) -> Option<Duration> {
    let elapsed = c.recording.as_ref()?.started.elapsed();
    Some(Duration::from_secs(1) - Duration::from_nanos(u64::from(elapsed.subsec_nanos())))
}

/// The main window's "● REC 02:13", beside its console's name in the title band.
pub fn badge_el(c: &Console, k: &Kit) -> Option<El> {
    let badge = badge(c)?;
    let el = text(badge)
        .key("console-rec-time")
        .font(k.ty.ui_medium)
        .color(k.c.danger.fg)
        .font_features([(*b"tnum", 1)])
        .pl(8.0);
    Some(el)
}

/// From `poll`: wakes each second while the main pane's console records, for its "● REC"
/// clock. True when the clock changed. (Pop-outs keep their own titles' clocks.)
pub fn poll(s: &mut State, tx: &mut Tx) -> bool {
    let c = s.ui.console.as_ref();
    let secs = c.and_then(|c| Some(c.recording.as_ref()?.started.elapsed().as_secs()));
    crate::wake(tx, crate::Wake::Recording, c.and_then(next_tick));
    std::mem::replace(&mut s.ui.record.shown, secs) != secs
}

/// The status bar's recording items: the file's size so far, and the video's size and
/// encoder.
pub fn stats(c: &Console) -> Option<[(&'static str, String); 2]> {
    let r = c.recording.as_ref()?;
    let (w, h) = r.size;
    Some([
        (
            "rec-file",
            format!("● {}", baud_core::size_label(r.bytes())),
        ),
        ("rec-video", format!("{w}×{h} · {}", r.encoder())),
    ])
}

#[cfg(test)]
mod tests;
