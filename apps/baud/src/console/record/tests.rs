#[cfg(unix)]
use rune::Runtime;

#[cfg(unix)]
use super::*;
#[cfg(unix)]
use crate::testing::{Rt, SIZE, rt};

/// pfsense-edge's live console in the main pane, with the pointer moved over its screen (so
/// captures can draw it).
#[cfg(unix)]
fn live_console() -> Rt {
    let mut rt = rt(None, SIZE);
    crate::scenes::fill_console(&mut rt.state);
    rt.frame(1.0 / 60.0);
    let ([x, y, w, h], _) = rt.presented("console").expect("the screen");
    rt.pointer_move(x + w / 2.0, y + h / 2.0);
    rt.frame(1.0 / 60.0);
    rt
}

#[cfg(unix)]
fn recording(s: &State) -> Option<&Recorder> {
    s.ui.console.as_ref()?.recording.as_ref()
}

/// Whether the element showing `words` is on screen.
#[cfg(unix)]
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

/// A recording carries on as its console moves to a pop-out's tab and back. The main window's
/// recording isn't closed for a console coming back to it: it takes that console's place in a
/// window. A pop-out with a recording in it asks before it closes.
#[cfg(unix)]
#[test]
fn a_recording_carries_on_as_its_console_moves() {
    use crate::console_window::{self, tests::console_for};
    let finished = |file: &Path| std::fs::read(file).unwrap().ends_with(b"END");
    let recording_at = |s: &State| {
        let mut all = crate::console::all(s);
        all.find(|(_, c)| c.recording.is_some()).map(|(p, _)| p)
    };
    let (mut rt, _dir, out) = ready_to_record();
    rt.click("console-rec");
    let file = the_file(&mut rt, &out);
    rt.click("console-tab");
    assert_eq!(recording_at(&rt.state), Some(Place::Slot(0)));
    rt.update(|s, tx| console_window::to_main(s, tx, 0));
    assert_eq!(recording_at(&rt.state), Some(Place::Main));

    rt.update(|s, tx| {
        console_window::place(s, tx, console_for("other")).unwrap();
    });
    let named = |(i, c): (usize, &Console)| (c.name == "other").then_some(i);
    let other = console_window::consoles(&rt.state).find_map(named).unwrap();
    rt.update(move |s, tx| console_window::to_main(s, tx, other));
    let main = rt.state.ui.console.as_ref().map(|c| c.name.as_str());
    assert_eq!(main, Some("other"));
    let Some(Place::Slot(i)) = recording_at(&rt.state) else {
        panic!("the recording is in a window");
    };
    rt.frame(1.0 / 60.0);
    assert!(!finished(&file), "it still records");

    let w = &rt.state.ui.console_windows;
    let key = w.host_of(i).expect("its window").key.clone();
    assert!(!rt.request_close_window(&key), "it asks first");
    rt.with_window(&key, |w| {
        assert!(says(w, "Close pfsense-edge's console?"));
        w.click("window-close-ok");
    })
    .expect("its window");
    rt.pump_until("the file", |_| finished(&file));
    assert!(rt.shared_window_keys().is_empty());
}

/// With two consoles recording, one in the main window and one in a pop-out, each window shows
/// its own console's recording: the Record button, the main window's clock and the pop-out's
/// title. Stopping one leaves the other window's as it was.
#[cfg(unix)]
#[test]
fn each_window_shows_its_own_consoles_recording() {
    use crate::testing::node;
    let (mut rt, _dir, _out) = ready_to_record();
    rt.click("console-rec");
    rt.update(|s, tx| crate::console_window::pop_out(s, tx, Place::Main));
    rt.frame(1.0 / 60.0);
    let key = rt.state.ui.console_windows.hosts()[0].key.clone();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    second_console(&mut rt, &tokio);
    let popout = |rt: &mut Rt| {
        let shown = rt.with_window(&key, |w| {
            w.frame(0.0);
            w.frame(0.0);
            let title = w.window_title().unwrap_or_default().to_owned();
            (node(w, "console-rec")["name"].clone(), title)
        });
        shown.expect("the pop-out")
    };
    let main = |rt: &mut Rt| {
        rt.frame(1.0 / 60.0);
        let clock = rt.find("console-rec-time").is_some();
        (node(rt, "console-rec")["name"].clone(), clock)
    };

    let (button, title) = popout(&mut rt);
    assert_eq!(button, "Stop recording");
    assert!(title.starts_with("pfsense-edge ● REC"), "{title}");
    assert_eq!(main(&mut rt), ("Start recording".into(), false));

    rt.click("console-rec");
    assert_eq!(rt.state.ui.record.running, 2);
    assert_eq!(main(&mut rt), ("Stop recording".into(), true));
    assert_eq!(popout(&mut rt).0, "Stop recording");

    rt.with_window(&key, |w| w.click("console-rec"))
        .expect("the pop-out");
    running(&mut rt, 1);
    assert_eq!(
        popout(&mut rt),
        ("Start recording".into(), "pfsense-edge".into())
    );
    assert_eq!(main(&mut rt), ("Stop recording".into(), true));

    rt.click("console-rec");
    running(&mut rt, 0);
    assert_eq!(main(&mut rt), ("Start recording".into(), false));
}

