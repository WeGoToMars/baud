//! The "Type text" dialog: text typed into a console one key at a time.

use std::time::Duration;

use baud_console::untypable;
use rune::{El, TextEdit, col, row, text};
use rune_kit::{Button, ButtonVariant, Dialog, Kit, NumberField, NumberFieldState, TextArea};

use super::{Console, Place, at, close_type_text};
use crate::{Modal, Popup, State};

/// The open "Type text" dialog: the console it types into, and the text. The text may be a
/// password, so it's wiped when the dialog closes and isn't kept once typing starts.
pub struct TypeText {
    pub place: Place,
    pub text: TextEdit,
    /// Milliseconds between key events (Shift, key down, key up).
    pub delay: NumberFieldState,
    pub failure: Option<String>,
}

/// The longest delay between keys the dialog offers, in milliseconds.
const MAX_TYPE_DELAY_MS: u32 = 200;

impl TypeText {
    /// The delay typed, if it's a whole number of milliseconds in range.
    fn delay(&self) -> Option<Duration> {
        if self.delay.is_invalid() {
            return None;
        }
        let ms = self.delay.as_i64()?;
        (0..=MAX_TYPE_DELAY_MS as i64)
            .contains(&ms)
            .then(|| Duration::from_millis(ms as u64))
    }
}

/// Opens the "Type text" dialog for the console at `place`.
pub fn open_type_text(s: &mut State, place: Place) {
    close_type_text(s);
    s.ui.popup = Popup::None;
    let delay = NumberFieldState::new(Some(f64::from(s.ui.type_delay_ms)));
    s.ui.open(Modal::TypeText(TypeText {
        place,
        text: TextEdit::new(""),
        delay,
        failure: None,
    }));
}

fn typing(s: &mut State) -> &mut TypeText {
    crate::dialog::form!(s, TypeText)
}

/// Starts typing the dialog's text into its console and closes the dialog, so the guest's
/// screen shows it arriving. Text the console can't type keeps the dialog open.
fn submit_type_text(s: &mut State) {
    let Modal::TypeText(t) = &s.ui.modal else {
        return;
    };
    let Some(every) = t.delay() else { return };
    if t.text.text.is_empty() {
        return;
    }
    let started = match at(s, t.place).and_then(Console::session) {
        // The owner's own typing, as much as a key pressed in the screen. Counted first, even
        // if refused: the agent's typing it replaces must not look stopped by nothing.
        Some(session) => {
            session.note_owner_input();
            session
                .type_text_every(&t.text.text, every)
                .map(|_| ())
                .map_err(|e| format!("Couldn't type this ({e})."))
        }
        None => Err("The console isn't connected.".into()),
    };
    match started {
        Ok(()) => {
            s.ui.type_delay_ms = every.as_millis() as u32;
            close_type_text(s);
        }
        Err(why) => {
            if let Modal::TypeText(t) = &mut s.ui.modal {
                t.failure = Some(why);
            }
        }
    }
}

/// The "Type text" dialog, if it's open for the console at `place`.
pub fn type_text_dialog(s: &State, place: Place, k: &Kit, layer: &mut Vec<El>) {
    let t = match &s.ui.modal {
        Modal::TypeText(t) if t.place == place => t,
        _ => return,
    };
    let Some(c) = at(s, place) else { return };
    let ready = c.connected();
    let bad = untypable(&t.text.text);
    let pad = crate::view::dialog_padding(k);
    let note = if !bad.is_empty() {
        let list: Vec<String> = bad
            .iter()
            .map(|c| format!("“{}”", c.escape_debug()))
            .collect();
        text(format!("Not on a US keyboard  {}", list.join(" ")))
            .key("type-text-untypable")
            .color(k.c.danger.fg)
    } else if let Some(why) = &t.failure {
        text(why.clone())
            .key("type-text-failure")
            .color(k.c.danger.fg)
    } else {
        text("Needs a US keyboard layout in the guest.")
            .key("type-text-hint")
            .color(k.c.text_muted)
    };
    let area = TextArea::new(&t.text)
        .label("Text to type")
        .width(None)
        .rows(6)
        .max_height(240.0)
        .scroll_bar(true)
        .spellcheck(false)
        .return_inserts_newline(true)
        .invalid(!bad.is_empty())
        .on_edit(|s: &mut State| &mut typing(s).text)
        .on_change(|s: &mut State, _| typing(s).failure = None)
        .on_submit(|s: &mut State, _| submit_type_text(s))
        .build(k)
        .key("type-text-input");
    let every = t.delay();
    let delay = NumberField::new(&t.delay)
        .label("Delay between keys")
        .integer()
        .range(0.0..=f64::from(MAX_TYPE_DELAY_MS))
        .step(5.0)
        .allow_empty(false)
        .suffix("ms")
        .stepper(true)
        .width(Some(120.0))
        .invalid(every.is_none())
        .on_edit(|s: &mut State| &mut typing(s).delay)
        .build(k)
        .key("type-text-delay")
        .help("Raise it if the guest drops keys");
    let mut speed = row()
        .key("type-text-speed")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            text("Delay between keys")
                .font(k.ty.small)
                .color(k.c.text_base),
        )
        .child(delay);
    if every.is_none() {
        speed = speed.child(
            text(format!("0 to {MAX_TYPE_DELAY_MS} ms"))
                .key("type-text-range")
                .font(k.ty.small)
                .color(k.c.danger.fg),
        );
    }
    let can = ready && bad.is_empty() && !t.text.text.is_empty() && every.is_some();
    let buttons = row()
        .key("type-text-buttons")
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .on_press(close_type_text)
                .build(k)
                .key("type-text-cancel"),
        )
        .child(
            // Plain Return is a new line in the text.
            Button::new("Type")
                .shortcut("mod+enter")
                .help(if ready {
                    "Type it into the machine"
                } else {
                    "The console isn't connected"
                })
                .disabled(!can)
                .on_press(submit_type_text)
                .build(k)
                .key("type-text-ok"),
        );
    let body = col()
        .key("type-text-form")
        .w_full()
        .px(pad)
        .pb(pad)
        .gap(10.0)
        .child(area)
        .child(note.font(k.ty.small).wrap().w_full())
        .child(speed);
    Dialog::new("type-text", "Type text")
        .open(true)
        .fit()
        .width(460.0)
        .on_close(close_type_text)
        .child(body)
        .footer(buttons)
        .build(k, layer);
}
