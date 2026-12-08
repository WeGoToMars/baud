//! An ask as the owner sees it: what the call would do, to which machine, a rule that made it
//! ask and who asks, with the answers. Text an agent gave (its client's name, or a vApp's name it
//! set) is plain text, cut at 80 characters, and no line of the card breaks. "This VM" and 30
//! minutes need a machine a rule can name: a Proxmox machine whose identity couldn't be read
//! gets neither. On a console, 30 minutes is the primary answer: under Allow once, every look
//! and every batch would ask again. Return gives no answer, since the dialog may come up while
//! the owner types into a console.

use std::time::Instant;

use baud_engine::{Command, NoticeKind};
use rune::{El, TextEdit, col, row, text};
use rune_kit::{Button, ButtonVariant, Callout, Dialog, Kit, Menu, MenuItem, TextInput};

use crate::State;
use crate::mcp::asks::{Answer, Ask, AskState, Reach};
use crate::mcp::bridge;
use crate::mcp::calls::Status;
use crate::mcp::permit::key_label;
use crate::mcp::policy::Key;

/// `ask`'s card, pinned above the Agents window's calls.
pub fn card(s: &State, ask: &Ask, state: &AskState, k: &Kit, layer: &mut Vec<El>) -> El {
    let card = Callout::warning()
        .title(title(ask))
        .children(facts(s, ask, k));
    let card = match state {
        AskState::Approved => card.description("Approved"),
        _ => card.child(answers(s, ask, k, layer)),
    };
    card.build(k).key(format!("ask/{}", ask.id))
}

/// `ask` as a dialog over the main window. Closing it puts it off: it waits in Agents.
pub fn dialog(s: &State, ask: &Ask, k: &Kit, layer: &mut Vec<El>) {
    let id = ask.id.clone();
    let pad = crate::view::dialog_padding(k);
    // The Allow ▾ menu opens over the dialog.
    let mut menus = Vec::new();
    let buttons = answers(s, ask, k, &mut menus);
    Dialog::new("agent-ask", title(ask))
        .open(true)
        .fit()
        .width(480.0)
        .close_label("Later")
        .on_close(move |s: &mut State| _ = s.mcp.window.later.insert(id.clone()))
        .child(
            col()
                .key("ask-facts")
                .px(pad)
                .gap(6.0)
                .children(facts(s, ask, k)),
        )
        .footer(buttons)
        .build(k, layer);
    layer.extend(menus);
}

fn title(ask: &Ask) -> String {
    // Every key's label reads as a verb phrase: "Hard power off", "asks to hard power off".
    let mut what = ask.what.chars();
    let first = what.next().into_iter().flat_map(char::to_lowercase);
    let what: String = first.chain(what).collect();
    let on = ask
        .machine
        .as_ref()
        .map_or(String::new(), |m| format!(" · {}", m.name));
    format!("{} asks to {what}{on}", ask.client)
}

