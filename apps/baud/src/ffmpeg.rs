//! Recording a console's screen with ffmpeg: finding it, choosing its H.264 encoder, and
//! feeding it the guest's frames.
//!
//! ffmpeg isn't bundled. It's found at run time on PATH and in each OS's usual install folders
//! (an app started from the desktop often lacks the shell's PATH), or where the user chose.
//! Frames go to its input as PAM images, only when the screen changes, and ffmpeg stamps each
//! as it arrives: a still screen costs nothing and the video keeps real time. The file is
//! fragmented MP4, so a crash loses only about the last second.

use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use baud_console::{Capture, Changes};
use baud_core::tuning::{RECORDING_ERROR_LINES, RECORDING_FPS, RECORDING_SIZE_EVERY};
use tokio::sync::watch;

/// The program's file name.
const PROGRAM: &str = if cfg!(windows) {
    "ffmpeg.exe"
} else {
    "ffmpeg"
};

/// This OS's hardware H.264 encoders, best first.
const HARDWARE: &[&str] = if cfg!(target_os = "macos") {
    &["h264_videotoolbox"]
} else if cfg!(windows) {
    &["h264_nvenc", "h264_qsv", "h264_amf", "h264_mf"]
} else {
    &["h264_vaapi", "h264_nvenc", "h264_qsv"]
};

/// The software H.264 encoders, after the hardware ones.
const SOFTWARE: &[&str] = &["libx264", "libopenh264"];

/// The time between frames: at most [`RECORDING_FPS`] a second.
const FRAME_GAP: Duration = Duration::from_nanos(1_000_000_000 / RECORDING_FPS as u64);

/// How long ffmpeg gets to list its encoders, and each encoder to show it works.
const ENCODER_TRY: Duration = Duration::from_secs(10);

/// An ffmpeg that runs, and the H.264 encoders to try with it, best first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ffmpeg {
    pub path: PathBuf,
    /// This OS's hardware encoders that work here, then libx264, then OpenH264. Empty when it
    /// lists none of them.
    pub encoders: Vec<&'static str>,
}

/// The ffmpeg to record with: `chosen` if the user picked one, else the first on PATH or in
/// the usual folders, with its encoders. `None` when there's none, or it doesn't run. Slow (it
/// runs ffmpeg): call it off the UI thread.
pub fn find(chosen: Option<&Path>) -> Option<Ffmpeg> {
    let path = match chosen {
        Some(p) => p.to_owned(),
        None => search(std::env::var_os("PATH").as_deref(), &usual_dirs())?,
    };
    let listed = encoders(&listing(&path, ENCODER_TRY)?, HARDWARE);
    let encoders = working(&path, listed);
    Some(Ffmpeg { path, encoders })
}

/// What `ffmpeg -encoders` prints, or `None` if that fails or takes longer than `limit`.
fn listing(path: &Path, limit: Duration) -> Option<String> {
    let deadline = Instant::now() + limit;
    let mut child = command(path)
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (send, printed) = mpsc::channel();
    // Not joined: a program ffmpeg started can keep this pipe open after ffmpeg exits.
    std::thread::spawn(move || {
        let mut text = Vec::new();
        if stdout.read_to_end(&mut text).is_ok() {
            let _ = send.send(text);
        }
    });
    let text = printed.recv_timeout(limit);
    let ok = finished(child, deadline).is_some_and(|s| s.success());
    let text = text.ok().filter(|_| ok)?;
    Some(String::from_utf8_lossy(&text).into_owned())
}

/// How `child` ended, or `None` if it was still running at `deadline`. Then it's killed, and a
/// thread waits for it to exit, which can take a while.
fn finished(mut child: Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                std::thread::spawn(move || child.wait());
                return None;
            }
        }
    }
}

