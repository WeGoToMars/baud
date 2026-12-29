use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use baud_core::mock::{Call, MockProvider};
use baud_core::{ConnectionId, Provider};
use baud_engine::Engine;
use rune::{
    FileDialogKind, Ime, Key, KeyEvent, Mods, PathAction, PathRequest, QuitCleanupStatus,
    QuitReason, QuitResponse,
};
use serde_json::Value;

use super::{select_vm, shows};
use crate::testing::{Rt, SIZE, node, rt_with, shown_text, states};

const GUEST: &str = "agentbox";

fn open_console(config: &Path) -> (Rt, Arc<MockProvider>, Arc<crate::fake_console::Recorder>) {
    let engine = Engine::new();
    let provider = MockProvider::demo(ConnectionId::new());
    let vm = baud_core::ObjectRef::new(
        provider.info().conn,
        baud_core::ObjectKind::Vm,
        "vm-agentbox",
    );
    let (endpoint, peer) = crate::fake_console::serve_recorded(&engine.runtime_handle(), 640, 480);
    peer.cap_size(640, 480);
    provider.set_console_endpoint(&vm, endpoint);
    engine.add_provider(provider.clone());

    let config = config.to_owned();
    let mut rt = rt_with(Some(engine), SIZE, move || {
        crate::config::load_from(&config)
    });
    select_vm(&mut rt, &*provider, GUEST);
    rt.key(KeyEvent::from(Key::Enter));
    rt.wait_for("the guest's first frame", |ui| {
        shown_text(ui, "stats/size").as_deref() == Some("640 × 480")
    });
    (rt, provider, peer)
}

fn reveal(rt: &mut Rt, file: &Path) {
    let button = rt
        .elements()
        .into_iter()
        .find(|el| !el.exiting && el.role == "button" && el.label.as_deref() == Some("Show"))
        .expect("Show on the capture notification");
    rt.click(&button.path);
    assert_eq!(
        rt.take_path_requests(),
        [PathRequest {
            path: file.to_owned(),
            action: PathAction::Reveal,
        }]
    );
}

fn output(folder: &Path, extension: &str) -> PathBuf {
    let files: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [file] = &files[..] else {
        panic!("expected one capture, got {files:?}")
    };
    assert!(
        file.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("Demo lab agentbox ")
    );
    assert_eq!(file.extension().and_then(|s| s.to_str()), Some(extension));
    file.clone()
}

fn read_config(config: &Path) -> toml_edit::DocumentMut {
    std::fs::read_to_string(config).unwrap().parse().unwrap()
}

fn assert_guest_png(bytes: &[u8], pointer: bool) {
    let (width, height, rgba) = rune::image::png_rgba_bytes(bytes).expect("a PNG");
    assert_eq!((width, height), (640, 480));
    // The guest's moving square can cover at most one of these three points.
    let gradient = [
        (0, 0, [16, 22, 40, 255]),
        (639, 0, [31, 22, 53, 255]),
        (639, 479, [31, 33, 63, 255]),
    ];
    let matches = gradient.iter().filter(|&&(x, y, expected)| {
        let offset = ((y * width + x) * 4) as usize;
        rgba[offset..offset + 4] == expected
    });
    assert!(
        matches.count() >= 2,
        "the PNG contains the guest's gradient"
    );
    let white = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| **pixel == [255; 4])
        .count();
    assert_eq!(white, if pointer { 64 } else { 0 }, "the guest's pointer");
}

#[test]
fn saves_and_copies_screenshots_using_the_capture_options() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("connections.toml");
    let folder = dir.path().join("screenshots");
    std::fs::write(&config, "# Keep this comment\n").unwrap();
    std::fs::create_dir(&folder).unwrap();
    let (mut rt, _, peer) = open_console(&config);
    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);

    rt.click("console-capture-more");
    rt.click("console-capture/folder");
    assert!(matches!(
        rt.file_dialog(),
        Some((FileDialogKind::Folder, _))
    ));
    rt.resolve_file_dialog(Some(folder.clone())).unwrap();
    rt.frame(0.0);
    let (x, y) = rt.find("console").expect("the guest screen");
    rt.pointer_move(x, y);
    rt.wait_for("pointer input at the guest", |_| {
        peer.events()
            .iter()
            .any(|event| matches!(event, crate::fake_console::Received::Pointer { .. }))
    });
    rt.click("console-shot");
    rt.wait_for("Screenshot saved", |ui| shows(ui, "Screenshot saved"));
    let saved = output(&folder, "png");
    assert_guest_png(&std::fs::read(&saved).unwrap(), true);
    reveal(&mut rt, &saved);

    rt.click("console-capture-more");
    rt.click("console-capture/copy");
    rt.click("console-capture/pointer");
    rt.key(KeyEvent::from(Key::Escape));
    rt.click("console-shot");
    rt.wait_for("Screenshot copied", |ui| shows(ui, "Screenshot copied"));
    let png = clipboard
        .content()
        .and_then(|c| c.image().cloned())
        .expect("an image on the clipboard");
    assert_guest_png(png.png(), false);
    assert_eq!(output(&folder, "png"), saved);
    rt.wait_for("the screenshot preference on disk", |_| {
        read_config(&config)["capture"]
            .get("screenshot")
            .and_then(|v| v.as_str())
            == Some("copy")
    });
    let doc = read_config(&config);
    assert_eq!(doc["capture"]["folder"].as_str(), folder.to_str());
    assert_eq!(doc["capture"]["include_pointer"].as_bool(), Some(false));
    assert!(doc.to_string().contains("# Keep this comment"));
}

