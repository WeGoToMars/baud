//! The VMware MKS dialect as observed on the VCD console proxy.
//! Clean-room: learned only from wire captures and public RFB specs.

/// `WMV*` pseudo-encodings, named by their ASCII.
pub(crate) const WMV_SESSION: i32 = 0x574d_567f; // 'WMV\x7f' session/display info
pub(crate) const WMV_CURSOR: i32 = 0x574d_5664; // 'WMVd' cursor image
pub(crate) const WMV_CURSOR_STATE: i32 = 0x574d_5665; // 'WMVe'
pub(crate) const WMV_CURSOR_POS: i32 = 0x574d_5666; // 'WMVf'
pub(crate) const WMV_KEY_REPEAT: i32 = 0x574d_5667; // 'WMVg'
pub(crate) const WMV_LEDS: i32 = 0x574d_5668; // 'WMVh'
pub(crate) const WMV_HEARTBEAT: i32 = 0x574d_567c; // 'WMV|'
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

/// What we advertise: the official client's list minus `WMV\x16` (switches on the undecoded
/// `0xB` tile codec), `WMVz` (more bytes, no gain; only in the first SetEncodings, see
/// [`WMV_CAPS`]) and `WMV~` / `WMV{` (never seen, payload layout unknown, so receiving one would
/// desync the stream). TightPNG and a JPEG quality level are mandatory: without them the proxy
/// closes with `vmware internal error 05`.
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
    WMV_HEARTBEAT,
    WMV_SESSION,
];

/// Client→server message type and subtypes. Layout: `7f <sub> <u16 total length> <payload>`.
pub(crate) const MSG: u8 = 0x7f;
const SUB_KEY: u8 = 0x00;
const SUB_ACK: u8 = 0x04;
const SUB_RESOLUTION: u8 = 0x05;

/// Server→client subtype that allows resolution requests (its payload, `021020bf` every time,
/// looks like capability bits; we don't read them).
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

/// Asks the guest to switch to `width` × `height`. VMware Tools in the guest does the switch and
/// the server then sends a DesktopSize. A size the guest can't show (more than its video memory
/// holds) or a guest without Tools changes nothing, and the server says nothing.
pub(crate) fn resolution(width: u16, height: u16) -> Vec<u8> {
    let ([w0, w1], [h0, h1]) = (width.to_be_bytes(), height.to_be_bytes());
    vec![MSG, SUB_RESOLUTION, 0x00, 0x08, w0, w1, h0, h1]
}
