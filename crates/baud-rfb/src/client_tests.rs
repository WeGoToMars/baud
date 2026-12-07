//! Synthetic server streams modelled after recorded VMware MKS and RFB sessions.

use super::*;
use crate::input::buttons;

/// ServerInit for a `w` × `h` screen named `name`.
pub(crate) fn server_init(w: u16, h: u16, name: &str) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend(w.to_be_bytes());
    m.extend(h.to_be_bytes());
    m.extend(PIXEL_FORMAT);
    m.extend((name.len() as u32).to_be_bytes());
    m.extend(name.as_bytes());
    m
}

/// A rectangle header: position, size and encoding.
pub(crate) fn rect(x: u16, y: u16, w: u16, h: u16, e: i32) -> Vec<u8> {
    let mut m = Vec::new();
    for v in [x, y, w, h] {
        m.extend(v.to_be_bytes());
    }
    m.extend(e.to_be_bytes());
    m
}

fn fbu(flags: u8, rects: &[Vec<u8>]) -> Vec<u8> {
    let mut m = vec![0, flags];
    m.extend((rects.len() as u16).to_be_bytes());
    rects.iter().for_each(|r| m.extend(r));
    m
}

/// The VCD proxy's handshake: RFB 3.8, security None, then ServerInit.
fn vmware_handshake() -> Vec<u8> {
    let mut s = b"RFB 003.008\n".to_vec();
    s.extend([1, 1]);
    s.extend([0, 0, 0, 0]);
    s.extend(server_init(1280, 800, "guest-x"));
    s
}

/// The first update as the proxy sends it: cursor, cursor state, key repeat, LEDs, then pixels
/// (TightPNG fill), then the capability flags. Flag byte 0x43.
fn vmware_first_update() -> Vec<u8> {
    let mut cursor = rect(0, 0, 1, 1, vmware::WMV_CURSOR);
    cursor.extend([1, 3, 0, 0, 0, 0]);
    let mut state = rect(0, 0, 0, 0, vmware::WMV_CURSOR_STATE);
    state.extend([0, 2]);
    let mut repeat = rect(0, 0, 0, 0, vmware::WMV_KEY_REPEAT);
    repeat.extend([0, 1, 0, 0, 0x82, 0x35, 0, 3, 0xd0, 0x90]);
    let mut leds = rect(0, 0, 0, 0, vmware::WMV_LEDS);
    leds.extend([0, 0, 0, 2]);
    let mut fill = rect(0, 0, 1280, 16, enc::TIGHT_PNG);
    fill.extend([0x80, 0x11, 0x22, 0x33]);
    let mut caps = rect(0, 0, 0, 0, vmware::WMV_CAPS64);
    caps.extend([0x58, 0, 0, 0, 0xfb, 0x08, 0, 0]);
    fbu(0x43, &[cursor, state, repeat, leds, fill, caps])
}

fn drain(c: &mut RfbClient) -> Vec<Vec<u8>> {
    std::iter::from_fn(|| c.poll_transmit()).collect()
}

fn events(c: &mut RfbClient) -> Vec<RfbEvent> {
    std::iter::from_fn(|| c.poll_event()).collect()
}

fn vmware_client(input: InputPolicy) -> RfbClient {
    let mut c = RfbClient::new(RfbConfig {
        input,
        ..RfbConfig::new(Dialect::Vmware)
    });
    c.receive(&vmware_handshake()).unwrap();
    c.receive(&vmware_first_update()).unwrap();
    drain(&mut c);
    events(&mut c);
    c.take_frame();
    c
}

