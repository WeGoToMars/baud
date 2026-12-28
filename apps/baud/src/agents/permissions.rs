//! Permissions: what agents may do everywhere, on a connection or on one machine. The
//! places are on the left, connections with the machines that have rules (or match the search).
//! On the right is the mode, or a machine's console access, over one row per action key: what
//! applies without a rule there, then Allow, Ask or Deny. What Default does is said once, above
//! the rows it applies to. A row decided by a rule set further out (on the connection or
//! Everywhere) names that rule. A change holds at once
//! and is saved; while a save fails, what it didn't keep says "Not saved".

use std::time::Instant;

use baud_core::{ConnectionId, ObjectRef};
use baud_engine::AppState;
use rune::{El, ScrollSpec, col, row, text};
use rune_kit::shell::SidebarRow;
use rune_kit::{
    Button, ButtonVariant, Callout, Checkbox, ControlSize, Kit, RadioGroup, RadioItem,
    SegmentedControl, TextInput,
};

use super::machine::{console_access, grant_left};
use crate::State;
use crate::config::console_typing::Speed;
use crate::mcp::permit::{capital, key_label, mode_label, setting};
use crate::mcp::policy::{Check, Key, Machine, Mode, Policy, Rule, Scope, Source, Value};
use crate::view::facts;

/// What each mode does, in [`Mode::ALL`]'s order.
const MODE_HELP: [&str; 4] = [
    "Agents can look, but every action is blocked.",
    "Every action asks you first.",
    "Changes run. Anything that can lose data, consoles and other people's machines ask first.",
    "Everything runs, except on other people's machines, which ask first.",
];

/// The headings the rows sit under, in order ([`heading`]).
const HEADINGS: [&str; 8] = [
    "Power",
    "Snapshots",
    "Settings",
    "Media",
    "Lease, owner and deleting",
    "New machines and uploads",
    "Consoles",
    "Someone else's machines",
];

/// Where Permissions looks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Shown {
    #[default]
    Everywhere,
    Connection(ConnectionId),
    Machine(ObjectRef),
}

impl Shown {
    /// The scope whose rules show here, whatever a machine's identity.
    pub(super) fn scope(&self) -> Scope {
        match self {
            Shown::Everywhere => Scope::All,
            Shown::Connection(conn) => Scope::Connection(*conn),
            Shown::Machine(vm) => Scope::Machine {
                vm: vm.clone(),
                identity: None,
                name: String::new(),
            },
        }
    }
}

pub fn tab(s: &State, k: &Kit) -> El {
    row()
        .key("permissions")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .pb(12.0)
        .gap(12.0)
        .child(places(s, k))
        .child(settings(s, k))
}

/// The heading `key`'s row sits under. Every key has one, so a new key shows.
fn heading(key: Key) -> &'static str {
    match key {
        Key::Power(_) | Key::BootIntoSetup | Key::DiscardSuspended => HEADINGS[0],
        Key::SnapshotCreate | Key::SnapshotRevert | Key::SnapshotDelete => HEADINGS[1],
        Key::Reconfigure | Key::EditBoot | Key::EditNotes | Key::Network | Key::Rename => {
            HEADINGS[2]
        }
        Key::InsertMedia | Key::EjectMedia | Key::InstallGuestTools => HEADINGS[3],
        Key::RenewLease | Key::EditLease | Key::ChangeOwner | Key::Delete => HEADINGS[4],
        Key::CreateVm | Key::CancelTransfer | Key::UploadLocal => HEADINGS[5],
        Key::Console => HEADINGS[6],
        Key::Others => HEADINGS[7],
    }
}

/// The rule for `key` at `scope` that still holds at `now`, timed console access included,
/// and for the machine there now ([`Rule::holds`]).
pub(super) fn rule_at<'a>(
    p: &'a Policy,
    app: &AppState,
    key: Key,
    scope: &Scope,
    now: Instant,
) -> Option<&'a Rule> {
    let holds = |r: &&Rule| r.until.is_none_or(|t| now < t) && r.holds(app);
    (p.rules.iter().filter(holds)).find(|r| r.key == key && r.scope.is(scope))
}

