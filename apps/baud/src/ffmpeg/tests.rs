use super::*;
use crate::testing::WAIT;
use std::sync::atomic::AtomicU32;

/// A one-pixel screen showing `n`.
fn screen(n: u32) -> Capture {
    Capture {
        width: 1,
        height: 1,
        rgba: n.to_le_bytes().to_vec(),
    }
}

/// The numbers the one-pixel PAM frames in `bytes` show, in order.
fn shown(bytes: &[u8]) -> Vec<u32> {
    let mut head = Vec::new();
    pam(&mut head, &screen(0)).unwrap();
    let frame = head.len();
    assert_eq!(bytes.len() % frame, 0, "whole frames");
    let pixel = |f: &[u8]| u32::from_le_bytes(f[frame - 4..].try_into().unwrap());
    bytes.chunks(frame).map(pixel).collect()
}

struct RecordingInput<F> {
    bytes: Vec<u8>,
    before_write: F,
}

impl<F: FnMut(&[u8])> Write for RecordingInput<F> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        (self.before_write)(b);
        self.bytes.write(b)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A numbered screen and a thread pumping its frames into a test writer.
struct Pumping {
    changes: watch::Sender<Changes>,
    screen: Arc<AtomicU32>,
    ctl: watch::Sender<Ctl>,
    thread: JoinHandle<(End, Vec<u32>)>,
}

impl Pumping {
    fn start(pointer: bool, before_write: impl FnMut(&[u8]) + Send + 'static) -> Pumping {
        let (changes, rx) = watch::channel(Changes::default());
        let (ctl, mut told) = watch::channel(Ctl::default());
        let screen = Arc::new(AtomicU32::new(0));
        let shows = screen.clone();
        let thread = std::thread::spawn(move || {
            let capture = || Some(self::screen(shows.load(Ordering::SeqCst)));
            let mut frames = Frames::new(rx, capture, pointer).unwrap();
            let mut out = RecordingInput {
                bytes: Vec::new(),
                before_write,
            };
            let end = frames.pump(&mut out, &mut told, Path::new(""), &Progress::default());
            (end, shown(&out.bytes))
        });
        Pumping {
            changes,
            screen,
            ctl,
            thread,
        }
    }

    /// The screen shows `n`, a new frame.
    fn show(&self, n: u32) {
        self.screen.store(n, Ordering::SeqCst);
        self.changes.send_modify(|c| c.frames += 1);
    }

    fn stop(self) -> (End, Vec<u32>) {
        self.ctl.send_modify(|c| c.stop = true);
        self.thread.join().unwrap()
    }
}

/// While ffmpeg is slow, the screen's changes don't queue up: each frame sent is the newest,
/// most are skipped, and the last goes again at Stop.
#[test]
fn a_slow_ffmpeg_gets_the_newest_frame_not_a_backlog() {
    let (pixels, frames) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let p = Pumping::start(false, move |b| {
        if let Ok(pixel) = <[u8; 4]>::try_from(b) {
            let frame = u32::from_le_bytes(pixel);
            let _ = pixels.send(frame);
            if frame == 0 {
                blocked.recv_timeout(WAIT).expect("release the first frame");
            }
        }
    });
    assert_eq!(frames.recv_timeout(WAIT).unwrap(), 0);
    for n in 1..=100 {
        p.show(n);
    }
    release.send(()).unwrap();
    assert_eq!(frames.recv_timeout(WAIT).unwrap(), 100);
    assert_eq!(p.stop(), (End::Finish, vec![0, 100, 100]));
}

/// A screen that changes a thousand times a second is sent at most 30 times a second.
#[test]
fn at_most_30_frames_a_second() {
    let p = Pumping::start(false, |_| {});
    let start = Instant::now();
    let mut n = 0;
    while start.elapsed() < Duration::from_millis(500) {
        n += 1;
        p.show(n);
        std::thread::sleep(Duration::from_millis(1));
    }
    let (_, frames) = p.stop();
    // The first, about 15 in half a second, and the last again at Stop.
    let sent = frames.len() - 1;
    assert!((5..=17).contains(&sent), "{sent} frames: {frames:?}");
}

/// A pointer move is a change only when the pointer is drawn in. The console's end finishes
/// the recording like Stop, with the last frame again.
#[test]
fn pointer_moves_count_only_when_drawn_and_the_console_s_end_finishes() {
    for (pointer, expected) in [(false, vec![0, 0]), (true, vec![0, 0, 0])] {
        let p = Pumping::start(pointer, |_| {});
        std::thread::sleep(Duration::from_millis(50));
        p.changes.send_modify(|c| c.pointer += 1);
        std::thread::sleep(Duration::from_millis(100));
        p.changes.send_modify(|c| c.done = true);
        let (end, frames) = p.thread.join().unwrap();
        assert_eq!(
            (end, frames),
            (End::Finish, expected),
            "pointer drawn: {pointer}"
        );
    }
}

