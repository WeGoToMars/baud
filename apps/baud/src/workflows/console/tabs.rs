//! Consoles as tabs of a pop-out, each on a fake guest of its own: what each guest receives as
//! the owner opens, switches, moves and closes them, and how many tickets that takes.

use std::sync::Arc;

use baud_core::mock::{Call, MockProvider};
use baud_core::{ConnectionId, PowerState, Provider, VmSummary};
use baud_engine::Engine;
use rune::rune_json::Value;
use rune::{
    Ime, Key, KeyEvent, KeyFallback, Mods, PhysicalKeyCode, Runtime, ShortcutsInhibitStatus,
};
use serde_json::json;

use super::{CTRL_ALT_DEL, open_guest, physical, shortcut};
use crate::console_window::{self, tests::tabs};
use crate::fake_console::Recorder;
use crate::mcp::console::tests::{acted, keys, lab, let_go, presses};
use crate::mcp::policy::Mode;
use crate::testing::{Rt, SIZE, busy, node, rt, shown_text, states};
use crate::workflows::{select_vm, shows};
use crate::{State, fake_console};

/// The pop-out the first console goes to.
const WINDOW: &str = "console-popout-0";

/// The demo with every machine on, so five can have consoles.
fn tabs_lab() -> (Rt, Arc<MockProvider>, tokio::runtime::Handle) {
    let engine = Engine::new();
    let network = engine.runtime_handle();
    let provider = MockProvider::demo(ConnectionId::new());
    for vm in futures::executor::block_on(provider.list_vms(false)).unwrap() {
        provider.set_vm(VmSummary {
            power: PowerState::On,
            ..vm
        });
    }
    engine.add_provider(provider.clone());
    (rt(Some(engine), SIZE), provider, network)
}

/// Opens `name`'s console in the main window on a guest of its own, then moves it with Open in
/// a tab: into the one pop-out there is, or a new window.
fn open_in_tab(
    rt: &mut Rt,
    provider: &MockProvider,
    network: &tokio::runtime::Handle,
    name: &str,
) -> Arc<Recorder> {
    let guest = open_guest(rt, provider, network, name);
    rt.click("console-tab");
    rt.frame(0.0);
    guest
}

fn tickets(provider: &MockProvider) -> usize {
    provider.calls(Call::ConsoleTicket)
}

/// The slot of `name`'s console.
#[track_caller]
fn slot(rt: &Rt, name: &str) -> usize {
    let mut all = console_window::consoles(&rt.state);
    let found = all.find(|(_, c)| c.name == name);
    found.unwrap_or_else(|| panic!("{name} is in a window")).0
}

/// The key of `name`'s tab.
#[track_caller]
fn tab(rt: &Rt, name: &str) -> String {
    let c = console_window::console(&rt.state, slot(rt, name)).unwrap();
    format!("t-{}", c.id)
}

/// The accessibility node of the tab named `name`.
fn tab_node(rt: &Runtime<State>, name: &str) -> Option<Value> {
    fn find(v: &Value, name: &str) -> Option<Value> {
        if v["role"] == "tab" && v["name"] == name {
            return Some(v.clone());
        }
        v["children"].as_array()?.iter().find_map(|c| find(c, name))
    }
    find(&rt.accessibility_json(), name)
}

fn svec<const N: usize>(names: [&str; N]) -> Vec<String> {
    names.map(str::to_owned).to_vec()
}

/// Draws window `key`, then runs `f` in it.
#[track_caller]
fn in_window<R>(rt: &mut Rt, key: &str, f: impl FnOnce(&mut Runtime<State>) -> R) -> R {
    let ran = rt.with_window(key, |w| {
        w.frame(0.0);
        w.frame(0.0);
        f(w)
    });
    ran.unwrap_or_else(|| panic!("{key} is open"))
}