#[test]
fn vmware_handshake_and_setup_messages() {
    let mut c = RfbClient::new(RfbConfig::new(Dialect::Vmware));
    c.receive(&vmware_handshake()).unwrap();
    let out = drain(&mut c);
    assert_eq!(out[0], b"RFB 003.008\n");
    assert_eq!(out[1], [1], "security None");
    assert_eq!(out[2], [1], "ClientInit shared");
    // Same pixel format as ours, so no SetPixelFormat: SetEncodings comes next, twice. The first
    // adds WMVz, which unlocks resolution requests; the second drops it again.
    let encodings = |m: &[u8]| -> Vec<i32> {
        assert_eq!(m[0], 2);
        m[4..]
            .chunks(4)
            .map(|b| i32::from_be_bytes(b.try_into().unwrap()))
            .collect()
    };
    let (first, encs) = (encodings(&out[3]), encodings(&out[4]));
    assert_eq!(first, [&[vmware::WMV_CAPS], &encs[..]].concat());
    assert!(
        encs.contains(&enc::TIGHT_PNG) && encs.contains(&enc::JPEG_QUALITY_9),
        "mandatory for the proxy"
    );
    assert!(!encs.contains(&vmware::WMV_CAPS), "WMVz stays off");
    assert_eq!(
        out[5],
        [3, 0, 0, 0, 0, 0, 0x05, 0x00, 0x03, 0x20],
        "one full update request"
    );
    assert_eq!(out.len(), 6);
    assert_eq!(
        events(&mut c),
        [RfbEvent::Connected {
            width: 1280,
            height: 800,
            name: "guest-x".into()
        }]
    );
    assert!(c.is_ready());
}

#[test]
fn vmware_update_is_decoded_and_acked_with_its_flag_byte() {
    let mut c = RfbClient::new(RfbConfig::new(Dialect::Vmware));
    c.receive(&vmware_handshake()).unwrap();
    drain(&mut c);
    events(&mut c);
    c.receive(&vmware_first_update()).unwrap();
    assert_eq!(
        drain(&mut c),
        [vec![0x7f, 0x04, 0x00, 0x08, 0x43, 0x00, 0x00, 0x14]]
    );
    assert_eq!(
        c.framebuffer().pixel(1279, 15),
        Some([0x11, 0x22, 0x33, 255])
    );
    assert_eq!(c.framebuffer().pixel(0, 16), Some([0, 0, 0, 255]));
    assert_eq!(c.take_frame(), Some(vec![Rect::new(0, 0, 1280, 16)]));
    assert_eq!(c.take_frame(), None, "taken");
    // The cursor image is skipped; WMVe 0002 is an absolute pointer.
    assert_eq!(
        events(&mut c),
        [RfbEvent::AbsolutePointer(true), RfbEvent::Leds(2)]
    );
}

#[test]
fn byte_at_a_time_gives_the_same_result() {
    let mut stream = vmware_handshake();
    stream.extend([0x7f, 0x00, 0x00, 0x08, 0x02, 0x10, 0x20, 0xbf]); // server hello, skipped
    stream.extend(vmware_first_update());
    let mut whole = RfbClient::new(RfbConfig::new(Dialect::Vmware));
    whole.receive(&stream).unwrap();
    let mut bytewise = RfbClient::new(RfbConfig::new(Dialect::Vmware));
    for b in &stream {
        bytewise.receive(std::slice::from_ref(b)).unwrap();
    }
    assert_eq!(drain(&mut whole), drain(&mut bytewise));
    assert_eq!(events(&mut whole), events(&mut bytewise));
    assert_eq!(whole.framebuffer().rgba(), bytewise.framebuffer().rgba());
}

#[test]
fn unknown_vmware_rect_fails_with_its_name() {
    let mut c = vmware_client(InputPolicy::ViewOnly);
    let err = c
        .receive(&fbu(0x43, &[rect(0, 0, 0, 0, 0x574d_567e)]))
        .unwrap_err();
    assert!(err.to_string().contains("WMV\\x7e"), "{err}");
    assert_eq!(c.receive(&[]).unwrap_err(), err, "errors stick");
}

#[test]
fn view_only_sends_nothing() {
    let mut c = vmware_client(InputPolicy::ViewOnly);
    assert!(!c.input(InputEvent::Pointer {
        x: 5,
        y: 5,
        buttons: 0
    }));
    assert!(!c.input(InputEvent::Key(KeyInput {
        scancode: Some(0x1e),
        keysym: Some(0x61),
        down: true
    })));
    assert!(!c.input(InputEvent::ReleaseKeys));
    assert!(drain(&mut c).is_empty());
}

