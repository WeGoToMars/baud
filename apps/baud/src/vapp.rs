//! A vApp's controls (Cloud Director), in its own view and in the card in each of its machines'
//! inspector: its power, offered as a machine's is (`power.rs`), and the rest in ⋯: discard the
//! suspended state, rename, lease lengths and owner, and delete. Its view's Snapshot row takes,
//! reverts and removes its one snapshot, in the dialogs a machine's use. Each follows the vApp's
//! own verdict and is dimmed with its reason when the user may not. Power off, Reset, Discard,
//! a revert or removal and Delete are confirmed first; the forms are in `forms.rs`. While a
//! change runs, the engine holds the vApp's machines, which show busy.

pub mod forms;

use std::rc::Rc;
use std::time::{Instant, SystemTime};

use baud_core::tuning::GROUP_FRESH;
use baud_core::{Action, GroupChange, GroupDetail, ObjectRef, PowerOp, PowerState, VmGroup};
use baud_engine::{AppState, Command, Op, Seen, VmRow};
use rune::{El, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, MenuItem};

use crate::power::{self, EVERYDAY, MORE, Power, START};
use crate::view::skeleton::{self, loading};
use crate::view::{fact, facts};
use crate::{Confirm, Modal, State};

pub use forms::{Form, dialog};

/// The listed machines in `group`.
pub(crate) fn members<'a>(
    app: &'a AppState,
    group: &'a ObjectRef,
) -> impl Iterator<Item = &'a VmRow> {
    let in_it = |r: &&VmRow| r.vm.group.as_ref().is_some_and(|g| g.r#ref == *group);
    app.vms().iter().filter(in_it)
}