/// The value a save keeps for `key` at `scope`: timed access never is.
fn lasting(p: &Policy, key: Key, scope: &Scope) -> Option<Value> {
    let mut lasting = p.rules.iter().filter(|r| r.until.is_none());
    let rule = lasting.find(|r| r.key == key && r.scope.is(scope));
    rule.map(|r| r.value)
}

/// The left side: Everywhere, then each connection with its machines that have rules, the
/// one shown and those the search finds.
fn places(s: &State, k: &Kit) -> El {
    let (p, app, shown) = (&s.mcp.settings.policy, &*s.app, &s.mcp.window.shown);
    let find = TextInput::new(&s.mcp.window.find)
        .label("Find a machine")
        .placeholder("Find a machine")
        .width(Some(280.0))
        .on_edit(|s: &mut State| &mut s.mcp.window.find)
        .build(k)
        .key("permissions-find");
    let place = |label: String, about: String, at: Shown, depth: u8| {
        let key = match &at {
            Shown::Everywhere => "place/everywhere".to_owned(),
            Shown::Connection(conn) => format!("place/{}", conn.0),
            Shown::Machine(vm) => format!("place/{}/{}", vm.conn.0, vm.id),
        };
        SidebarRow::new(label)
            .height(40.0)
            .subtitle(about)
            .depth(depth)
            .selected(*shown == at)
            .on_select(move |s: &mut State, _| s.mcp.window.shown = at.clone())
            .build(k)
            .key(key)
    };
    let yolo = if p.yolo { " · YOLO on" } else { "" };
    let mut list = col()
        .key("places")
        .role("list")
        .label("Where")
        .w(230.0)
        .h_full()
        .gap(2.0)
        .scroll(ScrollSpec::default())
        .child(find)
        .child(place(
            "Everywhere".into(),
            format!("{}{yolo}", mode_label(p.mode)),
            Shown::Everywhere,
            0,
        ));
    let query = s.mcp.window.find.text.trim().to_lowercase();
    let now = Instant::now();
    for c in &app.connections {
        let mode = p.connection_modes.get(&c.id);
        let about = mode.map_or("Same as everywhere", |&m| mode_label(m));
        list = list.child(place(
            c.name.clone(),
            about.into(),
            Shown::Connection(c.id),
            0,
        ));
        // Machines with rules first, then the one shown and what the search finds.
        let mut machines: Vec<(ObjectRef, String)> = Vec::new();
        let mut add = |vm: &ObjectRef, name: &str| {
            if vm.conn == c.id && !machines.iter().any(|(v, _)| v == vm) {
                machines.push((vm.clone(), name.to_owned()));
            }
        };
        for r in p.rules.iter().filter(|r| r.until.is_none_or(|t| now < t)) {
            if let Scope::Machine { vm, name, .. } = &r.scope {
                add(vm, app.row(vm).map_or(name, |r| &r.vm.name));
            }
        }
        if let Shown::Machine(vm) = shown {
            add(vm, &Machine::of(app, vm).name);
        }
        if !query.is_empty() {
            let rows = app.vms().iter().map(|r| &r.vm);
            for vm in rows.filter(|vm| vm.name.to_lowercase().contains(&query)) {
                add(&vm.r#ref, &vm.name);
            }
        }
        for (vm, name) in machines {
            let scope = Shown::Machine(vm.clone()).scope();
            let here = (p.rules.iter())
                .filter(|r| r.scope.is(&scope) && r.until.is_none() && r.holds(app))
                .count();
            let about = match grant_left(p, app, &vm, now) {
                Some(left) => format!("Console · {left}"),
                None if here > 0 => format!("{here} set here"),
                None => String::new(),
            };
            list = list.child(place(name, about, Shown::Machine(vm), 1));
        }
    }
    list
}

/// The right side: the place's name, its mode or console access, and a row per key.
fn settings(s: &State, k: &Kit) -> El {
    let (p, app, shown) = (&s.mcp.settings.policy, &*s.app, &s.mcp.window.shown);
    let now = Instant::now();
    let at = shown.scope();
    // Where a rule here can be written: a machine a rule can tell from one made later under
    // its id (`Machine::scope`).
    let writable = match shown {
        Shown::Machine(vm) => Machine::of(app, vm).scope(),
        _ => Some(at.clone()),
    };
    // The title, and for a machine, the name of its connection, where a rule further out may
    // be set.
    let (title, conn) = match shown {
        Shown::Everywhere => ("Everywhere".to_owned(), String::new()),
        Shown::Connection(c) => (connection(s, *c), String::new()),
        Shown::Machine(vm) => (Machine::of(app, vm).name, connection(s, vm.conn)),
    };
    let here: Vec<Key> = (Key::ALL.into_iter())
        .filter(|&key| rule_at(p, app, key, &at, now).is_some())
        .collect();
    let clear = Button::new("Clear the rules here")
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .disabled(here.is_empty())
        .on_press({
            let at = at.clone();
            move |s: &mut State| clear_rules(s, &at)
        });
    let set_here = Checkbox::new(s.mcp.window.set_here)
        .label("Set here")
        .on_toggle(|s: &mut State| s.mcp.window.set_here ^= true);
    let top = row()
        .key("permissions-top")
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            text(title)
                .font(k.ty.body_medium)
                .grow(1.0)
                .truncate()
                .min_w(0.0),
        )
        .child(set_here.build(k).key("permissions-set-here"))
        .child(clear.build(k).key("permissions-clear"));
    let mut out = col()
        .key("permissions-settings")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .gap(14.0)
        .scroll(ScrollSpec::default())
        .child(top);
    out = match shown {
        Shown::Everywhere => out.child(mode_everywhere(s, k)),
        Shown::Connection(c) => out.child(connection_mode(s, *c, k)),
        Shown::Machine(vm) => {
            let mut console = facts().item_el("Console access", console_access(s, vm, k));
            if app.row(vm).is_some() {
                let speeds = [Speed::Standard, Speed::Fast, Speed::Turbo];
                let current = s.ui.console_typing.speed(vm);
                let picked = speeds.iter().position(|&speed| speed == current);
                let vm = vm.clone();
                let typing = SegmentedControl::new(
                    &["Standard (15 ms)", "Fast (5 ms)", "Turbo (0 ms)"],
                    picked,
                )
                .label("Typing speed")
                .fit()
                .on_pick(move |s, i, _| crate::console::set_typing_speed(s, &vm, speeds[i]))
                .build(k)
                .key("agent-typing-speed");
                console = console.item_el("Typing speed", typing);
            }
            out.child(console.build(k))
        }
    };
    let Some(writable) = writable else {
        let why = crate::mcp::asks::NO_MACHINE;
        return out.child(text(why).font(k.ty.small).color(k.c.text_muted).wrap());
    };
    for title in HEADINGS {
        let keys = Key::ALL.into_iter().filter(|&key| heading(key) == title);
        let keys: Vec<Key> = keys
            .filter(|key| here.contains(key) || !s.mcp.window.set_here && applies(app, shown, *key))
            .collect();
        if keys.is_empty() {
            continue;
        }
        out = out.child(text(title).font(k.ty.ui_medium).pt(4.0));
        // "Default allows" (or asks, or blocks) shows above the first row it applies to, and
        // again wherever it changes. A row decided by a rule further out names that rule instead.
        let mut said = None;
        for key in keys {
            let (value, source) = p.inherited(key, &writable);
            let ruled = matches!(source, Source::Rule(_));
            let own = ruled.then(|| capital(setting(&Check { key, value, source }, &conn)));
            // Allow, Ask and Deny, in `Value`'s order.
            let does = ["allows", "asks", "blocks"][value as usize];
            let line = (!ruled && said.replace(value) != Some(value))
                .then(|| text(format!("Default {does}")));
            let line = line.map(|l| l.font(k.ty.small).color(k.c.text_faint));
            let row = key_row(s, key, &writable, own, k);
            out = out.child(col().gap(4.0).children(line).child(row));
        }
    }
    out
}