/// Draws the main window and window `key` until `seen` holds in that window.
#[track_caller]
fn wait_in(rt: &mut Rt, key: &str, what: &str, seen: impl Fn(&Runtime<State>) -> bool) {
    let deadline = std::time::Instant::now() + crate::testing::WAIT;
    loop {
        rt.frame(1.0 / 60.0);
        if in_window(rt, key, |w| seen(w)) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Opens the menu of the tab keyed `tab` and picks `item`.
#[track_caller]
fn tab_menu(w: &mut Runtime<State>, tab: &str, item: &str) {
    let (x, y) = w.find(tab).unwrap_or_else(|| panic!("{tab} in the tabs"));
    w.pointer_move(x, y);
    w.secondary_down(x, y);
    w.secondary_up(x, y);
    w.frame(0.0);
    w.click(item);
    w.frame(0.0);
}

/// The next tab (1) or the one before (-1), from the keyboard: ⌘⇧] and ⌘⇧[ on macOS, Ctrl+Page
/// Down and Ctrl+Page Up elsewhere.
fn step(w: &mut Runtime<State>, by: isize) {
    let (code, key, mods) = if cfg!(target_os = "macos") {
        let mods = Mods {
            cmd: true,
            logo: true,
            shift: true,
            ..Mods::default()
        };
        match by {
            1 => (PhysicalKeyCode::BracketRight, Key::Command('}'), mods),
            _ => (PhysicalKeyCode::BracketLeft, Key::Command('{'), mods),
        }
    } else {
        let mods = Mods {
            cmd: true,
            ctrl: true,
            ..Mods::default()
        };
        match by {
            1 => (PhysicalKeyCode::PageDown, Key::PageDown, mods),
            _ => (PhysicalKeyCode::PageUp, Key::PageUp, mods),
        }
    };
    w.key_with(KeyEvent { key, mods }, code, None);
    w.physical_input(physical(code, mods, false));
    w.frame(0.0);
}

/// Replaces the text of the field keyed `key` in a window.
fn replace(w: &mut Runtime<State>, key: &str, text: &str) {
    w.click(key);
    w.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    w.ime(Ime::Commit(text.into()));
    w.frame(0.0);
}

/// Open in a tab goes beside the pop-out's console, or to a new window when there's none, and
/// asks which window once there are two. Opening a machine again shows its tab, on the
/// connection it has. The keyboard goes around the tabs, and a tab's menu moves it on.
#[test]
fn opens_consoles_in_tabs_and_shows_one_opened_again() {
    let (mut rt, provider, network) = tabs_lab();
    let a = open_in_tab(&mut rt, &provider, &network, "agentbox");
    assert_eq!(rt.shared_window_keys(), [WINDOW]);
    let b = open_in_tab(&mut rt, &provider, &network, "ubuntu-26");
    assert_eq!(rt.shared_window_keys(), [WINDOW]);
    assert!(
        rt.state.ui.console.is_none(),
        "the main window shows the list"
    );
    assert_eq!(
        tabs(&rt, WINDOW),
        (svec(["agentbox", "ubuntu-26"]), "ubuntu-26".into())
    );
    let tab_b = tab(&rt, "ubuntu-26");
    in_window(&mut rt, WINDOW, |w| {
        assert!(tab_node(w, "agentbox").is_some());
        assert!(tab_node(w, "ubuntu-26").is_some());
        assert_eq!(w.window_title(), Some("ubuntu-26"));
    });

    select_vm(&mut rt, &*provider, "agentbox");
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);
    assert_eq!(tabs(&rt, WINDOW).1, "agentbox");
    select_vm(&mut rt, &*provider, "ubuntu-26");
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);
    assert_eq!(tabs(&rt, WINDOW).1, "ubuntu-26");
    assert_eq!(
        tickets(&provider),
        2,
        "no new ticket for a console that's open"
    );

    in_window(&mut rt, WINDOW, |w| step(w, 1));
    assert_eq!(tabs(&rt, WINDOW).1, "agentbox", "wraps around");
    in_window(&mut rt, WINDOW, |w| {
        assert_eq!(w.window_title(), Some("agentbox"));
        step(w, -1);
    });
    assert_eq!(tabs(&rt, WINDOW).1, "ubuntu-26");
    in_window(&mut rt, WINDOW, |w| {
        tab_menu(w, &tab_b, "console-tab/detach")
    });
    assert_eq!(rt.shared_window_keys(), [WINDOW, "console-popout-1"]);
    assert_eq!(tabs(&rt, WINDOW), (svec(["agentbox"]), "agentbox".into()));

    // Two windows: Open in a tab asks which, by what they show.
    let c = open_guest(&mut rt, &provider, &network, "pve-test");
    rt.click("console-tab-more");
    assert_eq!(
        node(&rt, "console-tab/console-popout-1")["name"],
        "ubuntu-26"
    );
    rt.click("console-tab/console-popout-1");
    assert_eq!(
        tabs(&rt, "console-popout-1"),
        (svec(["ubuntu-26", "pve-test"]), "pve-test".into())
    );
    let tab_c = tab(&rt, "pve-test");
    in_window(&mut rt, "console-popout-1", |w| {
        tab_menu(w, &tab_c, &format!("console-tab/to/{WINDOW}"))
    });
    assert_eq!(
        tabs(&rt, WINDOW),
        (svec(["agentbox", "pve-test"]), "pve-test".into())
    );
    assert_eq!(tabs(&rt, "console-popout-1").0, svec(["ubuntu-26"]));
    assert_eq!(tickets(&provider), 3);

    // With Send all keys on, the tab keys go to the guest, and the tab stays.
    in_window(&mut rt, WINDOW, |w| {
        w.click("console-view-more");
        w.click("console-all-keys-toggle");
        step(w, 1);
    });
    rt.wait_for("the tab key at pve-test", |_| keys(&c).len() >= 2);
    assert_eq!(tabs(&rt, WINDOW).1, "pve-test");
    for guest in [&a, &b, &c] {
        assert_eq!((guest.connections(), guest.disconnects()), (1, 0));
    }
    console_window::tests::check(&mut rt);
}

