//! What the UI sends to the guest, and the policy that decides what actually goes out.
//!
//! Keys carry both forms because dialects differ: VMware MKS takes PC (set 1) scancodes in its
//! `7f 00` message, QEMU's extended key event takes keysym + scancode, and plain RFB takes an
//! X11 keysym. Scancodes are written the way our MKS notes write them: E0-prefixed keys as
//! `0x100 | code`.

/// RFB pointer button bits.
pub mod buttons {
    pub const LEFT: u8 = 1;
    pub const MIDDLE: u8 = 2;
    pub const RIGHT: u8 = 4;
    pub const WHEEL_UP: u8 = 8;
    pub const WHEEL_DOWN: u8 = 16;
    pub const WHEEL_LEFT: u8 = 32;
    pub const WHEEL_RIGHT: u8 = 64;
}

/// One key going down or up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyInput {
    /// PC set-1 scancode, `0x100 | code` for E0-prefixed keys.
    pub scancode: Option<u16>,
    /// X11 keysym for dialects without scancodes.
    pub keysym: Option<u32>,
    pub down: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// Absolute pointer position in framebuffer pixels, with the RFB button mask held. To a
    /// guest that takes no absolute positions ([`RfbEvent::AbsolutePointer`]`(false)`), only
    /// the buttons and wheel go: the position isn't where its pointer is.
    ///
    /// [`RfbEvent::AbsolutePointer`]: crate::RfbEvent::AbsolutePointer
    Pointer {
        x: u16,
        y: u16,
        buttons: u8,
    },
    /// Moves the pointer of a guest that takes no absolute positions by `dx`, `dy` (in its
    /// pixels; the guest may accelerate them, as for a real mouse). Dropped for other guests.
    Motion {
        dx: i16,
        dy: i16,
    },
    Key(KeyInput),
    /// Release every key the guest holds, e.g. after the window loses focus while one was down.
    ReleaseKeys,
}

/// Which input reaches the guest. Anything the policy forbids is dropped inside the protocol
/// core, so no caller can send it by accident.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputPolicy {
    /// Nothing is sent. The default.
    #[default]
    ViewOnly,
    /// Pointer, buttons, keys and clipboard text.
    Full,
}

/// A key on a PC keyboard: its set-1 scancode and unshifted X11 keysym.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyCode {
    pub scancode: u16,
    pub keysym: u32,
}

impl KeyCode {
    pub fn input(self, down: bool) -> KeyInput {
        KeyInput {
            scancode: Some(self.scancode),
            keysym: Some(self.keysym),
            down,
        }
    }
}

/// Looks up a physical key by its W3C UI Events `code` name (`"KeyA"`, `"ShiftLeft"`,
/// `"ArrowUp"`, `"MetaLeft"` for the Windows key), as `rune::dom_code` gives them.
pub fn key_for_code(code: &str) -> Option<KeyCode> {
    KEYS.iter()
        .find(|(name, _, _)| *name == code)
        .map(|&(_, scancode, keysym)| KeyCode { scancode, keysym })
}

/// A character as a US keyboard types it: the key, whether Shift is held, and the character's
/// own keysym (`'A'` is KeyA with Shift and keysym `0x41`), for dialects that take keysyms.
/// [`key_for_name`] gives a named key the same way, with the key's own keysym.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CharKey {
    pub key: KeyCode,
    pub shift: bool,
    pub keysym: u32,
}

impl CharKey {
    pub fn input(self, down: bool) -> KeyInput {
        KeyInput {
            scancode: Some(self.key.scancode),
            keysym: Some(self.keysym),
            down,
        }
    }
}

/// Left Shift, which [`CharKey::shift`] means.
pub const SHIFT: KeyCode = KeyCode {
    scancode: 0x2a,
    keysym: 0xffe1,
};

