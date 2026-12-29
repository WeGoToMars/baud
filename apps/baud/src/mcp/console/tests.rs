//! The console tools' contract as an agent sees it: the real app headless on the demo
//! provider, its agent server on a loopback port with rmcp's client, and agentbox's console
//! served by a fake guest that records what it receives. What the owner sees of an agent's
//! console (its pop-out, the Agent mark, taking over) is a workflow (`workflows/console.rs`),
//! on this same lab.

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use baud_console::{ConsoleSession, buttons};
use baud_core::mock::MockProvider;
use baud_core::{ConnectionId, ObjectKind, ObjectRef};
use baud_engine::Engine;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::console::{self, Link, Place};
use crate::console_window;
use crate::fake_console::{Received, Recorder};
use crate::mcp::asks::{Answer, AskState, Reach, TOO_MANY};
use crate::mcp::calls::Status;
use crate::mcp::policy::{Key, Machine, Mode};
use crate::mcp::tests::{
    Client, Progress, Served, answer, call_params, client, error, serve_engine,
};

/// The app serving the demo to an agent, with agentbox's console on a fake guest.
pub(crate) struct Lab {
    s: Served,
    client: Arc<Client>,
    pub(in crate::mcp) progress: Progress,
    /// agentbox, which is on.
    pub(crate) vm: ObjectRef,
    pub(crate) guest: Arc<Recorder>,
    pub(crate) mock: Arc<MockProvider>,
    /// Where fake guests run.
    pub(crate) fake: tokio::runtime::Runtime,
}

/// The lab with agents' mode `mode`, and agentbox's screen `w` × `h`. Consoles keep their
/// guest's size: nothing fits it to a window.
pub(crate) fn lab(mode: Mode, (w, h): (u16, u16)) -> Lab {
    let conn = ConnectionId::new();
    let engine = Engine::new();
    let mock = MockProvider::demo(conn);
    engine.add_provider(mock.clone());
    let fake = tokio::runtime::Runtime::new().unwrap();
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    let (endpoint, guest) = crate::fake_console::serve_recorded(fake.handle(), w, h);
    mock.set_console_endpoint(&vm, endpoint);
    let mut s = serve_engine(engine, 1, 0, None);
    s.rt.state.mcp.settings.policy.mode = mode;
    s.rt.state.ui.console_fit = false;
    let progress = Progress::default();
    let client = Arc::new(s.tokio.block_on(client(s.port, progress.clone())));
    Lab {
        s,
        client,
        progress,
        vm,
        guest,
        mock,
        fake,
    }
}

impl Lab {
    /// The app.
    pub(crate) fn rt(&mut self) -> &mut crate::testing::Rt {
        &mut self.s.rt
    }

    /// A new guest for agentbox's next console: the fake takes one connection.
    fn new_guest(&mut self, (w, h): (u16, u16)) {
        let (endpoint, guest) = crate::fake_console::serve_recorded(self.fake.handle(), w, h);
        self.mock.set_console_endpoint(&self.vm, endpoint);
        self.guest = guest;
    }

    /// Starts a call, as the agent.
    pub(crate) fn start(&self, tool: &'static str, args: Value) -> JoinHandle<CallToolResult> {
        let client = self.client.clone();
        let call = async move { client.call_tool(call_params(tool, args)).await };
        self.s
            .tokio
            .spawn(async move { call.await.expect("answered") })
    }

    /// Draws frames until `call` ends, so its hops to the UI thread run, with `each` after
    /// every frame; then its result.
    pub(crate) fn finish(
        &mut self,
        call: JoinHandle<CallToolResult>,
        mut each: impl FnMut(&mut Lab),
    ) -> CallToolResult {
        let deadline = Instant::now() + crate::testing::WAIT;
        while !call.is_finished() {
            assert!(Instant::now() < deadline, "timed out waiting for the call");
            std::thread::sleep(Duration::from_millis(1));
            self.s.rt.frame(1.0 / 60.0);
            each(self);
        }
        self.s.tokio.block_on(call).unwrap()
    }

    pub(crate) fn call(&mut self, tool: &'static str, args: Value) -> CallToolResult {
        let call = self.start(tool, args);
        self.finish(call, |_| {})
    }

    /// `console_act` on agentbox with no wait to settle.
    fn act(&mut self, screen: &str, actions: Value) -> CallToolResult {
        let args = json!({"vm": "agentbox", "screen": screen, "actions": actions, "settle_ms": 0});
        self.call("console_act", args)
    }

    /// agentbox's console session, wherever it is.
    fn session(&self) -> Option<ConsoleSession> {
        let s = &self.s.rt.state;
        console::at(s, console::find(s, &self.vm)?)?
            .session()
            .cloned()
    }

    /// An agent's batch runs on agentbox's console.
    fn driving(&self) -> bool {
        let s = &self.s.rt.state;
        let place = console::find(s, &self.vm);
        place
            .and_then(|p| console::at(s, p))
            .is_some_and(|c| c.agent.driving())
    }
}

/// A result's JSON, which may have a PNG after it, and the PNG's size.
#[track_caller]
pub(crate) fn acted(result: &CallToolResult) -> (Value, Option<(u32, u32)>) {
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let text = &result.content[0].as_text().expect("JSON first").text;
    let json = serde_json::from_str(text).unwrap();
    let png = result.content.get(1).map(|image| {
        let image = image.as_image().expect("a PNG second");
        assert_eq!(image.mime_type, "image/png");
        let bytes = base64::engine::general_purpose::STANDARD.decode(&image.data);
        let (width, height, _) = rune::image::png_rgba_bytes(&bytes.unwrap()).expect("a PNG");
        (width, height)
    });
    (json, png)
}