/// A pop-out copies its screenshot by itself, while the main window behind it draws nothing.
#[test]
fn a_pop_out_copies_its_screenshot_while_the_main_window_rests() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("connections.toml");
    std::fs::write(&config, "").unwrap();
    let (mut rt, _, _peer) = open_console(&config);
    rt.click("console-capture-more");
    rt.click("console-capture/copy");
    rt.click("console-capture/pointer");
    rt.key(KeyEvent::from(Key::Escape));
    rt.click("console-pop-out");
    rt.frame(0.0);
    let clipboard = rune::clipboard::memory();
    let copied = rt.with_window("console-popout-0", |w| {
        w.use_clipboard(&clipboard);
        w.frame(0.0);
        // The PNG is made on this thread: headless, what other threads post reaches the state
        // only in the main window's frames, and its poll would copy the screenshot itself.
        let post = w.state.post.take();
        w.click("console-shot");
        w.state.post = post;
        let deadline = Instant::now() + crate::testing::WAIT;
        loop {
            w.frame(1.0 / 60.0);
            if let Some(image) = clipboard.content().and_then(|c| c.image().cloned()) {
                return image;
            }
            assert!(Instant::now() < deadline, "timed out waiting for the copy");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    assert_guest_png(copied.expect("the pop-out").png(), false);
}

#[test]
fn records_the_console_at_a_custom_size_and_saves_a_playable_video() {
    let required = std::env::var("BAUD_REQUIRE_TEST_TOOLS").as_deref() == Ok("1");
    let Some(ffmpeg) = crate::ffmpeg::find(None).filter(|program| !program.encoders.is_empty())
    else {
        assert!(!required, "ffmpeg with an H.264 encoder is required");
        eprintln!("skipped: ffmpeg with H.264 is unavailable");
        return;
    };
    let ffprobe = ffmpeg.path.with_file_name(if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    });
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("connections.toml");
    let folder = dir.path().join("videos");
    std::fs::write(&config, "[capture]\nfolder = \"videos\"\n").unwrap();
    std::fs::create_dir(&folder).unwrap();
    let (mut rt, provider, peer) = open_console(&config);

    rt.click("console-capture-more");
    rt.click("console-capture/ffmpeg");
    assert!(matches!(rt.file_dialog(), Some((FileDialogKind::Open, _))));
    rt.resolve_file_dialog(Some(ffmpeg.path)).unwrap();
    rt.wait_for("the Start recording control", |ui| {
        !states(ui, "console-rec").iter().any(|s| s == "disabled")
    });

    rt.click("console-capture-more");
    rt.click("console-capture/1080p");
    assert!(
        states(&rt, "console-capture/1080p")
            .iter()
            .any(|s| s == "checked")
    );
    rt.click("console-capture/custom");
    replace_number(&mut rt, "video-size-width/value/input", "9000");
    rt.wait_for("Use disabled for an out-of-range width", |ui| {
        states(ui, "video-size-ok").iter().any(|s| s == "disabled")
    });
    replace_number(&mut rt, "video-size-width/value/input", "321");
    replace_number(&mut rt, "video-size-height/value/input", "241");
    rt.click("video-size-ok");
    rt.wait_for("the custom size on disk", |_| {
        read_config(&config)["capture"]
            .get("video_size")
            .and_then(|v| v.as_str())
            == Some("322x242")
    });

    let started = Instant::now();
    rt.click("console-rec");
    assert_eq!(node(&rt, "console-rec")["name"], "Stop recording");
    assert!(!states(&rt, "console-shot").iter().any(|s| s == "disabled"));
    peer.cap_size(1600, 1200);
    rt.set_viewport((1100.0, 680.0), 1.0);
    rt.wait_for("the live guest to resize during recording", |ui| {
        shown_text(ui, "stats/size").is_some_and(|size| size != "640 × 480")
    });
    wait_for_recording(&mut rt);
    rt.click("console-rec");
    rt.wait_for("Recording saved", |ui| shows(ui, "Recording saved"));
    let elapsed = started.elapsed().as_secs_f64();
    assert_eq!(node(&rt, "console-rec")["name"], "Start recording");
    let saved = output(&folder, "mp4");
    reveal(&mut rt, &saved);
    assert_video(&ffprobe, &saved, elapsed, required);
    std::fs::rename(saved, dir.path().join("stopped.mp4")).unwrap();

    let started = Instant::now();
    rt.click("console-rec");
    wait_for_recording(&mut rt);
    let logout = provider.hold(Call::Logout, None);
    assert_eq!(rt.request_quit(QuitReason::User), QuitResponse::Quit);
    assert_eq!(rt.quit_cleanup_status(), QuitCleanupStatus::Waiting);
    assert!(!rt.window_closed());
    logout.wait_entered();
    let elapsed = started.elapsed().as_secs_f64();
    let saved = output(&folder, "mp4");
    let before_logout = std::fs::read(&saved).unwrap();
    assert!(!logout.dropped(), "logout is still in flight");
    logout.open();
    rt.wait_for("quit cleanup to finish", |ui| ui.window_closed());
    assert_eq!(rt.quit_cleanup_status(), QuitCleanupStatus::Completed);
    assert!(provider.is_logged_out());
    assert_eq!(
        before_logout,
        std::fs::read(&saved).unwrap(),
        "the video was complete before logout"
    );
    assert_video(&ffprobe, &saved, elapsed, required);
}

fn wait_for_recording(rt: &mut Rt) {
    rt.wait_for("recording time and encoder in the status bar", |ui| {
        shown_text(ui, "console-rec-time").is_some_and(|clock| !clock.ends_with("00:00"))
            && shown_text(ui, "stats/rec-video").is_some_and(|size| size.starts_with("322×242 · "))
    });
}

fn assert_video(ffprobe: &Path, saved: &Path, elapsed: f64, required: bool) {
    assert_eq!(&std::fs::read(saved).unwrap()[4..8], b"ftyp");
    let Ok(probe) = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=codec_name,width,height,nb_read_frames:format=duration",
            "-of",
            "json",
        ])
        .arg(saved)
        .output()
    else {
        assert!(!required, "ffprobe is required beside ffmpeg");
        eprintln!("ffprobe unavailable, verified the saved MP4 container only");
        return;
    };
    assert!(
        probe.status.success(),
        "ffprobe: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let data: Value = serde_json::from_slice(&probe.stdout).unwrap();
    let stream = &data["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(
        (stream["width"].as_u64(), stream["height"].as_u64()),
        (Some(322), Some(242))
    );
    assert!(
        stream["nb_read_frames"]
            .as_str()
            .unwrap()
            .parse::<u32>()
            .unwrap()
            > 1
    );
    let duration: f64 = data["format"]["duration"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (0.5..=elapsed + 0.5).contains(&duration),
        "{duration}s of {elapsed}s"
    );
}