/// Whether a rule for `key` can hold at `shown`. Canceling an upload or new machine is decided
/// on the connection, and so is starting one, but for a group's rules on what goes into it.
fn applies(app: &AppState, shown: &Shown, key: Key) -> bool {
    match (shown, key) {
        (Shown::Machine(_), Key::CancelTransfer) => false,
        (Shown::Machine(vm), Key::CreateVm | Key::UploadLocal) => app.row(vm).is_none(),
        _ => true,
    }
}

fn connection(s: &State, conn: ConnectionId) -> String {
    s.app
        .connection(conn)
        .map_or_else(String::new, |c| c.name.clone())
}

/// A "Not saved" mark, while a save fails, for a setting it didn't keep.
fn not_saved(s: &State, kept: impl FnOnce(&Policy, &Policy) -> bool, k: &Kit) -> Option<El> {
    let saved = crate::mcp::not_saved(s)?;
    let mark = text("Not saved").font(k.ty.small).color(k.c.danger.fg);
    (!kept(&s.mcp.settings.policy, saved)).then(|| mark.help("Lasts until baud quits"))
}

/// The mode everywhere, each with what it does, and YOLO beside them.
fn mode_everywhere(s: &State, k: &Kit) -> El {
    let p = &s.mcp.settings.policy;
    let mut group = RadioGroup::new().label("Mode everywhere");
    for (mode, help) in Mode::ALL.into_iter().zip(MODE_HELP) {
        let pick = move |s: &mut State| {
            let work = s.mcp.settings.policy.set_mode(mode);
            crate::mcp::save(s, work);
        };
        let item = RadioItem::new(mode_label(mode), p.mode == mode).description(help);
        group = group.item(item.on_select(pick));
    }
    let yolo = Button::new(if p.yolo { "Turn off YOLO" } else { "YOLO" })
        .variant(if p.yolo {
            ButtonVariant::Neutral
        } else {
            ButtonVariant::Danger
        })
        .help("Full access everywhere until baud quits, other people's machines included")
        .on_press(|s: &mut State| {
            s.mcp.settings.policy.yolo ^= true;
            crate::mcp::settle(s);
        });
    let mut out = col().key("mode-everywhere").gap(10.0).child(
        row()
            .gap(16.0)
            .child(group.build(k).key("mode").grow(1.0))
            .child(yolo.build(k).key("perm-yolo")),
    );
    out = out.children(not_saved(s, |p, saved| p.mode == saved.mode, k));
    if p.yolo {
        let warning = Callout::warning().title("YOLO is on").description(
            "Agents may do anything anywhere until baud quits, other people's machines \
             included. Rules still apply.",
        );
        out = out.child(warning.build(k).key("yolo-on"));
    }
    out
}

