//! The inspector's Snapshots section: the machine's snapshots (name, age, size, memory, which
//! one is current), a "+" that takes one, and per snapshot a ⋯ menu to revert to it or delete
//! it, both confirmed. The list is read only while the section is open (`sync_reads`, cached
//! per VM in `AppState::snapshots` and reread once stale); every change goes through
//! the engine, which follows the task and rereads the list.

use std::time::SystemTime;

use baud_core::ActionSet;
use baud_core::{
    Action, GroupChange, ObjectKind, ObjectRef, PowerState, Snapshot, SnapshotFeatures,
    SnapshotSpec, Verdict, size_label,
};
use baud_engine::{Cached, Command, Facet, Seen, SnapshotOp, VmRow};
use rune::{El, Icon, TextEdit, col, icon, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Field, IconButton,
    IconButtonVariant, Kit, Menu, MenuItem, Switch, TextInput, glyphs,
};

use crate::view::{MORE, Section, skeleton};
use crate::{Modal, Popup, State, Ui};

/// A memory module: the snapshot holds the machine's memory.
static MEMORY: Icon = Icon {
    name: "baud-memory",
    view: 16.0,
    body: r#"<rect x="2" y="4.5" width="12" height="6" rx="1" stroke="currentColor" stroke-width="1.2" fill="none"/><path d="M4.5 10.5v2M7 10.5v2M9.5 10.5v2M12 10.5v2M5 6.75v1.5M8 6.75v1.5M11 6.75v1.5" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" fill="none"/>"#,
};

/// The "Take snapshot" dialog.
pub struct TakeForm {
    /// The machine, or the vApp (Cloud Director), it snapshots.
    pub vm: ObjectRef,
    /// The machine as it was when the dialog opened.
    pub seen: Seen,
    pub vm_name: String,
    /// The platform's names are identifiers ([`SnapshotFeatures::identifier_names`]).
    pub identifiers: bool,
    pub name: TextEdit,
    pub memory: bool,
    pub quiesce: bool,
    /// What the dialog offers, fixed when it opens.
    pub offer_memory: bool,
    pub offer_quiesce: bool,
}

/// A revert or delete waiting for the user to confirm it.
pub struct SnapConfirm {
    pub target: crate::power::Target,
    pub snapshot: ObjectRef,
    pub name: String,
    pub revert: bool,
    /// Reverting leaves the machine off: it runs now and the snapshot has no memory.
    pub powers_off: bool,
}

// ── Section ─────────────────────────────────────────────────────────────────────────────

/// The inspector's Snapshots section, or `None` where the platform doesn't have it.
pub fn section(r: &VmRow, s: &State, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let vm = &r.vm.r#ref;
    let features = s.app.platform(vm.conn)?.snapshots?;
    let actions = s.app.actions(vm);
    if r.vm.is_template {
        return None;
    }
    let view = s.app.snapshots(vm);
    let pending = s.app.vm(vm).and_then(|v| v.pending_snapshot.as_ref());
    let busy = pending.is_some() || (s.app.loading(vm, Facet::Snapshots) && view.is_some());
    let mut trailing = row().gap(4.0).center_y();
    if busy {
        let done = pending
            .is_some()
            .then(|| crate::progress::of_vm(&s.app, vm))
            .flatten();
        trailing =
            trailing.child(crate::progress::mark(done, 12.0, "Snapshot", k).key("snapshots-busy"));
    }
    let trailing = trailing.child(take_button(r, actions, pending.is_some(), k));
    let (ui, done) = (&s.ui, crate::progress::of_vm(&s.app, vm));
    let body = move || body(r, actions, view, pending, features, ui, done, k, layer);
    Some(crate::view::section(
        s,
        k,
        Section::Snapshots,
        Some(trailing),
        body,
    ))
}

/// Why the user may not do `action` now, or `None` when they may.
fn denied(actions: Option<&ActionSet>, action: Action) -> Option<String> {
    match actions.map(|a| a.verdict(action)) {
        None => Some("Permissions must be checked first".into()),
        Some(Verdict::Denied(reason)) => Some(reason.message()),
        Some(Verdict::Allowed | Verdict::Unknown) => None,
    }
}