/// The key that types `c` on a US keyboard, or `None` for a character it has no key for
/// (anything outside printable ASCII, other than newline and tab). A newline is Enter; a
/// carriage return is too, so callers fold `"\r\n"` into one.
///
/// Every console dialect sends scancodes or keysyms of physical keys, so the guest reads them
/// with its own keyboard layout: on a guest set to another layout, some characters come out
/// differently.
pub fn key_for_char(c: char) -> Option<CharKey> {
    let (code, shift): (&str, bool) = match c {
        '\n' | '\r' => ("Enter", false),
        '\t' => ("Tab", false),
        ' ' => ("Space", false),
        _ if c.is_ascii_lowercase() => return letter(c, false),
        _ if c.is_ascii_uppercase() => return letter(c, true),
        _ => {
            let &(plain, shifted, code) = US_SYMBOLS.iter().find(|(p, s, _)| *p == c || *s == c)?;
            debug_assert!(plain != shifted);
            (code, c == shifted)
        }
    };
    let key = key_for_code(code)?;
    // Control keys keep their own keysym; printable ASCII keysyms are the character itself.
    let keysym = if c.is_ascii_graphic() || c == ' ' {
        c as u32
    } else {
        key.keysym
    };
    Some(CharKey { key, shift, keysym })
}

fn letter(c: char, shift: bool) -> Option<CharKey> {
    let key = key_for_code(&format!("Key{}", c.to_ascii_uppercase()))?;
    Some(CharKey {
        key,
        shift,
        keysym: c as u32,
    })
}

/// The characters in `text` that [`key_for_char`] can't type, each once, in order.
pub fn untypable(text: &str) -> Vec<char> {
    let mut out = Vec::new();
    for c in text.chars() {
        if key_for_char(c).is_none() && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// Looks up a key by name, ignoring case: an X11 or xdotool name (`"Return"`, `"BackSpace"`,
/// `"Page_Up"`, `"F5"`, `"KP_Enter"`), a modifier (`"ctrl"`, `"alt"`, `"shift"`, `"super"` and
/// their aliases, each the left-hand key), `"plus"` for the `+` key, or a single character as
/// [`key_for_char`] types it. Case matters only there: `"A"` holds Shift and `"a"` doesn't.
pub fn key_for_name(name: &str) -> Result<CharKey, UnknownKey> {
    let name = if name.eq_ignore_ascii_case("plus") {
        "+"
    } else {
        name
    };
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return key_for_char(c).ok_or_else(|| UnknownKey::new(name));
    }
    NAMES
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .and_then(|&(_, code)| key_for_code(code))
        .map(|key| CharKey {
            key,
            shift: false,
            keysym: key.keysym,
        })
        .ok_or_else(|| UnknownKey::new(name))
}

/// The keys a chord such as `"ctrl+alt+Delete"` or `"ctrl+shift+t"` presses, in order: hold each
/// in turn, then let go in reverse (`ConsoleSession::send_keys` in baud-console does). Names are
/// [`key_for_name`]'s, joined by `+`. The `+` key is `plus` in a chord (`"ctrl+plus"`); `"+"`
/// alone is the key too. A character that needs Shift brings it, once: `"ctrl+A"` presses Ctrl,
/// Shift and A. Each key carries the keysym it types, as typing sends it.
pub fn parse_chord(text: &str) -> Result<Vec<KeyCode>, UnknownKey> {
    let text = if text == "+" { "plus" } else { text };
    let mut keys = Vec::new();
    for name in text.split('+') {
        let k = key_for_name(name)?;
        let key = KeyCode {
            scancode: k.key.scancode,
            keysym: k.keysym,
        };
        for key in k.shift.then_some(SHIFT).into_iter().chain([key]) {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    Ok(keys)
}

/// A name [`key_for_name`] doesn't know; its message suggests the names meant most likely.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownKey {
    name: String,
    /// Up to three known names, best first.
    nearest: Vec<&'static str>,
}

impl UnknownKey {
    /// Suggests, in order of trust: the X11 name for a W3C one (`Enter` is `Return`), a name
    /// that `name` shortens or extends (`Esc`, `Control_L`), or else a typo's nearest names
    /// when at most a third of `name` is wrong. A far guess would press the wrong key, so
    /// there is none; nor for a single character, which no US keyboard key types.
    fn new(name: &str) -> UnknownKey {
        let names = NAMES.iter().copied().chain([("plus", "")]);
        let low = name.to_ascii_lowercase();
        let related = |&(n, code): &(&str, &str)| {
            let n = n.to_ascii_lowercase();
            code.eq_ignore_ascii_case(name) || n.starts_with(&low) || low.starts_with(&n)
        };
        let nearest = if name.chars().nth(1).is_none() {
            Vec::new()
        } else if names.clone().any(|n| related(&n)) {
            names.filter(related).map(|(n, _)| n).take(3).collect()
        } else {
            let best = names.clone().map(|(n, _)| distance(name, n)).min();
            let most = name.chars().count() / 3;
            names
                .filter(|&(n, _)| {
                    let d = distance(name, n);
                    Some(d) == best && d <= most
                })
                .map(|(n, _)| n)
                .take(3)
                .collect()
        };
        UnknownKey {
            name: name.to_owned(),
            nearest,
        }
    }
}

impl std::fmt::Display for UnknownKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.name.is_empty() {
            return f
                .write_str("a key name is missing: names are joined by +, and the + key is plus");
        }
        write!(f, "no key is named {:?}", self.name)?;
        if !self.nearest.is_empty() {
            write!(f, "; did you mean {}?", self.nearest.join(", "))?;
        }
        Ok(())
    }
}