#[test]
fn pointer_events_skip_repeats_and_clamp_to_the_screen() {
    let mut c = vmware_client(InputPolicy::Full);
    assert!(c.input(InputEvent::Pointer {
        x: 300,
        y: 200,
        buttons: buttons::LEFT
    }));
    assert_eq!(drain(&mut c), [vec![5, 1, 0x01, 0x2c, 0x00, 0xc8]]);
    // Same spot and buttons again: nothing new to say.
    assert!(!c.input(InputEvent::Pointer {
        x: 300,
        y: 200,
        buttons: buttons::LEFT
    }));
    // Off-screen positions clamp to the last pixel.
    c.input(InputEvent::Pointer {
        x: 9999,
        y: 9999,
        buttons: 0,
    });
    assert_eq!(drain(&mut c), [vec![5, 0, 0x04, 0xff, 0x03, 0x1f]]);
}

/// A guest without VMware's mouse driver (`WMVe` 0000, e.g. Windows Setup) gets the pointer as
/// relative motion (`7f 02`, absolute flag clear): moves as deltas with the buttons held,
/// positions only for their buttons and wheels (up and right +1), and nothing for a move without
/// a change.
#[test]
fn a_guest_without_an_absolute_pointer_gets_relative_motion() {
    let mut c = vmware_client(InputPolicy::Full);
    assert!(
        !c.input(InputEvent::Motion { dx: 5, dy: 5 }),
        "absolute guest"
    );
    let mut state = rect(0, 0, 0, 0, vmware::WMV_CURSOR_STATE);
    state.extend([0, 0]);
    c.receive(&fbu(0, &[state])).unwrap();
    drain(&mut c);
    assert_eq!(events(&mut c), [RfbEvent::AbsolutePointer(false)]);
    let at = |buttons| InputEvent::Pointer {
        x: 600,
        y: 400,
        buttons,
    };
    assert!(!c.input(at(0)), "a hover moves nothing");
    c.input(at(buttons::RIGHT));
    c.input(InputEvent::Motion { dx: -3, dy: 300 });
    c.input(at(0));
    for notch in [
        buttons::WHEEL_UP,
        buttons::WHEEL_DOWN,
        buttons::WHEEL_LEFT,
        buttons::WHEEL_RIGHT,
    ] {
        c.input(at(notch));
        assert!(!c.input(at(0)), "the wheel's release");
    }
    let head = [0x7f, 0x02, 0x00, 0x13, 0x00];
    let msg = |dx: i32, dy: i32, b: u32, wheels: [u8; 2]| {
        [
            &head[..],
            &dx.to_be_bytes(),
            &dy.to_be_bytes(),
            &b.to_be_bytes(),
            &wheels,
        ]
        .concat()
    };
    assert_eq!(
        drain(&mut c),
        [
            msg(0, 0, 2, [0, 0]),
            msg(-3, 300, 2, [0, 0]),
            msg(0, 0, 0, [0, 0]),
            msg(0, 0, 0, [1, 0]),
            msg(0, 0, 0, [0xff, 0]),
            msg(0, 0, 0, [0, 0xff]),
            msg(0, 0, 0, [0, 1]),
        ]
    );
}

fn key(scancode: u16, down: bool) -> InputEvent {
    InputEvent::Key(KeyInput {
        scancode: Some(scancode),
        keysym: None,
        down,
    })
}

/// The VMware key messages queued, as (scancode, down).
fn sent_keys(c: &mut RfbClient) -> Vec<(u16, bool)> {
    drain(c)
        .iter()
        .map(|m| (u16::from_be_bytes([m[4], m[5]]), m[6] != 0))
        .collect()
}