fn take_button(r: &VmRow, actions: Option<&ActionSet>, pending: bool, k: &Kit) -> El {
    let why = denied(actions, Action::SnapshotCreate);
    let row = r.clone();
    let take = move |s: &mut State| open_take_vm(s, &row);
    plus("Take snapshot", why, pending, take, k).key("snapshot-take")
}

/// "+", named `label`, which runs `take`: dimmed with `why` the user may not, or while `busy`.
pub fn plus(
    label: &str,
    why: Option<String>,
    busy: bool,
    take: impl Fn(&mut State) + 'static,
    k: &Kit,
) -> El {
    IconButton::new(&glyphs::PLUS)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label(label)
        .help(why.clone().unwrap_or_else(|| label.into()))
        .disabled(why.is_some() || busy)
        .on_press(take)
        .build(k)
}

/// A snapshot's ⋯ menu keyed `key`, open while its popup is; `hover` shows its trigger only
/// while the row is hovered or has focus.
pub fn row_menu_shell(key: String, snap: &Snapshot, open: bool, hover: bool, k: &Kit) -> Menu {
    let target = snap.r#ref.clone();
    let label = format!("Actions for {}", snap.name);
    let mut trigger = IconButton::new(&MORE)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .expanded(open)
        .label(label.clone())
        .on_press(move |s: &mut State| s.ui.popup.toggle(Popup::Snapshot(target.clone())))
        .build(k);
    if hover && !open {
        trigger = trigger.group_opacity(0.0, 1.0);
    }
    Menu::new(key)
        .label(label)
        .trigger(trigger)
        .open(open)
        .placement(rune_kit::Placement::BottomEnd)
        .on_close(|s: &mut State| s.ui.popup = Popup::None)
}

/// `done` is how far along the pending revert or delete's task is, when it says.
#[allow(clippy::too_many_arguments)]
fn body(
    r: &VmRow,
    actions: Option<&ActionSet>,
    view: Option<&Cached<Vec<Snapshot>>>,
    pending: Option<&SnapshotOp>,
    features: SnapshotFeatures,
    ui: &Ui,
    done: Option<f32>,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let popup = &ui.popup;
    let muted = |t: String| {
        text(t)
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap()
            .w_full()
    };
    match view.map(|v| &v.result) {
        None => {
            // Two snapshots: a name over when it was taken.
            let snap = || {
                let name = col().py(4.0).gap(1.0).child(skeleton::value(k));
                name.child(skeleton::label(k))
            };
            skeleton::loading("snapshots-loading", skeleton::rows(2, 2.0, snap))
        }
        Some(Err(why)) => text(why.clone())
            .font(k.ty.small)
            .color(k.c.danger.fg)
            .wrap()
            .w_full()
            .key("snapshots-error"),
        Some(Ok(list)) if list.is_empty() => muted("No snapshots".into()).key("snapshots-empty"),
        Some(Ok(list)) => {
            let now = ui.now;
            tree_order(list).into_iter().fold(
                col().key("snapshots").w_full().gap(2.0),
                |c, (snap, depth)| {
                    let depth = if features.tree { depth } else { 0 };
                    c.child(snapshot_row(
                        r,
                        actions,
                        snap,
                        depth,
                        list.len(),
                        features,
                        popup,
                        pending,
                        done,
                        now,
                        k,
                        layer,
                    ))
                },
            )
        }
    }
}