/// Switching tabs lets go of what the hidden guest holds: a key down, a button mid-drag. The
/// release, over the next tab, reaches neither guest, nor one over a console that took a closed
/// tab's slot meanwhile.
#[test]
fn a_hidden_tab_lets_go_of_the_keys_and_buttons_its_guest_holds() {
    let (mut rt, provider, network) = tabs_lab();
    let a = open_in_tab(&mut rt, &provider, &network, "agentbox");
    let b = open_in_tab(&mut rt, &provider, &network, "ubuntu-26");
    let (tab_a, tab_b) = (tab(&rt, "agentbox"), tab(&rt, "ubuntu-26"));
    let shift = Mods {
        shift: true,
        ..Mods::default()
    };
    in_window(&mut rt, WINDOW, |w| {
        w.click(&tab_a);
        w.frame(0.0);
        assert_eq!(w.presented_focus_key(), Some("console"));
        w.physical_input(physical(PhysicalKeyCode::ShiftLeft, shift, true));
        w.click(&tab_b);
        w.frame(0.0);
        assert_eq!(w.presented_focus_key(), Some("console"));
        w.physical_input(physical(PhysicalKeyCode::ShiftLeft, Mods::default(), false));
    });
    rt.wait_for("Shift down and up at agentbox", |_| keys(&a).len() >= 2);
    assert_eq!(keys(&a), [(0xffe1, true), (0xffe1, false)]);

    // A drag on agentbox's screen, its tab hidden from the keyboard mid-way.
    in_window(&mut rt, WINDOW, |w| {
        w.click(&tab_a);
        w.frame(0.0);
        let (x, y) = w.find("console").expect("agentbox's screen");
        w.pointer_move(x, y);
        w.pointer_down(x, y);
        w.pointer_move(x + 20.0, y);
        w.frame(0.0);
        step(w, 1);
        w.pointer_move(x + 40.0, y);
        w.pointer_up(x + 40.0, y);
        w.frame(0.0);
    });
    assert_eq!(tabs(&rt, WINDOW).1, "ubuntu-26");
    rt.wait_for("the button down at agentbox", |_| !presses(&a).is_empty());
    let_go(&a);
    in_window(&mut rt, WINDOW, |w| w.click("console-cad"));
    rt.wait_for("Ctrl+Alt+Del at ubuntu-26", |_| {
        keys(&b).len() >= CTRL_ALT_DEL.len()
    });
    assert_eq!(keys(&b), CTRL_ALT_DEL, "no key it never had down");
    assert!(presses(&b).is_empty(), "no button it never had down");

    // ubuntu-26 closes with a key down, and pve-test takes its slot.
    let freed = slot(&rt, "ubuntu-26");
    in_window(&mut rt, WINDOW, |w| {
        w.physical_input(physical(PhysicalKeyCode::KeyA, Mods::default(), true));
        tab_menu(w, &tab_b, "console-tab/close");
    });
    rt.wait_for("ubuntu-26's connection to close", |_| b.disconnects() == 1);
    let c = open_in_tab(&mut rt, &provider, &network, "pve-test");
    assert_eq!(slot(&rt, "pve-test"), freed);
    assert_eq!(tabs(&rt, WINDOW).1, "pve-test");
    in_window(&mut rt, WINDOW, |w| {
        w.physical_input(physical(PhysicalKeyCode::KeyA, Mods::default(), false));
        w.click("console-cad");
    });
    rt.wait_for("Ctrl+Alt+Del at pve-test", |_| {
        keys(&c).len() >= CTRL_ALT_DEL.len()
    });
    assert_eq!(keys(&c), CTRL_ALT_DEL);
    assert_eq!(keys(&a).len(), 2, "agentbox, hidden, got nothing more");
    console_window::tests::check(&mut rt);
}