/// A refusal: one sentence, and no pixels.
#[track_caller]
fn refused(result: &CallToolResult) -> String {
    assert_eq!(result.content.len(), 1, "no image: {result:?}");
    error(result)
}

/// The guest's pointer presses: where, and which buttons.
pub(crate) fn presses(guest: &Recorder) -> Vec<(u16, u16, u8)> {
    let pressed = guest.events().into_iter().filter_map(|e| match e {
        Received::Pointer { x, y, buttons } if buttons != 0 => Some((x, y, buttons)),
        _ => None,
    });
    pressed.collect()
}

pub(crate) fn keys(guest: &Recorder) -> Vec<(u32, bool)> {
    let keys = guest.events().into_iter().filter_map(|e| match e {
        Received::Key { keysym, down } => Some((keysym, down)),
        _ => None,
    });
    keys.collect()
}

/// Waits for the guest to hold nothing: its last pointer event has no button down, and each
/// key that went down came up.
#[track_caller]
pub(crate) fn let_go(guest: &Recorder) {
    let held = || {
        let events = guest.events();
        let pointer = events.iter().rev().find_map(|e| match e {
            Received::Pointer { buttons, .. } => Some(*buttons),
            _ => None,
        });
        let keys = keys(guest);
        let down = |k: u32, d: bool| keys.iter().filter(|&&(s, x)| s == k && x == d).count();
        pointer.unwrap_or(0) != 0 || keys.iter().any(|&(k, _)| down(k, true) != down(k, false))
    };
    let deadline = Instant::now() + crate::testing::WAIT;
    while held() {
        assert!(Instant::now() < deadline, "the guest still holds input");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn turbo_typing_from_agent_permissions_reaches_the_guest_in_order() {
    let mut lab = lab(Mode::Full, (1024, 768));
    let vm = lab.vm.clone();
    let place = format!("place/{}/{}", vm.conn.0, vm.id);
    lab.rt().click("agents-row");
    lab.rt()
        .with_window(crate::agents::KEY, |window| {
            window.frame(0.0);
            window.click("agents-tab/segment1");
            window.click("permissions-find");
            window.ime(rune::Ime::Commit("agentbox".into()));
            window.frame(0.0);
            window.click(&place);
            window.click("agent-typing-speed/segment2");
        })
        .expect("the Agents window");
    assert_eq!(
        lab.rt().state.ui.console_typing.speed(&vm),
        crate::config::console_typing::Speed::Turbo,
    );

    let repetitions = 12;
    let args = json!({
        "vm": "agentbox", "screen": "1024x768", "screenshot": false,
        "actions": [
            {"action": "type", "text": "aB!\r\n".repeat(repetitions)},
            {"action": "key", "text": "F2"},
        ],
    });
    let (result, _) = acted(&lab.call("console_act", args));
    assert_eq!(result["sent"], 2);
    let mut expected = [
        (0x61, true),
        (0x61, false),
        (0xffe1, true),
        (0x42, true),
        (0x42, false),
        (0xffe1, false),
        (0xffe1, true),
        (0x21, true),
        (0x21, false),
        (0xffe1, false),
        (0xff0d, true),
        (0xff0d, false),
    ]
    .repeat(repetitions);
    expected.extend([(0xffbf, true), (0xffbf, false)]);
    let deadline = Instant::now() + crate::testing::WAIT;
    while keys(&lab.guest).len() < expected.len() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the guest to receive the keys"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(keys(&lab.guest), expected);
}

/// Turbo can type many characters between progress updates. Revoking access
/// must stop it after the current character.
#[test]
fn revoking_access_during_turbo_stops_at_the_current_character() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let vm = lab.vm.clone();
    let s = &mut lab.rt().state;
    let machine = Machine::of(&s.app, &vm);
    let scope = machine.scope().unwrap();
    let work = s
        .mcp
        .settings
        .policy
        .grant_console(&machine, Instant::now() + Duration::from_secs(60))
        .unwrap();
    crate::mcp::save(s, work);
    crate::console::set_typing_speed(s, &vm, crate::config::console_typing::Speed::Turbo);
    let args = json!({
        "vm": "agentbox", "screen": "1024x768",
        "actions": [{"action": "type", "text": "a".repeat(2000)}]
    });
    let call = lab.start("console_act", args);
    let mut at_stop = None;
    let result = lab.finish(call, |lab| {
        if at_stop.is_some() {
            return;
        }
        let Some(session) = lab.session() else { return };
        let Some(before) = session.typing().filter(|p| p.typed > 0) else {
            return;
        };
        let s = &mut lab.rt().state;
        let work = s
            .mcp
            .settings
            .policy
            .set_rule(Key::Console, scope.clone(), None);
        crate::mcp::save(s, work);
        at_stop = Some(session.typing().map_or(before.typed, |p| p.typed));
    });
    assert!(refused(&result).contains("Console access to agentbox ended"));
    let_go(&lab.guest);
    let pressed = keys(&lab.guest).iter().filter(|(_, down)| *down).count();
    assert!(
        pressed > 0 && pressed <= at_stop.unwrap() + 1,
        "{pressed} key presses, stopped at {at_stop:?}"
    );
}

/// A screenshot is the guest's screen scaled to fit 1280 × 800, with the guest's resolution
/// to pass back. A console that failed or dropped connects again where it is.
#[test]
fn a_screenshot_fits_1280_by_800_and_a_failed_console_connects_again() {
    let mut lab = lab(Mode::Full, (1920, 1080));
    let (looked, png) = acted(&lab.call("console_screenshot", json!({"vm": "agentbox"})));
    assert_eq!(looked["screen"], "1920x1080");
    assert_eq!(looked["image"], json!([1280, 720]));
    assert_eq!(png, Some((1280, 720)));

    lab.new_guest((1024, 768));
    let failed = |s: &mut crate::State, _: &mut rune::Tx| {
        console_window::console_mut(s, 0).unwrap().link = Link::Failed("gone".into());
    };
    lab.s.rt.update(failed);
    let (looked, png) = acted(&lab.call("console_screenshot", json!({"vm": "agentbox"})));
    assert_eq!(looked["screen"], "1024x768");
    assert_eq!(looked["image"], json!([1024, 768]));
    assert_eq!(png, Some((1024, 768)));
    assert_eq!(lab.s.rt.shared_window_keys(), ["console-popout-0"]);
}

/// Clicks land on the guest pixel the screenshot showed there; a click or scroll without a
/// coordinate acts where the pointer is.
#[test]
fn clicks_land_where_the_screenshot_shows_them() {
    let mut lab = lab(Mode::Full, (1366, 768));
    let actions = json!([
        {"action": "left_click", "coordinate": [640, 360]},
        {"action": "double_click"},
        {"action": "right_click", "coordinate": [0, 719], "text": "ctrl+shift"},
        {"action": "scroll", "scroll_direction": "down", "scroll_amount": 2},
        {"action": "cursor_position"},
    ]);
    let args = json!({"vm": "agentbox", "screen": "1366x768", "actions": actions});
    let (done, png) = acted(&lab.call("console_act", args));
    assert_eq!(
        (done["sent"].as_u64(), &done["failed"]),
        (Some(5), &Value::Null)
    );
    // Where the pointer was last sent, in screenshot pixels.
    assert_eq!(done["cursor"], json!([0, 719]));
    assert_eq!(
        (done["screen"].as_str(), png),
        (Some("1366x768"), Some((1280, 720)))
    );
    let (left, right) = (buttons::LEFT, buttons::RIGHT);
    let down = buttons::WHEEL_DOWN;
    let pressed = [
        (683, 384, left),
        (683, 384, left),
        (683, 384, left),
        (0, 767, right),
    ];
    let scrolled = [(0, 767, down), (0, 767, down)];
    assert_eq!(presses(&lab.guest), [&pressed[..], &scrolled].concat());
    // Ctrl and Shift are held around the right click, and let go in reverse.
    let (ctrl, shift) = (0xffe3, 0xffe1);
    assert_eq!(
        keys(&lab.guest),
        [(ctrl, true), (shift, true), (shift, false), (ctrl, false)]
    );
    let_go(&lab.guest);
    let outside = json!([{"action": "left_click", "coordinate": [1280, 10]}]);
    let result = lab.act("1366x768", outside);
    assert!(refused(&result).contains("x goes from 0 to 1279 and y from 0 to 719"));
    assert_eq!(presses(&lab.guest), [&pressed[..], &scrolled].concat());
}

/// A chord's keys go down in order and up in reverse; text is typed a key at a time with
/// Shift where it needs it, with progress. A batch with text no US key types sends nothing.
#[test]
fn chords_and_text_reach_the_guest_and_untypable_text_sends_nothing() {
    let mut lab = lab(Mode::Full, (1024, 768));
    let actions = json!([
        {"action": "key", "text": "Return"},
        {"action": "type", "text": "héllo"},
    ]);
    let why = refused(&lab.act("1024x768", actions));
    let said = "actions[1] (type): no US keyboard key types 'é'; nothing was sent.";
    assert_eq!(why, said);
    // Over 4,000 characters, super held for a click, or a misspelled field: nothing is sent.
    let long = json!([{"action": "type", "text": "a".repeat(4001)}]);
    let why = refused(&lab.act("1024x768", long));
    assert!(
        why.starts_with("actions[0] (type): it types up to 4000"),
        "{why}"
    );
    let held = json!([{"action": "left_click", "coordinate": [1, 1], "text": "super"}]);
    let why = refused(&lab.act("1024x768", held));
    assert!(why.contains("super can't be held during a click"), "{why}");
    let typo = json!([{"action": "left_click", "coordinates": [1, 1]}]);
    let typo = json!({"vm": "agentbox", "screen": "1024x768", "actions": typo});
    let typo = call_params("console_act", typo);
    let typo = lab.s.tokio.block_on(lab.client.call_tool(typo)).unwrap();
    assert!(refused(&typo).contains("unknown field `coordinates`"));
    assert_eq!(
        lab.guest.connections(),
        0,
        "not even the console was opened"
    );

    let actions = json!([
        {"action": "key", "text": "ctrl+alt+Delete"},
        {"action": "type", "text": "Hi!\nthere"},
    ]);
    let (done, _) = acted(&lab.act("1024x768", actions));
    assert_eq!(done["sent"], 2);
    let (ctrl, alt, del, shift) = (0xffe3, 0xffe9, 0xffff, 0xffe1);
    let mut sent = vec![(ctrl, true), (alt, true), (del, true)];
    sent.extend([(del, false), (alt, false), (ctrl, false)]);
    sent.extend([(shift, true), (0x48, true), (0x48, false), (shift, false)]);
    sent.extend([(0x69, true), (0x69, false)]);
    sent.extend([(shift, true), (0x21, true), (0x21, false), (shift, false)]);
    sent.extend([(0xff0d, true), (0xff0d, false)]);
    for c in "there".bytes() {
        sent.extend([(u32::from(c), true), (u32::from(c), false)]);
    }
    let_go(&lab.guest);
    assert_eq!(keys(&lab.guest), sent);
    let progress: Vec<f64> = lab
        .progress
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|p| p.progress)
        .collect();
    assert!(progress.len() >= 2, "{progress:?}");
    assert!(progress.windows(2).all(|w| w[0] < w[1]), "{progress:?}");

    // An agent can't interrupt the owner's typing.
    let owners = lab
        .session()
        .unwrap()
        .type_text_every("the owner's long line of text", Duration::from_secs(1))
        .unwrap();
    let actions = json!([{"action": "type", "text": "agent"}]);
    let (done, _) = acted(&lab.act("1024x768", actions));
    let busy = "The owner is typing in this console. Try again when they finish.";
    assert_eq!(done["failed"], json!({"index": 0, "error": busy}));
    owners.stop();
}

