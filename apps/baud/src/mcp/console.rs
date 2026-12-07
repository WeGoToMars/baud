//! The console tools: `console_screenshot`, `console_act` ([`act`]) and `console_close`.
//!
//! Agents use the app's own console for a machine: the one open anywhere, or else a pop-out
//! window opened for them, never the main pane. Console access is the owner's to give
//! ([`Bridge::permit`], key `console`): it is checked before a look, before each action and
//! before pixels go back, so a revoked or expired grant stops a batch and returns no screenshot.
//! A console an agent opens or connects again gets its ticket only for the machine the access
//! was given for, and one already open, such as the owner's, is used only while the VM is still
//! that machine: a grant doesn't reach another machine made since under the same id.

mod act;
#[cfg(test)]
pub(crate) mod tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use baud_console::{ConsoleSession, ConsoleStatus};
use baud_core::{ObjectRef, PowerState};
use baud_engine::Seen;
use rmcp::model::{CallToolResult, ContentBlock};
use rune::Tx;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use tokio::sync::{Mutex, oneshot};

use super::ToolError;
use super::bridge::{self, Bridge};
use super::permit::{Leave, Need};
use super::policy::Key;
use super::screen::{self, Screen};
use crate::State;
use crate::console::{self, Link, Place};
use crate::console_window;

pub use act::{ActParams, console_act};

/// How long opening a console waits for its connection and first picture.
const OPEN_WAIT: Duration = Duration::from_secs(20);

/// How often a wait on the console looks again.
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// A screenshot waits for the screen to be still this long, unless the call says otherwise…
const SETTLE: Duration = Duration::from_millis(500);
/// …and at most this much longer while it keeps changing.
const SETTLE_MORE: Duration = Duration::from_secs(2);

/// A console ready for an agent, and its batch lock.
type Ready = (ConsoleSession, Arc<Mutex<()>>);

/// What agents do with one console; it moves with the console between places.
#[derive(Default)]
pub struct Agent {
    /// An agent opened it, so `console_close` may close it.
    pub opened: bool,
    /// Held while an agent's batch runs on the console: one batch at a time, and the toolbar
    /// marks the console meanwhile.
    batch: Arc<Mutex<()>>,
}

impl Agent {
    /// An agent's batch runs on the console now.
    pub fn driving(&self) -> bool {
        self.batch.try_lock().is_err()
    }
}

/// `console_screenshot`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    /// Draw the guest's pointer where it was last moved: true unless given.
    pub include_pointer: Option<bool>,
}

/// `console_close`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CloseParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
}

/// The machine's screen as a PNG that fits 1280 × 800, after console access and opening its
/// console if none is open, once the screen has settled.
pub async fn console_screenshot(
    b: &Bridge,
    p: ScreenshotParams,
) -> Result<CallToolResult, ToolError> {
    let g = access(b, &p.vm).await?;
    let (session, _) = open(b, &g).await?;
    let pointer = p.include_pointer.unwrap_or(true);
    let (screen, png) = shoot(b, &g, &session, SETTLE, pointer).await?;
    let typing = session.typing();
    let looked = json!({
        "screen": screen.label(),
        "image": screen.image,
        "pointer": session.pointer().0.map(|at| screen.to_image(at)),
        "absolute_pointer": session.absolute_pointer(),
        "typing": typing.map(|t| json!({"typed": t.typed, "total": t.total})),
    });
    Ok(answer(&looked, Some(png)))
}

/// Closes the machine's console if an agent opened it, it's still in its pop-out, it doesn't
/// record and no batch runs on it; it needs no console access.
pub async fn console_close(b: &Bridge, p: CloseParams) -> Result<Json, ToolError> {
    let vm = bridge::machine_ref(&b.app(), &p.vm)?;
    b.on_ui(move |s, _| {
        let Some(place) = console::find(s, &vm) else {
            return Ok(json!({"closed": false}));
        };
        let c = console::at(s, place).expect("found");
        let stays = if place == Place::Main || !c.agent.opened {
            "the owner opened it, and console_close closes only the consoles agents opened"
        } else if c.recording.is_some() {
            "it records until the owner stops the recording"
        } else if c.agent.driving() {
            // Closed mid-batch, the batch couldn't let go of what it holds in the guest.
            "a console_act batch runs on it; try again once it ends"
        } else {
            console::close_at(s, place);
            return Ok(json!({"closed": true}));
        };
        Err(ToolError(format!(
            "{}'s console stays open: {stays}.",
            c.name
        )))
    })
    .await?
}

