use rune::Runtime;

use super::*;
use crate::testing::{Rt, SIZE, rt};

/// pfsense-edge's live console in the main pane, with the pointer moved over its screen (so
/// captures can draw it).
fn live_console() -> Rt {
    let mut rt = rt(None, SIZE);
    crate::scenes::fill_console(&mut rt.state);
    rt.frame(1.0 / 60.0);
    let ([x, y, w, h], _) = rt.presented("console").expect("the screen");
    rt.pointer_move(x + w / 2.0, y + h / 2.0);
    rt.frame(1.0 / 60.0);
    rt
}

fn recording(s: &State) -> Option<&Recorder> {
    s.ui.console.as_ref()?.recording.as_ref()
}

/// Whether the element showing `words` is on screen.
fn says(rt: &mut Runtime<State>, words: &str) -> bool {
    rt.settle_all();
    rt.frame(1.0 / 60.0);
    let elements = rt.elements().into_iter();
    elements
        .filter(|e| !e.exiting)
        .any(|e| e.text.as_deref() == Some(words))
}

/// A live console in the main pane that can record: a stand-in ffmpeg, and captures going to
/// the returned folder. Its frames are PAM images, as baud sends them.
#[cfg(unix)]
fn ready_to_record() -> (Rt, tempfile::TempDir, PathBuf) {
    let mut rt = live_console();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("videos");
    std::fs::create_dir(&out).unwrap();
    rt.state.ui.capture.settings.folder = Some(out.clone());
    rt.state.ui.record.ffmpeg = Probe::Found(Ffmpeg {
        path: crate::ffmpeg::tests::fake(dir.path()),
        encoders: vec!["libx264"],
    });
    rt.frame(1.0 / 60.0);
    (rt, dir, out)
}

/// The one file in `dir`, once it holds something.
#[cfg(unix)]
fn the_file(rt: &mut Rt, dir: &Path) -> PathBuf {
    let file = |_: &State| {
        let files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        let [one] = &files[..] else { return None };
        (one.metadata().ok()?.len() > 0).then(|| one.path())
    };
    rt.pump_until("the recording's file", |s| file(s).is_some());
    file(&rt.state).unwrap()
}

/// A recording ends, and its file is finished, when its console disconnects, closes or
/// reconnects, or when the app quits; quitting waits for ffmpeg to finish.
#[cfg(unix)]
#[test]
fn a_recording_ends_with_its_console_and_the_app() {
    let finished = |file: &Path| std::fs::read(file).unwrap().ends_with(b"END");

    // Disconnected (or powered off): the console's window says the file is saved.
    let (mut rt, _dir, out) = ready_to_record();
    rt.click("console-rec");
    let file = the_file(&mut rt, &out);
    rt.state
        .ui
        .console
        .as_ref()
        .unwrap()
        .session()
        .unwrap()
        .close();
    rt.pump_until("the end", |s| {
        s.ui.console.as_ref().is_some_and(|c| c.note.is_some())
    });
    assert!(recording(&rt.state).is_none() && finished(&file));
    assert!(says(&mut rt, "Recording saved"));

    // Closed: nothing left to show the message, but the file is finished.
    let (mut rt, _dir, out) = ready_to_record();
    rt.click("console-rec");
    let file = the_file(&mut rt, &out);
    rt.click("console-close");
    rt.pump_until("the file", |_| finished(&file));

    // Reconnected: the new connection doesn't carry on recording.
    let (mut rt, _dir, out) = ready_to_record();
    rt.click("console-rec");
    let file = the_file(&mut rt, &out);
    rt.update(|s, _| crate::console::reconnect(s, Place::Main, Default::default()));
    assert!(recording(&rt.state).is_none());
    rt.pump_until("the file", |_| finished(&file));

    // The session ends: ffmpeg's input closes, and the app waits for it to finish the file.
    let (mut rt, _dir, out) = ready_to_record();
    rt.click("console-rec");
    let file = the_file(&mut rt, &out);
    rt.request_quit(rune::QuitReason::SessionEnd);
    assert!(finished(&file), "finished before the app goes");
}