/// Coordinates from a screenshot of another resolution are refused, even when the guest
/// changes resolution in the middle of a batch.
#[test]
fn a_stale_screen_is_refused_even_after_a_resize_mid_batch() {
    let mut lab = lab(Mode::Full, (1920, 1080));
    let click = json!({"action": "left_click", "coordinate": [10, 10]});
    let (done, _) = acted(&lab.act("1280x800", json!([click])));
    let stale = "The guest's screen is now 1920x1080 (it was 1280x800 in that screenshot); take \
                 a new screenshot.";
    assert_eq!(done["failed"], json!({"index": 0, "error": stale}));
    assert_eq!(
        (done["sent"].as_u64(), done["not_run"].as_u64()),
        (Some(0), Some(0))
    );
    assert!(presses(&lab.guest).is_empty());

    // The guest takes a new resolution during the wait: the click after it is refused.
    let actions = json!([click, {"action": "wait", "duration": 3}, click]);
    let args = json!({"vm": "agentbox", "screen": "1920x1080", "actions": actions, "settle_ms": 0});
    let call = lab.start("console_act", args);
    let mut asked = false;
    let result = lab.finish(call, |lab| {
        if !asked && !presses(&lab.guest).is_empty() {
            let session = lab.session().unwrap();
            session.fit_guest(true);
            session.set_view_size(800.0, 600.0);
            asked = true;
        }
    });
    let (done, _) = acted(&result);
    let stale = "The guest's screen is now 800x600 (it was 1920x1080 in that screenshot); take a \
                 new screenshot.";
    assert_eq!(
        done["failed"],
        json!({"index": 2, "error": stale}),
        "{done}"
    );
    assert_eq!(
        (done["sent"].as_u64(), done["screen"].as_str()),
        (Some(2), Some("800x600"))
    );
    assert_eq!(presses(&lab.guest).len(), 1);
}

