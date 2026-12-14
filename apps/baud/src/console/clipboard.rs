//! Manual text transfers. Only an explicit menu action reads or writes the local clipboard.

use std::time::{Duration, Instant};

use baud_console::{ClipboardActivity, ConsoleSession, InputPolicy};
use rune::{El, Icon, Tx, col, el, row, text};
use rune_kit::{Kit, Menu, MenuItem, Placement};

use super::capture::Note;
use super::menu::{self, MenuButton};
use super::{Console, Place, ToolMenu, at, at_mut, open_type_text};
use crate::{Popup, State};

static CLIPBOARD: Icon = Icon {
    name: "baud-console-clipboard",
    view: 16.0,
    body: r#"<path d="M5.5 3H4a1 1 0 0 0-1 1v9.5a1 1 0 0 0 1 1h8a1 1 0 0 0 1-1V4a1 1 0 0 0-1-1h-1.5" fill="none" stroke="currentColor" stroke-width="1.2"/><rect x="5.5" y="1.5" width="5" height="3" rx="1" fill="none" stroke="currentColor" stroke-width="1.2"/>"#,
};

#[derive(Default)]
pub(super) struct Transfers {
    copied: Option<Instant>,
    sending: bool,
    sent: Option<Instant>,
    next_tick: Option<Instant>,
}

/// Ignore clipboard callbacks if the console reconnected or switched to another VM.
fn current<'a>(
    s: &'a mut State,
    place: Place,
    session: &ConsoleSession,
) -> Option<&'a mut Console> {
    at_mut(s, place).filter(|c| c.session().is_some_and(|now| now.same_connection(session)))
}

fn send(s: &mut State, place: Place, tx: &mut Tx) {
    menu::done(s, tx);
    let Some(session) = at(s, place).and_then(Console::session).cloned() else {
        return;
    };
    session.note_owner_input();
    tx.read_clipboard(move |s: &mut State, content, _| {
        let Some(c) = current(s, place, &session) else {
            return;
        };
        let text = content.text();
        let why = if text.is_empty() {
            "There’s no text on your clipboard."
        } else if text.len() > baud_console::MAX_CLIPBOARD_BYTES {
            "The text is too long. Send a smaller selection."
        } else if text.contains('\0') {
            "Select plain text and try again."
        } else if session.send_clipboard(text) {
            c.clipboard.sending = true;
            return;
        } else {
            "Check the console connection and try again."
        };
        c.note = Some(Note::failed("Couldn’t send clipboard text", why.into()));
    });
}

fn copy(s: &mut State, place: Place, tx: &mut Tx) {
    menu::done(s, tx);
    let Some(session) = at(s, place).and_then(Console::session).cloned() else {
        return;
    };
    let Some((received, content)) = session.guest_clipboard() else {
        return;
    };
    tx.copy_rich_then(content, move |s: &mut State, result, _| {
        let Some(c) = current(s, place, &session) else {
            return;
        };
        c.note = Some(match result {
            Ok(_) => {
                // Newer text may already be waiting while the OS completes the copy.
                c.clipboard.copied = Some(received);
                Note::message("Copied text from guest", "")
            }
            Err(e) => Note::failed("Couldn’t copy from guest", e.to_string()),
        });
    });
}

/// Reports the result of a pending send and refreshes elapsed times while the menu is open.
pub fn poll(s: &mut State, place: Place, now: Instant, tx: &mut Tx) -> bool {
    let open = s.ui.popup == Popup::ConsoleMenu(place, ToolMenu::Clipboard) && tx.window_visible();
    let mut changed = false;
    let mut wake = None;
    if let Some(c) = at_mut(s, place) {
        if c.clipboard.sending {
            let sent = c
                .session()
                .and_then(|session| session.clipboard_activity().sent);
            if sent.is_some() && sent != c.clipboard.sent {
                c.clipboard.sent = sent;
                c.clipboard.sending = false;
                c.note = Some(Note::message(
                    "Clipboard text sent",
                    "Paste in the guest to check delivery.",
                ));
                changed = true;
            } else if !c.connected() {
                c.clipboard.sending = false;
                c.note = Some(Note::failed(
                    "Couldn’t send clipboard text",
                    "The console disconnected.".into(),
                ));
                changed = true;
            }
        }
        if open
            && c.session()
                .is_some_and(|s| s.clipboard_activity() != ClipboardActivity::default())
        {
            let tick = c
                .clipboard
                .next_tick
                .get_or_insert(now + Duration::from_secs(1));
            if now >= *tick {
                *tick = now + Duration::from_secs(1);
                changed = true;
            }
            wake = Some(*tick - now);
        } else {
            c.clipboard.next_tick = None;
        }
    }
    crate::wake(tx, crate::Wake::Clipboard, wake);
    changed
}