/// A hidden tab's menu and Type text dialog close, and its work carries on: its typing goes on
/// into its own guest, and its guest's clipboard still reaches it.
#[test]
fn a_hidden_tab_closes_its_menus_and_keeps_its_work() {
    let (mut rt, provider, network) = tabs_lab();
    let a = open_in_tab(&mut rt, &provider, &network, "agentbox");
    let b = open_in_tab(&mut rt, &provider, &network, "ubuntu-26");
    let (tab_a, tab_b) = (tab(&rt, "agentbox"), tab(&rt, "ubuntu-26"));
    let (slot_a, slot_b) = (slot(&rt, "agentbox"), slot(&rt, "ubuntu-26"));

    rt.update(move |s, _| console_window::select(s, slot_a));
    in_window(&mut rt, WINDOW, |w| {
        w.click("console-clipboard-more");
        assert!(w.find("clipboard-send").is_some());
    });
    rt.update(move |s, _| console_window::select(s, slot_b));
    in_window(&mut rt, WINDOW, |w| {
        assert!(w.find("clipboard-send").is_none(), "agentbox's menu closed");
    });
    assert_eq!(rt.state.ui.menu.which(), None);

    rt.update(move |s, _| console_window::select(s, slot_a));
    in_window(&mut rt, WINDOW, |w| {
        w.click("console-type");
        assert!(w.find("type-text-input").is_some());
    });
    rt.update(move |s, _| console_window::select(s, slot_b));
    in_window(&mut rt, WINDOW, |w| {
        assert!(
            w.find("type-text-input").is_none(),
            "agentbox's dialog closed"
        );
        w.click(&tab_a);
    });

    // Typing into agentbox goes on with its tab hidden.
    let text = "a".repeat(300);
    in_window(&mut rt, WINDOW, |w| {
        w.click("console-type");
        replace(w, "type-text-input", &text);
        replace(w, "type-text-delay/value/input", "5");
        w.click("type-text-ok");
    });
    wait_in(&mut rt, WINDOW, "Stop typing", |w| {
        w.find("console-type-stop").is_some()
    });
    in_window(&mut rt, WINDOW, |w| w.click(&tab_b));
    assert_eq!(tabs(&rt, WINDOW).1, "ubuntu-26");
    rt.wait_for("all the text at agentbox", |_| {
        keys(&a).len() >= 2 * text.len()
    });
    let typed = keys(&a);
    assert!(typed.chunks(2).all(|p| p == [(0x61, true), (0x61, false)]));
    assert_eq!(typed.len(), 2 * text.len());
    assert!(keys(&b).is_empty());

    // So does its clipboard: agentbox's text waits for its tab, not ubuntu-26's.
    a.send_clipboard("from agentbox");
    busy(&mut rt, 0.3, |_| {});
    in_window(&mut rt, WINDOW, |w| {
        assert!(w.find("clipboard-unread").is_none());
        w.click(&tab_a);
    });
    wait_in(&mut rt, WINDOW, "agentbox's clipboard text", |w| {
        w.find("clipboard-unread").is_some()
    });
    in_window(&mut rt, WINDOW, |w| {
        assert!(w.find("console-type").is_some())
    });
}