/// A result of compact JSON, and a PNG after it if there is one.
fn answer(json: &impl Serialize, png: Option<Vec<u8>>) -> CallToolResult {
    let mut content = vec![ContentBlock::text(super::json(json))];
    if let Some(png) = png {
        let data = base64::engine::general_purpose::STANDARD.encode(png);
        content.push(ContentBlock::image(data, "image/png"));
    }
    CallToolResult::success(content)
}

/// Console access to one machine, given for one call.
struct Grant {
    vm: ObjectRef,
    name: String,
    leave: Leave,
}

impl Grant {
    /// Console access still holds; else the call ends, sending nothing more and returning no
    /// pixels.
    async fn check(&self, b: &Bridge) -> Result<(), ToolError> {
        match b.holds(&self.leave).await? {
            true => Ok(()),
            false => Err(ToolError(format!(
                "Console access to {} ended in baud: nothing more is sent, and no screenshot is \
                 returned. Ask the owner to allow it under Agents in baud.",
                self.name
            ))),
        }
    }
}

/// Console access to the machine `vm` names, after asking the owner if their settings say so.
async fn access(b: &Bridge, vm: &str) -> Result<Grant, ToolError> {
    let (vm, name) = {
        let app = b.app();
        let row = bridge::machine(&app, vm)?;
        (row.vm.r#ref.clone(), row.vm.name.clone())
    };
    let leave = b.permit(Need::vm(Key::Console, vm.clone())).await?;
    Ok(Grant { vm, name, leave })
}

/// The console agents use for the machine once it shows a picture, and its batch lock: the
/// console open anywhere, or else a new pop-out window. Waits up to [`OPEN_WAIT`].
async fn open(b: &Bridge, g: &Grant) -> Result<Ready, ToolError> {
    let (vm, name, seen) = (g.vm.clone(), g.name.clone(), g.leave.seen);
    if b.on_ui(move |s, tx| show(s, tx, vm, name, seen)).await?? {
        same_machine(b, g).await?;
    }
    let deadline = Instant::now() + OPEN_WAIT;
    loop {
        let vm = g.vm.clone();
        match b.on_ui(move |s, _| look(s, &vm)).await? {
            Ok(Some(ready)) => return Ok(ready),
            Ok(None) if Instant::now() < deadline => sleep(b, LOOK_EVERY).await?,
            Ok(None) => {
                let secs = OPEN_WAIT.as_secs();
                let why = format!("showed no picture within {secs} s; try again.");
                return Err(ToolError(format!("{}'s console {why}", g.name)));
            }
            Err(why) => return Err(ToolError(format!("{}'s console {why}", g.name))),
        }
    }
}

/// On the UI thread: has `vm`'s console open, connecting one that failed or dropped again, as
/// its Reconnect does, for the machine `seen` names. A new one opens in a pop-out, and only for
/// a machine that's on. True when one was open or connecting already: this call didn't ask for
/// its ticket.
fn show(
    s: &mut State,
    tx: &mut Tx,
    vm: ObjectRef,
    name: String,
    seen: Seen,
) -> Result<bool, ToolError> {
    if let Some(place) = console::find(s, &vm) {
        let c = console::at(s, place).expect("found");
        let already = c.live() || matches!(c.link, Link::Requesting(_));
        if !already {
            console::reconnect(s, place, seen);
        }
        return Ok(already);
    }
    let power = s.app.row(&vm).map(|r| r.vm.power);
    if let Some(power) = power.filter(|p| *p != PowerState::On) {
        let power = power.label().to_lowercase();
        let why = format!("{name} is {power}: its console shows only while it's on.");
        return Err(ToolError(why));
    }
    console_window::open(s, tx, vm, name, seen).map_err(|full| {
        ToolError(format!(
            "Every console window is in use ({full}); ask the owner to close one, or use \
             console_close on one an agent opened."
        ))
    })?;
    Ok(false)
}

/// A console this call found open, which the owner may have opened on a machine made since
/// under the id, is used only while the VM is still the machine `g` was given for: checked the
/// way its ticket would be (`Engine::ask_about`).
async fn same_machine(b: &Bridge, g: &Grant) -> Result<(), ToolError> {
    let (tx, rx) = oneshot::channel();
    let (vm, seen) = (g.vm.clone(), g.leave.seen);
    b.on_ui(move |s, _| {
        if let Some(e) = &s.engine {
            let nothing = |_| async { Ok::<_, baud_core::Error>(()) };
            e.ask_about(vm, seen, nothing, move |r| _ = tx.send(r));
        }
    })
    .await?;
    let checked = tokio::select! {
        checked = rx => checked.map_err(|_| bridge::cancelled())?,
        () = b.cancelled() => return Err(bridge::cancelled()),
    };
    checked.map_err(|why| {
        let why = why.trim_end_matches('.');
        ToolError(format!("{}'s console wasn't used: {why}.", g.name))
    })
}

/// `vm`'s console and its batch lock once it shows a picture, `None` while it connects, or
/// why it can't.
fn look(s: &State, vm: &ObjectRef) -> Result<Option<Ready>, String> {
    let c = console::find(s, vm).and_then(|place| console::at(s, place));
    let c = c.ok_or("was closed in baud.")?;
    match &c.link {
        Link::Requesting(_) => Ok(None),
        Link::Failed(why) => Err(format!("couldn't open: {why}")),
        Link::Open(session) => match session.status() {
            ConsoleStatus::Disconnected(why) => Err(format!("lost its connection: {why}.")),
            _ => Ok((session.frames() > 0).then(|| (session.clone(), c.agent.batch.clone()))),
        },
    }
}

/// Sleeps `d`, unless the call is cancelled first.
async fn sleep(b: &Bridge, d: Duration) -> Result<(), ToolError> {
    tokio::select! {
        () = tokio::time::sleep(d) => Ok(()),
        () = b.cancelled() => Err(bridge::cancelled()),
    }
}

/// Waits for the screen to settle, then takes it, scaled and encoded as a PNG. Console access
/// is checked once more before the pixels go back.
async fn shoot(
    b: &Bridge,
    g: &Grant,
    session: &ConsoleSession,
    settle: Duration,
    include_pointer: bool,
) -> Result<(Screen, Vec<u8>), ToolError> {
    settled(b, session, settle).await?;
    let no_picture = || ToolError(format!("{}'s console has no picture; try again.", g.name));
    let capture = session.monitor().capture(include_pointer);
    let capture = capture.ok_or_else(no_picture)?;
    let screen = Screen::of((capture.width as u16, capture.height as u16));
    let png = tokio::task::spawn_blocking(move || screen::png(capture, screen.image));
    let png = png.await.map_err(|_| no_picture())?.map_err(ToolError)?;
    g.check(b).await?;
    Ok((screen, png))
}

/// Waits until no frame has come for `quiet`, or [`SETTLE_MORE`] past that at most.
async fn settled(b: &Bridge, session: &ConsoleSession, quiet: Duration) -> Result<(), ToolError> {
    let mut changes = session.monitor().changes();
    let deadline = tokio::time::Instant::now() + quiet + SETTLE_MORE;
    loop {
        let until = (tokio::time::Instant::now() + quiet).min(deadline);
        let changed = tokio::time::timeout_at(until, changes.changed());
        let changed = tokio::select! {
            changed = changed => changed,
            () = b.cancelled() => return Err(bridge::cancelled()),
        };
        // Still for long enough, out of time, or the connection ended.
        if !matches!(changed, Ok(Ok(()))) || tokio::time::Instant::now() >= deadline {
            return Ok(());
        }
    }
}