/// Parents before their children, siblings oldest first, with each one's depth.
fn tree_order(list: &[Snapshot]) -> Vec<(&Snapshot, usize)> {
    fn walk<'a>(
        list: &'a [Snapshot],
        parent: Option<&ObjectRef>,
        depth: usize,
        out: &mut Vec<(&'a Snapshot, usize)>,
    ) {
        let mut kids: Vec<&Snapshot> = list
            .iter()
            .filter(|s| s.parent.as_ref() == parent)
            .collect();
        kids.sort_by_key(|s| s.created_at);
        for kid in kids {
            out.push((kid, depth));
            walk(list, Some(&kid.r#ref), depth + 1, out);
        }
    }
    let mut out = Vec::with_capacity(list.len());
    // Roots, and orphans whose parent isn't listed.
    let known = |p: &ObjectRef| list.iter().any(|s| &s.r#ref == p);
    let mut roots: Vec<&Snapshot> = list
        .iter()
        .filter(|s| s.parent.as_ref().is_none_or(|p| !known(p)))
        .collect();
    roots.sort_by_key(|s| s.created_at);
    for root in roots {
        out.push((root, 0));
        walk(list, Some(&root.r#ref), 1, &mut out);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn snapshot_row(
    r: &VmRow,
    actions: Option<&ActionSet>,
    snap: &Snapshot,
    depth: usize,
    count: usize,
    features: SnapshotFeatures,
    popup: &Popup,
    pending: Option<&SnapshotOp>,
    done: Option<f32>,
    now: SystemTime,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let detail = [
        snap.created_at.map(|t| crate::format::ago(t, now)),
        snap.size_bytes.map(size_label),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    let mut name_line = row().gap(6.0).center_y().child(
        text(snap.name.clone())
            .font(k.ty.ui)
            .color(k.c.text_base)
            .truncate()
            .shrink()
            .min_w(0.0),
    );
    if snap.includes_memory == Some(true) {
        name_line = name_line.child(
            icon(&MEMORY, 14.0)
                .color(k.c.text_faint)
                .help("Includes memory")
                .key("memory"),
        );
    }
    if snap.is_current && count > 1 {
        name_line = name_line.child(
            Badge::new("Current")
                .variant(BadgeVariant::Subtle)
                .build(k)
                .key("current"),
        );
    }
    let mut info = col().gap(1.0).grow(1.0).shrink().child(name_line);
    if !detail.is_empty() {
        info = info.child(
            text(detail)
                .font(k.ty.small)
                .color(k.c.text_faint)
                .truncate(),
        );
    }
    let busy_here =
        matches!(pending, Some(SnapshotOp::Revert(x) | SnapshotOp::Delete(x)) if x == &snap.r#ref);
    let open = matches!(popup, Popup::Snapshot(open) if *open == snap.r#ref);
    let trailing = if busy_here {
        crate::progress::mark(done, 12.0, "Snapshot", k)
    } else {
        row_menu(
            r,
            actions,
            snap,
            features,
            open,
            pending.is_some(),
            k,
            layer,
        )
    };
    row()
        .key(format!("snapshot/{}", snap.r#ref.id))
        .w_full()
        .gap(8.0)
        .pl(12.0 * depth.min(4) as f32)
        .py(4.0)
        .center_y()
        .hover_group()
        .child(info)
        .child(trailing)
}

#[allow(clippy::too_many_arguments)]
fn row_menu(
    r: &VmRow,
    actions: Option<&ActionSet>,
    snap: &Snapshot,
    features: SnapshotFeatures,
    open: bool,
    busy: bool,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let revert_why = denied(actions, Action::SnapshotRevert).or_else(|| {
        (!features.revert_any && !snap.is_current)
            .then(|| "Only the current snapshot can be reverted".into())
    });
    let delete_why = denied(actions, Action::SnapshotDelete);
    let confirm = |revert: bool| {
        let (row, snapshot, name) = (r.clone(), snap.r#ref.clone(), snap.name.clone());
        let powers_off =
            revert && r.vm.power == PowerState::On && snap.includes_memory != Some(true);
        move |s: &mut State| {
            s.ui.popup = Popup::None;
            s.ui.open(Modal::SnapshotConfirm(SnapConfirm {
                target: crate::power::Target::of(&s.app, &row),
                snapshot: snapshot.clone(),
                name: name.clone(),
                revert,
                powers_off,
            }));
        }
    };
    let item = |label: &str, key: &str, why: Option<String>| {
        let mut i = MenuItem::new(label)
            .key(key.to_owned())
            .danger(true)
            .disabled(why.is_some() || busy);
        if let Some(why) = why {
            i = i.description(why);
        }
        i
    };
    let key = format!("snapshot-menu/{}", snap.r#ref.id);
    row_menu_shell(key, snap, open, true, k)
        .item(item("Revert", "snapshot-revert", revert_why).on_select(confirm(true)))
        .item(item("Delete", "snapshot-delete", delete_why).on_select(confirm(false)))
        .build(k, layer)
}

// ── Take ────────────────────────────────────────────────────────────────────────────────

/// The name the dialog starts with: the local time, as an identifier where names must be one.
pub fn default_name(identifiers: bool, now: rune::LocalTime) -> String {
    let (y, mo, d, h, mi) = (now.year, now.month, now.day, now.hour, now.minute);
    if identifiers {
        format!("snap-{y:04}{mo:02}{d:02}-{h:02}{mi:02}")
    } else {
        format!("Snapshot {y:04}-{mo:02}-{d:02} {h:02}:{mi:02}")
    }
}

/// Why `name` can't be a snapshot's name, if it can't.
pub fn name_problem(identifiers: bool, name: &str) -> Option<&'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Some("Enter a name");
    }
    if identifiers {
        let ok = (2..=40).contains(&name.len())
            && name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !ok {
            return Some("2 to 40 letters, digits, - and _, starting with a letter");
        }
    }
    None
}

fn open_take_vm(s: &mut State, r: &VmRow) {
    let on = r.vm.power == PowerState::On;
    let tools_off = matches!(
        r.vm.agent,
        baud_core::GuestAgentState::NotRunning | baud_core::GuestAgentState::NotInstalled
    );
    // Containers have no memory to keep (Proxmox refuses).
    let memory = on && r.vm.r#ref.kind != ObjectKind::Container;
    open_take(s, &r.vm.r#ref, &r.vm.name, memory, on && !tools_off);
}

/// Opens the dialog for `target`, a machine or a vApp, named `name`. It offers to keep the
/// memory where `memory` and to quiesce where `quiesce`, if the platform can.
pub fn open_take(s: &mut State, target: &ObjectRef, name: &str, memory: bool, quiesce: bool) {
    let Some(features) = s.app.platform(target.conn).and_then(|p| p.snapshots) else {
        return;
    };
    let identifiers = features.identifier_names;
    let now = crate::format::local(SystemTime::now());
    let mut text = TextEdit::new(default_name(identifiers, now));
    text.set_selection(0, text.text.len());
    s.ui.popup = Popup::None;
    s.ui.open(Modal::TakeSnapshot(TakeForm {
        vm: target.clone(),
        seen: s.app.seen(target),
        vm_name: name.to_owned(),
        identifiers,
        name: text,
        memory: false,
        quiesce: false,
        offer_memory: features.memory && memory,
        offer_quiesce: features.quiesce && quiesce,
    }));
}

fn take(s: &mut State) {
    let Modal::TakeSnapshot(f) = &s.ui.modal else {
        return;
    };
    if name_problem(f.identifiers, &f.name.text).is_some() {
        return;
    }
    let spec = SnapshotSpec {
        name: f.name.text.trim().to_owned(),
        description: None,
        memory: f.offer_memory && f.memory,
        // vSphere ignores quiescing when memory is kept.
        quiesce: f.offer_quiesce && f.quiesce && !(f.offer_memory && f.memory),
    };
    let (vm, seen) = (f.vm.clone(), f.seen);
    s.ui.modal = Modal::None;
    match (vm.kind, &s.engine) {
        (ObjectKind::VmGroup, _) => {
            s.dispatch(Command::ChangeGroup(vm, GroupChange::TakeSnapshot(spec)))
        }
        (_, Some(e)) => e.change_snapshot(vm, seen, SnapshotOp::Create(spec), |_| {}),
        (_, None) => {}
    }
}

fn form_mut(s: &mut State) -> &mut TakeForm {
    crate::dialog::form!(s, TakeSnapshot)
}

pub fn take_dialog(f: &TakeForm, k: &Kit, layer: &mut Vec<El>) {
    let pad = crate::view::dialog_padding(k);
    let problem = name_problem(f.identifiers, &f.name.text).filter(|_| !f.name.is_pristine());
    let input = TextInput::new(&f.name)
        .label("Name")
        .width(None)
        .invalid(problem.is_some())
        .on_edit(|s: &mut State| &mut form_mut(s).name)
        .on_submit(|s: &mut State, _| take(s))
        .build(k)
        .key("snapshot-name");
    let mut form = col()
        .key("snapshot-form")
        .w_full()
        .px(pad)
        .pb(pad)
        .gap(14.0)
        .child(
            Field::new()
                .label("Name")
                .control(input)
                .error_opt(problem)
                .build(k),
        );
    if f.offer_memory {
        form = form.child(
            Switch::new(f.memory)
                .label("Include memory")
                .on_toggle(|s: &mut State| {
                    let f = form_mut(s);
                    f.memory = !f.memory;
                })
                .build(k)
                .key("snapshot-memory"),
        );
    }
    if f.offer_quiesce {
        let off = f.offer_memory && f.memory;
        let mut q = Switch::new(f.quiesce && !off)
            .label("Quiesce guest file system")
            .disabled(off)
            .on_toggle(|s: &mut State| {
                let f = form_mut(s);
                f.quiesce = !f.quiesce;
            })
            .build(k)
            .key("snapshot-quiesce");
        if off {
            q = q.help("Not with memory");
        }
        form = form.child(q);
    }
    let close = crate::dialog::close;
    let buttons = row()
        .key("snapshot-buttons")
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .on_press(close)
                .build(k)
                .key("snapshot-cancel"),
        )
        .child(
            Button::new("Take snapshot")
                .variant(ButtonVariant::Submit)
                .disabled(problem.is_some())
                .on_press(take)
                .build(k)
                .key("snapshot-submit"),
        );
    Dialog::new("snapshot-take", format!("Snapshot {}", f.vm_name))
        .open(true)
        .fit()
        .width(400.0)
        .on_close(close)
        .child(form)
        .footer(buttons)
        .build(k, layer);
}

pub fn confirm_dialog(c: &SnapConfirm, k: &Kit, layer: &mut Vec<El>) {
    let (title, label) = if c.revert {
        (
            format!("Revert {} to “{}”?", c.target.name, c.name),
            "Revert",
        )
    } else {
        (format!("Delete snapshot “{}”?", c.name), "Delete")
    };
    let (vm, snapshot, revert) = (c.target.vm.clone(), c.snapshot.clone(), c.revert);
    let seen = c.target.seen;
    let close = crate::dialog::close;
    let buttons = row()
        .key("snapshot-confirm-buttons")
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .on_press(close)
                .build(k)
                .key("snapshot-confirm-cancel"),
        )
        .child(
            Button::new(label)
                .variant(ButtonVariant::Danger)
                .on_press(move |s: &mut State| {
                    s.ui.modal = Modal::None;
                    let op = if revert {
                        SnapshotOp::Revert(snapshot.clone())
                    } else {
                        SnapshotOp::Delete(snapshot.clone())
                    };
                    if let Some(e) = &s.engine {
                        e.change_snapshot(vm.clone(), seen, op, |_| {});
                    }
                })
                .build(k)
                .key("snapshot-confirm-ok"),
        );
    // What a revert throws away; a delete keeps the machine as it is.
    let what = match (c.revert, c.powers_off) {
        (false, _) => "",
        (true, false) => "Changes since then are lost.",
        (true, true) => "Changes since then are lost, and the machine will be off.",
    };
    let mut d = Dialog::new("snapshot-confirm", title)
        .open(true)
        .fit()
        .width(400.0)
        .on_close(close);
    if !what.is_empty() {
        d = d.description(what);
    }
    if let Some(owner) = &c.target.owner {
        d = d.child(owner.callout(k));
    }
    d.footer(buttons).build(k, layer);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn tree_order_puts_children_under_parents() {
        let conn = baud_core::ConnectionId::new();
        let r = |id: &str| ObjectRef::new(conn, ObjectKind::Snapshot, id);
        let at = |s: u64| Some(SystemTime::UNIX_EPOCH + Duration::from_secs(s));
        let snap = |id: &str, parent: Option<&str>, t: u64| Snapshot {
            r#ref: r(id),
            name: id.into(),
            description: None,
            parent: parent.map(r),
            created_at: at(t),
            includes_memory: None,
            is_current: false,
            size_bytes: None,
        };
        let list = vec![
            snap("c", Some("a"), 3),
            snap("b", Some("a"), 2),
            snap("a", None, 1),
            snap("d", Some("gone"), 4),
        ];
        let order: Vec<(&str, usize)> = tree_order(&list)
            .into_iter()
            .map(|(s, d)| (s.name.as_str(), d))
            .collect();
        assert_eq!(order, [("a", 0), ("b", 1), ("c", 1), ("d", 0)]);
    }
}