/// What runs on the listed machine `r`, as its state shows it: its own power operation, or a
/// change to its whole vApp.
pub fn running(app: &AppState, r: &VmRow) -> Option<&'static str> {
    if let Some(op) = app.pending_power(&r.vm.r#ref) {
        return Some(op.label());
    }
    let g = r.vm.group.as_ref()?;
    let change = app.group(&g.r#ref)?.pending.as_ref()?;
    app.busy(&r.vm.r#ref, Op::Group).then(|| change.label())
}

/// Reads the details of the vApp the inspector shows: the selected group's, or the selected
/// machine's. The engine reads them only when they're missing, aged or from before its machines
/// changed; a failed read waits for Retry. Returns when they next age.
pub fn reads(s: &State, now: Instant) -> Option<Instant> {
    let group = match s.selected_group() {
        Some(g) => &g.group,
        None => {
            let r = s.selected()?;
            r.vm.group
                .as_ref()
                .filter(|_| crate::view::vapp_section(s, r))?
        }
    };
    if !s.ui.inspector.is_open() || !s.app.platform(group.r#ref.conn)?.groups {
        return None;
    }
    let cached = s.app.group_detail(&group.r#ref);
    if cached.is_some_and(|c| c.ok().is_none()) {
        return None;
    }
    s.dispatch(Command::LoadGroup(group.r#ref.clone()));
    cached.map(|c| c.at + GROUP_FRESH).filter(|due| *due > now)
}

/// Where a vApp's controls show, which decides what they offer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Its own view, with its row selected: its power, the rest in ⋯ beside it, and its
    /// snapshot's controls on the Snapshot row.
    View,
    /// The card in one of its machines' inspector, when it has two or more: its power in the
    /// card, the rest in the card's ⋯.
    Card,
    /// The card of a one-VM vApp: only ⋯, since the machine's own power covers the rest. It
    /// holds Power off, which stops the lease.
    Lone,
}

/// How far the vApp's details have come.
enum Status<'a> {
    Reading,
    Unread(&'a str),
    Deleting,
    Read(&'a GroupDetail),
}

/// The vApp's status, or `None` where its platform has no vApp controls.
fn status<'a>(g: &VmGroup, app: &'a AppState) -> Option<Status<'a>> {
    if !app.platform(g.r#ref.conn)?.groups {
        return None;
    }
    let view = app.group(&g.r#ref);
    let deleting = view.and_then(|v| v.pending.as_ref()) == Some(&GroupChange::Delete);
    Some(
        match view.and_then(|v| v.detail.as_ref()).map(|c| &c.result) {
            None => Status::Reading,
            Some(Err(why)) => Status::Unread(why),
            Some(Ok(_)) if deleting => Status::Deleting,
            Some(Ok(d)) => Status::Read(d),
        },
    )
}

/// How the vApp's power runs: waiting while a change to it or one of its machines' runs, as
/// the engine refuses a vApp change then.
fn power_of(g: &VmGroup, app: &AppState) -> Power {
    let pending = app.group(&g.r#ref).and_then(|v| v.pending.as_ref());
    let unsettled = members(app, &g.r#ref).any(|r| {
        app.pending_power(&r.vm.r#ref).is_some() || r.vm.power == PowerState::Transitioning
    });
    let group = g.r#ref.clone();
    Power {
        key: "vapp",
        noun: " vApp",
        busy: pending.is_some() || unsettled,
        pending: match pending {
            Some(GroupChange::Power(op)) => Some(*op),
            _ => None,
        },
        run: Rc::new(move |s, op| run(s, &group, op)),
    }
}

/// The vApp's power buttons where `place` has them, with ⋯ beside them in its view; a
/// placeholder until its verdicts are read, why they couldn't be, or "Deleting…". `None` where
/// its platform has no vApp controls, or a lone vApp's card once they're read.
pub fn controls(g: &VmGroup, s: &State, place: Place, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let app = &*s.app;
    let d = match status(g, app)? {
        Status::Reading | Status::Read(_) if place == Place::Lone => return None,
        Status::Reading => {
            // Power on goes over the everyday row only while its machines differ.
            let mut states = members(app, &g.r#ref).map(|r| r.vm.power);
            let first = states.next();
            let mixed = states.any(|p| Some(p) != first);
            let outline = power::outline(mixed, place == Place::View, k);
            return Some(loading("vapp-actions-loading", outline));
        }
        Status::Unread(why) => return Some(unread(&g.r#ref, why, k)),
        Status::Deleting => {
            let mark = crate::progress::mark(None, 12.0, "Delete", k);
            let says = text("Deleting…").font(k.ty.small).color(k.c.text_muted);
            let line = row().key("vapp-actions").gap(8.0).center_y();
            return Some(line.child(mark).child(says));
        }
        Status::Read(d) => d,
    };
    let power = power_of(g, app);
    let offers = power::offers(&d.actions);
    let button = |o, variant| power.button(o, variant, k);
    let start = power::pick(&offers, &START).into_iter().take(1);
    let start = start.map(|o| button(o, ButtonVariant::Submit)).collect();
    let everyday = power::pick(&offers, &EVERYDAY).into_iter();
    let everyday = everyday
        .map(|o| button(o, ButtonVariant::Neutral))
        .collect();
    let more = (place == Place::View).then(|| more(g, d, &power, &offers, place, s, k, layer));
    Some(power::arrange("vapp-actions", start, everyday, more))
}

/// The ⋯ in a vApp card's header: a placeholder until the vApp's verdicts are read.
pub fn card_menu(g: &VmGroup, s: &State, place: Place, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let app = &*s.app;
    match status(g, app)? {
        Status::Reading => Some(loading("vapp-more-loading", power::more_outline(k))),
        Status::Read(d) => {
            let offers = power::offers(&d.actions);
            Some(more(g, d, &power_of(g, app), &offers, place, s, k, layer))
        }
        Status::Unread(_) | Status::Deleting => None,
    }
}

/// Why the vApp's details couldn't be read, with Retry.
fn unread(group: &ObjectRef, why: &str, k: &Kit) -> El {
    let retry = Command::LoadGroup(group.clone());
    let says = text("Couldn't read the vApp")
        .font(k.ty.small)
        .color(k.c.text_muted)
        .wrap()
        .grow(1.0)
        .help(why.to_owned());
    let button = Button::new("Retry")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut State| s.dispatch(retry.clone()))
        .build(k)
        .key("vapp-retry");
    let line = row().key("vapp-actions").w_full().gap(8.0).center_y();
    line.child(says).child(button)
}

/// One of the vApp's own ⋯ items: the action whose verdict decides it, its key and label, what
/// it does (or nothing to say), and what choosing it does.
type Entry = (
    Action,
    &'static str,
    &'static str,
    &'static str,
    fn(&mut State, &ObjectRef),
);

const DISCARD: [Entry; 1] = [(
    Action::DiscardSuspended,
    "vapp-discard",
    "Discard vApp's suspended state",
    "Its suspended machines lose their saved memory",
    |s, g| confirm(s, g, GroupChange::DiscardSuspended),
)];

const EDITS: [Entry; 3] = [
    (
        Action::Rename,
        "vapp-rename",
        "Rename vApp…",
        "",
        forms::open_rename,
    ),
    (
        Action::EditLease,
        "vapp-leases",
        "vApp lease lengths…",
        "",
        forms::open_leases,
    ),
    (
        Action::ChangeOwner,
        "vapp-owner",
        "Change vApp owner…",
        "",
        forms::open_owner,
    ),
];

/// Take a snapshot, revert to it, remove it.
const SNAPSHOT: [Entry; 3] = [
    (
        Action::SnapshotCreate,
        "vapp-snapshot-take",
        "Take vApp snapshot…",
        "",
        take,
    ),
    (
        Action::SnapshotRevert,
        "vapp-snapshot-revert",
        "Revert vApp to snapshot…",
        "Changes since the snapshot are lost",
        |s, g| confirm_snapshot(s, g, GroupChange::RevertSnapshot),
    ),
    (
        Action::SnapshotDelete,
        "vapp-snapshot-remove",
        "Remove vApp snapshot…",
        "",
        |s, g| confirm_snapshot(s, g, GroupChange::RemoveSnapshot),
    ),
];

const DELETE: [Entry; 1] = [(
    Action::Delete,
    "vapp-delete",
    "Delete vApp…",
    "Deletes its machines and disks",
    |s, g| confirm(s, g, GroupChange::Delete),
)];

/// The menu item for `entry` on `d`'s vApp: dimmed with why the user may not (or while `busy`),
/// else saying what it does where it says something. `None` where the platform doesn't have it.
fn item(d: &GroupDetail, busy: bool, (action, key, label, about, go): Entry) -> Option<MenuItem> {
    let denied = power::offer(d.actions.verdict(action))?;
    let group = d.r#ref.clone();
    let mut item = MenuItem::new(label).key(key.to_owned());
    let about = denied.clone().unwrap_or_else(|| about.to_owned());
    if !about.is_empty() {
        item = item.description(about);
    }
    let item = item
        .disabled(denied.is_some() || busy)
        .on_select(move |s: &mut State| go(s, &group));
    Some(item)
}

/// Opens Take snapshot for the vApp: its name, and its memory while a machine in it runs.
fn take(s: &mut State, group: &ObjectRef) {
    let Some(d) = s.app.group_detail(group).and_then(|c| c.ok()) else {
        return;
    };
    let name = d.name.clone();
    let on = members(&s.app, group).any(|r| r.vm.power == PowerState::On);
    crate::snapshots::open_take(s, group, &name, on, false);
}

/// The ⋯ menu: the power operations that aren't buttons where `place` has them (Power off
/// alone for a lone vApp), then the vApp's own controls, each with what it does or why the
/// user may not.
#[allow(clippy::too_many_arguments)]
fn more(
    g: &VmGroup,
    d: &GroupDetail,
    power: &Power,
    offers: &[power::Offer],
    place: Place,
    s: &State,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let ops: &[PowerOp] = match place {
        Place::Lone => &[PowerOp::Off],
        Place::View | Place::Card => &MORE,
    };
    let ops = power::pick(offers, ops);
    let help = "More actions";
    let menu = power::more_shell("vapp-more", &g.r#ref, &s.ui.menu, help, k);
    let mut menu = power.items(menu, &ops, |op| match op {
        PowerOp::Off => "Unsaved work is lost",
        PowerOp::Reset => "Unsaved work is lost",
        PowerOp::Suspend => "Save its machines' memory and pause them",
        _ => "",
    });
    let busy = power.busy;
    let [rename, leases, owner] = EDITS.map(|e| item(d, busy, e));
    // The lengths are the machines' leases, read with them.
    let leases = leases.map(|i| match forms::lengths(&s.app, &g.r#ref) {
        Some(_) => i,
        None => i.disabled(true).description("Reading its leases…"),
    });
    // Where the vApp has no row, and so no view of its own, its card holds the snapshot's
    // controls.
    let snapshot = match s.ui.row_at.contains_key(&crate::row_key(&g.r#ref)) {
        true => Vec::new(),
        false => SNAPSHOT.map(|e| item(d, busy, e)).into(),
    };
    let sections = [
        DISCARD.map(|e| item(d, busy, e)).into(),
        vec![rename, leases, owner],
        snapshot,
        DELETE.map(|e| item(d, busy, e)).into(),
    ];
    let mut any = !ops.is_empty();
    for items in sections {
        let items: Vec<MenuItem> = items.into_iter().flatten().collect();
        if any && !items.is_empty() {
            menu = menu.separator();
        }
        any |= !items.is_empty();
        for i in items {
            menu = menu.item(i);
        }
    }
    menu.build(k, layer)
}

/// Runs `op` on the whole vApp, through its confirmation when it skips the guests.
fn run(s: &mut State, group: &ObjectRef, op: PowerOp) {
    if op.is_destructive() {
        confirm(s, group, GroupChange::Power(op));
    } else {
        s.dispatch(Command::ChangeGroup(
            group.clone(),
            GroupChange::Power(op),
            Seen::default(),
        ));
    }
}

/// Asks before `change`, saying what it does to the vApp and whose it is.
pub fn confirm(s: &mut State, group: &ObjectRef, change: GroupChange) {
    let app = &*s.app;
    let Some(d) = app.group_detail(group).and_then(|c| c.ok()) else {
        return;
    };
    let Some((title, what)) = warning(app, d, &change, str::to_owned) else {
        return;
    };
    let owner = members(app, group).find_map(|r| crate::power::Owner::of(&r.vm));
    let seen = app.seen(group);
    let group = group.clone();
    s.ui.open(Modal::Confirm(Confirm::Group {
        group,
        change,
        seen,
        title,
        about: what,
        owner,
    }));
}

/// [`confirm`] for a change to the snapshot the vApp has now, and no later one.
fn confirm_snapshot(s: &mut State, group: &ObjectRef, change: fn(ObjectRef) -> GroupChange) {
    let detail = s.app.group_detail(group).and_then(|c| c.ok());
    let snapshot = detail.and_then(|d| Some(d.snapshot.as_ref()?.r#ref.clone()));
    if let Some(snapshot) = snapshot {
        confirm(s, group, change(snapshot));
    }
}

/// The confirmation's title and what it says `change` does to `d`'s vApp, for the changes
/// that lose something; `None` for the rest. Its machines' names show as `named` gives them.
pub(crate) fn warning(
    app: &AppState,
    d: &GroupDetail,
    change: &GroupChange,
    named: fn(&str) -> String,
) -> Option<(String, String)> {
    let name = &d.name;
    let snapshot = d.snapshot.as_ref().map_or("", |s| s.name.as_str());
    Some(match change {
        GroupChange::Power(op @ (PowerOp::Reset | PowerOp::Off)) => (
            format!("{} {name}?", op.label()),
            "Unsaved work in its machines is lost.".into(),
        ),
        GroupChange::DiscardSuspended => (
            format!("Discard the suspended state of {name}?"),
            "Its suspended machines lose their saved memory.".into(),
        ),
        GroupChange::RevertSnapshot(_) => (
            format!("Revert {name} to “{snapshot}”?"),
            "Changes since then are lost.".into(),
        ),
        GroupChange::RemoveSnapshot(_) => {
            (format!("Remove the snapshot “{snapshot}”?"), String::new())
        }
        GroupChange::Delete => (
            format!("Delete vApp {name}?"),
            format!(
                "Deletes {}, with their disks. It can't be undone.",
                machines(app, d, named)
            ),
        ),
        _ => return None,
    })
}

/// The vApp's machines by name, as `named` gives each, in a sentence: "ubuntu-26 and
/// win11-build", and how many more aren't listed here.
pub(crate) fn machines(app: &AppState, d: &GroupDetail, named: fn(&str) -> String) -> String {
    let mut names: Vec<String> = (d.machines.iter())
        .filter_map(|vm| Some(named(&app.row(vm)?.vm.name)))
        .collect();
    let unlisted = d.machines.len() - names.len();
    if unlisted > 0 {
        names.push(format!("{unlisted} more"));
    }
    match names.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// The group view's rows from the vApp's details: its snapshot, and its description as notes.
/// A placeholder until they're read; `None` where the platform has no vApp controls or the
/// read failed (the controls say why).
pub fn details(
    g: &VmGroup,
    s: &State,
    k: &Kit,
    now: SystemTime,
    layer: &mut Vec<El>,
) -> Option<El> {
    let app = &*s.app;
    if !app.platform(g.r#ref.conn)?.groups {
        return None;
    }
    let Some(cached) = app.group_detail(&g.r#ref) else {
        let snapshot = facts().item_el("Snapshot", skeleton::value(k)).build(k);
        let shape = col().w_full().gap(16.0).child(snapshot);
        let shape = shape.child(crate::about::notes_outline(k));
        return Some(loading("vapp-details-loading", shape));
    };
    let d = cached.ok()?;
    let edit = power::offer(d.actions.verdict(Action::Rename)).map(|denied| {
        let saving = app.group(&g.r#ref).and_then(|v| v.pending.as_ref());
        let saving = matches!(saving, Some(GroupChange::Edit { .. }));
        crate::about::edit_button(&g.r#ref, denied, saving, k)
    });
    let notes = crate::about::notes(s, &g.r#ref, d.description.as_deref(), edit, k);
    let snapshot = facts().item_el("Snapshot", snapshot_row(g, d, s, k, now, layer));
    let rows = col().key("vapp-details").w_full().gap(16.0);
    Some(rows.child(snapshot.build(k)).child(notes))
}

/// The Snapshot row: the vApp's one snapshot, "+" to take it, and its ⋯ to revert to it or
/// remove it, as a machine's Snapshots section has them.
fn snapshot_row(
    g: &VmGroup,
    d: &GroupDetail,
    s: &State,
    k: &Kit,
    now: SystemTime,
    layer: &mut Vec<El>,
) -> El {
    let value = match &d.snapshot {
        Some(snap) => {
            let at = snap.created_at.map(|t| crate::format::ago(t, now));
            let line = [Some(snap.name.clone()), at].into_iter().flatten();
            line.collect::<Vec<_>>().join(" · ")
        }
        None => "None".into(),
    };
    let value = fact(value, k).key("vapp-snapshot");
    let mut line = row().w_full().gap(4.0).center_y();
    line = line.child(value.grow(1.0).shrink().min_w(0.0));
    let busy = power_of(g, &s.app).busy;
    let Some(why) = power::offer(d.actions.verdict(Action::SnapshotCreate)) else {
        return line;
    };
    let group = g.r#ref.clone();
    let take = move |s: &mut State| take(s, &group);
    let plus = crate::snapshots::plus("Take vApp snapshot", why, busy, take, k);
    line = line.child(plus.key("vapp-snapshot-take"));
    let Some(snap) = &d.snapshot else {
        return line;
    };
    let [_, revert, remove] = SNAPSHOT.map(|e| item(d, busy, e));
    let key = "vapp-snapshot-menu".into();
    let mut menu = crate::snapshots::row_menu_shell(key, snap, &s.ui.menu, false, k);
    for i in [revert, remove].into_iter().flatten() {
        menu = menu.item(i);
    }
    line.child(menu.build(k, layer))
}