/// ⌘ is the guest's Windows key, but only in a chord: ⌘Tab and ⌘Space switch apps on the Mac,
/// and a lone Windows-key tap would open the guest's Start menu.
#[test]
fn the_windows_key_goes_only_with_another_key() {
    const WIN: u16 = 0x15b;
    const R: u16 = 0x13;
    let mut c = vmware_client(InputPolicy::Full);
    // ⌘Tab: macOS takes the Tab, and the window loses focus.
    c.input(key(WIN, true));
    c.input(InputEvent::ReleaseKeys);
    c.input(key(WIN, false));
    // A tap.
    c.input(key(WIN, true));
    c.input(key(WIN, false));
    assert_eq!(sent_keys(&mut c), []);
    // ⌘R is Win+R.
    for (k, down) in [(WIN, true), (R, true), (R, false), (WIN, false)] {
        c.input(key(k, down));
    }
    assert_eq!(
        drain(&mut c),
        [
            vec![0x7f, 0x00, 0x00, 0x08, 0x01, 0x5b, 0x01, 0x00],
            vec![0x7f, 0x00, 0x00, 0x08, 0x00, 0x13, 0x01, 0x00],
            vec![0x7f, 0x00, 0x00, 0x08, 0x00, 0x13, 0x00, 0x00],
            // Captured release of the left Windows key.
            vec![0x7f, 0x00, 0x00, 0x08, 0x01, 0x5b, 0x00, 0x00],
        ]
    );
}

/// Losing focus lets go of exactly the keys the guest holds, the last pressed first.
#[test]
fn releasing_lets_go_of_every_held_key() {
    const SHIFT: u16 = 0x2a;
    const A: u16 = 0x1e;
    const UP: u16 = 0x148;
    let mut c = vmware_client(InputPolicy::Full);
    for k in [SHIFT, A, UP] {
        c.input(key(k, true));
    }
    c.input(key(UP, false));
    drain(&mut c);
    c.input(InputEvent::ReleaseKeys);
    assert_eq!(sent_keys(&mut c), [(A, false), (SHIFT, false)]);
    // Nothing is held now: no more releases, not even for a key let go of late.
    c.input(InputEvent::ReleaseKeys);
    c.input(key(A, false));
    assert_eq!(sent_keys(&mut c), []);
}

// ---- standard / QEMU

/// The proxy's answer to WMVz, seen in every session: `7f 00`, length 8, `021020bf`.
const VMWARE_CAPS: [u8; 8] = [0x7f, 0x00, 0x00, 0x08, 0x02, 0x10, 0x20, 0xbf];

#[test]
fn vmware_guest_size_waits_for_the_capability_message() {
    let mut c = vmware_client(InputPolicy::Full);
    assert!(!c.can_resize_guest());
    // Asked early (the window laid out before the server spoke): held, not sent. A 7f 05
    // before the capability message makes the proxy close the connection.
    assert!(c.request_guest_size(1152, 864));
    assert!(drain(&mut c).is_empty());
    c.receive(&VMWARE_CAPS).unwrap();
    assert_eq!(events(&mut c), [RfbEvent::GuestResizable(true)]);
    assert_eq!(
        drain(&mut c),
        [vec![0x7f, 0x05, 0x00, 0x08, 0x04, 0x80, 0x03, 0x60]]
    );
    assert!(c.can_resize_guest());

    // The guest switched: a DesktopSize. Asking for the size it has sends nothing.
    c.receive(&fbu(0x43, &[rect(0, 0, 1152, 864, enc::DESKTOP_SIZE)]))
        .unwrap();
    assert!(events(&mut c).contains(&RfbEvent::Resized {
        width: 1152,
        height: 864
    }));
    drain(&mut c);
    assert!(!c.request_guest_size(1152, 864));
    assert!(drain(&mut c).is_empty());
    assert!(c.request_guest_size(1280, 800));
    assert_eq!(
        drain(&mut c),
        [vec![0x7f, 0x05, 0x00, 0x08, 0x05, 0x00, 0x03, 0x20]]
    );
    // A second capability message (none seen, but harmless) doesn't announce it again.
    c.receive(&VMWARE_CAPS).unwrap();
    assert!(events(&mut c).is_empty());
}

#[test]
fn guest_size_needs_full_input_and_a_sane_size() {
    let mut c = vmware_client(InputPolicy::ViewOnly);
    c.receive(&VMWARE_CAPS).unwrap();
    assert!(
        !c.request_guest_size(1024, 768),
        "view-only doesn't change the guest"
    );
    assert!(drain(&mut c).is_empty());
    let mut c = vmware_client(InputPolicy::Full);
    c.receive(&VMWARE_CAPS).unwrap();
    drain(&mut c);
    assert!(!c.request_guest_size(0, 768));
    assert!(!c.request_guest_size(u16::MAX, u16::MAX));
    assert!(drain(&mut c).is_empty());
}

