//! What the providers' live lab tests share (`src/lab.rs` in each, built with their `lab`
//! feature): the opt-in switches, one session per test that always logs out, the task waiter,
//! the Activity list's reads, progress that can cancel, and test images.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use futures::{FutureExt, StreamExt};

use crate::{
    Error, ObjectRef, Phase, Progress, Provider, Result, TaskHandle, TaskInfo, TaskRef, TaskState,
};

/// One test at a time: a lab is shared.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Whether the switch `name` is on: set to `1`, and nothing else.
pub fn on(name: &str) -> bool {
    var(name).as_deref() == Some("1")
}

/// A lab step that didn't go as planned, in words the failure shows.
pub fn fail(message: impl Into<String>) -> Error {
    Error::Invalid {
        message: message.into(),
        ctx: crate::ErrorCtx::new("lab"),
    }
}

/// Runs `body` in one session if the switch `opt_in` is on (`None`: always), logs out whatever
/// happens, then fails the test if `body` or the logout did.
pub async fn run<P: Provider>(
    opt_in: Option<&str>,
    connect: impl Future<Output = Arc<P>>,
    body: impl AsyncFnOnce(&P) -> Result<()>,
) {
    if let Some(name) = opt_in
        && !on(name)
    {
        println!("skipped: set {name}=1");
        return;
    }
    let _turn = TURN.lock().await;
    let p = connect.await;
    println!(
        "connected: {} {}",
        p.info().display_name,
        p.info().product_version
    );
    let outcome = AssertUnwindSafe(body(&p)).catch_unwind().await;
    let logout = p.logout().await;
    match &logout {
        Ok(()) => println!("logged out"),
        Err(e) => eprintln!("logout failed: {}", e.user_message()),
    }
    // A session left behind fails the test too.
    // `Debug`: an unreadable reply's detail, which `user_message` leaves to the log.
    if let Err(e) = settle(outcome.map(|r| r.and(logout)), Ok(())) {
        panic!("{e:?}");
    }
}