fn replace_number(rt: &mut Rt, key: &str, number: &str) {
    rt.click(key);
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.ime(Ime::Commit(number.into()));
    rt.frame(0.0);
}

/// Opening another machine's console while the main window's records moves the recording to a
/// window of its own, where it goes on.
#[test]
fn a_recording_goes_on_when_another_console_opens() {
    use crate::console::{self, Place};
    let Some(ffmpeg) = crate::ffmpeg::find(None).filter(|f| !f.encoders.is_empty()) else {
        let required = std::env::var("BAUD_REQUIRE_TEST_TOOLS").as_deref() == Ok("1");
        assert!(!required, "ffmpeg with an H.264 encoder is required");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("connections.toml");
    let folder = dir.path().join("videos");
    std::fs::write(&config, "[capture]\nfolder = \"videos\"\n").unwrap();
    std::fs::create_dir(&folder).unwrap();
    let (mut rt, provider, _peer) = open_console(&config);
    rt.state.ui.record.ffmpeg = console::record::Probe::Found(ffmpeg);
    rt.frame(0.0);
    rt.click("console-rec");
    let recorded = |s: &crate::State| {
        let mut all = console::all(s);
        let (place, c) = all.find(|(_, c)| c.recording.is_some())?;
        Some((place, c.recording.as_ref()?.bytes()))
    };
    rt.pump_until("the video", |s| recorded(s).is_some_and(|(_, n)| n > 0));

    let other = baud_core::ObjectRef::new(
        provider.info().conn,
        baud_core::ObjectKind::Vm,
        "vm-pfsense",
    );
    let vm = other.clone();
    rt.update(move |s, _| console::open(s, vm, "pfsense-edge".into()));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.ui.console.as_ref().map(|c| &c.vm), Some(&other));
    let (place, _) = recorded(&rt.state).expect("it still records");
    assert_eq!(place, Place::Slot(0));
    assert_eq!(rt.shared_window_keys(), ["console-popout-0"]);

    rt.update(move |s, _| console::close_at(s, place));
    rt.pump_until("the file", |s| s.ui.record.running == 0);
    assert!(std::fs::metadata(output(&folder, "mp4")).unwrap().len() > 0);
}