impl std::error::Error for UnknownKey {}

/// The Levenshtein distance between `a` and `b`, ignoring ASCII case.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], i + 1);
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            let substitute = diagonal + usize::from(!ca.eq_ignore_ascii_case(cb));
            row[j + 1] = substitute.min(row[j] + 1).min(above + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

/// The names [`key_for_name`] knows, besides single characters and `plus`, and the key each
/// means. X11's keysym names, as xdotool and computer-use agents write keys; the key table ends
/// at F12.
#[rustfmt::skip]
const NAMES: &[(&str, &str)] = &[
    ("Return", "Enter"), ("Escape", "Escape"), ("BackSpace", "Backspace"), ("Tab", "Tab"),
    ("Delete", "Delete"), ("Insert", "Insert"), ("Home", "Home"), ("End", "End"),
    ("Page_Up", "PageUp"), ("Prior", "PageUp"), ("Page_Down", "PageDown"), ("Next", "PageDown"),
    ("Up", "ArrowUp"), ("Down", "ArrowDown"), ("Left", "ArrowLeft"), ("Right", "ArrowRight"),
    ("space", "Space"), ("KP_Enter", "NumpadEnter"), ("Print", "PrintScreen"),
    ("Menu", "ContextMenu"),
    ("F1", "F1"), ("F2", "F2"), ("F3", "F3"), ("F4", "F4"), ("F5", "F5"), ("F6", "F6"),
    ("F7", "F7"), ("F8", "F8"), ("F9", "F9"), ("F10", "F10"), ("F11", "F11"), ("F12", "F12"),
    ("ctrl", "ControlLeft"), ("control", "ControlLeft"), ("alt", "AltLeft"), ("option", "AltLeft"),
    ("shift", "ShiftLeft"), ("super", "MetaLeft"), ("win", "MetaLeft"), ("cmd", "MetaLeft"),
    ("meta", "MetaLeft"),
];

/// The rest of a US keyboard's printable keys: unshifted, shifted, key code.
#[rustfmt::skip]
const US_SYMBOLS: &[(char, char, &str)] = &[
    ('1', '!', "Digit1"), ('2', '@', "Digit2"), ('3', '#', "Digit3"), ('4', '$', "Digit4"),
    ('5', '%', "Digit5"), ('6', '^', "Digit6"), ('7', '&', "Digit7"), ('8', '*', "Digit8"),
    ('9', '(', "Digit9"), ('0', ')', "Digit0"),
    ('-', '_', "Minus"), ('=', '+', "Equal"), ('[', '{', "BracketLeft"), (']', '}', "BracketRight"),
    ('\\', '|', "Backslash"), (';', ':', "Semicolon"), ('\'', '"', "Quote"), ('`', '~', "Backquote"),
    (',', '<', "Comma"), ('.', '>', "Period"), ('/', '?', "Slash"),
];

/// The Windows keys' scancodes (⌘ on a Mac).
pub(crate) const WINDOWS_KEYS: [u16; 2] = [0x15b, 0x15c];

#[rustfmt::skip]
const KEYS: &[(&str, u16, u32)] = &[
    ("Escape", 0x01, 0xff1b),
    ("Digit1", 0x02, 0x31), ("Digit2", 0x03, 0x32), ("Digit3", 0x04, 0x33), ("Digit4", 0x05, 0x34),
    ("Digit5", 0x06, 0x35), ("Digit6", 0x07, 0x36), ("Digit7", 0x08, 0x37), ("Digit8", 0x09, 0x38),
    ("Digit9", 0x0a, 0x39), ("Digit0", 0x0b, 0x30),
    ("Minus", 0x0c, 0x2d), ("Equal", 0x0d, 0x3d), ("Backspace", 0x0e, 0xff08), ("Tab", 0x0f, 0xff09),
    ("KeyQ", 0x10, 0x71), ("KeyW", 0x11, 0x77), ("KeyE", 0x12, 0x65), ("KeyR", 0x13, 0x72),
    ("KeyT", 0x14, 0x74), ("KeyY", 0x15, 0x79), ("KeyU", 0x16, 0x75), ("KeyI", 0x17, 0x69),
    ("KeyO", 0x18, 0x6f), ("KeyP", 0x19, 0x70),
    ("BracketLeft", 0x1a, 0x5b), ("BracketRight", 0x1b, 0x5d), ("Enter", 0x1c, 0xff0d),
    ("ControlLeft", 0x1d, 0xffe3),
    ("KeyA", 0x1e, 0x61), ("KeyS", 0x1f, 0x73), ("KeyD", 0x20, 0x64), ("KeyF", 0x21, 0x66),
    ("KeyG", 0x22, 0x67), ("KeyH", 0x23, 0x68), ("KeyJ", 0x24, 0x6a), ("KeyK", 0x25, 0x6b),
    ("KeyL", 0x26, 0x6c),
    ("Semicolon", 0x27, 0x3b), ("Quote", 0x28, 0x27), ("Backquote", 0x29, 0x60),
    ("ShiftLeft", 0x2a, 0xffe1), ("Backslash", 0x2b, 0x5c),
    ("KeyZ", 0x2c, 0x7a), ("KeyX", 0x2d, 0x78), ("KeyC", 0x2e, 0x63), ("KeyV", 0x2f, 0x76),
    ("KeyB", 0x30, 0x62), ("KeyN", 0x31, 0x6e), ("KeyM", 0x32, 0x6d),
    ("Comma", 0x33, 0x2c), ("Period", 0x34, 0x2e), ("Slash", 0x35, 0x2f),
    ("ShiftRight", 0x36, 0xffe2), ("NumpadMultiply", 0x37, 0xffaa), ("AltLeft", 0x38, 0xffe9),
    ("Space", 0x39, 0x20), ("CapsLock", 0x3a, 0xffe5),
    ("F1", 0x3b, 0xffbe), ("F2", 0x3c, 0xffbf), ("F3", 0x3d, 0xffc0), ("F4", 0x3e, 0xffc1),
    ("F5", 0x3f, 0xffc2), ("F6", 0x40, 0xffc3), ("F7", 0x41, 0xffc4), ("F8", 0x42, 0xffc5),
    ("F9", 0x43, 0xffc6), ("F10", 0x44, 0xffc7), ("F11", 0x57, 0xffc8), ("F12", 0x58, 0xffc9),
    ("NumLock", 0x45, 0xff7f), ("ScrollLock", 0x46, 0xff14),
    ("Numpad7", 0x47, 0xffb7), ("Numpad8", 0x48, 0xffb8), ("Numpad9", 0x49, 0xffb9),
    ("NumpadSubtract", 0x4a, 0xffad),
    ("Numpad4", 0x4b, 0xffb4), ("Numpad5", 0x4c, 0xffb5), ("Numpad6", 0x4d, 0xffb6),
    ("NumpadAdd", 0x4e, 0xffab),
    ("Numpad1", 0x4f, 0xffb1), ("Numpad2", 0x50, 0xffb2), ("Numpad3", 0x51, 0xffb3),
    ("Numpad0", 0x52, 0xffb0), ("NumpadDecimal", 0x53, 0xffae),
    ("IntlBackslash", 0x56, 0x3c),
    ("NumpadEnter", 0x11c, 0xff8d), ("ControlRight", 0x11d, 0xffe4), ("NumpadDivide", 0x135, 0xffaf),
    ("PrintScreen", 0x137, 0xff61), ("AltRight", 0x138, 0xffea),
    ("Home", 0x147, 0xff50), ("ArrowUp", 0x148, 0xff52), ("PageUp", 0x149, 0xff55),
    ("ArrowLeft", 0x14b, 0xff51), ("ArrowRight", 0x14d, 0xff53), ("End", 0x14f, 0xff57),
    ("ArrowDown", 0x150, 0xff54), ("PageDown", 0x151, 0xff56), ("Insert", 0x152, 0xff63),
    ("Delete", 0x153, 0xffff),
    ("MetaLeft", 0x15b, 0xffeb), ("MetaRight", 0x15c, 0xffec),
    ("ContextMenu", 0x15d, 0xff67),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// A chord's keys as (scancode, keysym), in the order they go down.
    fn chord(text: &str) -> Result<Vec<(u16, u32)>, UnknownKey> {
        parse_chord(text).map(|ks| ks.iter().map(|k| (k.scancode, k.keysym)).collect())
    }

    const CTRL: (u16, u32) = (0x1d, 0xffe3);
    #[test]
    fn chords_press_named_keys_in_order() {
        let cad = vec![CTRL, (0x38, 0xffe9), (0x153, 0xffff)];
        assert_eq!(chord("ctrl+alt+Delete"), Ok(cad.clone()));
        assert_eq!(chord("CONTROL+option+delete"), Ok(cad), "names ignore case");
        assert_eq!(chord("super+r"), Ok(vec![(0x15b, 0xffeb), (0x13, 0x72)]));
        assert_eq!(chord("KP_Enter"), Ok(vec![(0x11c, 0xff8d)]));
        assert_eq!(chord("Prior"), Ok(vec![(0x149, 0xff55)]));
    }

    #[test]
    fn an_unknown_name_suggests_the_nearest() {
        let typo = key_for_name("Retrun").unwrap_err();
        assert_eq!(typo.nearest, ["Return"]);
        assert_eq!(
            typo.to_string(),
            "no key is named \"Retrun\"; did you mean Return?"
        );
        assert_eq!(
            parse_chord("ctrl+Page_Upp").unwrap_err().nearest,
            ["Page_Up"]
        );
        let nearest = |name| key_for_name(name).unwrap_err().nearest;
        // W3C names aren't keys here, but say which X11 name they mean.
        assert_eq!(nearest("Enter"), ["Return"]);
        assert_eq!(nearest("ArrowUp"), ["Up"]);
        assert_eq!(nearest("Esc"), ["Escape"], "short for");
        assert_eq!(nearest("Control_L"), ["control"]);
        // Far from every name: a guess would press the wrong key.
        assert_eq!(nearest("equal"), Vec::<&str>::new());
        assert_eq!(nearest("é"), Vec::<&str>::new());
        for (name, _) in NAMES {
            assert!(
                key_for_name(name).is_ok(),
                "{name} names no key in the table"
            );
        }
    }
}
