//! Groups in the inspector: a group's own view, and the vApp card of a machine in a Cloud
//! Director vApp. Both carry the vApp icon, so what belongs to the vApp reads apart from what
//! belongs to the machine.

use std::time::SystemTime;

use baud_core::{ObjectRef, PlatformKind};
use baud_engine::{AppState, VmRow};
use rune::{El, Tx, col, icon, row, text};
use rune_kit::{Kit, Link};

use super::table::{dot, power_color};
use crate::rows::Group;
use crate::vapp::Place;
use crate::{State, row_key};

/// Whether `r` is in a Cloud Director vApp, which the inspector gives a card: its leases are
/// the vApp's.
pub fn vapp_section(s: &State, r: &VmRow) -> bool {
    let kind = s.app.connection(r.vm.r#ref.conn).map(|c| c.kind);
    r.vm.group.is_some() && kind == Some(PlatformKind::Vcd)
}

/// A group's view: its name, platform and owner, its controls where the platform has them, its
/// machines and leases, then its snapshot and description.
pub(super) fn inspector(g: &Group, s: &State, k: &Kit, now: SystemTime, layer: &mut Vec<El>) -> El {
    let (vms, c) = (s.app.vms(), &k.c);
    let lead = g.lead(vms);
    let platform = s.app.connection(g.group.r#ref.conn).map(|conn| {
        let noun = match conn.kind {
            PlatformKind::Proxmox => "pool",
            PlatformKind::Vcd | PlatformKind::Vsphere => "vApp",
        };
        format!("{} {noun} · {}", conn.kind.label(), conn.name)
    });
    let name = text(g.group.name.clone())
        .key("group-name")
        .font(k.ty.body_medium)
        .color(c.text_base)
        .wrap();
    let star = crate::favorites::button(s, &g.group.r#ref, k);
    let title = row()
        .w_full()
        .gap(6.0)
        .child(vapp_icon(k).mt(2.0))
        .child(name.grow(1.0).shrink().min_w(0.0))
        .child(star.key("group-favorite"));
    let mut head = col().gap(4.0).child(title);
    let small = |t: String| text(t).font(k.ty.small).color(c.text_muted).wrap();
    head = head.child(small(platform.unwrap_or_default()));
    // Its machines share one owner: the vApp's.
    if let Some(owner) = crate::power::owner(&lead.vm) {
        head = head.child(small(format!("Owned by {owner}")).key("group-owner"));
    }

    let mut machines = col().key("group-machines").w_full().gap(8.0);
    for &i in &g.members {
        machines = machines.child(machine(&vms[i], &s.app, k));
    }
    let facts = super::facts().item_el("Machines", machines);
    let rows = [
        Some(crate::lease::rows(facts, lead, s, k, now).build(k)),
        crate::vapp::details(&g.group, s, k, now, layer),
    ];
    let body = rows.into_iter().flatten();
    let controls = crate::vapp::controls(&g.group, s, Place::View, k, layer);
    [
        Some(head),
        controls,
        Some(body.fold(col().w_full().gap(16.0), El::child)),
    ]
    .into_iter()
    .flatten()
    .fold(
        col().key("details").w_full().padding(16.0).gap(16.0),
        El::child,
    )
}

/// One of a group's machines: its state (a spinner while a change runs on it) and its name,
/// which selects it.
fn machine(r: &VmRow, app: &AppState, k: &Kit) -> El {
    let vm = r.vm.r#ref.clone();
    let name = Link::new(r.vm.name.clone())
        .truncate()
        .on_press_tx(move |s: &mut State, tx: &mut Tx| show(s, &vm, tx))
        .build(k)
        .key(format!("group-machine/{}", r.vm.name));
    let state = text(r.vm.power.label())
        .font(k.ty.small)
        .color(k.c.text_muted);
    let lead = match crate::vapp::running(app, r) {
        Some(what) => crate::progress::mark(None, 10.0, what, k),
        None => dot(power_color(r.vm.power, k)),
    };
    row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(lead)
        .child(name.shrink().min_w(0.0))
        .child(row().grow(1.0))
        .child(state)
}

/// Selects the row of `obj`, a machine or a group, and scrolls to it, opening the machine's
/// group if it's closed.
fn show(s: &mut State, obj: &ObjectRef, tx: &mut Tx) {
    s.open_group_of(obj);
    s.ui.table.reveal(row_key(obj), tx);
}

/// The vApp icon, beside a vApp's name.
fn vapp_icon(k: &Kit) -> El {
    icon(&super::VAPP, 16.0).color(k.c.icon_muted).a11y_hidden()
}

/// The card of the vApp a machine is in, apart from what's the machine's own: a group named
/// "vApp {name}", with the vApp's name (which shows its row when it has one) and ⋯ in its
/// header, how many machines it has and whose it is, its lease rows, and its power buttons
/// when it has two or more machines, listed or not. A one-VM vApp has only ⋯: the machine's
/// power is its own.
pub(super) fn vapp(
    r: &VmRow,
    s: &State,
    k: &Kit,
    now: SystemTime,
    layer: &mut Vec<El>,
) -> Option<El> {
    let g = r.vm.group.as_ref().filter(|_| vapp_section(s, r))?;
    let has_row = s.ui.row_at.contains_key(&row_key(&g.r#ref));
    let name = if has_row {
        let group = g.r#ref.clone();
        Link::new(g.name.clone())
            .truncate()
            .help("Show the vApp and its machines")
            .on_press_tx(move |s: &mut State, tx: &mut Tx| show(s, &group, tx))
            .build(k)
    } else {
        text(g.name.clone())
            .font(k.ty.ui_medium)
            .color(k.c.text_base)
            .truncate()
    };
    let label = text("vApp").font(k.ty.ui_medium).color(k.c.text_muted);
    let mut head = row().w_full().h(20.0).gap(6.0).center_y();
    head = head.child(vapp_icon(k)).child(label);
    head = head.child(name.key("vapp-name").shrink().min_w(0.0));
    // Every machine in it, listed or not, once it's read.
    let detail = s.app.group_detail(&g.r#ref).and_then(|c| c.ok());
    let listed = crate::vapp::members(&s.app, &g.r#ref);
    let count = detail.map_or_else(|| listed.count(), |d| d.machines.len());
    let place = if count > 1 { Place::Card } else { Place::Lone };
    head = head.child(row().grow(1.0));
    head = head.child(crate::favorites::button(s, &g.r#ref, k).key("vapp-favorite"));
    head = head.children(crate::vapp::card_menu(g, s, place, k, layer));
    let mut about = format!("{count} machine{}", if count == 1 { "" } else { "s" });
    if let Some(owner) = crate::power::owner(&r.vm) {
        about = format!("{about} · Owned by {owner}");
    }
    let about = text(about).font(k.ty.small).color(k.c.text_muted).wrap();
    let rows = [
        Some(head),
        Some(about.key("vapp-about")),
        Some(crate::lease::rows(super::facts(), r, s, k, now).build(k)),
        crate::vapp::controls(g, s, place, k, layer),
    ];
    let card = col()
        .key("vapp-card")
        .role("group")
        .label(format!("vApp {}", g.name))
        .w_full()
        .padding(12.0)
        .gap(12.0)
        .radius(k.radius.md)
        .border(1.0, k.c.border_base);
    Some(rows.into_iter().flatten().fold(card, El::child))
}