/// Those of `listed` that encode a picture on this computer. ffmpeg lists every encoder it was
/// built with, whatever the GPU and its driver, and one that fails as a recording starts costs
/// its first seconds. All of them when none works, so a recording says why.
fn working(path: &Path, listed: Vec<&'static str>) -> Vec<&'static str> {
    let works: Vec<bool> = std::thread::scope(|s| {
        let tries: Vec<_> = (listed.iter())
            .map(|e| s.spawn(move || encodes(path, e, ENCODER_TRY).unwrap_or(false)))
            .collect();
        (tries.into_iter())
            .map(|t| t.join().unwrap_or(false))
            .collect()
    });
    if !works.contains(&true) {
        return listed;
    }
    let tried = listed.into_iter().zip(works);
    tried.filter_map(|(e, works)| works.then_some(e)).collect()
}

/// Whether `encoder` makes a video of two black frames within `limit`, run as a recording
/// runs it.
fn encodes(path: &Path, encoder: &str, limit: Duration) -> io::Result<bool> {
    let dir = tempfile::tempdir()?;
    let out = dir.path().join("try.mp4");
    let mut child = command(path)
        .args(args(encoder, (640, 480), &out))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let stdin = child.stdin.take();
    // On its own thread, which isn't joined: an ffmpeg that hangs would block the writes too, and
    // a program ffmpeg started can keep this pipe open after ffmpeg exits.
    std::thread::spawn(move || {
        let black = Capture {
            width: 640,
            height: 480,
            rgba: [0, 0, 0, 255].repeat(640 * 480),
        };
        let Some(mut stdin) = stdin else { return };
        let _ = pam(&mut stdin, &black).and_then(|()| pam(&mut stdin, &black));
    });
    let status = finished(child, Instant::now() + limit);
    Ok(status.is_some_and(|s| s.success()) && file_size(&out) > 0)
}

/// The first ffmpeg in `path`'s folders (a PATH value), then in `usual`. Relative folders are
/// skipped: they'd run whatever ffmpeg is in the current folder.
fn search(path: Option<&OsStr>, usual: &[PathBuf]) -> Option<PathBuf> {
    let listed = path.into_iter().flat_map(std::env::split_paths);
    listed
        .chain(usual.iter().cloned())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(PROGRAM))
        .find(|p| runnable(p))
}

/// Where ffmpeg is usually installed, for when PATH doesn't say: the package managers'
/// folders.
fn usual_dirs() -> Vec<PathBuf> {
    let env = |var: &str, sub: &str| std::env::var_os(var).map(|d| PathBuf::from(d).join(sub));
    if cfg!(target_os = "macos") {
        // Homebrew on Apple silicon, then on Intel; MacPorts; zerobrew.
        let dirs = [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/opt/local/bin",
            "/opt/zerobrew/bin",
        ];
        dirs.map(PathBuf::from).into()
    } else if cfg!(windows) {
        // winget's links, Scoop's shims, Chocolatey's, and the folder most guides unpack to.
        let mut dirs: Vec<_> = [
            env("LOCALAPPDATA", r"Microsoft\WinGet\Links"),
            env("USERPROFILE", r"scoop\shims"),
            env("ProgramData", r"chocolatey\bin"),
        ]
        .into_iter()
        .flatten()
        .collect();
        dirs.push(r"C:\ffmpeg\bin".into());
        dirs
    } else {
        // The distribution's, a local build's and Snap's commands. (Flatpak's are named for
        // their app ids, never plain `ffmpeg`.)
        ["/usr/bin", "/usr/local/bin", "/snap/bin"]
            .map(PathBuf::from)
            .into()
    }
}

/// Whether `p` is a file that can be run: on Unix, one with an execute bit.
fn runnable(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    #[cfg(unix)]
    let run = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let run = true;
    meta.is_file() && run
}