/// The fixed fields: the machine and its connection and owner, what a console grant means,
/// someone else's machine, and the rule that made it ask.
fn facts(s: &State, ask: &Ask, k: &Kit) -> Vec<El> {
    let app = &*s.app;
    let conn = app.connection(ask.conn).map_or("", |c| c.name.as_str());
    let mut lines = Vec::new();
    match &ask.machine {
        Some(m) => {
            let name = &m.name;
            let id = bridge::machine_id(&bridge::short_ids(app), &m.r#ref);
            let owner = app.row(&m.r#ref).and_then(|r| r.vm.owner.as_ref());
            let owner = owner.map_or(String::new(), |o| format!(", owned by {}", o.name));
            lines.push(format!("{name} ({id}) on {conn}{owner}"));
            if ask.keys.contains(&Key::Console) {
                lines.push(format!(
                    "Lets {} see {name}'s screen, and type and click as whoever is signed in there.",
                    ask.client
                ));
            }
        }
        None => lines.push(format!("On {conn}")),
    }
    lines.extend(ask.also.clone());
    if ask.keys.contains(&Key::Others) {
        // A new machine's ask names the vApp it goes into as its machine.
        lines.push(match ask.what == key_label(Key::CreateVm) {
            true => "It goes into someone else's vApp.".into(),
            false => "It's someone else's machine.".into(),
        });
    }
    lines.extend(ask.why.clone());
    // A line break an agent's text brought into a sentence would add lines of its own.
    let line = |l: String| {
        let l = l.replace(char::is_control, " ");
        text(l).font(k.ty.small).color(k.c.text_muted).wrap()
    };
    lines.into_iter().map(line).collect()
}

/// Deny…, Allow ▾ and Approve; for a console, "Allow once" and 30 minutes, the primary answer.
fn answers(s: &State, ask: &Ask, k: &Kit, layer: &mut Vec<El>) -> El {
    let id = ask.id.clone();
    let buttons = row().key("ask-answers").gap(8.0).center_y();
    if let Some((_, reason)) = (s.mcp.window.deny.as_ref()).filter(|(d, _)| *d == id) {
        let input = TextInput::new(reason)
            .label("Why")
            .placeholder("Optional, the agent sees it")
            .on_edit(|s: &mut State| &mut s.mcp.window.deny.get_or_insert_default().1)
            .on_submit(deny_with_reason)
            .build(k)
            .key("ask-reason");
        let cancel = Button::new("Cancel")
            .variant(ButtonVariant::Ghost)
            .on_press(|s: &mut State| s.mcp.window.deny = None);
        let deny = Button::new("Deny")
            .variant(ButtonVariant::Danger)
            .on_press_tx(deny_with_reason);
        return buttons
            .child(input)
            .child(cancel.build(k).key("ask-cancel"))
            .child(deny.build(k).key("ask-deny"));
    }
    let console = ask.keys.contains(&Key::Console);
    let thirty = console && ask.offers_machine();
    let deny = Button::new("Deny…")
        .variant(ButtonVariant::Ghost)
        .on_press({
            let id = id.clone();
            move |s: &mut State| s.mcp.window.deny = Some((id.clone(), TextEdit::default()))
        });
    let approve = Button::new(if console { "Allow once" } else { "Approve" })
        .variant(match thirty {
            true => ButtonVariant::Neutral,
            false => ButtonVariant::Submit,
        })
        .on_press(on(&id, Answer::Approve));
    let buttons = buttons
        .child(deny.build(k).key("ask-deny-open"))
        .child(allow_menu(s, ask, k, layer))
        .child(approve.build(k).key("ask-approve"));
    if !thirty {
        return buttons;
    }
    let minutes = Button::new("30 minutes")
        .variant(ButtonVariant::Submit)
        .on_press(on(&id, Answer::ThirtyMinutes));
    buttons.child(minutes.build(k).key("ask-30-minutes"))
}

/// Allow ▾: Allow rules for the keys that asked, on this VM, this connection or everywhere.
/// Each item names what it allows.
fn allow_menu(s: &State, ask: &Ask, k: &Kit, layer: &mut Vec<El>) -> El {
    let open = s.mcp.window.menu.as_ref() == Some(&ask.id);
    let id = ask.id.clone();
    let trigger = Button::new("Allow ▾")
        .on_press(move |s: &mut State| {
            let open = s.mcp.window.menu.as_ref() == Some(&id);
            s.mcp.window.menu = (!open).then(|| id.clone());
        })
        .build(k);
    let keys: Vec<_> = (ask.keys.iter())
        .map(|&key| format!("\"{}\"", key_label(key)))
        .collect();
    let allows = format!("Allows {} from now on", keys.join(" and "));
    let conn = s.app.connection(ask.conn).map_or("", |c| c.name.as_str());
    let mut reaches = Vec::new();
    if let Some(m) = ask.machine.as_ref().filter(|_| ask.offers_machine()) {
        let always = ask.keys.contains(&Key::Console);
        let label = if always { "Always on" } else { "On" };
        reaches.push((Reach::Machine, format!("{label} {}", m.name)));
    }
    reaches.push((Reach::Connection, format!("On {conn}")));
    reaches.push((Reach::Everywhere, "Everywhere".into()));
    let mut menu = Menu::new(format!("ask-allow/{}", ask.id))
        .label("Allow")
        .trigger(trigger)
        .open(open)
        .on_close(|s: &mut State| s.mcp.window.menu = None);
    for (reach, label) in reaches {
        let item = MenuItem::new(label)
            .key(format!("allow/{reach:?}"))
            .description(allows.clone())
            .on_select(on(&ask.id, Answer::Allow(reach)));
        menu = menu.item(item);
    }
    menu.build(k, layer)
}

/// A handler that gives `answer` to ask `id`.
fn on(id: &str, answer: Answer) -> impl Fn(&mut State) + Clone + 'static {
    let id = id.to_owned();
    move |s: &mut State| give(s, &id, answer.clone())
}

fn deny_with_reason(s: &mut State, _: &mut rune::Tx) {
    let Some((id, reason)) = s.mcp.window.deny.take() else {
        return;
    };
    let reason = reason.text.trim().to_owned();
    give(s, &id, Answer::Deny((!reason.is_empty()).then_some(reason)));
}

/// Answers ask `id`. An answer that allows from now on changes the owner's settings at once
/// and saves them off the UI thread. A call that returned `waiting_for_owner` for it shows
/// the answer: Denied, or else Done, as it ended without an error and runs nothing itself.
pub fn give(s: &mut State, id: &str, answer: Answer) {
    s.mcp.window.deny = None;
    s.mcp.window.menu = None;
    let status = match answer {
        Answer::Deny(_) => Status::Denied,
        _ => Status::Done,
    };
    let asks = s.mcp.asks.clone();
    match asks.answer(id, answer, &mut s.mcp.settings.policy, Instant::now()) {
        Ok(save) => {
            s.mcp.calls.answered(id, status);
            if let Some(work) = save {
                crate::mcp::save(s, work);
            }
        }
        Err(why) => s.dispatch(Command::Notify(NoticeKind::Info, why)),
    }
}