/// A grant that's revoked, or that runs out, stops a batch at once, and the agent gets no
/// screenshot, also when the answer that gave it let the call touch someone else's machine.
#[test]
fn revoked_or_expired_access_stops_the_batch_with_no_pixels() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let ended = "Console access to agentbox ended in baud: nothing more is sent, and no \
                 screenshot is returned. Ask the owner to allow it under Agents in baud.";
    let asks = lab.s.rt.state.mcp.asks.clone();
    // "30 minutes", answered while the call waits, then revoked as the console opens: the
    // click isn't sent. An answer that grants access holds only while the grant does.
    let click = json!([{"action": "left_click", "coordinate": [9, 9]}]);
    let args = json!({"vm": "agentbox", "screen": "1024x768", "actions": click});
    let call = lab.start("console_act", args.clone());
    let result = lab.finish(call, |lab| {
        let pending = asks
            .list()
            .into_iter()
            .find(|(_, s)| *s == AskState::Pending);
        if let Some((ask, _)) = pending {
            let policy = &mut lab.s.rt.state.mcp.settings.policy;
            let thirty = Answer::ThirtyMinutes;
            asks.answer(&ask.id, thirty, policy, Instant::now())
                .unwrap();
        }
        if !lab.s.rt.shared_window_keys().is_empty() {
            lab.s.rt.state.mcp.settings.policy.rules.clear();
        }
    });
    assert_eq!(refused(&result), ended);
    assert!(presses(&lab.guest).is_empty());

    // Answered after the call returned, the repeat runs on the grant. Once that's revoked,
    // the same call asks again: the answer isn't left to be used once more.
    let waiting = answer(&lab.call("console_act", args.clone()));
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    let id = waiting["ask"].as_str().unwrap();
    asks.answer(id, Answer::ThirtyMinutes, policy, Instant::now())
        .unwrap();
    acted(&lab.call("console_act", args.clone()));
    lab.s.rt.state.mcp.settings.policy.rules.clear();
    let again = answer(&lab.call("console_act", args));
    assert_eq!(again["state"], "waiting_for_owner");
    assert_eq!(presses(&lab.guest).len(), 1);

    // Revoked before the agent calls again, the answer is worth nothing either.
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    let id = again["ask"].as_str().unwrap();
    asks.answer(id, Answer::ThirtyMinutes, policy, Instant::now())
        .unwrap();
    policy.end_grant(&lab.vm);
    let click = json!([{"action": "left_click", "coordinate": [9, 9]}]);
    let args = json!({"vm": "agentbox", "screen": "1024x768", "actions": click});
    let again = answer(&lab.call("console_act", args));
    assert_eq!(again["state"], "waiting_for_owner");
    assert_eq!(presses(&lab.guest).len(), 1);

    // A grant ended during a wait, as its ✕ in the inspector ends it.
    let machine = Machine::of(&lab.s.rt.state.app, &lab.vm);
    let this_vm = machine
        .scope()
        .expect("Cloud Director names its machines for good");
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    policy.grant_console(&machine, Instant::now() + Duration::from_secs(1800));
    let actions =
        json!([{"action": "wait", "duration": 5}, {"action": "left_click", "coordinate": [9, 9]}]);
    let args = json!({"vm": "agentbox", "screen": "1024x768", "actions": actions});
    let call = lab.start("console_act", args);
    let mut since = None;
    let result = lab.finish(call, |lab| {
        let driving = lab
            .driving()
            .then(|| *since.get_or_insert_with(Instant::now));
        // The owner ends it half a second into the wait.
        if driving.is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
            let policy = &mut lab.s.rt.state.mcp.settings.policy;
            _ = policy.set_rule(Key::Console, this_vm.clone(), None);
        }
    });
    assert_eq!(refused(&result), ended);
    assert_eq!(
        presses(&lab.guest).len(),
        1,
        "only the earlier batch's click"
    );
    let took = since.unwrap().elapsed();
    assert!(
        took < Duration::from_secs(3),
        "it stopped mid-wait: {took:?}"
    );

    // Thirty minutes, here a second, run out while it types: the typing stops.
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    policy.grant_console(&machine, Instant::now() + Duration::from_secs(1));
    let text = "abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz";
    let why = refused(&lab.act("1024x768", json!([{"action": "type", "text": text}])));
    assert_eq!(why, ended);
    let_go(&lab.guest);
    let typed = keys(&lab.guest).len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(keys(&lab.guest).len(), typed, "no more keys come");
    assert!(typed > 0 && typed < 2 * text.len(), "{typed}");

    // Access that runs out while a screenshot settles (the fake guest never stops moving, so
    // that takes 2.5 s): no pixels go back.
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    policy.grant_console(&machine, Instant::now() + Duration::from_secs(1));
    let why = refused(&lab.call("console_screenshot", json!({"vm": "agentbox"})));
    assert_eq!(why, ended);

    // On someone else's machine `others` asks too. "30 minutes" gives the console for that
    // long and `others` for this call: revoking the console grant still stops the batch.
    let all = baud_engine::Command::ShowAllVms(true);
    lab.s.rt.state.dispatch(all);
    lab.s
        .rt
        .pump_until("everyone's machines", |s| s.app.vms().len() == 6);
    let theirs = ObjectRef::new(lab.vm.conn, ObjectKind::Vm, "vm-scoreboard");
    let (endpoint, guest) = crate::fake_console::serve_recorded(lab.fake.handle(), 1024, 768);
    lab.mock.set_console_endpoint(&theirs, endpoint);
    let click = json!([{"action": "left_click", "coordinate": [9, 9]}]);
    let args = json!({"vm": "ctf-scoreboard", "screen": "1024x768", "actions": click});
    let call = lab.start("console_act", args);
    let result = lab.finish(call, |lab| {
        let on_theirs = |a: &crate::mcp::asks::Ask| a.machine.as_ref().unwrap().r#ref == theirs;
        let pending = asks
            .list()
            .into_iter()
            .find(|(a, s)| *s == AskState::Pending && on_theirs(a));
        if let Some((ask, _)) = pending {
            assert_eq!(ask.keys, [Key::Console, Key::Others]);
            let policy = &mut lab.s.rt.state.mcp.settings.policy;
            asks.answer(&ask.id, Answer::ThirtyMinutes, policy, Instant::now())
                .unwrap();
        }
        if console::find(&lab.s.rt.state, &theirs).is_some() {
            lab.s.rt.state.mcp.settings.policy.rules.clear();
        }
    });
    let why = refused(&result);
    assert!(
        why.starts_with("Console access to ctf-scoreboard ended"),
        "{why}"
    );
    assert!(presses(&guest).is_empty());
}

