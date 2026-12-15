mod tabs;

use std::sync::Arc;
use std::time::Duration;

use baud_core::tuning::FIT_SETTLE;
use baud_core::{ConnectionId, ConsoleEndpoint, Provider, Trust, mock::MockProvider};
use baud_engine::Engine;
use futures::SinkExt;
use rune::{Ime, Key, KeyEvent, KeyFallback, Mods, PhysicalInput, PhysicalKeyCode, Runtime};
use serde_json::json;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{Request, Response},
    http::HeaderValue,
};

use super::select_vm;
use crate::fake_console::{Received, Recorder};
use crate::mcp::console::tests::{acted, keys, lab, let_go, presses};
use crate::mcp::policy::Mode;
use crate::testing::{Rt, SIZE, rt, shown_text, states};
use crate::{State, fake_console, row_key};

const CTRL_ALT_DEL: [(u32, bool); 6] = [
    (0xffe3, true),
    (0xffe9, true),
    (0xffff, true),
    (0xffff, false),
    (0xffe9, false),
    (0xffe3, false),
];

fn console_lab() -> (Rt, Arc<MockProvider>, tokio::runtime::Handle) {
    let engine = Engine::new();
    let network = engine.runtime_handle();
    let provider = MockProvider::demo(ConnectionId::new());
    engine.add_provider(provider.clone());
    (rt(Some(engine), SIZE), provider, network)
}

fn open_guest(
    rt: &mut Rt,
    provider: &MockProvider,
    network: &tokio::runtime::Handle,
    name: &str,
) -> Arc<Recorder> {
    let vm = select_vm(rt, provider, name);
    let (endpoint, guest) = fake_console::serve_recorded(network, 640, 400);
    provider.set_console_endpoint(&vm, endpoint);
    rt.key(KeyEvent::from(Key::Enter));
    rt.wait_for("the live guest", |ui| {
        ui.find("stats/size").is_some() && ui.presented_focus_key() == Some("console")
    });
    guest
}

fn replace_text(rt: &mut Rt, key: &str, text: &str) {
    rt.click(key);
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.ime(Ime::Commit(text.into()));
    rt.frame(0.0);
}

#[test]
fn types_text_into_the_guest_and_stops_a_long_delivery() {
    let (mut rt, provider, network) = console_lab();
    let guest = open_guest(&mut rt, &provider, &network, "agentbox");
    let delay = "type-text-delay/value/input";
    rt.click("console-type");
    replace_text(&mut rt, "type-text-input", "héllo");
    assert!(rt.find("type-text-untypable").is_some());
    assert!(states(&rt, "type-text-ok").contains(&"disabled".into()));
    rt.click("type-text-ok");
    assert!(rt.find("type-text-input").is_some());

    replace_text(&mut rt, "type-text-input", "Hi!\n");
    replace_text(&mut rt, delay, "5000");
    assert!(rt.find("type-text-range").is_some());
    assert!(states(&rt, "type-text-ok").contains(&"disabled".into()));
    replace_text(&mut rt, delay, "5");
    rt.click("type-text-ok");
    let short = [
        (0xffe1, true),
        (0x48, true),
        (0x48, false),
        (0xffe1, false),
        (0x69, true),
        (0x69, false),
        (0xffe1, true),
        (0x21, true),
        (0x21, false),
        (0xffe1, false),
        (0xff0d, true),
        (0xff0d, false),
    ];
    rt.wait_for("the text and the restored Type text button", |ui| {
        ui.find("console-type").is_some() && keys(&guest).len() >= short.len()
    });
    assert_eq!(keys(&guest), short);
    assert_eq!(rt.presented_focus_key(), Some("console"));

    rt.click("console-type");
    assert!(
        rt.elements().iter().any(|el| {
            !el.exiting && el.path.ends_with(delay) && el.text.as_deref() == Some("5")
        }),
        "the dialog remembers the last delay"
    );
    let long = "a".repeat(1_200);
    replace_text(&mut rt, "type-text-input", &long);
    // Keyboard focus selects the delay, so the 0 typed replaces the 5.
    rt.update(|_, tx| tx.focus("type-text-delay", false));
    rt.frame(0.0);
    rt.ime(Ime::Commit("0".into()));
    rt.frame(0.0);
    assert!(
        rt.elements().iter().any(|el| {
            !el.exiting && el.path.ends_with(delay) && el.text.as_deref() == Some("0")
        }),
        "typing replaced the delay"
    );
    rt.click("type-text-ok");
    rt.wait_for("Stop typing and the first key at the guest", |ui| {
        ui.find("console-type-stop").is_some() && keys(&guest).len() > short.len()
    });
    let focus = rt.presented_focus_key().map(str::to_owned);
    rt.click("console-type-stop");
    rt.wait_for("the Type text button to return", |ui| {
        ui.find("console-type").is_some()
    });
    assert!(rt.find("console-type-progress").is_none());
    assert_eq!(rt.presented_focus_key(), focus.as_deref());
    rt.click("console-cad");
    rt.wait_for("the next toolbar command after Stop", |_| {
        keys(&guest).ends_with(&CTRL_ALT_DEL)
    });
    let sent = keys(&guest);
    let partial = &sent[short.len()..sent.len() - CTRL_ALT_DEL.len()];
    assert!(!partial.is_empty() && partial.len() < long.len() * 2);
    assert!(
        partial
            .chunks(2)
            .all(|pair| pair == [(0x61, true), (0x61, false)])
    );
}