/// What a fake keep-awake hold saw: how many were taken, and how many are held now.
#[derive(Default)]
#[cfg(unix)]
struct Holds {
    taken: std::sync::atomic::AtomicUsize,
    held: std::sync::atomic::AtomicUsize,
}

/// A hold that counts itself in `holds` while it lives.
#[cfg(unix)]
struct Hold(std::sync::Arc<Holds>);

#[cfg(unix)]
impl Drop for Hold {
    fn drop(&mut self) {
        self.0
            .held
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(unix)]
impl Holds {
    /// Fakes the computer's keep-awake in `s`; `works` false fakes a system that has none.
    fn install(s: &mut State, works: bool) -> std::sync::Arc<Holds> {
        let holds = std::sync::Arc::new(Holds::default());
        let mine = holds.clone();
        s.ui.record.keep_awake.take = Box::new(move || {
            if !works {
                return Err("unsupported".into());
            }
            mine.taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            mine.held.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::new(Hold(mine.clone())))
        });
        holds
    }

    /// (taken, held now)
    fn now(&self) -> (usize, usize) {
        let load = |n: &std::sync::atomic::AtomicUsize| n.load(std::sync::atomic::Ordering::SeqCst);
        (load(&self.taken), load(&self.held))
    }
}

/// Puts a second live console, agentbox's, in the main pane, on `tokio`.
#[cfg(unix)]
fn second_console(rt: &mut Rt, tokio: &tokio::runtime::Runtime) -> ObjectRef {
    let (endpoint, _guest) = crate::fake_console::serve_recorded(tokio.handle(), 640, 480);
    let session =
        ConsoleSession::connect_on(tokio.handle(), endpoint, baud_console::InputPolicy::Full);
    let vm = crate::scenes::select(&mut rt.state, "agentbox");
    rt.state.ui.console = Some(Console::preview(vm.clone(), "agentbox".into(), session));
    rt.pump_until("agentbox's picture", |s| {
        s.ui.console
            .as_ref()
            .and_then(Console::session)
            .is_some_and(|c| c.frames() > 0)
    });
    vm
}

/// Waits until `n` recordings are running, in any window.
#[cfg(unix)]
fn running(rt: &mut Rt, n: usize) {
    let what = format!("the recording count to drop to {n}");
    rt.pump_until(&what, |s| s.ui.record.running == n);
}

/// Turns Keep Computer Awake on or off from the main console's Capture options, which stay
/// open for another option until Escape.
#[cfg(unix)]
fn toggle(rt: &mut Rt) {
    rt.click("console-capture-more");
    rt.click("console-capture/keep-awake");
    rt.key(rune::KeyEvent::from(rune::Key::Escape));
    rt.settle_all();
    rt.frame(1.0 / 60.0);
}