/// Batches on one console run one at a time, in the order they came.
#[test]
fn one_batch_at_a_time_on_a_console() {
    let mut lab = lab(Mode::Full, (1920, 1080));
    let first = json!([
        {"action": "left_click", "coordinate": [1, 1]},
        {"action": "wait", "duration": 1},
        {"action": "left_click", "coordinate": [1, 1]},
    ]);
    let args = |actions| json!({"vm": "agentbox", "screen": "1920x1080", "actions": actions, "settle_ms": 0, "screenshot": false});
    acted(&lab.call("console_screenshot", json!({"vm": "agentbox"})));
    let first = lab.start("console_act", args(first));
    let deadline = Instant::now() + crate::testing::WAIT;
    while presses(&lab.guest).is_empty() {
        assert!(Instant::now() < deadline, "the first batch runs");
        lab.s.rt.frame(1.0 / 60.0);
    }
    let second = lab.start(
        "console_act",
        args(json!([{"action": "left_click", "coordinate": [2, 2]}])),
    );
    let second = lab.finish(second, |_| {});
    acted(&second);
    acted(&lab.finish(first, |_| {}));
    let left = buttons::LEFT;
    assert_eq!(
        presses(&lab.guest),
        [(2, 2, left), (2, 2, left), (3, 3, left)]
    );
}