/// A recording that never writes anything, for a console that must count as recording.
pub fn idle(folder: &Path) -> Recorder {
    let (_, changes) = watch::channel(Changes::default());
    let job = Job {
        ffmpeg: Ffmpeg {
            path: folder.join("no-ffmpeg"),
            encoders: Vec::new(),
        },
        size: (64, 48),
        folder: folder.to_owned(),
        stem: "idle".into(),
        changes,
        capture: Box::new(|| None),
        pointer: false,
    };
    Recorder::start(job, |_| {}).0
}

/// A stand-in for ffmpeg in `dir`: lists libx264; with `h264_fails` it prints seven error
/// lines and exits before writing anything; otherwise it copies its input into the file named
/// last, and after its input closes takes 0.3 s more and ends the file with `END`.
#[cfg(unix)]
pub fn fake(dir: &Path) -> PathBuf {
    let path = dir.join("fake-ffmpeg");
    let script = r#"#!/bin/sh
case " $* " in *" -encoders "*) printf 'Encoders:\n ------\n V....D libx264  fake\n'; exit 0;; esac
for a; do out=$a; done
case " $* " in *" h264_fails "*) for n in 1 2 3 4 5 6 7; do echo "error $n" >&2; done; exit 1;; esac
cat > "$out"
sleep 0.3
printf END >> "$out"
"#;
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// The check for ffmpeg times out if ffmpeg hangs, or leaves a program running that keeps its
/// pipes open.
#[test]
fn checking_a_hanging_ffmpeg_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let limit = Duration::from_millis(300);
    let scripts = if cfg!(windows) {
        [
            ("waits.cmd", "@ping -n 9 127.0.0.1\r\n"),
            ("leaves.cmd", "@start /b ping -n 9 127.0.0.1\r\n@exit 0\r\n"),
        ]
    } else {
        [
            ("waits", "#!/bin/sh\nsleep 8\n"),
            ("leaves", "#!/bin/sh\nsleep 8 &\nexit 0\n"),
        ]
    };
    for (name, script) in scripts {
        let path = dir.path().join(name);
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let start = Instant::now();
        assert_eq!(listing(&path, limit), None, "{name}");
        assert!(!encodes(&path, "libx264", limit).unwrap_or(false), "{name}");
        let took = start.elapsed();
        assert!(took < Duration::from_secs(5), "{name} took {took:?}");
    }
}

/// Records a screen that changes once with `ffmpeg` into `dir` until the file has something
/// in it (or the recording ends), then stops: the file or why not, and the encoder it used.
#[cfg(unix)]
fn record_into(ffmpeg: Ffmpeg, dir: &Path) -> (Result<PathBuf, String>, &'static str) {
    let (changes, rx) = watch::channel(Changes::default());
    let (tx, done) = mpsc::channel();
    let job = Job {
        ffmpeg,
        size: (64, 48),
        folder: dir.to_owned(),
        stem: "Lab vm".into(),
        changes: rx,
        capture: Box::new(|| Some(screen(7))),
        pointer: true,
    };
    let (rec, thread) = Recorder::start(job, move |r| tx.send(r).unwrap());
    changes.send_modify(|c| c.frames += 1);
    let deadline = Instant::now() + WAIT;
    while rec.bytes() == 0 && !rec.finished() {
        assert!(Instant::now() < deadline, "timed out waiting for the file");
        std::thread::sleep(Duration::from_millis(10));
    }
    let encoder = rec.encoder();
    drop(rec);
    let result = done.recv_timeout(WAIT).unwrap();
    thread.join().unwrap();
    (result, encoder)
}

/// A listed encoder that fails before ffmpeg writes anything hands over to the next, as many
/// times as it takes; with none left, ffmpeg's last error lines say why, and no empty file is
/// left.
#[cfg(unix)]
#[test]
fn a_failing_encoder_hands_over_to_the_next_and_errors_show_ffmpeg_s_last_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = fake(dir.path());
    let with = |encoders: Vec<&'static str>| Ffmpeg {
        path: path.clone(),
        encoders,
    };
    // Two hardware encoders for GPUs this machine lacks, then the software one.
    let (saved, encoder) = record_into(
        with(vec!["h264_fails", "h264_fails", "libx264"]),
        dir.path(),
    );
    let saved = saved.unwrap();
    assert_eq!(encoder, "libx264", "the first that works");
    assert_eq!(saved, dir.path().join("Lab vm.mp4"));
    let bytes = std::fs::read(&saved).unwrap();
    assert!(
        bytes.starts_with(b"P7\nWIDTH 1\n"),
        "the frames went to the one that works"
    );
    assert!(bytes.ends_with(b"END"), "ffmpeg finished the file");

    let (failed, _) = record_into(with(vec!["h264_fails", "h264_fails"]), dir.path());
    let why = failed.unwrap_err();
    assert_eq!(why, "error 3\nerror 4\nerror 5\nerror 6\nerror 7");
    assert!(
        !dir.path().join("Lab vm (2).mp4").exists(),
        "nothing recorded, no file"
    );
}