/// With Keep Computer Awake on, recordings keep the computer awake with one hold, wherever their
/// consoles are: two recordings share it while one moves to a pop-out, the other joins it as a
/// tab and the hidden tab stops. The hold goes once the last file is finished, when the setting
/// goes off, when ffmpeg fails, on reconnect and on quit. Off (the default) takes none, and a
/// system that can't hold the computer awake still records. Every file is finished.
#[cfg(unix)]
#[test]
fn recordings_keep_the_computer_awake_when_asked() {
    let finished = |file: &Path| std::fs::read(file).unwrap().ends_with(b"END");
    let (mut rt, dir, out) = ready_to_record();
    let holds = Holds::install(&mut rt.state, true);

    // Off by default.
    assert!(!rt.state.ui.capture.settings.keep_awake);
    rt.click("console-rec");
    let file = the_file(&mut rt, &out);
    assert_eq!(holds.now(), (0, 0), "off by default");
    rt.click("console-rec");
    running(&mut rt, 0);
    assert!(finished(&file));
    std::fs::remove_file(file).unwrap();

    // On: one recording, moved to a pop-out, and a second in the main pane share one hold.
    toggle(&mut rt);
    assert!(rt.state.ui.capture.settings.keep_awake);
    assert_eq!(holds.now(), (0, 0), "nothing records yet");
    rt.click("console-rec");
    assert_eq!(holds.now(), (1, 1));
    let first = rt.state.ui.console.as_ref().unwrap().vm.clone();
    rt.update(|s, tx| crate::console_window::pop_out(s, tx, Place::Main));
    rt.frame(1.0 / 60.0);
    let Some(Place::Slot(slot)) = find(&rt.state, &first) else {
        panic!("pfsense-edge in a pop-out");
    };
    assert!(at(&rt.state, Place::Slot(slot)).is_some_and(|c| c.recording.is_some()));
    assert_eq!(holds.now(), (1, 1), "moving keeps the hold");
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let second = second_console(&mut rt, &tokio);
    rt.click("console-rec");
    assert_eq!(rt.state.ui.record.running, 2);
    assert_eq!(holds.now(), (1, 1), "one hold for both");
    // Both in one window's tabs: the hidden one stops, and the shown one keeps the hold.
    let w = &rt.state.ui.console_windows;
    let key = w.host_of(slot).expect("its window").key.clone();
    rt.update(move |s, tx| crate::console_window::to_tab(s, tx, Some(&key)));
    rt.frame(1.0 / 60.0);
    let Some(Place::Slot(beside)) = find(&rt.state, &second) else {
        panic!("agentbox in a tab");
    };
    let shown = rt.state.ui.console_windows.host_of(slot).map(|h| h.active);
    assert_eq!(shown, Some(beside), "pfsense-edge's tab is hidden");
    assert_eq!(holds.now(), (1, 1), "tabs keep the hold");
    rt.update(|s, _| stop(s, Place::Slot(slot)));
    running(&mut rt, 1);
    assert_eq!(holds.now(), (1, 1), "one still records");
    rt.update(move |s, tx| crate::console_window::to_main(s, tx, beside));
    rt.frame(1.0 / 60.0);
    rt.click("console-rec");
    running(&mut rt, 0);
    assert_eq!(holds.now(), (1, 0), "the last one's file is finished");

    // Turned off while recording: the hold goes, and the recording carries on; turned on again,
    // the hold is taken again.
    rt.click("console-rec");
    assert_eq!(holds.now(), (2, 1));
    toggle(&mut rt);
    assert_eq!(holds.now(), (2, 0), "off");
    assert!(recording(&rt.state).is_some_and(|r| !r.finished()));
    toggle(&mut rt);
    assert_eq!(holds.now(), (3, 1), "on again");

    // Reconnected: the recording ends, and so does the hold.
    rt.update(|s, _| crate::console::reconnect(s, Place::Main, Default::default()));
    running(&mut rt, 0);
    assert_eq!(holds.now(), (3, 0), "reconnect");

    // ffmpeg fails: the hold goes with the recording.
    let ffmpeg = crate::ffmpeg::tests::fake(dir.path());
    rt.state.ui.record.ffmpeg = Probe::Found(Ffmpeg {
        path: ffmpeg.clone(),
        encoders: vec!["h264_fails"],
    });
    rt.update(|s, tx| start(s, tx, Place::Slot(slot)));
    assert_eq!(holds.now().0, 4, "taken for it");
    running(&mut rt, 0);
    assert_eq!(holds.now(), (4, 0), "ffmpeg failed");

    // A system that can't hold the computer awake: the recording runs and saves its file.
    rt.state.ui.record.ffmpeg = Probe::Found(Ffmpeg {
        path: ffmpeg,
        encoders: vec!["libx264"],
    });
    let none = Holds::install(&mut rt.state, false);
    rt.update(|s, tx| start(s, tx, Place::Slot(slot)));
    assert_eq!(rt.state.ui.record.running, 1);
    assert!(at(&rt.state, Place::Slot(slot)).is_some_and(|c| c.recording.is_some()));
    rt.update(|s, _| stop(s, Place::Slot(slot)));
    running(&mut rt, 0);
    assert_eq!(none.now(), (0, 0));

    // Quitting lets go at once, while ffmpeg finishes the file.
    let holds = Holds::install(&mut rt.state, true);
    rt.update(|s, tx| start(s, tx, Place::Slot(slot)));
    assert_eq!(holds.now(), (1, 1));
    rt.request_quit(rune::QuitReason::SessionEnd);
    assert_eq!(holds.now(), (1, 0), "quit");

    let files: Vec<_> = std::fs::read_dir(&out).unwrap().flatten().collect();
    assert!(files.len() >= 5, "{files:?}");
    for f in files {
        assert!(finished(&f.path()), "{:?} is finished", f.path());
    }
}