#[test]
fn set_desktop_size_once_the_server_sends_extended_desktop_size() {
    let mut c = RfbClient::new(RfbConfig {
        input: InputPolicy::Full,
        ..RfbConfig::new(Dialect::Qemu)
    });
    let mut s = b"RFB 003.008\n".to_vec();
    s.extend([1, 1, 0, 0, 0, 0]);
    s.extend(server_init(800, 600, "q"));
    c.receive(&s).unwrap();
    drain(&mut c);
    events(&mut c);
    assert!(!c.can_resize_guest());

    // The server's layout: one screen, id 7, flags 0.
    let screen = |w: u16, h: u16| {
        let mut m = vec![1, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0];
        m.extend(w.to_be_bytes());
        m.extend(h.to_be_bytes());
        m.extend([0, 0, 0, 0]);
        m
    };
    let mut ext = rect(0, 0, 800, 600, enc::EXT_DESKTOP_SIZE);
    ext.extend(screen(800, 600));
    c.receive(&fbu(0, &[raw_fill(800, 600)])).unwrap();
    c.receive(&fbu(0, &[ext])).unwrap();
    let ev = events(&mut c);
    assert!(ev.contains(&RfbEvent::GuestResizable(true)));
    assert!(
        !ev.iter().any(|e| matches!(e, RfbEvent::Resized { .. })),
        "same size: not a resize"
    );
    assert_eq!(
        c.framebuffer().pixel(10, 10),
        Some([0x30, 0x20, 0x10, 255]),
        "the screen keeps its pixels"
    );
    drain(&mut c);

    assert!(c.request_guest_size(1024, 768));
    let want = vec![
        251, 0, 4, 0, 3, 0, 1, 0, 0, 0, 0, 7, 0, 0, 0, 0, 4, 0, 3, 0, 0, 0, 0, 0,
    ];
    assert_eq!(drain(&mut c), [want]);

    // Forwarded (status 4): the guest may still follow, so nothing changes.
    let mut maybe = rect(1, 4, 800, 600, enc::EXT_DESKTOP_SIZE);
    maybe.extend(screen(800, 600));
    c.receive(&fbu(0, &[maybe])).unwrap();
    assert_eq!(events(&mut c), []);
    assert!(c.can_resize_guest());
    drain(&mut c);

    // Refused (reason 1 = our request, status 3 = invalid layout, as QEMU's std VGA answers):
    // the size stays, and this guest isn't asked again.
    let mut no = rect(1, 3, 800, 600, enc::EXT_DESKTOP_SIZE);
    no.extend(screen(800, 600));
    c.receive(&fbu(0, &[no])).unwrap();
    assert_eq!(events(&mut c), [RfbEvent::GuestResizable(false)]);
    assert_eq!(
        (c.framebuffer().width(), c.framebuffer().height()),
        (800, 600)
    );
    assert!(!c.can_resize_guest());
    drain(&mut c);
    // Not even after the server announces its layout again.
    let mut again = rect(0, 0, 800, 600, enc::EXT_DESKTOP_SIZE);
    again.extend(screen(800, 600));
    c.receive(&fbu(0, &[again])).unwrap();
    assert!(!c.can_resize_guest());
    assert!(!c.request_guest_size(1024, 768));
    assert!(
        drain(&mut c).iter().all(|m| m[0] != 251),
        "no SetDesktopSize"
    );
}

/// A TightPNG fill of the whole `w` × `h` screen in R 0x30, G 0x20, B 0x10.
fn raw_fill(w: u16, h: u16) -> Vec<u8> {
    let mut r = rect(0, 0, w, h, enc::TIGHT_PNG);
    r.extend([0x80, 0x30, 0x20, 0x10]);
    r
}

fn vnc_password() -> Option<SecretString> {
    Some(SecretString::from("password"))
}