/// An agent's console in a tab works while another tab is shown, and the owner still takes it
/// over from its tab: hiding it isn't taking over.
#[test]
fn an_agent_works_in_a_hidden_tab_until_the_owner_takes_over() {
    let mut lab = lab(Mode::Full, (1024, 768));
    let mock = lab.mock.clone();
    let (looked, _) = acted(&lab.call("console_screenshot", json!({"vm": "agentbox"})));
    assert_eq!(looked["screen"], "1024x768");
    assert_eq!(lab.rt().shared_window_keys(), [WINDOW]);
    let (endpoint, owners) = fake_console::serve_recorded(lab.fake.handle(), 640, 400);
    let rt = lab.rt();
    let ubuntu = select_vm(rt, &*mock, "ubuntu-26");
    mock.set_console_endpoint(&ubuntu, endpoint);
    rt.key(KeyEvent::from(Key::Enter));
    rt.wait_for("the owner's console", |ui| {
        shown_text(ui, "console-title").as_deref() == Some("ubuntu-26 — console")
    });
    rt.click("console-tab");
    assert_eq!(
        tabs(rt, WINDOW),
        (svec(["agentbox", "ubuntu-26"]), "ubuntu-26".into())
    );
    let (tab_a, tab_b) = (tab(rt, "agentbox"), tab(rt, "ubuntu-26"));

    let click = json!([{"action": "left_click", "coordinate": [10, 10]}]);
    let args = json!({"vm": "agentbox", "screen": "1024x768", "actions": click, "settle_ms": 0});
    let (done, png) = acted(&lab.call("console_act", args));
    assert!(done["failed"].is_null(), "{done}");
    assert!(png.is_some());
    assert!(
        !presses(&lab.guest).is_empty(),
        "the click reached agentbox"
    );
    assert!(presses(&owners).is_empty());

    let driving = |rt: &Rt| {
        crate::console::all(&rt.state).any(|(_, c)| c.name == "agentbox" && c.agent.driving())
    };
    let mark = |w: &mut Runtime<State>| {
        w.frame(0.0);
        w.find("console-agent").is_some()
    };
    in_window(lab.rt(), WINDOW, |w| w.click(&tab_a));
    let actions = json!([{"action": "wait", "duration": 5}, {"action": "left_click"}]);
    let args = json!({"vm": "agentbox", "screen": "1024x768", "actions": actions});
    let call = lab.start("console_act", args);
    let mut pressed = false;
    let result = lab.finish(call, |lab| {
        let rt = lab.rt();
        if pressed || rt.with_window(WINDOW, mark) != Some(true) {
            return;
        }
        in_window(rt, WINDOW, |w| w.click(&tab_b));
        assert!(driving(rt), "hiding its tab leaves the agent at work");
        in_window(rt, WINDOW, |w| {
            w.click(&tab_a);
            assert!(mark(w));
            w.click("console-cad");
        });
        pressed = true;
    });
    assert!(pressed, "the agent's tab marked its batch");
    let (done, _) = acted(&result);
    let took = json!({"index": 0, "error": "The owner took over the console."});
    assert_eq!(
        (&done["failed"], done["not_run"].as_u64()),
        (&took, Some(1))
    );
    assert!(keys(&owners).is_empty() && presses(&owners).is_empty());
}

