//! A machine's agent settings in the main window: the inspector's Agents section, with
//! what applies there, its console access, "Edit in Agents…" and its last three agent calls.
//! Console access is Off, 30 min or Always, here and in Permissions alike.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use baud_core::tuning::CONSOLE_GRANT;
use baud_core::{ObjectRef, PowerOp};
use baud_engine::{AppState, VmRow};
use rune::{El, col, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, SegmentedControl,
    glyphs,
};

use super::permissions::{Shown, rule_at};
use crate::State;
use crate::mcp::permit::{act_label, source_label};
use crate::mcp::policy::{Key, Machine, Policy, Scope, Value};
use crate::view::{Section, facts};

/// The Agents section of `r`'s inspector, while the agent server is on.
pub fn section(r: &VmRow, s: &State, k: &Kit) -> Option<El> {
    if !s.mcp.settings.enabled {
        return None;
    }
    let vm = r.vm.r#ref.clone();
    let body = move || {
        let p = &s.mcp.settings.policy;
        let conn = s.app.connection(vm.conn).map_or("", |c| c.name.as_str());
        // What a write there gets with no rule: YOLO, else its connection's mode or the global one.
        let (_, mode) = p.fallback(Key::Power(PowerOp::On), Some(vm.conn));
        let mut summary = source_label(&mode, conn);
        let scope = here(&vm);
        let now = Instant::now();
        let rules = (p.rules.iter())
            .filter(|r| r.scope.is(&scope) && r.until.is_none_or(|t| now < t) && r.holds(&s.app))
            .map(|r| r.key)
            .collect::<HashSet<_>>()
            .len();
        if rules > 0 {
            summary.push_str(&format!(" · {rules} set here"));
        }
        let edit = Button::new("Edit in Agents…")
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Small)
            .on_press({
                let vm = vm.clone();
                move |s: &mut State, tx: &mut rune::Tx| super::open_on(s, tx, vm.clone())
            });
        let calls = s.mcp.calls.last_on(&vm, 3);
        let line = |c: &crate::mcp::calls::Call| {
            let key = (c.on.as_ref()).map_or(&*c.action, |on| act_label(on.key, &c.tool));
            let local = crate::format::local(c.at);
            let at = format!("{:02}:{:02}", local.hour, local.minute);
            text(format!("{key} · {} · {at}", c.status.label()))
                .font(k.ty.small)
                .color(k.c.text_muted)
        };
        let recent = match calls.is_empty() {
            true => vec![text("None").font(k.ty.small).color(k.c.text_muted)],
            false => calls.iter().map(line).collect(),
        };
        let list = facts()
            .item("Mode", summary)
            .item_el("Console access", console_access(s, &vm, k))
            .item_el("Last calls", col().gap(2.0).children(recent));
        col()
            .key("agents-section")
            .w_full()
            .gap(12.0)
            .child(list.build(k))
            .child(edit.build(k).key("agents-edit"))
    };
    Some(crate::view::section(s, k, Section::Agents, None, body))
}

/// The scope of `vm`'s own rules, whatever its identity, to find them by.
fn here(vm: &ObjectRef) -> Scope {
    Shown::Machine(vm.clone()).scope()
}

/// How long `vm`'s 30 minutes of console access has left, while it has some: "23 min left".
pub(super) fn grant_left(
    p: &Policy,
    app: &AppState,
    vm: &ObjectRef,
    now: Instant,
) -> Option<String> {
    let until = console_now(p, app, vm, now).1?;
    let minutes = (until - now + Duration::from_secs(59)).as_secs() / 60;
    Some(format!("{minutes} min left"))
}

/// What `vm`'s console gets now, its own rule or else what it inherits, and when a timed
/// grant ends.
fn console_now(
    p: &Policy,
    app: &AppState,
    vm: &ObjectRef,
    now: Instant,
) -> (Value, Option<Instant>) {
    match rule_at(p, app, Key::Console, &here(vm), now) {
        Some(r) => (r.value, r.until),
        None => (p.inherited(Key::Console, &here(vm)).0, None),
    }
}

/// `vm`'s console access: Off, 30 minutes (with its time left and ✕) or Always, as it stands
/// now. Off where a wider setting would allow it means agents ask first.
pub(super) fn console_access(s: &State, vm: &ObjectRef, k: &Kit) -> El {
    let p = &s.mcp.settings.policy;
    let now = Instant::now();
    let machine = Machine::of(&s.app, vm);
    let picked = match console_now(p, &s.app, vm, now) {
        (Value::Allow, Some(_)) => 1,
        (Value::Allow, None) => 2,
        _ => 0,
    };
    let at = vm.clone();
    let mut choice = SegmentedControl::new(&["Off", "30 min", "Always"], Some(picked))
        .label("Console access")
        .fit()
        .on_pick(move |s: &mut State, i, _| set_console(s, &at, i));
    if machine.scope().is_none() {
        let why = crate::mcp::asks::NO_MACHINE;
        for i in 0..3 {
            choice = choice
                .segment_state(i, rune_kit::State::Disabled)
                .help(i, why);
        }
    }
    let mut out = col()
        .key("console-access")
        .gap(6.0)
        .child(choice.build(k).key("console-access-choice"));
    if let Some(left) = grant_left(p, &s.app, vm, now) {
        let at = vm.clone();
        let revoke = IconButton::new(&glyphs::CLOSE)
            .variant(IconButtonVariant::GhostMuted)
            .label("End console access now")
            .on_press(move |s: &mut State| {
                let policy = &mut s.mcp.settings.policy;
                policy.end_grant(&at);
                let work = policy.save();
                crate::mcp::save(s, work);
            });
        out = out.child(
            row()
                .gap(4.0)
                .center_y()
                .child(text(left).font(k.ty.small).color(k.c.text_muted))
                .child(revoke.build(k).key("console-grant-end")),
        );
    }
    out
}

/// Console access choice `i` for `vm`: Off, 30 minutes or Always.
fn set_console(s: &mut State, vm: &ObjectRef, i: usize) {
    let machine = Machine::of(&s.app, vm);
    let Some(scope) = machine.scope() else { return };
    let p = &mut s.mcp.settings.policy;
    let work = match i {
        1 => p.grant_console(&machine, Instant::now() + CONSOLE_GRANT),
        2 => Some(p.set_rule(Key::Console, scope, Some(Value::Allow))),
        // Off where agents already ask or are blocked changes nothing: a Deny stays.
        _ if console_now(p, &s.app, vm, Instant::now()).0 != Value::Allow => None,
        _ => {
            p.end_grant(vm);
            if console_now(p, &s.app, vm, Instant::now()).0 != Value::Allow {
                let work = p.save();
                return crate::mcp::save(s, work);
            }
            p.put(Key::Console, scope.clone(), None, None);
            let wider = p.inherited(Key::Console, &scope).0;
            let ask = (wider == Value::Allow).then_some(Value::Ask);
            Some(p.set_rule(Key::Console, scope, ask))
        }
    };
    if let Some(work) = work {
        crate::mcp::save(s, work);
    }
}