#[test]
fn vnc_auth_answers_the_challenge_then_runs_classic_requests() {
    let mut c = RfbClient::new(RfbConfig {
        password: Some(SecretString::from("password-and-more")),
        ..RfbConfig::new(Dialect::Qemu)
    });
    let mut s = b"RFB 003.008\n".to_vec();
    s.extend([2, 1, 2]); // None and VNC auth offered: we have a password, so VNC auth
    c.receive(&s).unwrap();
    assert_eq!(drain(&mut c), [b"RFB 003.008\n".to_vec(), vec![2]]);
    let challenge: [u8; 16] = core::array::from_fn(|i| i as u8);
    c.receive(&challenge).unwrap();
    assert_eq!(
        drain(&mut c),
        // OpenSSL DES ECB with the bit-reversed first eight password bytes.
        [vec![
            0xb8, 0x66, 0x92, 0x41, 0x25, 0xc8, 0xee, 0xbb, 0x9d, 0xeb, 0xc1, 0xdb, 0x61, 0xc5,
            0x38, 0xe2
        ]]
    );
    c.receive(&[0, 0, 0, 0]).unwrap();
    assert_eq!(drain(&mut c), [vec![1]]);
    c.receive(&server_init(4, 2, "VM 100")).unwrap();
    let out = drain(&mut c);
    assert_eq!(out[0][0], 0, "SetPixelFormat first");
    assert_eq!(&out[0][4..], PIXEL_FORMAT);
    let encs: Vec<i32> = out[1][4..]
        .chunks(4)
        .map(|b| i32::from_be_bytes(b.try_into().unwrap()))
        .collect();
    assert!(encs.contains(&enc::QEMU_EXT_KEY));
    assert_eq!(out[2], [3, 0, 0, 0, 0, 0, 0, 4, 0, 2]);

    // Raw (B, G, R, X) then CopyRect, then an incremental request.
    let mut raw = rect(0, 0, 2, 1, enc::RAW);
    raw.extend([3, 2, 1, 0, 6, 5, 4, 0]);
    let mut copy = rect(2, 1, 2, 1, enc::COPY_RECT);
    copy.extend([0, 0, 0, 0]);
    c.receive(&fbu(0, &[raw, copy])).unwrap();
    assert_eq!(c.framebuffer().pixel(1, 0), Some([4, 5, 6, 255]));
    assert_eq!(c.framebuffer().pixel(2, 1), Some([1, 2, 3, 255]));
    assert_eq!(
        c.take_frame(),
        Some(vec![Rect::new(0, 0, 2, 1), Rect::new(2, 1, 2, 1)]),
        "CopyRect changes where it copies to"
    );
    assert_eq!(drain(&mut c), [vec![3, 1, 0, 0, 0, 0, 0, 4, 0, 2]]);
}

#[test]
fn qemu_ext_key_after_server_acknowledges_it() {
    let mut c = RfbClient::new(RfbConfig {
        input: InputPolicy::Full,
        password: vnc_password(),
        ..RfbConfig::new(Dialect::Qemu)
    });
    let mut s = b"RFB 003.008\n".to_vec();
    s.extend([1, 2]);
    s.extend([0u8; 16]);
    s.extend([0, 0, 0, 0]);
    s.extend(server_init(640, 480, "q"));
    c.receive(&s).unwrap();
    drain(&mut c);
    let a = KeyInput {
        scancode: Some(0x1e),
        keysym: Some(0x61),
        down: true,
    };
    c.input(InputEvent::Key(a));
    assert_eq!(
        drain(&mut c),
        [vec![4, 1, 0, 0, 0, 0, 0, 0x61]],
        "plain KeyEvent until acknowledged"
    );
    let mut leds = rect(0, 0, 0, 0, enc::QEMU_LED_STATE);
    leds.push(4);
    c.receive(&fbu(0, &[rect(0, 0, 0, 0, enc::QEMU_EXT_KEY), leds]))
        .unwrap();
    assert!(events(&mut c).contains(&RfbEvent::Leds(4)));
    drain(&mut c);
    let up = KeyInput {
        scancode: Some(0x148),
        keysym: Some(0xff52),
        down: true,
    };
    c.input(InputEvent::Key(up));
    c.input(InputEvent::Key(KeyInput { down: false, ..up }));
    assert_eq!(
        drain(&mut c),
        [
            vec![255, 0, 0, 1, 0, 0, 0xff, 0x52, 0, 0, 0, 0xc8],
            vec![255, 0, 0, 0, 0, 0, 0xff, 0x52, 0, 0, 0, 0xc8]
        ]
    );
}

