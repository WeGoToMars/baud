//! The machines table, or why it's empty.

use std::borrow::Cow;
use std::time::SystemTime;

use baud_core::{Action, PowerState};
use baud_engine::{AppState, Command, ConnStatus, VmRow};
use rune::{Align, Color, El, col, el, row, text};
use rune_kit::{Button, ButtonVariant, Cell, Kit, Spinner, Table, TableColumn, TableStyle};

use super::owners;
use crate::rows::{Filter, Group, Row};
use crate::{State, format};

pub(super) fn machines(s: &State, k: &Kit, now: SystemTime) -> El {
    if s.ui.rows.is_empty() {
        return empty_state(s, k);
    }
    let cell_kit = k.clone();
    // A vApp's row and its machines share one tint, so what belongs to it reads as one block.
    // It's the text colour, as the kit's stripe is, but more than twice as strong, so a block
    // stands out from striped rows in dark and light alike. Hover mixes toward the selection
    // as a stripe's does; a selected row keeps the selection.
    let style = TableStyle::from_kit(k);
    let tint = k.alpha(k.c.text_base, 0.08);
    let hover = tint.mix(style.selected, 0.5);
    let table = Table::new(
        |s: &State| &s.ui.table,
        |s: &mut State| &mut s.ui.table,
        |s: &State| s.ui.rows.len(),
        |s: &State, i| Cow::Owned(s.ui.rows[i].key(s.app.vms())),
    )
    .name("Machines")
    // Groups of machines (vApps, pools) open and close under their own rows.
    .row_nesting(|s: &State, i| s.ui.rows[i].nesting())
    .tree_column("name")
    .tree_indent(24.0)
    .row(move |s: &State, i, r| {
        let row = &s.ui.rows[i];
        let in_group = matches!(
            row,
            Row::Group(_)
                | Row::Vm {
                    parent: Some(_),
                    ..
                }
        );
        match in_group && !s.ui.table.is_selected(&row.key(s.app.vms())) {
            true => r.fill(tint).hover(hover),
            false => r,
        }
    })
    .on_toggle(|s: &mut State, id, open, _| s.toggle_group(id, open))
    // Location lives in the inspector; the table keeps what you scan and sort by. In a narrow
    // window Name and Guest OS give way first, so State, Name, Guest OS and Size still fit in
    // the table beside the inspector at the smallest window; the IP address and lease go past
    // the edge.
    .column(
        TableColumn::new("power", "State")
            .width(state_width(s))
            .min(64.0)
            .sortable(),
    )
    .column(
        TableColumn::new("name", "Name")
            .flex(2.0)
            .min(96.0)
            .sortable(),
    )
    .column(
        TableColumn::new("os", "Guest OS")
            .flex(1.4)
            .min(56.0)
            .sortable(),
    )
    .column(TableColumn::new("size", "Size").width(112.0).min(84.0))
    .column(
        TableColumn::new("ip", "IP address")
            .width(120.0)
            .min(96.0)
            .sortable(),
    )
    .column(
        TableColumn::new("lease", "Lease")
            .width(68.0)
            .min(56.0)
            .align(Align::End)
            .sortable(),
    )
    .cell(move |s: &State, i, col| {
        let (vms, k) = (s.app.vms(), &cell_kit);
        let (r, in_group) = match &s.ui.rows[i] {
            Row::Group(g) => return group_cell(g, s, col, k, now),
            Row::Vm { vm, parent } => (&vms[*vm], parent.is_some()),
        };
        match col {
            "power" => Cell::el(power_cell(r, &s.app, k)),
            "name" if s.ui.favorites.stars.contains(&r.vm.r#ref) => {
                let name = text(r.vm.name.clone())
                    .font(k.ty.text_small)
                    .color(k.c.text_base)
                    .truncate()
                    .shrink()
                    .min_w(0.0)
                    .help_when_truncated(r.vm.name.clone());
                Cell::el(starred(name, k))
            }
            "name" => Cell::text(r.vm.name.clone()),
            "os" => Cell::text(r.vm.guest_os.clone().unwrap_or_else(|| "—".into())).muted(),
            "size" => Cell::text(format::hardware([&r.vm])).muted(),
            "ip" => Cell::text(format::ips(&r.vm)).mono(),
            // The lease is the group's, on its row.
            _ if in_group => Cell::text(""),
            _ => lease_cell(r.vm.expiry.as_ref().map(|e| e.at), k, now),
        }
    })
    .on_sort(|s: &mut State, col, dir, _| s.sort_rows(col, dir))
    // Double-click or Return: on a group, opens or closes it; on a machine, its console if it
    // has one, else its details.
    .on_open(|s: &mut State, id, _| {
        if let Some(g) = s.selected_group() {
            let open = !g.open;
            return s.toggle_group(id, open);
        }
        let console = s
            .selected()
            .filter(|r| can_open_console(r, &s.app))
            .map(|r| (r.vm.r#ref.clone(), r.vm.name.clone()));
        match console {
            Some((vm, name)) => crate::console::open(s, vm, name),
            None if !s.ui.inspector.is_open() => s.ui.inspector.toggle(),
            None => {}
        }
    })
    .zebra(true)
    .build(s, k)
    .grow(1.0)
    .min_h(0.0);
    col().key("machines").w_full().h_full().child(table)
}

/// Why the table is empty, for the connections it shows: there are none, they're signing in,
/// they failed, nothing is starred (Favorites), Mine leaves out every machine or every
/// favorite, or they have none.
fn empty_state(s: &State, k: &Kit) -> El {
    let mine = owners(s) == Some(true) && !s.app.show_all_vms;
    let shown = s.app.connections.iter();
    let shown: Vec<_> = shown.filter(|c| s.ui.filter.covers(c.id)).collect();
    let loading = shown.iter().any(|c| c.status == ConnStatus::Loading);
    let failures: Vec<&str> = shown.iter().filter_map(|c| c.status.failure()).collect();
    let failed = !loading && failures.len() == shown.len();
    // A connection signed in has a platform: only its list failed.
    let signed_in = shown.iter().any(|c| s.app.platform(c.id).is_some());
    let (title, go) = if shown.is_empty() {
        let add = action("Add connection", "empty/add", State::open_connect, k);
        ("", Some(add))
    } else if loading {
        ("Loading machines…", None)
    } else if failed && signed_in {
        ("Couldn't load machines", None)
    } else if failed {
        ("Not connected", None)
    } else if s.ui.filter == Filter::Favorites && (s.ui.favorites.stars.is_empty() || !mine) {
        ("Star a machine or vApp to keep it here", None)
    } else if mine {
        // As Everyone's in the scope control.
        let go = |s: &mut State| s.dispatch(Command::ShowAllVms(true));
        let all = action("Show everyone's", "empty/everyone", go, k);
        ("No machines of yours", Some(all))
    } else {
        ("No machines", None)
    };
    let mut c = col().key("empty").w_full().h_full().center().gap(6.0);
    if loading {
        c = c.child(Spinner::new().size(16.0).build(k));
    }
    if !title.is_empty() {
        c = c.child(text(title).font(k.ty.ui_medium).color(k.c.text_base));
    }
    // One connection's failure says why; several say it on their rows.
    if let (true, [why]) = (failed, &failures[..]) {
        let why = text(*why).font(k.ty.small).color(k.c.text_muted);
        c = c.child(why.wrap().max_w(420.0).align(Align::Center));
    }
    c.children(go)
}

/// The empty table's one button.
fn action(label: &str, key: &str, go: fn(&mut State), k: &Kit) -> El {
    let button = Button::new(label)
        .variant(ButtonVariant::Neutral)
        .on_press(go);
    el().pt(8.0).child(button.build(k).key(key))
}

/// The State column fits the longest state in the list: narrow for On and Off, wider once a
/// machine is Suspended or Partly on, or a group's machines differ. Pending operations don't
/// change the label, so a power action never makes the column jump.
fn state_width(s: &State) -> f32 {
    let vms = s.app.vms();
    let short = |row: &Row| match row {
        Row::Vm { vm, .. } => vms[*vm].vm.power.label().len() <= 4,
        Row::Group(g) => g.power(vms).is_some_and(|p| p.label().len() <= 4),
    };
    if s.ui.rows.iter().all(short) {
        72.0
    } else {
        104.0
    }
}

/// A group's state: its machines' when they share one, else how many are on, such as
/// "2 of 3 on".
fn group_state(g: &Group, vms: &[VmRow]) -> String {
    if let Some(p) = g.power(vms) {
        return p.label().into();
    }
    let on = g
        .members
        .iter()
        .filter(|&&i| vms[i].vm.power == PowerState::On);
    format!("{} of {} on", on.count(), g.members.len())
}

/// A group row's cells: its state, its name and how many machines it has, their total size and
/// its lease. It has no OS or address of its own.
fn group_cell(g: &Group, s: &State, col: &str, k: &Kit, now: SystemTime) -> Cell {
    let vms = s.app.vms();
    match col {
        "power" => {
            let color = power_color(g.power(vms).unwrap_or(PowerState::Partial), k);
            Cell::el(state_cell(dot(color), group_state(g, vms), k))
        }
        "name" => {
            let name = text(g.group.name.clone())
                .font(k.ty.text_small_medium)
                .color(k.c.text_base)
                .truncate()
                .shrink();
            let count = text(g.members.len().to_string())
                .font(k.ty.text_small)
                .color(k.c.text_faint);
            let name = match s.ui.favorites.stars.contains(&g.group.r#ref) {
                true => starred(name, k),
                false => name,
            };
            // Shrinks in a narrow column, so the name truncates and the count stays.
            Cell::el(
                row()
                    .shrink()
                    .min_w(0.0)
                    .gap(6.0)
                    .center_y()
                    .child(name)
                    .child(count),
            )
        }
        "size" => Cell::text(format::hardware(g.members.iter().map(|&i| &vms[i].vm))).muted(),
        "lease" => lease_cell(g.expiry(vms), k, now),
        _ => Cell::text(""),
    }
}

/// A favorite's `name`, with the star after it. The name truncates and the star stays.
fn starred(name: El, k: &Kit) -> El {
    let star = crate::favorites::mark(k);
    let r = row().shrink().min_w(0.0).gap(6.0).center_y();
    r.child(name).child(star)
}

/// When a lease ends, coloured as it nears; "—" without one.
fn lease_cell(at: Option<SystemTime>, k: &Kit, now: SystemTime) -> Cell {
    let Some(at) = at else {
        return Cell::text("—").muted();
    };
    let color = crate::lease::color(format::urgency(at, now), k, k.c.text_muted);
    Cell::text(format::until(at, now)).color(color)
}

fn power_cell(r: &VmRow, app: &AppState, k: &Kit) -> El {
    let label = r.vm.power.label();
    match crate::vapp::running(app, r) {
        // A spinner in place of the dot; the operation (its own, or its vApp's) is in the
        // tooltip and under Activity.
        Some(what) => {
            let done = crate::progress::of_vm(app, &r.vm.r#ref);
            let mark = crate::progress::mark(done, 10.0, what, k);
            state_cell(mark, label, k).help(format!("{what}…"))
        }
        None => state_cell(dot(power_color(r.vm.power, k)), label, k),
    }
}

/// A state: `lead` (a dot, or a spinner while an operation runs) and its name.
fn state_cell(lead: El, label: impl Into<String>, k: &Kit) -> El {
    let label = text(label.into())
        .font(k.ty.text_small)
        .color(k.c.text_muted)
        .truncate()
        .shrink();
    row()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .center_y()
        .child(lead)
        .child(label)
}

pub(super) fn dot(c: Color) -> El {
    el().size(7.0, 7.0).radius(3.5).fill(c)
}

pub(super) fn power_color(p: PowerState, k: &Kit) -> Color {
    match p {
        PowerState::On => k.c.success.icon,
        PowerState::Suspended
        | PowerState::Paused
        | PowerState::Partial
        | PowerState::Transitioning => k.c.warning.icon,
        PowerState::Failed => k.c.danger.icon,
        _ => k.c.icon_faint,
    }
}

/// While a machine's permissions are read (it was just selected), a running one is taken to
/// have a console, as Power on's "and open its console" does: the platform decides.
pub(super) fn can_open_console(r: &VmRow, app: &AppState) -> bool {
    match app.vm(&r.vm.r#ref).and_then(|v| v.permissions.as_ref()) {
        Some(read) => read.ok().is_some_and(|a| a.allows(Action::OpenConsole)),
        None => r.vm.power == PowerState::On,
    }
}

pub fn sort_key(r: &VmRow, col: &str) -> String {
    match col {
        "power" => format!("{:?}", r.vm.power),
        "location" => r.vm.location.join("/").to_lowercase(),
        "os" => r.vm.guest_os.clone().unwrap_or_default().to_lowercase(),
        // By address value, IPv4 before IPv6: 10.0.0.20 before 10.0.1.1.
        "ip" => r.vm.ips.first().map_or_else(String::new, |ip| match *ip {
            std::net::IpAddr::V4(a) => format!("4{:010}", u32::from(a)),
            std::net::IpAddr::V6(a) => format!("6{:039}", u128::from(a)),
        }),
        "lease" => lease_sort_key(r.vm.expiry.as_ref().map(|e| e.at)),
        _ => r.vm.name.to_lowercase(),
    }
}

/// Sooner lease ends first, and none after them all.
pub fn lease_sort_key(at: Option<SystemTime>) -> String {
    at.and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(String::from("~"), |d| format!("{:020}", d.as_secs()))
}