/// Under "Ask every time" a console asks the owner; the agent is told to call again, and an
/// Allow once covers that one call. Someone else's machine asks even under Full access.
#[test]
fn a_console_asks_the_owner_and_allow_once_covers_one_call() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let look = json!({"vm": "agentbox"});
    let waiting = answer(&lab.call("console_screenshot", look.clone()));
    assert_eq!(waiting["state"], "waiting_for_owner");
    assert_eq!(
        waiting["hint"],
        "The owner hasn't answered in baud yet. Call again once with the same arguments to wait \
         for their answer; if it still waits, tell the user it waits for them in baud."
    );
    assert_eq!(
        lab.guest.connections(),
        0,
        "nothing is opened before the answer"
    );
    let asks = lab.s.rt.state.mcp.asks.clone();
    let id = waiting["ask"].as_str().unwrap();
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    asks.answer(id, Answer::Approve, policy, Instant::now())
        .unwrap();
    let (looked, _) = acted(&lab.call("console_screenshot", look.clone()));
    assert_eq!(looked["screen"], "1024x768");

    let again = answer(&lab.call("console_screenshot", look.clone()));
    assert_eq!(again["state"], "waiting_for_owner", "once is once");
    let id = again["ask"].as_str().unwrap();
    let no = Answer::Deny(Some("use the staging VM".into()));
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    asks.answer(id, no, policy, Instant::now()).unwrap();
    let denied = refused(&lab.call("console_screenshot", look));
    assert_eq!(
        denied,
        "The owner denied this and said “use the staging VM”"
    );

    lab.s.rt.state.mcp.settings.policy.mode = Mode::Full;
    lab.s.rt.click("scope/segment1");
    lab.s
        .rt
        .pump_until("everyone's machines", |s| s.app.vms().len() == 6);
    let theirs = answer(&lab.call("console_screenshot", json!({"vm": "ctf-scoreboard"})));
    assert_eq!(theirs["state"], "waiting_for_owner");
    lab.s.rt.state.mcp.settings.policy.mode = Mode::ReadOnly;
    let blocked = refused(&lab.call("console_screenshot", json!({"vm": "agentbox"})));
    let said = "Blocked by the owner's setting for \"See and use the console\" on agentbox (the \
                mode everywhere is Read only). Ask them to allow it under Agents in baud.";
    assert_eq!(blocked, said);
}

/// console_close closes a console an agent opened, and never the owner's own, one in the main
/// window, or one that records.
#[test]
fn console_close_closes_only_what_an_agent_opened() {
    let mut lab = lab(Mode::Full, (1024, 768));
    let close = json!({"vm": "agentbox"});
    assert_eq!(
        answer(&lab.call("console_close", close.clone())),
        json!({"closed": false})
    );
    acted(&lab.act("1024x768", json!([{"action": "cursor_position"}])));
    assert_eq!(lab.s.rt.shared_window_keys(), ["console-popout-0"]);

    // Not while a batch runs on it, which couldn't then let go of what it holds.
    let wait = json!([{"action": "wait", "duration": 1}]);
    let args =
        json!({"vm": "agentbox", "screen": "1024x768", "actions": wait, "screenshot": false});
    let batch = lab.start("console_act", args);
    let mut why = None;
    let done = lab.finish(batch, |lab| {
        if why.is_none() && lab.driving() {
            why = Some(refused(
                &lab.call("console_close", json!({"vm": "agentbox"})),
            ));
        }
    });
    acted(&done);
    let why = why.expect("tried while the batch ran");
    assert!(why.contains("a console_act batch runs on it"), "{why}");

    #[cfg(unix)]
    {
        // The owner records the agent's console: it stays open while it records.
        let dir = tempfile::tempdir().unwrap();
        let s = &mut lab.s.rt.state;
        s.ui.capture.settings.folder = Some(dir.path().to_owned());
        s.ui.record.ffmpeg = console::record::Probe::Found(crate::ffmpeg::Ffmpeg {
            path: crate::ffmpeg::tests::fake(dir.path()),
            encoders: vec!["libx264"],
        });
        let rec = |w: &mut rune::Runtime<crate::State>| {
            w.frame(1.0 / 60.0);
            w.click("console-rec");
        };
        lab.s.rt.with_window("console-popout-0", rec).unwrap();
        let why = refused(&lab.call("console_close", close.clone()));
        assert!(why.contains("it records"), "{why}");
        lab.s.rt.with_window("console-popout-0", rec).unwrap();
    }
    assert_eq!(
        answer(&lab.call("console_close", close.clone())),
        json!({"closed": true})
    );
    assert!(lab.s.rt.shared_window_keys().is_empty());

    // A console the owner opened and popped out stays.
    lab.new_guest((1024, 768));
    let vm = lab.vm.clone();
    lab.s.rt.update(move |s, tx| {
        console::open(s, vm, "agentbox".into());
        console_window::pop_out(s, tx, Place::Main);
    });
    let why = refused(&lab.call("console_close", close.clone()));
    let owners = "agentbox's console stays open: the owner opened it";
    assert!(why.starts_with(owners), "{why}");
    assert_eq!(lab.s.rt.shared_window_keys(), ["console-popout-1"]);
    lab.s.rt.update(|s, _| console_window::close(s, 0));

    // Brought into the main window, an agent's console is the owner's.
    lab.new_guest((1024, 768));
    acted(&lab.act("1024x768", json!([{"action": "cursor_position"}])));
    lab.s.rt.update(|s, tx| console_window::to_main(s, tx, 0));
    let why = refused(&lab.call("console_close", close));
    assert!(why.starts_with(owners), "{why}");
    assert!(lab.s.rt.state.ui.console.is_some());
}