#[test]
fn password_required_but_missing() {
    let mut c = RfbClient::new(RfbConfig::new(Dialect::Qemu));
    let mut s = b"RFB 003.008\n".to_vec();
    s.extend([1, 2]);
    assert!(matches!(c.receive(&s), Err(RfbError::Auth(_))));
}

#[test]
fn security_failure_reason_is_reported() {
    let mut c = RfbClient::new(RfbConfig {
        password: vnc_password(),
        ..RfbConfig::new(Dialect::Qemu)
    });
    let mut s = b"RFB 003.008\n".to_vec();
    s.extend([1, 2]);
    s.extend([0u8; 16]);
    s.extend([0, 0, 0, 1, 0, 0, 0, 12]);
    s.extend(b"bad password");
    assert_eq!(c.receive(&s), Err(RfbError::Auth("bad password".into())));
}

#[test]
fn rfb_3_3_server_picks_security_itself() {
    let mut c = RfbClient::new(RfbConfig::new(Dialect::Qemu));
    let mut s = b"RFB 003.003\n".to_vec();
    s.extend([0, 0, 0, 1]); // None, no SecurityResult in 3.3
    s.extend(server_init(2, 2, "old"));
    c.receive(&s).unwrap();
    let out = drain(&mut c);
    assert_eq!(out[0], b"RFB 003.003\n");
    assert_eq!(out[1], [1], "ClientInit right away");
    assert!(c.is_ready());
}

fn qemu_client() -> RfbClient {
    let mut c = RfbClient::new(RfbConfig::new(Dialect::Qemu));
    let mut s = b"RFB 003.008\n".to_vec();
    s.extend([1, 1, 0, 0, 0, 0]);
    s.extend(server_init(8, 8, "x"));
    c.receive(&s).unwrap();
    events(&mut c);
    c
}

fn shape(w: u16, h: u16, hotspot: (u16, u16), rgba: &[u8]) -> RfbEvent {
    RfbEvent::Cursor(Some(Arc::new(CursorShape {
        width: w,
        height: h,
        hotspot,
        rgba: rgba.to_vec(),
    })))
}

#[test]
fn a_qemu_cursor_is_kept_and_announced_when_it_changes() {
    let mut c = qemu_client();
    // 3 × 2, hotspot (2, 1): BGRX pixels, then the mask rows 101 and 010.
    let mut cur = rect(2, 1, 3, 2, enc::CURSOR);
    cur.extend([0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0]);
    cur.extend([9, 9, 9, 0, 1, 2, 3, 0, 9, 9, 9, 0]);
    cur.extend([0b1010_0000, 0b0100_0000]);
    c.receive(&fbu(0, &[cur.clone()])).unwrap();
    #[rustfmt::skip]
    let want = shape(3, 2, (2, 1), &[
        255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 255, 255,
        0, 0, 0, 0, 3, 2, 1, 255, 0, 0, 0, 0,
    ]);
    assert_eq!(events(&mut c), [want]);
    c.receive(&fbu(0, &[cur.clone()])).unwrap();
    assert!(
        events(&mut c).is_empty(),
        "the same shape again says nothing"
    );
    // A cursor with no pixel shown hides the pointer.
    let mut clear = rect(0, 0, 1, 1, enc::CURSOR);
    clear.extend([255, 255, 255, 0, 0]);
    c.receive(&fbu(0, &[clear])).unwrap();
    assert_eq!(events(&mut c), [RfbEvent::Cursor(None)]);
}