/// The H.264 encoders `ffmpeg -encoders` listed, best first: `hardware`'s in its order, then
/// libx264, then OpenH264.
fn encoders(listing: &str, hardware: &[&'static str]) -> Vec<&'static str> {
    // Each row after the legend's "------": flags, name, description.
    let rows = listing.lines().skip_while(|l| !l.trim().starts_with("---"));
    let names: Vec<&str> = rows.filter_map(|l| l.split_whitespace().nth(1)).collect();
    let wanted = hardware.iter().chain(SOFTWARE);
    wanted.copied().filter(|e| names.contains(e)).collect()
}

/// ffmpeg without a console window, which Windows would open for it.
fn command(path: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// ffmpeg's arguments for a video of `size` with `encoder` into `out`: PAM frames on its input,
/// each stamped as it arrives, scaled to fit `size` with black bars, H.264 in fragmented MP4.
fn args(encoder: &str, (w, h): (u32, u32), out: &Path) -> Vec<OsString> {
    // VAAPI encodes from the GPU's memory: the frames are uploaded to it.
    let vaapi = encoder == "h264_vaapi";
    let format = if vaapi {
        "format=nv12,hwupload"
    } else {
        "format=yuv420p"
    };
    let fit = format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,{format}"
    );
    let mut a: Vec<OsString> = Vec::new();
    let mut add = |args: &[&str]| a.extend(args.iter().map(OsString::from));
    add(&["-hide_banner", "-loglevel", "error", "-nostats", "-y"]);
    if vaapi {
        add(&["-vaapi_device", "/dev/dri/renderD128"]);
    }
    add(&["-f", "image2pipe", "-framerate", "1000", "-c:v", "pam"]);
    add(&["-use_wallclock_as_timestamps", "1", "-i", "-"]);
    add(&["-vf", &fit, "-fps_mode", "passthrough", "-c:v", encoder]);
    if encoder == "libx264" {
        add(&["-preset", "veryfast", "-tune", "zerolatency"]);
    }
    add(&["-force_key_frames", "expr:gte(t,n_forced*2)"]);
    add(&["-movflags", "+frag_keyframe+empty_moov+default_base_moof"]);
    add(&["-frag_duration", "1000000", "-flush_packets", "1"]);
    add(&["-video_track_timescale", "1000", "-f", "mp4"]);
    a.push(out.into());
    a
}

/// Writes `frame` as a PAM image, the form ffmpeg reads from its input.
fn pam(out: &mut impl Write, frame: &Capture) -> io::Result<()> {
    let (w, h) = (frame.width, frame.height);
    let head =
        format!("P7\nWIDTH {w}\nHEIGHT {h}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n");
    out.write_all(head.as_bytes())?;
    out.write_all(&frame.rgba)
}

/// What a recording needs: the ffmpeg, the video's size, where the file goes, and the screen.
pub struct Job {
    pub ffmpeg: Ffmpeg,
    /// The video's width and height, even numbers.
    pub size: (u32, u32),
    pub folder: PathBuf,
    /// The file's name without `.mp4`; " (2)" and on are added if it's taken.
    pub stem: String,
    /// The screen's changes ([`baud_console::ConsoleMonitor::changes`]).
    pub changes: watch::Receiver<Changes>,
    /// A copy of the screen now ([`baud_console::ConsoleMonitor::capture`]).
    pub capture: Box<dyn FnMut() -> Option<Capture> + Send>,
    /// Whether the copy has the pointer drawn in, so its moves are changes too.
    pub pointer: bool,
}

/// What the recording's thread tells its console.
#[derive(Default)]
struct Progress {
    /// Which encoder ffmpeg is using.
    encoder: AtomicUsize,
    /// The file's size, as last seen.
    bytes: AtomicU64,
    /// The file is finished (or the recording failed).
    finished: AtomicBool,
}

/// What the recording's thread is told.
#[derive(Clone, Copy, Debug, Default)]
struct Ctl {
    /// Stop: the user stopped it, or its console closed.
    stop: bool,
    /// How many ffmpeg processes have exited.
    exited: u32,
}

/// A recording on its way: ffmpeg writing one console's screen into a file, on a thread of its
/// own. Dropping it stops it: the last frame is sent again, ffmpeg's input closes, and ffmpeg
/// finishes the file.
pub struct Recorder {
    ctl: Arc<watch::Sender<Ctl>>,
    progress: Arc<Progress>,
    encoders: Vec<&'static str>,
    /// The video's size.
    pub size: (u32, u32),
    pub started: Instant,
}

impl Recorder {
    /// Starts recording `job` on a thread, which ends by calling `done` with the file, or with
    /// what went wrong (ffmpeg's last error lines), and returns the thread.
    pub fn start(
        job: Job,
        done: impl FnOnce(Result<PathBuf, String>) + Send + 'static,
    ) -> (Recorder, JoinHandle<()>) {
        let (ctl, mut rx) = watch::channel(Ctl::default());
        let ctl = Arc::new(ctl);
        let progress = Arc::new(Progress::default());
        let rec = Recorder {
            ctl: ctl.clone(),
            progress: progress.clone(),
            encoders: job.ffmpeg.encoders.clone(),
            size: job.size,
            started: Instant::now(),
        };
        let thread = std::thread::spawn(move || {
            let result = record(job, &mut rx, &ctl, &progress);
            progress.finished.store(true, Ordering::SeqCst);
            done(result);
        });
        (rec, thread)
    }

    /// The encoder ffmpeg is using.
    pub fn encoder(&self) -> &'static str {
        let i = self.progress.encoder.load(Ordering::Relaxed);
        self.encoders.get(i).copied().unwrap_or_default()
    }

    /// The file's size so far, as last seen.
    pub fn bytes(&self) -> u64 {
        self.progress.bytes.load(Ordering::Relaxed)
    }

    /// Whether the file is finished: the console ended, or the recording failed.
    pub fn finished(&self) -> bool {
        self.progress.finished.load(Ordering::SeqCst)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.ctl.send_modify(|c| c.stop = true);
    }
}

/// Waits up to `limit` for recordings' threads to finish their files (the app is quitting).
pub fn wait(threads: Vec<JoinHandle<()>>, limit: Duration) {
    let deadline = Instant::now() + limit;
    for t in threads {
        while !t.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The recording's thread: creates the file, runs ffmpeg and feeds it until told to stop or
/// the console ends. An encoder that fails before ffmpeg wrote anything (one that doesn't take
/// this size, or a GPU that's busy) hands over to the next, until one works or none is left.
fn record(
    job: Job,
    ctl: &mut watch::Receiver<Ctl>,
    wake: &Arc<watch::Sender<Ctl>>,
    progress: &Progress,
) -> Result<PathBuf, String> {
    let mut frames =
        Frames::new(job.changes, job.capture, job.pointer).map_err(|e| e.to_string())?;
    let folder = &job.folder;
    let (file, path) = crate::console::create_file(folder, &job.stem, "mp4")
        .map_err(|e| format!("Couldn't create the file in {}. {e}", folder.display()))?;
    drop(file);
    let empty = || std::fs::metadata(&path).is_ok_and(|m| m.len() == 0);
    let encoders = &job.ffmpeg.encoders;
    let mut tried = 0;
    let finished = loop {
        let Some(&encoder) = encoders.get(tried) else {
            break Err("This ffmpeg has no H.264 encoder".into());
        };
        progress.encoder.store(tried, Ordering::Relaxed);
        let args = args(encoder, job.size, &path);
        let mut ffmpeg = match Process::spawn(&job.ffmpeg.path, &args, wake.clone()) {
            Ok(p) => p,
            Err(e) => break Err(format!("Couldn't start {}. {e}", job.ffmpeg.path.display())),
        };
        let end = frames.pump(&mut ffmpeg.stdin, ctl, &path, progress);
        let result = ffmpeg.finish();
        tried += 1;
        match end {
            End::Finish => break result,
            End::Failed if empty() && tried < encoders.len() => continue,
            End::Failed => break result.and(Err("ffmpeg stopped early".into())),
        }
    };
    progress.bytes.store(file_size(&path), Ordering::Relaxed);
    match finished {
        Ok(()) => Ok(path),
        Err(why) => {
            // Nothing recorded: no empty file left behind.
            if empty() {
                let _ = std::fs::remove_file(&path);
            }
            Err(why)
        }
    }
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

/// Why [`Frames::pump`] returned.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// Stopped, or the console ended: the last frame went again.
    Finish,
    /// ffmpeg exited, or stopped taking frames.
    Failed,
}

/// The screen's frames on their way to ffmpeg.
struct Frames<C> {
    changes: watch::Receiver<Changes>,
    capture: C,
    pointer: bool,
    /// The changes the last frame sent had seen; `None` sends the next frame whatever changed.
    seen: Option<Changes>,
    last: Option<Capture>,
    /// When the next frame may go.
    next: Instant,
    /// Waits for a change, a word from the console, or the time to look at the file again.
    waits: tokio::runtime::Runtime,
}

impl<C: FnMut() -> Option<Capture>> Frames<C> {
    fn new(changes: watch::Receiver<Changes>, capture: C, pointer: bool) -> io::Result<Self> {
        let waits = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        Ok(Frames {
            changes,
            capture,
            pointer,
            seen: None,
            last: None,
            next: Instant::now(),
            waits,
        })
    }

    /// Sends `out` the screen, then each change to it, until told to stop, the console ends,
    /// or ffmpeg stops. At most 30 frames a second, and always the newest: while a frame is on
    /// its way or the gap runs, changes only mark the screen as changed, so a slow ffmpeg
    /// never builds a backlog and the connection never waits.
    fn pump(
        &mut self,
        out: &mut impl Write,
        ctl: &mut watch::Receiver<Ctl>,
        path: &Path,
        progress: &Progress,
    ) -> End {
        let exited = ctl.borrow().exited;
        self.seen = None;
        loop {
            let now = *self.changes.borrow_and_update();
            let changed = self.seen.is_none_or(|seen| {
                seen.frames != now.frames || self.pointer && seen.pointer != now.pointer
            });
            if changed && let Some(frame) = (self.capture)() {
                if pam(out, &frame).is_err() {
                    return End::Failed;
                }
                self.last = Some(frame);
                self.next = Instant::now() + FRAME_GAP;
            }
            self.seen = Some(now);
            let c = *ctl.borrow_and_update();
            if c.stop || now.done {
                // Again: ffmpeg stamps it now, so a still screen at the end lasts until Stop.
                if let Some(last) = &self.last {
                    let _ = pam(out, last);
                }
                return End::Finish;
            }
            if c.exited != exited {
                return End::Failed;
            }
            let changes = &mut self.changes;
            let woke = self.waits.block_on(async {
                tokio::select! {
                    r = changes.changed() => r,
                    r = ctl.changed() => r,
                    () = tokio::time::sleep(RECORDING_SIZE_EVERY) => Ok(()),
                }
            });
            if woke.is_err() {
                // The screen or the recording is gone, which can't happen while this holds
                // their receivers and the recording its sender: finish rather than spin.
                return End::Finish;
            }
            progress.bytes.store(file_size(path), Ordering::Relaxed);
            std::thread::sleep(self.next.saturating_duration_since(Instant::now()));
        }
    }
}

/// A running ffmpeg, its input, and its last error lines.
struct Process {
    child: Child,
    stdin: ChildStdin,
    tail: Arc<Mutex<Vec<String>>>,
    reader: JoinHandle<()>,
}

impl Process {
    /// Starts ffmpeg with `args`. A thread keeps its last error lines and, when its error
    /// output closes as it exits, tells the recording through `wake`.
    fn spawn(path: &Path, args: &[OsString], wake: Arc<watch::Sender<Ctl>>) -> io::Result<Process> {
        let mut child = command(path)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let (Some(stdin), Some(stderr)) = (child.stdin.take(), child.stderr.take()) else {
            unreachable!("both are piped");
        };
        let tail = Arc::new(Mutex::new(Vec::new()));
        let lines = tail.clone();
        let reader = std::thread::spawn(move || {
            keep_tail(stderr, &lines);
            wake.send_modify(|c| c.exited += 1);
        });
        Ok(Process {
            child,
            stdin,
            tail,
            reader,
        })
    }

    /// Closes ffmpeg's input, so it finishes the file, and waits for it to exit. Its last
    /// error lines if it failed.
    fn finish(self) -> Result<(), String> {
        let Process {
            mut child,
            stdin,
            tail,
            reader,
        } = self;
        drop(stdin);
        let status = child.wait();
        let _ = reader.join();
        let lines = tail.lock().unwrap_or_else(|e| e.into_inner()).join("\n");
        match status {
            Ok(s) if s.success() => Ok(()),
            Ok(s) if lines.is_empty() => Err(format!("ffmpeg stopped ({s})")),
            Ok(_) => Err(lines),
            Err(e) => Err(format!("Couldn't wait for ffmpeg. {e}")),
        }
    }
}

/// Reads `stderr` to its end, keeping its last [`RECORDING_ERROR_LINES`] lines in `lines`.
fn keep_tail(stderr: impl Read, lines: &Mutex<Vec<String>>) {
    let mut r = BufReader::new(stderr);
    let mut line = Vec::new();
    while r.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let text = String::from_utf8_lossy(&line).trim().to_owned();
        line.clear();
        if text.is_empty() {
            continue;
        }
        let mut kept = lines.lock().unwrap_or_else(|e| e.into_inner());
        if kept.len() == RECORDING_ERROR_LINES {
            kept.remove(0);
        }
        kept.push(text);
    }
}

#[cfg(test)]
pub(crate) mod tests;