/// Connection `conn`'s own mode, or the mode everywhere; with Full access where the platform
/// records owners, whether that includes other people's machines.
fn connection_mode(s: &State, conn: ConnectionId, k: &Kit) -> El {
    let p = &s.mcp.settings.policy;
    let own = p.connection_modes.get(&conn).copied();
    let mut group = RadioGroup::new().label("Mode here");
    let same = format!("Same as everywhere ({})", mode_label(p.mode));
    let choices = std::iter::once((None, same, ""));
    let modes = Mode::ALL.into_iter().zip(MODE_HELP);
    let choices = choices.chain(modes.map(|(m, help)| (Some(m), mode_label(m).to_owned(), help)));
    for (mode, label, help) in choices {
        let pick = move |s: &mut State| {
            let work = s.mcp.settings.policy.set_connection_mode(conn, mode);
            crate::mcp::save(s, work);
        };
        let item = RadioItem::new(label, own == mode);
        let item = if help.is_empty() {
            item
        } else {
            item.description(help)
        };
        group = group.item(item.on_select(pick));
    }
    let mut out = col()
        .key("mode-connection")
        .gap(10.0)
        .child(group.build(k).key("mode"));
    let kept = |p: &Policy, saved: &Policy| {
        p.connection_modes.get(&conn) == saved.connection_modes.get(&conn)
    };
    out = out.children(not_saved(s, kept, k));
    if p.yolo {
        let line = "YOLO overrides this until baud quits";
        out = out.child(
            text(line)
                .font(k.ty.small)
                .color(k.c.warning.fg)
                .wrap()
                .key("yolo-overrides"),
        );
    }
    let owners = s.app.platform(conn).is_some_and(|p| p.owners);
    if own == Some(Mode::Full) && owners {
        let scope = Scope::Connection(conn);
        let others = lasting(p, Key::Others, &scope) == Some(Value::Allow);
        let check = Checkbox::new(others)
            .label("Including other people's machines")
            .on_toggle(move |s: &mut State| {
                let value = (!others).then_some(Value::Allow);
                let work = s
                    .mcp
                    .settings
                    .policy
                    .set_rule(Key::Others, scope.clone(), value);
                crate::mcp::save(s, work);
            });
        out = out.child(check.build(k).key("full-others"));
    }
    out
}