/// A console opens, or connects again, only for the machine the owner allowed: one removed and
/// made again under its id since gets no ticket, and the next call asks about the new machine.
#[test]
fn a_console_opens_only_for_the_machine_the_owner_allowed() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let look = json!({"vm": "agentbox"});
    let asks = lab.s.rt.state.mcp.asks.clone();
    let mut waiting = answer(&lab.call("console_screenshot", look.clone()));
    for reconnect in [false, true] {
        // Allow ▾ this VM, for the machine agentbox is now.
        let policy = &mut lab.s.rt.state.mcp.settings.policy;
        let this_vm = Answer::Allow(Reach::Machine);
        let id = waiting["ask"].as_str().unwrap();
        asks.answer(id, this_vm, policy, Instant::now()).unwrap();
        acted(&lab.call("console_screenshot", look.clone()));
        if reconnect {
            let failed = |s: &mut crate::State, _: &mut rune::Tx| {
                console_window::console_mut(s, 0).unwrap().link = Link::Failed("gone".into());
            };
            lab.s.rt.update(failed);
        } else {
            answer(&lab.call("console_close", look.clone()));
        }
        // Removed and made again under its id, unannounced, with a new guest behind it.
        let again = lab.mock.take_vm(&lab.vm).unwrap();
        lab.mock.set_vm(again);
        lab.new_guest((1024, 768));
        let why = refused(&lab.call("console_screenshot", look.clone()));
        assert!(
            why.contains("was replaced. Check it and try again."),
            "{why}"
        );
        assert_eq!(lab.guest.connections(), 0, "no ticket for the new machine");
        waiting = answer(&lab.call("console_screenshot", look.clone()));
        let why = "the rule was the old machine's";
        assert_eq!(waiting["state"], "waiting_for_owner", "{why}");
    }
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    let id = waiting["ask"].as_str().unwrap();
    asks.answer(id, Answer::Approve, policy, Instant::now())
        .unwrap();
    acted(&lab.call("console_screenshot", look));
    assert_eq!(lab.guest.connections(), 1, "the new machine, once allowed");
}

/// A console already open, such as the owner's, serves an agent's grant only while the VM is
/// still the machine it was given for: once one is made again under its id, the call is refused
/// with no pixels, and the next asks about the new machine.
#[test]
fn an_open_console_serves_only_the_machine_the_owner_allowed() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let look = json!({"vm": "agentbox"});
    let asks = lab.s.rt.state.mcp.asks.clone();
    let waiting = answer(&lab.call("console_screenshot", look.clone()));
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    let id = waiting["ask"].as_str().unwrap();
    asks.answer(id, Answer::Allow(Reach::Machine), policy, Instant::now())
        .unwrap();
    acted(&lab.call("console_screenshot", look.clone()));
    answer(&lab.call("console_close", look.clone()));
    // Made again under its id, unannounced; the owner opens the new machine's console.
    let again = lab.mock.take_vm(&lab.vm).unwrap();
    lab.mock.set_vm(again);
    lab.new_guest((1024, 768));
    let vm = lab.vm.clone();
    lab.rt()
        .update(move |s, _| console::open(s, vm, "agentbox".into()));
    let live = |s: &crate::State| s.ui.console.as_ref().is_some_and(|c| c.live());
    lab.rt().pump_until("the owner's console", live);
    let why = refused(&lab.call("console_screenshot", look.clone()));
    assert!(
        why.contains("was replaced. Check it and try again."),
        "{why}"
    );
    let waiting = answer(&lab.call("console_screenshot", look));
    let why = "the rule was the old machine's";
    assert_eq!(waiting["state"], "waiting_for_owner", "{why}");
}

/// Batches waiting their turn on a console give back their place among the running calls:
/// eight of them don't hold up a ninth call.
#[test]
fn batches_waiting_their_turn_leave_room_for_other_calls() {
    let mut lab = lab(Mode::Full, (1024, 768));
    acted(&lab.call("console_screenshot", json!({"vm": "agentbox"})));
    let batch = {
        let s = &lab.s.rt.state;
        let place = console::find(s, &lab.vm).unwrap();
        console::at(s, place).unwrap().agent.batch.clone()
    };
    let held = batch.clone().try_lock_owned().unwrap();
    let before = Arc::strong_count(&batch);
    let actions = json!([{"action": "cursor_position"}]);
    let args =
        json!({"vm": "agentbox", "screen": "1024x768", "actions": actions, "screenshot": false});
    let queued: Vec<_> = (0..8)
        .map(|_| lab.start("console_act", args.clone()))
        .collect();
    // Each batch waiting for the lock holds it.
    let waiting = |_: &crate::State| Arc::strong_count(&batch) == before + 8;
    lab.s.rt.pump_until("eight batches waiting", waiting);
    answer(&lab.call("vm_list", json!({})));
    drop(held);
    for call in queued {
        acted(&lab.finish(call, |_| {}));
    }
}

