//! The VMware MKS dialect of Cloud Director's console proxy and ESXi, worked out from VMware's
//! WebMKS viewer and VMRC and checked against our own wire captures (see the crate docs).

/// `WMV*` pseudo-encodings, named by their ASCII.
pub(crate) const WMV_CURSOR: i32 = 0x574d_5664; // 'WMVd' cursor image
pub(crate) const WMV_CURSOR_STATE: i32 = 0x574d_5665; // 'WMVe'
pub(crate) const WMV_CURSOR_POS: i32 = 0x574d_5666; // 'WMVf'
pub(crate) const WMV_KEY_REPEAT: i32 = 0x574d_5667; // 'WMVg'
pub(crate) const WMV_LEDS: i32 = 0x574d_5668; // 'WMVh'
/// 'WMV\x16': JPEG tiles may come as `B` tiles, reusing the previous JPEG's header (see
/// `tight::rebuild_jpeg`). Less than half the bytes of whole JPEGs on a firmware screen.
pub(crate) const WMV_JPEG_DIFF: i32 = 0x574d_5616;
/// 'WMV|': the server's 64-bit capability flags, sent with every update. Not read.
pub(crate) const WMV_CAPS64: i32 = 0x574d_567c;
/// 'WMVz'. Advertising it makes the proxy send `7f 00 021020bf` once, and from then on it takes
/// resolution requests (`7f 05`); without that message a `7f 05` closes the connection. The
/// permission outlives the encoding, so we advertise it in a first SetEncodings and drop it in a
/// second one right behind it: kept, it makes the server send tiles twice.
pub(crate) const WMV_CAPS: i32 = 0x574d_567a;

/// `WMVe` flag: the guest has an absolute pointer (VMMouse). Seen `0002` on Linux with the
/// kernel's driver, `0003` on Windows with VMware Tools, `0000` in Windows Setup without them.
pub(crate) const CURSOR_ABSOLUTE: u16 = 0x0002;
/// `WMVe` flag: the guest shows its pointer (the community RFB registry's VMware Cursor State).
/// Clear on Linux's text console, set on Windows with VMware Tools.
pub(crate) const CURSOR_VISIBLE: u16 = 0x0001;

/// What we advertise: the official client's list minus `WMVz` (more bytes, no gain; only in the
/// first SetEncodings, see [`WMV_CAPS`]), `WMV\x7f` (UpdateCache: the server would draw from
/// screen regions it told us to save, which we don't keep) and the encodings we have no decoder
/// for. TightPNG and a JPEG quality level are mandatory: without them the proxy closes with
/// `vmware internal error 05`.
pub(crate) const ENCODINGS: &[i32] = &[
    crate::enc::COPY_RECT,
    crate::enc::TIGHT_PNG,
    crate::enc::DESKTOP_SIZE,
    WMV_CURSOR,
    WMV_CURSOR_STATE,
    WMV_CURSOR_POS,
    WMV_KEY_REPEAT,
    WMV_LEDS,
    crate::enc::JPEG_QUALITY_9,
    WMV_CAPS64,
    WMV_JPEG_DIFF,
];

/// Client→server message type and subtypes. Layout: `7f <sub> <u16 total length> <payload>`.
pub(crate) const MSG: u8 = 0x7f;
const SUB_KEY: u8 = 0x00;
const SUB_ACK: u8 = 0x04;
const SUB_RESOLUTION: u8 = 0x05;
const SUB_POINTER: u8 = 0x02;

/// Server→client subtype carrying the server's capability flags (`021020bf` every time; VMRC
/// reads bit 12 as "takes resolution requests", yet `7f 05` works with it clear). We don't read
/// them: its arrival is what allows resolution requests.
pub(crate) const SERVER_CAPS: u8 = 0x00;

/// The update ack the proxy needs after every FramebufferUpdate (flow control). It echoes the
/// update's flag byte; the trailing u16 looks like a render time in ms, and 20 always works.
pub(crate) fn ack(flags: u8) -> Vec<u8> {
    vec![MSG, SUB_ACK, 0x00, 0x08, flags, 0x00, 0x00, 0x14]
}

/// A key as a PC scancode (`0x100 | code` for E0 keys). The release form (`down = 0`) is seen in
/// captures; the press form was inferred from it, and typing works.
pub(crate) fn key(scancode: u16, down: bool) -> Vec<u8> {
    let [hi, lo] = scancode.to_be_bytes();
    vec![MSG, SUB_KEY, 0x00, 0x08, hi, lo, down as u8, 0x00]
}

/// A relative pointer event (VMRC's pointer event v2 with its absolute flag clear): moves by
/// `dx`, `dy` with `buttons` held (RFB bits) and turns the wheels `wheel` and `hwheel` notches
/// (positive is up and right, as wmks sends them). The one pointer a guest without VMware's
/// mouse driver follows, e.g. Windows Setup.
pub(crate) fn relative_pointer(dx: i16, dy: i16, buttons: u8, wheel: i8, hwheel: i8) -> Vec<u8> {
    use crate::input::buttons::{LEFT, MIDDLE, RIGHT};
    // Its own button bits: 1 left, 2 right, 4 middle.
    let held = [(LEFT, 1), (RIGHT, 2), (MIDDLE, 4)]
        .iter()
        .filter(|(rfb, _)| buttons & rfb != 0)
        .fold(0u32, |b, (_, bit)| b | bit);
    let mut m = vec![MSG, SUB_POINTER, 0x00, 0x13, 0];
    m.extend(i32::from(dx).to_be_bytes());
    m.extend(i32::from(dy).to_be_bytes());
    m.extend(held.to_be_bytes());
    m.extend([wheel as u8, hwheel as u8]);
    m
}

/// The message an RFB pointer event becomes for a guest that takes relative motion, given the
/// buttons it holds (`held`, updated): only a change in the held buttons goes, and a wheel notch
/// is one event of its own (its RFB release is no change).
pub(crate) fn relative_buttons(held: &mut u8, buttons: u8) -> Option<Vec<u8>> {
    use crate::input::buttons::*;
    let now = buttons & (LEFT | MIDDLE | RIGHT);
    let notch = |plus: u8, minus: u8| match (buttons & plus != 0, buttons & minus != 0) {
        (true, false) => 1,
        (false, true) => -1,
        _ => 0,
    };
    let (wheel, hwheel) = (notch(WHEEL_UP, WHEEL_DOWN), notch(WHEEL_RIGHT, WHEEL_LEFT));
    if now == *held && (wheel, hwheel) == (0, 0) {
        return None;
    }
    *held = now;
    Some(relative_pointer(0, 0, now, wheel, hwheel))
}

/// Asks the guest to switch to `width` × `height`. VMware Tools in the guest does the switch and
/// the server then sends a DesktopSize. A size the guest can't show (more than its video memory
/// holds) or a guest without Tools changes nothing, and the server says nothing.
pub(crate) fn resolution(width: u16, height: u16) -> Vec<u8> {
    let ([w0, w1], [h0, h1]) = (width.to_be_bytes(), height.to_be_bytes());
    vec![MSG, SUB_RESOLUTION, 0x00, 0x08, w0, w1, h0, h1]
}
