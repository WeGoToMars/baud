//! `console_act`: a batch of clicks, keys, typing and waits on a console, run in order and
//! stopped at the first that fails, then a screenshot. The action names and parameters are
//! those of Anthropic's computer-use tool.
//!
//! The whole batch is checked before anything is sent. While it runs, the owner can take the
//! console back by pressing a key, clicking or scrolling in it; console access is checked
//! before each action and through waits and typing; and the console's toolbar shows "Agent".
//! However the batch ends, nothing stays held in the guest.

use std::time::{Duration, Instant};

use baud_console::{
    ConsoleSession, ConsoleStatus, InputEvent, KeyCode, TypeTextError, Typing, buttons,
    key_for_code, parse_chord, untypable,
};
use baud_core::tuning::{
    ACTION_CHECK_EVERY, ACTION_WAIT_MOST, ACTIONS_MOST, BEFORE_CLICK, BETWEEN_CLICKS, DRAG_EVERY,
    DRAG_MOVES, KEY_REPEAT_MOST, SCREEN_SETTLE, SCREEN_SETTLE_MOST_MS, SCROLL_NOTCHES_MOST,
    TYPE_INTERVAL, TYPE_TEXT_CHARS,
};
use rmcp::model::CallToolResult;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::OwnedMutexGuard;

use super::{Grant, ToolError, access, answer, open, shoot, sleep};
use crate::mcp::bridge::{self, Bridge};
use crate::mcp::policy::{Value, decide};
use crate::mcp::screen::{self, Screen};

const TOOK_OVER: &str = "The owner took over the console.";
const NO_MOUSE: &str =
    "This guest ignores the mouse until VMware Tools is installed; use key and type actions.";

/// `console_act`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    /// The `screen` of the screenshot these coordinates come from, such as "1920x1080". It only
    /// catches a resolution change: coordinates stay in that screenshot's image pixels.
    #[schemars(pattern(r"^[0-9]+x[0-9]+$"))]
    pub screen: String,
    /// What to do, in order: 1 to 50 actions.
    #[schemars(length(min = 1, max = ACTIONS_MOST))]
    pub actions: Vec<Action>,
    /// Return a screenshot afterwards: true unless given.
    pub screenshot: Option<bool>,
    /// Wait for the screen to be still this long before that screenshot: 500 unless given.
    #[schemars(range(max = SCREEN_SETTLE_MOST_MS))]
    pub settle_ms: Option<u64>,
}

/// One action. The fields it takes depend on `action`.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Action {
    /// What to do.
    pub action: Kind,
    /// [x, y] in pixels of the screenshot's image (its `image` size, not `screen`); baud scales
    /// them to the guest. Where to click, move to, scroll or end a drag. A click or scroll
    /// without it acts where the pointer is.
    pub coordinate: Option<[i64; 2]>,
    /// left_click_drag: where the drag starts, [x, y] in pixels of the screenshot's image, as
    /// `coordinate`.
    pub start_coordinate: Option<[i64; 2]>,
    /// type: the text, up to 4,000 characters. key: a key or chord, such as "Return", "Tab",
    /// "ctrl+alt+Delete" or "F2". Clicks and scroll: modifiers held meanwhile, such as "shift"
    /// or "ctrl+alt".
    pub text: Option<String>,
    /// scroll: which way.
    pub scroll_direction: Option<Direction>,
    /// scroll: wheel notches, 1 to 50.
    #[schemars(range(min = 1, max = SCROLL_NOTCHES_MOST))]
    pub scroll_amount: Option<u32>,
    /// key: how many times to press it, 1 to 100; 1 unless given.
    #[schemars(range(min = 1, max = KEY_REPEAT_MOST))]
    pub repeat: Option<u32>,
    /// wait: seconds, up to 30.
    #[schemars(range(min = 0, max = 30))]
    pub duration: Option<f64>,
}

/// The actions, as Anthropic's computer-use tool names them.
#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    LeftClick,
    RightClick,
    MiddleClick,
    DoubleClick,
    TripleClick,
    LeftClickDrag,
    MouseMove,
    Scroll,
    Type,
    Key,
    Wait,
    // Sends nothing: the answer's `cursor` is where the pointer was last moved. A doc comment
    // here would turn the schema's plain enum into a `oneOf`.
    CursorPosition,
}