/// What `body` ended with, once its cleanup ran: a panic carries on, and a failed cleanup is
/// reported either way and fails the test too.
pub fn settle(outcome: std::thread::Result<Result<()>>, cleanup: Result<()>) -> Result<()> {
    if let Err(e) = &cleanup {
        eprintln!(
            "CLEANUP FAILED, look for baud-test-… by hand: {}",
            e.user_message()
        );
    }
    match outcome {
        Ok(r) => r.and(cleanup),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Waits for the task to end; an error unless it succeeded.
pub async fn wait(p: &dyn Provider, h: TaskHandle, what: &str) -> Result<()> {
    let mut last = h.info.clone();
    if !last.state.is_terminal() {
        let mut watch = p.tasks().watch(h.info.r#ref.clone());
        while let Some(info) = watch.next().await {
            last = info?;
        }
    }
    match last.state {
        TaskState::Succeeded => {
            println!("  {what}: done");
            Ok(())
        }
        state => Err(fail(format!(
            "{what}: the task ended {state:?}: {}",
            last.error.map(|e| e.message).unwrap_or_default()
        ))),
    }
}

/// Multi-line Markdown with what a platform might mangle: non-ASCII text, XML and URL
/// specials, a heading's `#` (Proxmox keeps notes as `#` lines), a hard break's two trailing
/// spaces, indentation and a tab.
pub const NOTES: &str = "# Notes from baud ✓\n\
    Zeile «ünï» — 日本語 🚀, 100% <b>&amp;</b> \"quoted\" 'single'  \n\
    next line after a hard break\n\n\
    - [runbook](https://example.com/a?b=1&c=%20)\n\
    \x20   indented\n\
    \ttabbed\n\n\
    ```\ncode block\n```";

/// The notes check each lab runs on its own scratch `vm`: reads them, writes [`NOTES`] and reads
/// them back as written, then writes them again as another client would and checks the next
/// read differs from what the first write left (what the editor's save compares before it
/// writes), and clears them.
pub async fn notes(p: &dyn Provider, vm: &ObjectRef) -> Result<()> {
    let read = async || Ok::<_, Error>(p.get_vm(vm).await?.notes);
    println!("  notes at first: {:?}", read().await?);
    wait(p, p.set_notes(vm, NOTES).await?, "write the notes").await?;
    let back = read().await?;
    println!("  round trip exact: {}", back.as_deref() == Some(NOTES));
    if back.as_deref() != Some(NOTES) {
        return Err(fail(format!("wrote {NOTES:?}, read back {back:?}")));
    }
    let theirs = format!("{NOTES}\nchanged by someone else");
    wait(
        p,
        p.set_notes(vm, &theirs).await?,
        "change them as someone else",
    )
    .await?;
    let now = read().await?;
    println!(
        "  the save's check sees the change: {}",
        now.as_deref() != Some(NOTES)
    );
    if now.as_deref() != Some(theirs.as_str()) {
        return Err(fail(format!("after the second write: {now:?}")));
    }
    wait(p, p.set_notes(vm, "").await?, "clear them").await?;
    match read().await? {
        None => Ok(()),
        left => Err(fail(format!("cleared, yet read {left:?}"))),
    }
}

/// Fails unless no VM called `name` is listed any more; a listing can lag a delete by a few
/// seconds (Proxmox's cluster view does).
pub async fn gone(p: &dyn Provider, name: &str) -> Result<()> {
    for _ in 0..4 {
        let left = p
            .list_vms(false)
            .await?
            .iter()
            .filter(|v| v.name == name)
            .count();
        println!("  listed VMs named {name}: {left}");
        if left == 0 {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
    Err(fail(format!("{name} is still listed")))
}

/// The user's tasks of the last day, as the Activity list reads them, the unfinished ones
/// printed without user names; fails if `mine` says one isn't the user's.
pub async fn own_tasks(p: &dyn Provider, mine: impl Fn(&str) -> bool) -> Result<Vec<TaskInfo>> {
    let since = SystemTime::now() - Duration::from_secs(24 * 3600);
    let listed = p.tasks().recent(since).await?;
    let ended = listed.iter().filter(|t| t.state.is_terminal());
    let (ended, stoppable) = (
        ended.clone().count(),
        ended.filter(|t| t.cancellable).count(),
    );
    println!(
        "  {} task(s) of the user's, {ended} ended ({stoppable} cancellable):",
        listed.len()
    );
    for t in listed.iter().filter(|t| !t.state.is_terminal()) {
        let whose = match t.user.as_deref() {
            Some(u) if mine(u) => "the user's",
            _ => "SOMEONE ELSE'S",
        };
        let on = t.target_name.as_deref().unwrap_or("-");
        let (state, cancellable) = (t.state, t.cancellable);
        println!(
            "    {} on {on}: {state:?}, cancellable {cancellable}, {whose}",
            t.operation
        );
    }
    match listed
        .iter()
        .find(|t| !t.user.as_deref().is_some_and(&mine))
    {
        Some(t) => Err(fail(format!("someone else's task listed: {}", t.operation))),
        None => Ok(listed),
    }
}

/// Cancels `task` (one this test started), then reads the list until it shows the task ended,
/// for up to a minute.
pub async fn cancel_listed(p: &dyn Provider, task: &TaskRef) -> Result<TaskInfo> {
    p.tasks().cancel(task).await?;
    let since = SystemTime::now() - Duration::from_secs(24 * 3600);
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let listed = p.tasks().recent(since).await?;
        if let Some(t) = listed
            .iter()
            .find(|t| t.r#ref == *task && t.state.is_terminal())
        {
            let why = t.error.as_ref().map(|e| e.message.as_str()).unwrap_or("");
            println!("  after the cancel: {:?} {why}", t.state);
            return Ok(t.clone());
        }
    }
    Err(fail("still running a minute after the cancel"))
}

/// Lists the user's tasks, `h`'s among them; cancels it if it still runs and the server says it
/// may be cancelled, else waits for it to end. Says whether it cancelled.
pub async fn cancel_if_allowed(
    p: &dyn Provider,
    h: TaskHandle,
    mine: impl Fn(&str) -> bool,
    what: &str,
) -> Result<bool> {
    // A list made from a change feed shows a task once the feed has seen it.
    let mut listed = own_tasks(p, &mine).await?;
    for _ in 0..5 {
        if listed.iter().any(|t| t.r#ref == h.info.r#ref) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        listed = own_tasks(p, &mine).await?;
    }
    let t = listed.iter().find(|t| t.r#ref == h.info.r#ref);
    let t = t.ok_or_else(|| fail(format!("{what}: not listed")))?;
    println!(
        "  {what} as listed: {:?}, cancellable {}",
        t.state, t.cancellable
    );
    if t.cancellable && !t.state.is_terminal() {
        cancel_listed(p, &h.info.r#ref).await?;
        return Ok(true);
    }
    wait(p, h, what).await?;
    Ok(false)
}

/// Prints each phase as it starts, and `done/total` each time a phase with a total passes
/// another tenth of it; cancels once the phase `cancel_at` names has done that many bytes.
pub fn progress(label: &str, cancel_at: Option<(Phase, u64)>) -> Progress {
    let label = label.to_owned();
    let last = Mutex::new((None, 0u64));
    let me: Arc<OnceLock<Progress>> = Arc::default();
    let handle = me.clone();
    let p = Progress::new(move |s| {
        let mut last = last.lock().unwrap();
        if last.0.replace(s.phase) != Some(s.phase) {
            last.1 = 0;
            println!("    [{label}] {}", s.phase.label());
        }
        if let Some(total) = s.total.filter(|t| *t > 0) {
            let tenth = s.done.min(total) * 10 / total;
            if tenth > last.1 {
                last.1 = tenth;
                println!("    [{label}] {}: {}/{total}", s.phase.label(), s.done);
            }
        }
        drop(last);
        if cancel_at.is_some_and(|(phase, at)| s.phase == phase && s.done >= at)
            && let Some(p) = handle.get()
            && !p.is_cancelled()
        {
            println!("    [{label}] cancelled at {}", s.done);
            p.cancel();
        }
    });
    let _ = me.set(p.clone());
    p
}

pub fn sh(cmd: &mut Command) {
    let out = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Packs `members` of `dir`, the OVF first, into the OVA `ova` with `tar`.
pub fn ova(dir: &Path, ova: &Path, members: &[&str]) {
    // Without COPYFILE_DISABLE, macOS's tar can put `._` files first.
    sh(Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .current_dir(dir)
        .args(["--format", "ustar", "-cf"])
        .arg(ova)
        .args(members));
}

/// The OVF disk format of a streamOptimized VMDK.
const STREAM_OPTIMIZED: &str =
    "http://www.vmware.com/interfaces/specifications/vmdk.html#streamOptimized";

/// The values the lab sets on the test appliance ([`appliance_ova`]) at its large size. The
/// password is a dummy, made up for these checks.
pub const APPLIANCE_VALUES: [(&str, &str); 5] = [
    ("vami.hostname.baud-appliance", "baud-lab"),
    ("vami.mode.baud-appliance", "static"),
    ("root.password", "baud-dummy-pass"),
    ("ssh.enabled", "True"),
    ("workers", "8"),
];

/// [`APPLIANCE_VALUES`] as a VM's appliance source takes them.
pub fn appliance_values() -> crate::PropertyValues {
    let set = APPLIANCE_VALUES
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()));
    crate::PropertyValues(set.collect())
}

/// Builds `appliance.ova` in `dir` from `appliance.ovf` with a 32 MiB system disk.
/// When `qcow2` is true, writes a qcow2 disk so baud exercises conversion (standalone ESXi 8.0.3
/// rejects raw `qemu-img` streamOptimized VMDKs directly).
pub fn appliance_ova(dir: &Path, qcow2: bool) -> PathBuf {
    write_raw_disk(&dir.join("appliance.img"), 32 << 20, 2 << 20);
    let (disk, to) = match qcow2 {
        false => ("disk1.vmdk", "vmdk -o subformat=streamOptimized"),
        true => ("disk1.qcow2", "qcow2"),
    };
    let mut convert = Command::new("qemu-img");
    convert
        .args(["convert", "-q", "-f", "raw", "-O"])
        .args(to.split(' '));
    sh(convert.arg(dir.join("appliance.img")).arg(dir.join(disk)));
    let size = std::fs::metadata(dir.join(disk)).unwrap().len();
    let mut ovf = include_str!("../../baud-image/tests/fixtures/appliance.ovf").replace(
        "ovf:href=\"disk1.vmdk\"",
        &format!("ovf:href=\"{disk}\" ovf:size=\"{size}\""),
    );
    if qcow2 {
        let format = "ovf:fileRef=\"file1\" ovf:format=";
        let stream = format!("{format}\"{}\"", STREAM_OPTIMIZED);
        let qcow = format!("{format}\"http://www.gnome.org/~markmc/qcow-image-format.html\"");
        ovf = ovf.replace(&stream, &qcow);
    }
    std::fs::write(dir.join("appliance.ovf"), ovf).unwrap();
    let path = dir.join("appliance.ova");
    ova(dir, &path, &["appliance.ovf", disk]);
    path
}

/// Bytes that don't compress, so transfers take several chunks.
fn noise(buf: &mut [u8], mut x: u32) {
    for b in buf {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = x as u8;
    }
}

/// A minimal ISO 9660 image: one primary volume descriptor and a terminator, then noise.
pub fn write_iso(path: &Path, size: usize) {
    let mut data = vec![0u8; size.max(0x9000)];
    let pvd = &mut data[0x8000..0x8800];
    pvd[..6].copy_from_slice(b"\x01CD001");
    pvd[6] = 1;
    pvd[80..84].copy_from_slice(&((size / 2048) as u32).to_le_bytes());
    pvd[128..130].copy_from_slice(&2048u16.to_le_bytes());
    data[0x8800..0x8806].copy_from_slice(b"\xffCD001");
    noise(&mut data[0x9000..], 0x1234_5678);
    std::fs::write(path, data).unwrap();
}

/// A raw disk with a marker at the start and `data_len` bytes of noise at 1 MiB.
pub fn write_raw_disk(path: &Path, size: usize, data_len: usize) {
    let mut data = vec![0u8; size];
    data[..14].copy_from_slice(b"baud test disk");
    noise(&mut data[1 << 20..(1 << 20) + data_len], 0x9e37_79b9);
    std::fs::write(path, data).unwrap();
}