/// A ticket that comes after its console's tab closed opens nothing, though another console has
/// its slot by then.
#[test]
fn a_ticket_for_a_closed_tab_reaches_no_console() {
    let (mut rt, provider, network) = tabs_lab();
    open_in_tab(&mut rt, &provider, &network, "agentbox");
    let vm = select_vm(&mut rt, &*provider, "ubuntu-26");
    let (endpoint, late) = fake_console::serve_recorded(&network, 640, 400);
    provider.set_console_endpoint(&vm, endpoint);
    let gate = provider.hold(Call::ConsoleTicket, Some(&vm));
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);
    gate.wait_entered();

    // Moved while it waits, then closed.
    rt.click("console-tab");
    let (tab_b, freed) = (tab(&rt, "ubuntu-26"), slot(&rt, "ubuntu-26"));
    in_window(&mut rt, WINDOW, |w| {
        let tab = tab_node(w, "ubuntu-26").unwrap();
        assert_eq!(tab["description"], "Connecting");
        tab_menu(w, &tab_b, "console-tab/close");
    });
    let c = open_in_tab(&mut rt, &provider, &network, "pve-test");
    assert_eq!(slot(&rt, "pve-test"), freed);
    let id = console_window::console(&rt.state, freed).unwrap().id;

    gate.open();
    busy(&mut rt, 0.5, |_| {});
    rt.wait_for("the late connection to close", |_| {
        late.disconnects() == late.connections()
    });
    let shown = console_window::console(&rt.state, freed).unwrap();
    assert!(shown.name == "pve-test" && shown.id == id && shown.live());
    assert_eq!(tickets(&provider), 3);
    assert_eq!((c.connections(), c.disconnects()), (1, 0));
    console_window::tests::check(&mut rt);
}

/// Closing a tab ends its console alone: a hidden one, the one shown (its neighbor shows), the
/// last (its window closes). Closing a window of live consoles asks first; Cancel leaves them
/// all running.
#[test]
fn closing_a_tab_or_its_window_ends_only_their_consoles() {
    let (mut rt, provider, network) = tabs_lab();
    let a = open_in_tab(&mut rt, &provider, &network, "agentbox");
    let b = open_in_tab(&mut rt, &provider, &network, "ubuntu-26");
    let c = open_in_tab(&mut rt, &provider, &network, "pve-test");
    let (tab_a, tab_c) = (tab(&rt, "agentbox"), tab(&rt, "pve-test"));
    in_window(&mut rt, WINDOW, |w| {
        tab_menu(w, &tab_a, "console-tab/close")
    });
    rt.wait_for("agentbox's connection to close", |_| a.disconnects() == 1);
    assert_eq!(
        tabs(&rt, WINDOW),
        (svec(["ubuntu-26", "pve-test"]), "pve-test".into())
    );
    in_window(&mut rt, WINDOW, |w| {
        tab_menu(w, &tab_c, "console-tab/close")
    });
    rt.wait_for("pve-test's connection to close", |_| c.disconnects() == 1);
    assert_eq!(tabs(&rt, WINDOW), (svec(["ubuntu-26"]), "ubuntu-26".into()));
    assert_eq!(b.disconnects(), 0);
    in_window(&mut rt, WINDOW, |w| w.click("console-close"));
    rt.wait_for("ubuntu-26's connection to close", |_| b.disconnects() == 1);
    assert!(rt.shared_window_keys().is_empty());

    let a = open_in_tab(&mut rt, &provider, &network, "agentbox");
    let b = open_in_tab(&mut rt, &provider, &network, "ubuntu-26");
    let window = "console-popout-1";
    assert_eq!(rt.shared_window_keys(), [window]);
    assert!(!rt.request_close_window(window), "it asks first");
    let asking = |rt: &Rt| {
        let host = rt.state.ui.console_windows.host(window);
        host.is_some_and(|h| h.closing)
    };
    in_window(&mut rt, window, |w| {
        assert!(shows(w, "Close 2 consoles?"));
        w.click("window-close-cancel");
    });
    assert!(!asking(&rt));
    let cmd = Mods {
        logo: true,
        cmd: cfg!(target_os = "macos"),
        ..Mods::default()
    };
    in_window(&mut rt, window, |w| {
        shortcut(
            w,
            PhysicalKeyCode::KeyW,
            Key::Command('w'),
            cmd,
            KeyFallback::Close,
        );
    });
    // The window's close request runs once its turn is over, so the dialog shows on the next.
    assert!(asking(&rt), "⌘W asks too");
    in_window(&mut rt, window, |w| {
        assert!(w.find("window-close-ok").is_some(), "⌘W asks too");
        w.click("window-close-cancel");
    });
    assert!(!asking(&rt));
    busy(&mut rt, 0.2, |_| {});
    assert_eq!(rt.shared_window_keys(), [window]);
    assert_eq!(
        (a.disconnects(), b.disconnects()),
        (0, 0),
        "Cancel leaves them running"
    );

    assert!(!rt.request_close_window(window));
    in_window(&mut rt, window, |w| w.click("window-close-ok"));
    rt.wait_for("both connections to close", |_| {
        a.disconnects() == 1 && b.disconnects() == 1
    });
    assert!(rt.shared_window_keys().is_empty());
    console_window::tests::check(&mut rt);
}