/// Which way a scroll turns the wheel.
#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// Runs `p`'s actions on its machine's console, in order, as [`act`](self) describes, then
/// takes a screenshot unless asked not to. The answer: `sent` (actions sent in full; the guest
/// doesn't say what it made of them, the screenshot does), `failed` (`{index, error}`),
/// `not_run`, `cursor` (where the pointer was last moved, in screenshot pixels), `screen` and
/// `image`.
pub async fn console_act(b: &Bridge, p: ActParams) -> Result<CallToolResult, ToolError> {
    let guest = screen::parse(&p.screen).ok_or_else(|| {
        ToolError(format!(
            "screen is the `screen` of the screenshot the coordinates come from, such as \
             \"1920x1080\", not {:?}.",
            p.screen
        ))
    })?;
    let shown = Screen::of(guest);
    if !(1..=ACTIONS_MOST).contains(&p.actions.len()) {
        return Err(ToolError(format!(
            "actions takes 1 to {ACTIONS_MOST} actions; split the work into batches."
        )));
    }
    let steps = (p.actions.iter().enumerate())
        .map(|(i, a)| {
            plan(a, &shown).map_err(|why| {
                let kind = json!(a.action);
                let kind = kind.as_str().unwrap_or_default();
                ToolError(format!("actions[{i}] ({kind}): {why}; nothing was sent."))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let settle = (p.settle_ms).map_or(SCREEN_SETTLE, |ms| {
        Duration::from_millis(ms.min(SCREEN_SETTLE_MOST_MS))
    });
    let g = access(b, &p.vm).await?;
    let (session, batch) = open(b, &g).await?;
    // One batch at a time on a console. The toolbar shows "Agent" while this one runs: the
    // first action's access check draws the window again. Another batch may run for an hour:
    // other calls run meanwhile.
    b.leave_room();
    let lock = tokio::select! {
        lock = batch.lock_owned() => lock,
        () = b.cancelled() => return Err(bridge::cancelled()),
    };
    let driving = Driving {
        b,
        lock: Some(lock),
    };
    // Calls shows what the agent saw before this batch beside what it gets after.
    if let Some(call) = &b.call {
        call.before();
    }
    let to_type = (steps.iter())
        .map(|s| match s {
            Step::Type(text) => text.chars().count(),
            _ => 0,
        })
        .sum();
    let mut run = Run {
        b,
        g: &g,
        owner: session.owner_input(),
        hands: Hands {
            session: session.clone(),
            typing: None,
        },
        screen: shown,
        typed: 0,
        to_type,
    };
    let (mut sent, mut failed) = (0, None);
    for (i, step) in steps.iter().enumerate() {
        match run.step(step).await {
            Ok(()) => sent += 1,
            Err(Stop::Failed(error)) => {
                failed = Some(json!({"index": i, "error": error}));
                break;
            }
            Err(Stop::Error(e)) => return Err(e),
        }
    }
    drop(run);
    drop(driving);
    let shot = match p.screenshot.unwrap_or(true) {
        true => Some(shoot(b, &g, &session, settle, true).await?),
        false => None,
    };
    let screen = (shot.as_ref()).map_or_else(|| session.size().map_or(shown, Screen::of), |s| s.0);
    let acted = json!({
        "sent": sent,
        "not_run": steps.len() - sent - usize::from(failed.is_some()),
        "failed": failed,
        "cursor": session.pointer().0.map(|at| screen.to_image(at)),
        "screen": screen.label(),
        "image": shot.as_ref().map(|s| s.0.image),
    });
    Ok(answer(&acted, shot.map(|s| s.1)))
}

/// One action, checked, with its coordinates in the guest's pixels.
enum Step {
    /// `button` pressed `times`, `gap` apart, at `at` or else where the pointer is, with `mods`
    /// held.
    Click {
        button: u8,
        times: u32,
        gap: Duration,
        at: Option<(u16, u16)>,
        mods: Vec<KeyCode>,
    },
    Drag {
        from: (u16, u16),
        to: (u16, u16),
        mods: Vec<KeyCode>,
    },
    Move((u16, u16)),
    Type(String),
    Key {
        keys: Vec<KeyCode>,
        times: u32,
    },
    Wait(Duration),
    /// cursor_position, which the answer's `cursor` covers.
    Nothing,
}

/// `a` as a step, or why it can't be run.
fn plan(a: &Action, screen: &Screen) -> Result<Step, String> {
    let at = |c: Option<[i64; 2]>| c.map(|[x, y]| screen.to_guest((x, y))).transpose();
    let need = |c: Option<[i64; 2]>, what: &str| match c {
        Some([x, y]) => screen.to_guest((x, y)),
        None => Err(format!("it needs {what}, [x, y] in screenshot pixels")),
    };
    let mods = || modifiers(a.text.as_deref());
    let click = |button, times, gap| -> Result<Step, String> {
        Ok(Step::Click {
            button,
            times,
            gap,
            at: at(a.coordinate)?,
            mods: mods()?,
        })
    };
    Ok(match a.action {
        Kind::LeftClick => click(buttons::LEFT, 1, BETWEEN_CLICKS)?,
        Kind::RightClick => click(buttons::RIGHT, 1, BETWEEN_CLICKS)?,
        Kind::MiddleClick => click(buttons::MIDDLE, 1, BETWEEN_CLICKS)?,
        Kind::DoubleClick => click(buttons::LEFT, 2, BETWEEN_CLICKS)?,
        Kind::TripleClick => click(buttons::LEFT, 3, BETWEEN_CLICKS)?,
        Kind::LeftClickDrag => Step::Drag {
            from: need(a.start_coordinate, "start_coordinate")?,
            to: need(a.coordinate, "coordinate")?,
            mods: mods()?,
        },
        Kind::MouseMove => Step::Move(need(a.coordinate, "coordinate")?),
        Kind::Scroll => {
            let way = a.scroll_direction.ok_or("it needs scroll_direction")?;
            let times = a.scroll_amount.ok_or("it needs scroll_amount")?;
            if !(1..=SCROLL_NOTCHES_MOST).contains(&times) {
                return Err(format!(
                    "scroll_amount is 1 to {SCROLL_NOTCHES_MOST} notches"
                ));
            }
            // A wheel notch is a click of its own button, and notches come with no gap.
            let notch = match way {
                Direction::Up => buttons::WHEEL_UP,
                Direction::Down => buttons::WHEEL_DOWN,
                Direction::Left => buttons::WHEEL_LEFT,
                Direction::Right => buttons::WHEEL_RIGHT,
            };
            click(notch, times, Duration::ZERO)?
        }
        Kind::Type => {
            let text = a.text.clone().ok_or("it needs text")?;
            if text.chars().count() > TYPE_TEXT_CHARS {
                return Err(format!(
                    "it types up to {TYPE_TEXT_CHARS} characters; split the text"
                ));
            }
            let bad = untypable(&text);
            if !bad.is_empty() {
                return Err(TypeTextError::Untypable(bad).to_string());
            }
            Step::Type(text)
        }
        Kind::Key => {
            let text = a.text.as_deref();
            let text = text.ok_or("it needs text: a key or chord, such as \"Return\"")?;
            let times = a.repeat.unwrap_or(1);
            if !(1..=KEY_REPEAT_MOST).contains(&times) {
                return Err(format!("repeat is 1 to {KEY_REPEAT_MOST}"));
            }
            Step::Key {
                keys: parse_chord(text).map_err(|e| e.to_string())?,
                times,
            }
        }
        Kind::Wait => {
            let secs = a.duration.ok_or("it needs duration, in seconds")?;
            if !(0.0..=ACTION_WAIT_MOST).contains(&secs) {
                return Err(format!("duration is 0 to {ACTION_WAIT_MOST} seconds"));
            }
            Step::Wait(Duration::from_secs_f64(secs))
        }
        Kind::CursorPosition => Step::Nothing,
    })
}

/// The keys `text` holds during a click or scroll.
fn modifiers(text: Option<&str>) -> Result<Vec<KeyCode>, String> {
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    let keys = parse_chord(text).map_err(|e| e.to_string())?;
    // baud holds a lone Windows key back until the next key, and a click isn't one.
    if keys.iter().any(|k| Some(*k) == key_for_code("MetaLeft")) {
        return Err("super can't be held during a click or scroll".into());
    }
    Ok(keys)
}

/// Why a batch stopped early.
enum Stop {
    /// This action failed: the batch ends, and the agent still gets a screenshot.
    Failed(String),
    /// Console access ended, or the call was cancelled: no screenshot.
    Error(ToolError),
}

impl From<ToolError> for Stop {
    fn from(e: ToolError) -> Stop {
        Stop::Error(e)
    }
}

/// One batch's hold on its console, one at a time; dropping it lets the next batch in and
/// takes the toolbar's mark away.
struct Driving<'a> {
    b: &'a Bridge,
    lock: Option<OwnedMutexGuard<()>>,
}

impl Drop for Driving<'_> {
    fn drop(&mut self) {
        drop(self.lock.take());
        self.b.redraw();
    }
}

/// A batch's console. Dropping it, however the batch ends, stops the batch's typing and lets
/// go of every key and pointer button.
struct Hands {
    session: ConsoleSession,
    typing: Option<Typing>,
}

impl Drop for Hands {
    fn drop(&mut self) {
        if let Some(typing) = &self.typing {
            typing.stop();
        }
        self.session.input(InputEvent::ReleaseKeys);
        if let (Some((x, y)), _) = self.session.pointer() {
            self.session.input(InputEvent::Pointer { x, y, buttons: 0 });
        }
    }
}

/// A batch on its way.
struct Run<'a> {
    b: &'a Bridge,
    g: &'a Grant,
    /// The owner's input count when the batch started: when it moves, they took over.
    owner: u64,
    hands: Hands,
    /// The screenshot the coordinates come from.
    screen: Screen,
    /// Characters the batch's finished `type` actions typed, and all it has to type.
    typed: usize,
    to_type: usize,
}

impl Run<'_> {
    fn session(&self) -> &ConsoleSession {
        &self.hands.session
    }

    /// Still the agent's console, and still connected.
    fn ours(&self) -> Result<(), Stop> {
        if self.session().owner_input() != self.owner {
            return Err(Stop::Failed(TOOK_OVER.into()));
        }
        if let ConsoleStatus::Disconnected(why) = self.session().status() {
            return Err(Stop::Failed(format!(
                "The console lost its connection: {why}."
            )));
        }
        Ok(())
    }

    /// [`Run::ours`], and console access still holds.
    async fn check(&self) -> Result<(), Stop> {
        self.ours()?;
        Ok(self.g.check(self.b).await?)
    }

    async fn step(&mut self, step: &Step) -> Result<(), Stop> {
        self.check().await?;
        let s = self.session();
        // Pointer actions need a guest that takes the mouse, and those at a point of the
        // screenshot a guest screen still that size.
        let (pointer, at) = match step {
            Step::Click { at, .. } => (true, *at),
            Step::Drag { to, .. } | Step::Move(to) => (true, Some(*to)),
            _ => (false, None),
        };
        if pointer && s.absolute_pointer() == Some(false) {
            return Err(Stop::Failed(NO_MOUSE.into()));
        }
        if at.is_some() && s.size() != Some(self.screen.guest) {
            let now = s.size().map_or("unknown".into(), |g| Screen::of(g).label());
            return Err(Stop::Failed(format!(
                "The guest's screen is now {now} (it was {} in that screenshot); take a new \
                 screenshot.",
                self.screen.label()
            )));
        }
        match step {
            Step::Click {
                button,
                times,
                gap,
                at,
                mods,
            } => {
                let at = (at.or(s.pointer().0)).ok_or_else(|| {
                    Stop::Failed("There's no pointer position yet: pass a coordinate.".into())
                })?;
                self.hold(mods, true);
                self.point(at, 0);
                sleep(self.b, BEFORE_CLICK).await?;
                for n in 0..*times {
                    if n > 0 {
                        sleep(self.b, *gap).await?;
                    }
                    self.point(at, *button);
                    self.point(at, 0);
                }
                self.hold(mods, false);
            }
            Step::Drag { from, to, mods } => {
                self.hold(mods, true);
                self.point(*from, 0);
                sleep(self.b, BEFORE_CLICK).await?;
                self.point(*from, buttons::LEFT);
                let lerp = |a: u16, b: u16, i: i32| {
                    (i32::from(a) + (i32::from(b) - i32::from(a)) * i / DRAG_MOVES) as u16
                };
                for i in 1..=DRAG_MOVES {
                    sleep(self.b, DRAG_EVERY).await?;
                    let p = (lerp(from.0, to.0, i), lerp(from.1, to.1, i));
                    self.point(p, buttons::LEFT);
                }
                self.point(*to, 0);
                self.hold(mods, false);
            }
            Step::Move(to) => self.point(*to, 0),
            Step::Type(text) => self.type_text(text).await?,
            Step::Key { keys, times } => {
                for n in 0..*times {
                    if n > 0 {
                        sleep(self.b, TYPE_INTERVAL).await?;
                        self.ours()?;
                    }
                    self.session().send_keys(keys);
                }
            }
            Step::Wait(d) => {
                let end = Instant::now() + *d;
                while let Some(left) = end.checked_duration_since(Instant::now()) {
                    sleep(self.b, left.min(ACTION_CHECK_EVERY)).await?;
                    self.check().await?;
                }
            }
            Step::Nothing => {}
        }
        Ok(())
    }

    fn point(&self, (x, y): (u16, u16), buttons: u8) {
        self.session().input(InputEvent::Pointer { x, y, buttons });
    }

    /// Presses `keys` in order, or lets them go in reverse.
    fn hold(&self, keys: &[KeyCode], down: bool) {
        let mut keys: Vec<_> = keys.iter().map(|k| k.input(down)).collect();
        if !down {
            keys.reverse();
        }
        for k in keys {
            self.session().input(InputEvent::Key(k));
        }
    }

    /// Types `text` to the end, with progress, unless the owner types already. It stops when
    /// the owner takes over, access ends or the call is cancelled.
    async fn type_text(&mut self, text: &str) -> Result<(), Stop> {
        let vm = self.g.vm.clone();
        let (every, mut changes, mut policy) = self
            .b
            .on_ui(move |s, _| {
                (
                    s.ui.console_typing.speed(&vm).interval(),
                    s.mcp.typing_policy.subscribe(),
                    s.mcp.settings.policy.clone(),
                )
            })
            .await?;
        let call = self.g.leave.call.clone();
        let cancelled = self.b.cancellation();
        let allowed = move || {
            if cancelled() {
                return false;
            }
            match changes.has_changed() {
                Ok(true) => policy = changes.borrow_and_update().clone(),
                Ok(false) => {}
                Err(_) => return false,
            }
            decide(&call, &mut policy, Instant::now()).value() == Value::Allow
        };
        self.ours()?;
        let typing = self
            .session()
            .type_for_agent(text, every, self.owner, allowed)
            .map_err(|e| Stop::Failed(e.to_string()))?;
        self.hands.typing = Some(typing.clone());
        while !typing.finished() && !typing.stopped() {
            let (done, total) = (self.typed + typing.typed(), self.to_type);
            let say = format!("Typed {done} of {total} characters");
            self.b.progress(done as f64, total as f64, say).await;
            tokio::select! {
                biased;
                () = self.b.cancelled() => return Err(Stop::Error(bridge::cancelled())),
                () = typing.wait() => break,
                () = tokio::time::sleep(ACTION_CHECK_EVERY) => self.check().await?,
            }
        }
        self.check().await?;
        if typing.stopped() {
            return Err(Stop::Failed(
                "The typing was stopped before the end.".into(),
            ));
        }
        self.hands.typing = None;
        self.typed += typing.total();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use baud_console::InputPolicy;

    use super::*;
    use crate::fake_console::{Received, serve_recorded};

    /// However a batch ends, even mid-drag with Shift held, the guest is left holding nothing.
    #[test]
    fn dropped_hands_let_go_of_every_key_and_button() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (endpoint, guest) = serve_recorded(rt.handle(), 640, 480);
        let session = ConsoleSession::connect_on(rt.handle(), endpoint, InputPolicy::Full);
        let deadline = Instant::now() + crate::testing::WAIT;
        while !matches!(session.status(), ConsoleStatus::Connected { .. }) {
            assert!(Instant::now() < deadline, "the fake console connects");
            std::thread::sleep(Duration::from_millis(5));
        }
        let shift = key_for_code("ShiftLeft").unwrap();
        session.input(InputEvent::Key(shift.input(true)));
        session.input(InputEvent::Pointer {
            x: 7,
            y: 9,
            buttons: buttons::LEFT,
        });
        // The console keeps its session; the batch's goes.
        drop(Hands {
            session: session.clone(),
            typing: None,
        });
        let up = [
            Received::Key {
                keysym: 0xffe1,
                down: false,
            },
            Received::Pointer {
                x: 7,
                y: 9,
                buttons: 0,
            },
        ];
        while !guest.events().ends_with(&up) {
            assert!(Instant::now() < deadline, "{:?}", guest.events());
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