/// `key`'s row at `scope`: its name, with a dot when a rule is set here. Under the name goes
/// `line`, naming the rule further out that Default follows, if one decides it. Then come the
/// Default, Allow, Ask and Deny choices.
fn key_row(s: &State, key: Key, scope: &Scope, line: Option<String>, k: &Kit) -> El {
    let p = &s.mcp.settings.policy;
    let here = rule_at(p, &s.app, key, scope, Instant::now()).map(|r| r.value);
    let line = line.map(|l| text(l).font(k.ty.small).color(k.c.text_faint).wrap());
    let picked = here.map_or(0, |v| 1 + v as usize);
    let name = key.name();
    let at = scope.clone();
    let choice = SegmentedControl::new(&["Default", "Allow", "Ask", "Deny"], Some(picked))
        .label(key_label(key))
        .fit()
        .on_pick(move |s: &mut State, i, _| {
            let value = i.checked_sub(1).map(|i| Value::ALL[i]);
            let work = s.mcp.settings.policy.set_rule(key, at.clone(), value);
            crate::mcp::save(s, work);
        });
    let dot = text(if here.is_some() { "●" } else { "" })
        .font(k.ty.small)
        .color(k.c.info.icon)
        .w(10.0);
    let label = col()
        .grow(1.0)
        .min_w(0.0)
        .child(text(key_label(key)).font(k.ty.ui).wrap())
        .children(line);
    let kept = |p: &Policy, saved: &Policy| lasting(p, key, scope) == lasting(saved, key, scope);
    row()
        .key(format!("perm/{name}"))
        .w_full()
        .gap(8.0)
        .center_y()
        .child(dot)
        .child(label)
        .children(not_saved(s, kept, k))
        .child(choice.build(k).key(format!("rule-{name}")))
}

/// "Clear the rules here": every rule at `at`, timed console access included, in one save.
fn clear_rules(s: &mut State, at: &Scope) {
    let p = &mut s.mcp.settings.policy;
    let keys: Vec<Key> = (p.rules.iter().filter(|r| r.scope.is(at)))
        .map(|r| r.key)
        .collect();
    for key in keys {
        p.put(key, at.clone(), None, None);
    }
    let work = p.save();
    crate::mcp::save(s, work);
}