/// A tab goes to a picture-in-picture window and on to a pop-out and the main window on its
/// connection, and the tab it left keeps its own.
#[test]
fn a_tab_moves_to_pip_and_back_on_its_connection() {
    let (mut rt, provider, network) = tabs_lab();
    let a = open_in_tab(&mut rt, &provider, &network, "agentbox");
    let b = open_in_tab(&mut rt, &provider, &network, "ubuntu-26");
    let tab_b = tab(&rt, "ubuntu-26");
    in_window(&mut rt, WINDOW, |w| tab_menu(w, &tab_b, "console-tab/pip"));
    assert_eq!(rt.shared_window_keys(), [WINDOW, "console-pip-1"]);
    assert_eq!(tabs(&rt, WINDOW), (svec(["agentbox"]), "agentbox".into()));
    in_window(&mut rt, "console-pip-1", |w| {
        let (x, y) = w.find("pip-screen").expect("the picture");
        w.pointer_move(x, y);
        w.frame(0.0);
        w.click("pip-pop-out");
    });
    assert_eq!(rt.shared_window_keys(), [WINDOW, "console-popout-2"]);
    in_window(&mut rt, "console-popout-2", |w| w.click("console-to-main"));
    assert_eq!(rt.shared_window_keys(), [WINDOW]);
    let main = rt.state.ui.console.as_ref().map(|c| c.name.as_str());
    assert_eq!(main, Some("ubuntu-26"));

    rt.click("console-cad");
    rt.wait_for("Ctrl+Alt+Del at ubuntu-26", |_| {
        keys(&b).len() >= CTRL_ALT_DEL.len()
    });
    assert_eq!(keys(&b), CTRL_ALT_DEL);
    assert!(keys(&a).is_empty());
    assert_eq!(tickets(&provider), 2);
    for guest in [&a, &b] {
        assert_eq!((guest.connections(), guest.disconnects()), (1, 0));
    }
    console_window::tests::check(&mut rt);
}