#[test]
fn clipboard_transfers_are_manual_and_show_separate_times() {
    let (mut rt, provider, network) = console_lab();
    let guest = open_guest(&mut rt, &provider, &network, "agentbox");
    let board = rune::clipboard::memory();
    rt.use_clipboard(&board);
    let sent = || {
        guest
            .events()
            .into_iter()
            .filter_map(|event| match event {
                Received::Clipboard { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    rt.click("console-clipboard-more");
    assert!(states(&rt, "clipboard-copy").contains(&"disabled".into()));
    for key in ["clipboard-last-sent", "clipboard-last-received"] {
        assert_eq!(shown_text(&rt, key).as_deref(), Some("Never"));
    }
    rt.click("clipboard-send");
    rt.wait_for("empty clipboard feedback", |ui| {
        super::shows(ui, "Couldn’t send clipboard text")
    });
    assert!(sent().is_empty());

    board.set_text("local text");
    rt.click("console-clipboard-more");
    assert_eq!(
        shown_text(&rt, "clipboard-last-sent").as_deref(),
        Some("Never")
    );
    rt.click("clipboard-send");
    rt.wait_for("clipboard text at the guest", |ui| {
        sent() == ["local text"] && super::shows(ui, "Clipboard text sent")
    });
    assert_eq!(rt.presented_focus_key(), Some("console"));
    rt.click("console-clipboard-more");
    assert_ne!(shown_text(&rt, "clipboard-last-sent").unwrap(), "Never");
    assert_eq!(
        shown_text(&rt, "clipboard-last-received").as_deref(),
        Some("Never")
    );

    guest.send_clipboard("guest text");
    rt.wait_for("new clipboard text", |ui| {
        ui.find("clipboard-unread").is_some()
    });
    assert_ne!(shown_text(&rt, "clipboard-last-received").unwrap(), "Never");
    assert!(!super::shows(&rt, "guest text"));
    assert_eq!(board.text().unwrap().as_str(), "local text");
    board.fail_writes(Some("busy"));
    rt.click("clipboard-copy");
    rt.wait_for("copy failure", |ui| {
        super::shows(ui, "Couldn’t copy from guest")
    });
    assert!(rt.find("clipboard-unread").is_some());
    board.fail_writes(None);
    rt.click("console-clipboard-more");
    rt.click("clipboard-copy");
    rt.wait_for("successful copy", |ui| {
        ui.find("clipboard-unread").is_none()
    });
    assert_eq!(board.text().unwrap().as_str(), "guest text");
    assert_eq!(sent(), ["local text"]);
    rt.click("console-clipboard-more");
    rt.click("clipboard-type");
    assert!(rt.find("type-text-input").is_some());
}

#[test]
fn clipboard_follows_the_guest_to_its_popout() {
    let (mut rt, provider, network) = console_lab();
    let first = open_guest(&mut rt, &provider, &network, "agentbox");
    first.send_clipboard("first guest");
    rt.wait_for("text from the first guest", |ui| {
        ui.find("clipboard-unread").is_some()
    });
    rt.click("console-pop-out");
    let second = open_guest(&mut rt, &provider, &network, "ubuntu-26");
    assert!(rt.find("clipboard-unread").is_none());
    let board = rune::clipboard::memory();
    rt.with_window("console-popout-0", |w| {
        w.use_clipboard(&board);
        w.frame(0.0);
        assert!(w.find("clipboard-unread").is_some());
        w.click("console-clipboard-more");
        w.click("clipboard-copy");
        w.frame(0.0);
        assert_eq!(board.text().unwrap().as_str(), "first guest");
        board.set_text("to the pop-out");
        w.click("console-clipboard-more");
        w.click("clipboard-send");
        w.frame(0.0);
    })
    .expect("pop-out");
    rt.wait_for("text at the popped-out console", |_| {
        first
            .events()
            .iter()
            .any(|e| matches!(e, Received::Clipboard { text } if text == "to the pop-out"))
    });
    assert!(
        !second
            .events()
            .iter()
            .any(|e| matches!(e, Received::Clipboard { .. }))
    );
}

#[test]
fn keeps_a_guest_resolution_until_fit_is_reenabled_and_explains_a_guest_limit() {
    let (mut rt, provider, network) = console_lab();
    let guest = open_guest(&mut rt, &provider, &network, "agentbox");
    let sizes = || {
        guest
            .events()
            .into_iter()
            .filter_map(|event| match event {
                Received::DesktopSize { width, height } => Some((width, height)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let resolution = |ui: &Runtime<State>| shown_text(ui, "stats/size");
    rt.wait_for("the guest to fit the window", |ui| {
        resolution(ui).is_some_and(|size| size != "640 × 400") && !sizes().is_empty()
    });
    let before = resolution(&rt).unwrap();
    let initial_requests = sizes();
    rt.click("console-view-more");
    assert!(states(&rt, "console-fit-toggle").contains(&"checked".into()));
    rt.click("console-fit-toggle");
    rt.set_viewport((1500.0, 900.0), 1.0);
    crate::testing::busy(&mut rt, (FIT_SETTLE * 2).as_secs_f64(), |_| {});
    assert_eq!(resolution(&rt).as_deref(), Some(before.as_str()));
    assert_eq!(sizes(), initial_requests);

    let &(width, height) = initial_requests.last().unwrap();
    guest.cap_size(width, height);
    rt.click("console-view-more");
    assert!(!states(&rt, "console-fit-toggle").contains(&"checked".into()));
    rt.click("console-fit-toggle");
    rt.wait_for("the guest resolution hint", |ui| {
        ui.find("console-fit-hint").is_some()
    });
    assert!(
        sizes()
            .last()
            .is_some_and(|&(w, h)| w > width || h > height)
    );
    assert_eq!(resolution(&rt).as_deref(), Some(before.as_str()));
    rt.click("console-fit-hide");
    assert!(rt.find("console-fit-hint").is_none());

    guest.cap_size(1800, 1200);
    rt.set_viewport((1450.0, 850.0), 1.0);
    rt.wait_for("the guest to fit again", |ui| {
        resolution(ui).is_some_and(|size| size != before)
    });
    let ([_, _, width, height], _) = rt.presented("console").expect("the console area");
    assert_eq!(sizes().last(), Some(&(width as u16, height as u16)));
}

/// The toolbar's menus close themselves: picking an action closes its menu and gives the guest
/// its keys back, a checked option keeps the menu open, and Escape closes it.
#[test]
fn toolbar_menus_close_on_a_pick_or_escape() {
    use crate::Popup::ConsoleMenu;
    use crate::console::{Place, ToolMenu};
    let (mut rt, provider, network) = console_lab();
    open_guest(&mut rt, &provider, &network, "agentbox");
    let open = |rt: &Rt| rt.state.ui.menu.which().cloned();

    rt.click("console-view-more");
    assert_eq!(open(&rt), Some(ConsoleMenu(Place::Main, ToolMenu::View)));
    rt.click("console-stats-toggle");
    assert_eq!(open(&rt), None, "a pick closes the menu");
    rt.wait_for("the guest's focus", |ui| {
        ui.presented_focus_key() == Some("console")
    });

    rt.click("console-capture-more");
    rt.click("console-capture/pointer");
    let capture = Some(ConsoleMenu(Place::Main, ToolMenu::Capture));
    assert_eq!(open(&rt), capture, "an option keeps it open");
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.0);
    assert_eq!(open(&rt), None);
    rt.wait_for("the guest's focus", |ui| {
        ui.presented_focus_key() == Some("console")
    });
}

/// The console's name sits in the middle of the toolbar where the controls leave it room, and
/// follows the keys where they don't. A long name truncates and never runs under a control.
#[test]
fn the_console_title_sits_in_the_middle_only_with_room() {
    let mut rt = rt(None, (1800.0, 900.0));
    crate::scenes::fill_console(&mut rt.state);
    rt.state.ui.inspector.set_open(true);
    let settle = |rt: &mut Rt| {
        for _ in 0..3 {
            rt.settle_all();
            rt.frame(1.0 / 60.0);
        }
    };
    settle(&mut rt);
    let rect = |rt: &Rt, key: &str| rt.presented(key).expect(key).0;
    let title = |rt: &Rt| {
        let all = rt.elements().into_iter();
        all.filter(|e| !e.exiting)
            .find(|e| e.key.as_deref() == Some("console-title"))
            .expect("the title")
    };
    // Clear of the keys on its left and the view's controls on its right.
    let clear = |rt: &Rt| {
        let [x, _, w, _] = title(rt).rect;
        let [kx, _, kw, _] = rect(rt, "console-keys-more");
        let [cx, ..] = rect(rt, "console-capture-controls");
        let [bx, _, bw, _] = rect(rt, "toolbar");
        let [ix, _, iw, _] = rect(rt, "inspector-toggle");
        assert!(x >= kx + kw && x + w <= cx, "between the controls");
        assert!(ix + iw <= bx + bw + 0.5, "every control in the band");
        (x + w / 2.0, bx + bw / 2.0, kx + kw)
    };

    let (middle, band, _) = clear(&rt);
    assert!(
        (middle - band).abs() <= 1.0,
        "in the middle: {middle} of {band}"
    );
    assert!(!title(&rt).text_cut);

    rt.state.ui.console.as_mut().unwrap().name =
        format!("{}07", "nightly-windows-build-agent-".repeat(5));
    settle(&mut rt);
    clear(&rt);
    assert!(title(&rt).text_cut, "a long name truncates");

    rt.set_viewport((900.0, 520.0), 1.0);
    settle(&mut rt);
    let (middle, band, keys) = clear(&rt);
    assert!(middle < band, "short of the middle");
    assert!(title(&rt).rect[0] <= keys + 16.0, "after the keys");
    assert!(title(&rt).text_cut);
}

fn physical(key: PhysicalKeyCode, mods: Mods, pressed: bool) -> PhysicalInput {
    PhysicalInput::Key {
        key,
        mods,
        pressed,
        repeat: false,
        text: None,
        consumed_mods: Default::default(),
    }
}

fn shortcut(
    window: &mut Runtime<State>,
    key: PhysicalKeyCode,
    logical: Key,
    mods: Mods,
    fallback: KeyFallback,
) {
    let text = match &logical {
        Key::Text(value) => value.chars().next(),
        Key::Command(c) => Some(*c),
        _ => None,
    };
    window.physical_key_input_with_fallback(
        physical(key, mods, true),
        KeyEvent { key: logical, mods },
        text,
        fallback,
    );
    window.physical_input(physical(key, mods, false));
    window.frame(0.0);
}

#[test]
fn sends_keys_to_the_right_guest_and_respects_the_pop_out_shortcut_setting() {
    let (mut rt, provider, network) = console_lab();
    let first = open_guest(&mut rt, &provider, &network, "agentbox");
    rt.click("console-pop-out");
    let second = open_guest(&mut rt, &provider, &network, "ubuntu-26");
    rt.click("console-view-more");
    assert!(!states(&rt, "console-all-keys-toggle").contains(&"checked".into()));
    rt.click("console-all-keys-toggle");
    rt.click("console-pop-out");
    assert_eq!(
        rt.shared_window_keys(),
        ["console-popout-0", "console-popout-1"]
    );

    let alt = Mods {
        alt: true,
        ..Mods::default()
    };
    let cmd = Mods {
        logo: true,
        cmd: cfg!(target_os = "macos"),
        ..Mods::default()
    };
    rt.with_window("console-popout-1", |window| {
        window.frame(0.0);
        window.frame(0.0);
        assert_eq!(window.presented_focus_key(), Some("console"));
        window.click("console-view-more");
        assert!(states(window, "console-all-keys-toggle").contains(&"checked".into()));
        window.click("console-all-keys-toggle");
        for pressed in [true, false] {
            window.physical_input(physical(PhysicalKeyCode::Tab, Mods::default(), pressed));
        }
        window.physical_input(physical(PhysicalKeyCode::AltLeft, alt, true));
        for pressed in [true, false] {
            window.physical_input(physical(PhysicalKeyCode::KeyN, alt, pressed));
        }
        // Let the window handle Alt+Space while Alt is still held in the guest.
        shortcut(
            window,
            PhysicalKeyCode::Space,
            Key::Text(" ".into()),
            alt,
            KeyFallback::WindowMenu,
        );
        assert_eq!(window.presented_focus_key(), Some("console"));
    })
    .expect("the second pop-out");
    let forwarded = [
        (0xff09, true),
        (0xff09, false),
        (0xffe9, true),
        (0x6e, true),
        (0x6e, false),
        (0xffe9, false),
    ];
    rt.wait_for(
        "Tab, Alt+N and the released Alt at the second guest",
        |_| keys(&second).len() >= forwarded.len(),
    );
    assert_eq!(keys(&second), forwarded);
    assert!(keys(&first).is_empty());

    rt.with_window("console-popout-1", |window| {
        window.click("console-view-more");
        assert!(!states(window, "console-all-keys-toggle").contains(&"checked".into()));
        window.click("console-all-keys-toggle");
        shortcut(
            window,
            PhysicalKeyCode::KeyW,
            Key::Command('w'),
            cmd,
            KeyFallback::Close,
        );
        shortcut(
            window,
            PhysicalKeyCode::Space,
            Key::Text(" ".into()),
            alt,
            KeyFallback::WindowMenu,
        );
    })
    .expect("the second pop-out");
    rt.wait_for(
        "the close and window menu shortcuts at the second guest",
        |_| keys(&second).len() >= forwarded.len() + 4,
    );
    assert_eq!(
        &keys(&second)[forwarded.len()..],
        &[(0x77, true), (0x77, false), (0x20, true), (0x20, false)]
    );
    assert_eq!(
        rt.shared_window_keys(),
        ["console-popout-0", "console-popout-1"]
    );
    assert!(keys(&first).is_empty());

    rt.with_window("console-popout-1", |window| {
        window.click("console-view-more");
        assert!(states(window, "console-all-keys-toggle").contains(&"checked".into()));
        window.click("console-all-keys-toggle");
        shortcut(
            window,
            PhysicalKeyCode::KeyW,
            Key::Command('w'),
            cmd,
            KeyFallback::Close,
        );
    })
    .expect("the second pop-out");
    assert_eq!(rt.shared_window_keys(), ["console-popout-0"]);
    rt.wait_for("the second guest's connection to close", |_| {
        second.disconnects() == 1
    });
    rt.with_window("console-popout-0", |window| window.click("console-cad"))
        .expect("the first pop-out");
    rt.wait_for("the first guest still responds", |_| {
        keys(&first).len() >= CTRL_ALT_DEL.len()
    });
    assert_eq!(keys(&first), CTRL_ALT_DEL);
    assert_eq!(keys(&second).len(), forwarded.len() + 4);
}

#[test]
fn opens_the_running_vms_console_and_retries_with_a_fresh_connection() {
    let engine = Engine::new();
    let mock = MockProvider::demo(ConnectionId::new());
    let vms = futures::executor::block_on(mock.list_vms(false)).unwrap();
    let reference = |name: &str| &vms.iter().find(|vm| vm.name == name).unwrap().r#ref;
    let running = reference("agentbox");
    let stopped = reference("pve-test");

    let network = engine.runtime_handle();
    let failed = network
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr = failed.local_addr().unwrap();
    network.spawn(async move {
        let (tcp, _) = failed.accept().await.unwrap();
        let mut socket =
            tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut response: Response| {
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", HeaderValue::from_static("binary"));
                Ok(response)
            })
            .await
            .unwrap();
        socket
            .send(Message::binary(b"HTTP/1.1 400".as_slice()))
            .await
            .unwrap();
    });
    mock.set_console_endpoint(
        running,
        ConsoleEndpoint::Vnc {
            url: format!("ws://{addr}/").into(),
            password: None,
            headers: Vec::new(),
            tls: Trust::WebPki,
        },
    );

    engine.add_provider(mock.clone());
    let mut rt = rt(Some(engine), SIZE);
    let stopped = row_key(stopped);
    rt.wait_for("the VM inventory", |ui| ui.find(&stopped).is_some());
    rt.click(&stopped);
    rt.key(KeyEvent::from(Key::Enter));
    assert_eq!(shown_text(&rt, "details-name").as_deref(), Some("pve-test"));
    assert!(rt.find("guest-thumb").is_none());

    rt.click(&row_key(running));
    rt.wait_for("the running VM's thumbnail", |ui| {
        ui.elements().iter().any(|el| {
            !el.exiting
                && el.key.as_deref() == Some("guest-thumb")
                && el.label.as_deref() == Some("Open console")
        }) && ui.find("guest-thumb-loading").is_none()
    });
    rt.click("guest-thumb");
    rt.wait_for("a visible Retry action", |ui| {
        ui.find("console-retry").is_some()
    });
    assert!(
        shown_text(&rt, "console-problem-detail")
            .unwrap()
            .contains("The console sent data baud can't read.")
    );

    let (endpoint, peer) = fake_console::serve_recorded(&network, 640, 480);
    mock.set_console_endpoint(running, endpoint);
    rt.click("console-retry");
    rt.wait_for("the live console and its stats", |ui| {
        ui.find("console").is_some() && ui.find("stats/fps").is_some()
    });
    assert_eq!(peer.connections(), 1);
    rt.click("console-pop-out");
    rt.with_window("console-popout-0", |window| {
        window.frame(0.0);
        assert!(window.find("console").is_some());
        window.click("console-cad");
    })
    .expect("the pop-out");
    rt.wait_for("Ctrl+Alt+Del at the guest", |_| {
        keys(&peer).len() >= CTRL_ALT_DEL.len()
    });
    assert_eq!(keys(&peer), CTRL_ALT_DEL);

    rt.with_window("console-popout-0", |window| window.click("console-pip"))
        .expect("the pop-out");
    rt.with_window("console-pip-1", |window| {
        window.frame(0.0);
        let (x, y) = window.find("pip-screen").expect("the picture");
        window.pointer_move(x, y);
        window.pointer_down(x, y);
        // Pressing the picture moves the window: at once, or on Linux once the pointer moves.
        let mut drag = window.take_titlebar_action();
        if drag.is_none() {
            window.pointer_move(x + 10.0, y);
            drag = window.take_titlebar_action();
        }
        assert_eq!(
            drag,
            Some(rune::TitlebarAction::Drag),
            "the picture moves the PiP"
        );
        window.pointer_up(x, y);
        window.key(KeyEvent::from(Key::Enter));
        window.frame(0.0);
        window.click("pip-to-main");
    })
    .expect("the picture-in-picture window");

    rt.wait_for("the console back in the main window", |ui| {
        ui.find("console").is_some()
    });
    rt.click("console-cad");
    rt.wait_for("the second chord at the guest", |_| {
        keys(&peer).len() >= 2 * CTRL_ALT_DEL.len()
    });
    assert_eq!(
        keys(&peer),
        [CTRL_ALT_DEL, CTRL_ALT_DEL].concat(),
        "PiP sent no keys"
    );
    assert_eq!(peer.connections(), 1, "moving preserves the connection");
    rt.click("console-pop-out");
    assert!(rt.request_close_window("console-popout-2"));
    assert!(rt.find("machines").is_some());
}

/// An agent's console opens in a pop-out of its own, and the owner's console stays theirs.
/// While the agent's batch runs, the pop-out's toolbar marks it, and the owner's press there
/// takes the console back: the batch stops before its next action, and so does its typing.
#[test]
fn an_agent_works_in_a_pop_out_until_the_owner_takes_over() {
    let mut lab = lab(Mode::Full, (1024, 768));
    let mock = lab.mock.clone();
    let ubuntu = super::select_vm(lab.rt(), &*mock, "ubuntu-26");
    let (endpoint, owners) = fake_console::serve_recorded(lab.fake.handle(), 640, 400);
    mock.set_console_endpoint(&ubuntu, endpoint);
    lab.rt().key(KeyEvent::from(Key::Enter));
    let title = |ui: &rune::Runtime<crate::State>| shown_text(ui, "console-title");
    lab.rt().wait_for("the owner's console", |ui| {
        title(ui).as_deref() == Some("ubuntu-26 — console")
    });

    let (looked, _) = acted(&lab.call("console_screenshot", json!({"vm": "agentbox"})));
    assert_eq!(looked["screen"], "1024x768");
    let rt = lab.rt();
    assert_eq!(rt.shared_window_keys(), ["console-popout-0"]);
    let shows = |w: &mut rune::Runtime<crate::State>| {
        w.frame(0.0);
        w.find("console").is_some()
    };
    assert_eq!(rt.with_window("console-popout-0", shows), Some(true));
    rt.frame(0.0);
    assert_eq!(title(rt).as_deref(), Some("ubuntu-26 — console"));
    // A console already open is the one an agent uses: no other window or connection.
    let (looked, _) = acted(&lab.call("console_screenshot", json!({"vm": "ubuntu-26"})));
    assert_eq!(looked["screen"], "640x400");
    assert_eq!(lab.rt().shared_window_keys(), ["console-popout-0"]);
    assert_eq!(owners.connections(), 1);

    let mark = |w: &mut rune::Runtime<crate::State>| {
        w.frame(0.0);
        w.find("console-agent").is_some()
    };
    let actions = json!([{"action": "wait", "duration": 5}, {"action": "left_click"}]);
    let args = json!({"vm": "agentbox", "screen": "1024x768", "actions": actions});
    let call = lab.start("console_act", args);
    let mut pressed = false;
    let result = lab.finish(call, |lab| {
        let rt = lab.rt();
        if !pressed && rt.with_window("console-popout-0", mark) == Some(true) {
            let cad = |w: &mut rune::Runtime<crate::State>| w.click("console-cad");
            rt.with_window("console-popout-0", cad)
                .expect("the pop-out");
            pressed = true;
        }
    });
    assert!(pressed, "the pop-out marked the batch");
    let (done, png) = acted(&result);
    let took = json!({"index": 0, "error": "The owner took over the console."});
    assert_eq!(
        (&done["failed"], done["not_run"].as_u64()),
        (&took, Some(1))
    );
    assert!(png.is_some(), "the agent still sees the screen");
    assert!(presses(&lab.guest).is_empty(), "the click wasn't sent");
    let marked = lab.rt().with_window("console-popout-0", mark);
    assert_eq!(marked, Some(false), "the mark goes with the batch");

    let text = "the quick brown fox jumps over the lazy dog";
    let actions = json!([{"action": "type", "text": text}]);
    let args = json!({"vm": "agentbox", "screen": "1024x768", "actions": actions, "settle_ms": 0});
    let before = keys(&lab.guest).len();
    let call = lab.start("console_act", args);
    let mut pressed = false;
    let result = lab.finish(call, |lab| {
        if !pressed && keys(&lab.guest).len() > before + 6 {
            let cad = |w: &mut rune::Runtime<crate::State>| {
                w.frame(0.0);
                w.click("console-cad");
            };
            lab.rt()
                .with_window("console-popout-0", cad)
                .expect("the pop-out");
            pressed = true;
        }
    });
    let (done, _) = acted(&result);
    assert_eq!(done["failed"]["error"], "The owner took over the console.");
    let_go(&lab.guest);
    let typed = keys(&lab.guest).len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(keys(&lab.guest).len(), typed, "no more keys come");
    assert!(typed < before + 6 + text.len(), "it stopped early");
}