/// A "this VM" rule doesn't reach a machine made again under its id whose identity can't be
/// read: the call asks about it, and no ticket is asked for.
#[test]
fn a_rule_for_a_machine_doesnt_hold_once_its_identity_cant_be_read() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let look = json!({"vm": "agentbox"});
    let asks = lab.s.rt.state.mcp.asks.clone();
    let waiting = answer(&lab.call("console_screenshot", look.clone()));
    let policy = &mut lab.s.rt.state.mcp.settings.policy;
    let id = waiting["ask"].as_str().unwrap();
    asks.answer(id, Answer::Allow(Reach::Machine), policy, Instant::now())
        .unwrap();
    acted(&lab.call("console_screenshot", look.clone()));
    answer(&lab.call("console_close", look.clone()));
    // Made again, and announced with a change that has baud read its permissions again.
    let mut again = lab.mock.take_vm(&lab.vm).unwrap();
    lab.mock.hide_identity(&lab.vm);
    again.agent = baud_core::GuestAgentState::NotInstalled;
    lab.mock.put_vm(again);
    lab.new_guest((1024, 768));
    let waiting = answer(&lab.call("console_screenshot", look));
    assert_eq!(waiting["state"], "waiting_for_owner", "{waiting}");
    assert_eq!(lab.guest.connections(), 0);
    let rules = &lab.s.rt.state.mcp.settings.policy.rules;
    assert_eq!(rules.len(), 1, "kept for when it's read");
}

/// At most 20 asks wait for the owner at once: past that a call is told to wait for an
/// answer, though one the owner is asked about already still waits on its ask. "30 minutes"
/// for agentbox's console then takes the other console asks for agentbox away, since the
/// settings allow them now: a call waiting on one runs, and none of the others is left.
#[test]
fn twenty_asks_wait_at_most_and_a_grant_takes_the_ones_it_allows() {
    let mut lab = lab(Mode::Ask, (1024, 768));
    let asks = lab.s.rt.state.mcp.asks.clone();
    let args = |x: u32| {
        let actions = json!([{"action": "mouse_move", "coordinate": [x, 9]}]);
        json!({"vm": "agentbox", "screen": "1024x768", "actions": actions, "settle_ms": 0})
    };
    let calls: Vec<_> = (0..20).map(|x| lab.start("console_act", args(x))).collect();
    let mut first = None;
    for call in calls {
        let waiting = answer(&lab.finish(call, |_| {}));
        assert_eq!(waiting["state"], "waiting_for_owner", "{waiting}");
        first.get_or_insert(waiting);
    }
    let first = first.unwrap();
    assert_eq!(refused(&lab.call("console_act", args(20))), TOO_MANY);
    let joined = answer(&lab.call("console_act", args(19)));
    assert_eq!(joined["state"], "waiting_for_owner", "{joined}");

    let call = lab.start("console_act", args(5));
    let (mut since, mut granted) = (None, false);
    let result = lab.finish(call, |lab| {
        let last = lab.s.rt.state.mcp.calls.list().pop();
        if last.is_some_and(|c| c.status == Status::Waiting && c.ask.is_none()) {
            since.get_or_insert_with(Instant::now);
        }
        // Long enough for the call to wait on its ask, and well short of its 600 ms.
        let waited = since.is_some_and(|t: Instant| t.elapsed() > Duration::from_millis(100));
        if granted || !waited {
            return;
        }
        granted = true;
        let policy = &mut lab.s.rt.state.mcp.settings.policy;
        let id = first["ask"].as_str().unwrap();
        let save = asks.answer(id, Answer::ThirtyMinutes, policy, Instant::now());
        crate::mcp::save(&lab.s.rt.state, save.unwrap().unwrap());
    });
    acted(&result);
    let left: Vec<_> = (asks.list().into_iter()).map(|(a, s)| (a.id, s)).collect();
    let answered = first["ask"].as_str().unwrap().to_owned();
    assert_eq!(
        left,
        [(answered, AskState::Approved)],
        "only the answered one"
    );
}

/// Calls keeps the screenshot each console call returned, as the agent got it, and for
/// console_act the one the agent last got of that console before its batch. console_close
/// needs no permission, as the read tools.
#[test]
fn calls_keeps_what_the_agent_saw() {
    let mut lab = lab(Mode::Full, (640, 480));
    let png = |r: &CallToolResult| {
        let image = r.content.iter().find_map(|c| c.as_image());
        let image = image.unwrap_or_else(|| panic!("a screenshot: {r:?}"));
        base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .unwrap()
    };
    let looked = png(&lab.call("console_screenshot", json!({"vm": "agentbox"})));
    let moved = json!([{"action": "mouse_move", "coordinate": [5, 5]}]);
    let moved = png(&lab.act("640x480", moved));
    assert_ne!(looked, moved, "the pointer moved");
    lab.call("console_close", json!({"vm": "agentbox"}));
    let calls = lab.s.rt.state.mcp.calls.list();
    let [look, act, close] = &calls[..] else {
        panic!("three calls: {calls:?}")
    };
    assert_eq!(look.screenshot.as_deref(), Some(&looked[..]));
    assert_eq!(act.before.as_deref(), Some(&looked[..]));
    assert_eq!(act.screenshot.as_deref(), Some(&moved[..]));
    assert_eq!(close.permitted.as_deref(), Some("Always runs"));
}