/// Four consoles fill the slots in two windows, and a fifth stays in the main window; consoles
/// still move between windows, and out to new ones, meanwhile.
#[test]
fn four_consoles_in_two_windows_fill_the_slots() {
    let (mut rt, provider, network) = tabs_lab();
    let a = open_in_tab(&mut rt, &provider, &network, "agentbox");
    let b = open_in_tab(&mut rt, &provider, &network, "ubuntu-26");
    let c = open_guest(&mut rt, &provider, &network, "pve-test");
    rt.click("console-pop-out");
    let d = open_guest(&mut rt, &provider, &network, "pfsense-edge");
    rt.click("console-tab-more");
    rt.click("console-tab/console-popout-1");
    assert_eq!(rt.shared_window_keys(), [WINDOW, "console-popout-1"]);
    assert_eq!(
        tabs(&rt, "console-popout-1").0,
        svec(["pve-test", "pfsense-edge"])
    );

    let e = open_guest(&mut rt, &provider, &network, "win11-build");
    for key in ["console-tab-more", "console-pop-out", "console-pip"] {
        assert!(
            states(&rt, key).contains(&"disabled".into()),
            "{key} is off"
        );
    }
    let (tab_b, tab_d) = (tab(&rt, "ubuntu-26"), tab(&rt, "pfsense-edge"));
    in_window(&mut rt, WINDOW, |w| {
        tab_menu(w, &tab_b, "console-tab/to/console-popout-1")
    });
    assert_eq!(
        tabs(&rt, "console-popout-1").0,
        svec(["pve-test", "pfsense-edge", "ubuntu-26"])
    );
    in_window(&mut rt, "console-popout-1", |w| {
        tab_menu(w, &tab_d, "console-tab/detach")
    });
    in_window(&mut rt, "console-popout-1", |w| {
        tab_menu(w, &tab_b, "console-tab/pip")
    });
    assert_eq!(
        rt.shared_window_keys(),
        [
            WINDOW,
            "console-popout-1",
            "console-popout-2",
            "console-pip-3"
        ]
    );
    let main = rt.state.ui.console.as_ref().map(|c| c.name.as_str());
    assert_eq!(main, Some("win11-build"));
    assert_eq!(tickets(&provider), 5);
    for guest in [&a, &b, &c, &d, &e] {
        assert_eq!((guest.connections(), guest.disconnects()), (1, 0));
    }
    console_window::tests::check(&mut rt);
}

/// With "Send all keys" on, the window that shows its console asks for the system's shortcuts
/// (⌘Tab, Alt+Tab), and no other: not the main window once it moves to a tab, not its pop-out
/// while another tab shows, and not once it's off. The menu says when the system keeps them.
#[test]
fn send_all_keys_takes_the_systems_shortcuts_where_its_console_shows() {
    let (mut rt, provider, network) = tabs_lab();
    open_guest(&mut rt, &provider, &network, "agentbox");
    assert!(!rt.inhibits_shortcuts());
    rt.click("console-view-more");
    rt.click("console-all-keys-toggle");
    rt.frame(0.0);
    assert!(rt.inhibits_shortcuts(), "the main window asks");

    let help = |rt: &mut Rt| {
        rt.frame(0.0);
        rt.click("console-view-more");
        let help = node(rt, "console-all-keys-toggle")["description"].clone();
        rt.key(KeyEvent::from(Key::Escape));
        rt.frame(0.0);
        help.as_str().unwrap_or_default().to_owned()
    };
    assert!(help(&mut rt).contains("go to the machine instead of"));
    rt.set_shortcuts_inhibit_status(ShortcutsInhibitStatus::PermissionRequired);
    assert!(help(&mut rt).contains("Privacy & Security › Accessibility"));
    rt.set_shortcuts_inhibit_status(ShortcutsInhibitStatus::Unsupported);
    assert!(help(&mut rt).contains("keeps its own shortcuts"));
    rt.set_shortcuts_inhibit_status(ShortcutsInhibitStatus::Inactive);

    rt.click("console-tab");
    rt.frame(0.0);
    assert!(!rt.inhibits_shortcuts(), "the main window shows the list");
    in_window(&mut rt, WINDOW, |w| assert!(w.inhibits_shortcuts()));
    open_in_tab(&mut rt, &provider, &network, "ubuntu-26");
    let tab_a = tab(&rt, "agentbox");
    in_window(&mut rt, WINDOW, |w| {
        assert!(!w.inhibits_shortcuts(), "ubuntu-26 shows, with its keys");
        w.click(&tab_a);
        w.frame(0.0);
        assert!(w.inhibits_shortcuts(), "agentbox shows again");
        w.click("console-view-more");
        w.click("console-all-keys-toggle");
        w.frame(0.0);
        assert!(!w.inhibits_shortcuts(), "turned off");
    });
    console_window::tests::check(&mut rt);
}