fn age(at: Option<Instant>) -> String {
    let Some(at) = at else { return "Never".into() };
    match at.elapsed().as_secs() {
        0 => "Just now".into(),
        n @ 1..60 => format!("{n}s ago"),
        n @ 60..3600 => format!("{}m ago", n / 60),
        n @ 3600..86400 => format!("{}h ago", n / 3600),
        n => format!("{}d ago", n / 86400),
    }
}

fn activity(label: &str, key: &str, at: Option<Instant>, k: &Kit) -> El {
    row()
        .w_full()
        .center_y()
        .child(
            text(label.to_owned())
                .font(k.ty.small)
                .color(k.c.text_muted),
        )
        .child(el().grow(1.0))
        .child(
            text(age(at))
                .key(key.to_owned())
                .font(k.ty.small)
                .color(k.c.text_base),
        )
}

pub(super) fn button(s: &State, c: &Console, place: Place, k: &Kit, layer: &mut Vec<El>) -> El {
    let session = c.session();
    let active = c.connected() && session.is_some_and(|s| s.input_policy() == InputPolicy::Full);
    let status = session
        .map(ConsoleSession::clipboard_activity)
        .unwrap_or_default();
    let unread = status.available && c.clipboard.copied != status.received;
    let button = MenuButton {
        key: "console-clipboard",
        icon: &CLIPBOARD,
        label: if unread {
            "Clipboard · New text from guest"
        } else {
            "Clipboard"
        },
        popup: Popup::ConsoleMenu(place, ToolMenu::Clipboard),
        off: None,
    };
    let items = |menu: Menu| {
        let send = MenuItem::new("Send clipboard to guest")
            .key("clipboard-send")
            .disabled(!active || c.clipboard.sending)
            .help("Send text from your clipboard. This may replace the guest’s clipboard.")
            .on_select_tx(move |s, tx| send(s, place, tx));
        let copy = MenuItem::new("Copy from guest")
            .key("clipboard-copy")
            .disabled(!active || !status.available)
            .help(if status.available {
                "Copy the latest text received from the guest"
            } else {
                "No text available from the guest"
            })
            .on_select_tx(move |s, tx| copy(s, place, tx));
        let type_text = MenuItem::new("Type text…")
            .key("clipboard-type")
            .disabled(!active || session.is_some_and(|s| s.typing().is_some()))
            .help("Send keystrokes even if clipboard sharing is unavailable")
            .on_select(move |s| open_type_text(s, place));
        let details = col()
            .w_full()
            .px(12.0)
            .py(4.0)
            .gap(6.0)
            .child(
                activity("Last sent", "clipboard-last-sent", status.sent, k)
                    .help("The guest doesn’t confirm delivery. Paste in the guest to check."),
            )
            .child(activity(
                "Last received",
                "clipboard-last-received",
                status.received,
                k,
            ));
        let hint = text("Clipboard sharing depends on the guest and server settings.")
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap()
            .w_full()
            .px(12.0)
            .py(4.0);
        menu.placement(Placement::BottomStart)
            .min_width(262.0)
            .max_width(280.0)
            .item(send)
            .item(copy)
            .item(type_text)
            .separator()
            .custom(details)
            .separator()
            .custom(hint)
    };
    let trigger = button.build(s, items, k, layer);
    if unread {
        trigger.child(
            el().key("clipboard-unread")
                .w(6.0)
                .h(6.0)
                .radius(3.0)
                .fill(k.c.icon_accent)
                .pin(None, Some(2.0), Some(2.0), None),
        )
    } else {
        trigger
    }
}