#[test]
fn vmware_cursor_images_are_decoded() {
    let mut c = vmware_client(InputPolicy::ViewOnly);
    // The guest shows its pointer (Windows with VMware Tools).
    let mut shown = rect(0, 0, 0, 0, vmware::WMV_CURSOR_STATE);
    shown.extend([0, 3]);
    // Kind 1: RGBA as sent (premultiplied alpha); hotspot (1, 0).
    let mut rgba = rect(1, 0, 2, 1, vmware::WMV_CURSOR);
    rgba.extend([1, 3]);
    rgba.extend([10, 20, 30, 128, 40, 50, 60, 0]);
    let moved = rect(3, 4, 0, 0, vmware::WMV_CURSOR_POS);
    let mut leds = rect(0, 0, 0, 0, vmware::WMV_LEDS);
    leds.extend([0, 0, 0, 4]);
    c.receive(&fbu(0x43, &[shown, rgba, moved, leds])).unwrap();
    let want = shape(2, 1, (1, 0), &[10, 20, 30, 128, 40, 50, 60, 0]);
    assert_eq!(
        events(&mut c),
        [RfbEvent::AbsolutePointer(true), want, RfbEvent::Leds(4)]
    );
    // Kind 0: AND and XOR images in our pixel format (B, G, R, X). AND 0 draws the XOR colour;
    // AND 1s keep the screen: clear with XOR 0, inverting otherwise, drawn black.
    let mut and_xor = rect(0, 1, 4, 1, vmware::WMV_CURSOR);
    and_xor.extend([0, 3]);
    and_xor.extend([0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 0, 255, 255, 255, 255]);
    and_xor.extend([3, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 0]);
    c.receive(&fbu(0x43, &[and_xor])).unwrap();
    #[rustfmt::skip]
    let want = shape(4, 1, (0, 1), &[
        1, 2, 3, 255, 0, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 255,
    ]);
    assert_eq!(events(&mut c), [want]);
    assert!(c.inbuf.is_empty());
}

/// The text console's 1 × 1 clear cursor and `WMVe` without its visible bit both hide the
/// pointer; the bit coming back shows the last shape again.
#[test]
fn vmware_hides_the_pointer_with_a_clear_cursor_or_its_state() {
    let mut c = vmware_client(InputPolicy::ViewOnly);
    let mut arrow = rect(0, 0, 1, 1, vmware::WMV_CURSOR);
    arrow.extend([1, 3, 255, 255, 255, 255]);
    let mut clear = rect(0, 0, 1, 1, vmware::WMV_CURSOR);
    clear.extend([1, 3, 0, 0, 0, 0]);
    let state = |flags: u8| {
        let mut m = rect(0, 0, 0, 0, vmware::WMV_CURSOR_STATE);
        m.extend([0, flags]);
        m
    };
    let white = shape(1, 1, (0, 0), &[255; 4]);
    c.receive(&fbu(0x43, &[state(3), arrow.clone()])).unwrap();
    assert_eq!(
        events(&mut c),
        [RfbEvent::AbsolutePointer(true), white.clone()]
    );
    c.receive(&fbu(0x43, &[clear])).unwrap();
    assert_eq!(events(&mut c), [RfbEvent::Cursor(None)]);
    c.receive(&fbu(0x43, &[arrow])).unwrap();
    assert_eq!(events(&mut c), std::slice::from_ref(&white));
    c.receive(&fbu(0x43, &[state(2)])).unwrap();
    assert_eq!(
        events(&mut c),
        [RfbEvent::AbsolutePointer(true), RfbEvent::Cursor(None)]
    );
    c.receive(&fbu(0x43, &[state(3)])).unwrap();
    assert_eq!(events(&mut c), [RfbEvent::AbsolutePointer(true), white]);
}

#[test]
fn cursors_over_the_size_limit_are_refused() {
    use crate::limits::CURSOR_BYTES;
    let refused = Err(RfbError::Limit {
        resource: "cursor bytes",
        limit: CURSOR_BYTES,
    });
    // 1025 × 1024 × 4 bytes is just over: refused from the header, before any pixels.
    let mut c = qemu_client();
    assert_eq!(
        c.receive(&fbu(0, &[rect(0, 0, 1025, 1024, enc::CURSOR)])),
        refused
    );
    let mut c = vmware_client(InputPolicy::ViewOnly);
    let mut big = rect(0, 0, 1024, 1025, vmware::WMV_CURSOR);
    big.extend([1, 3]);
    assert_eq!(c.receive(&fbu(0x43, &[big])), refused);
}
