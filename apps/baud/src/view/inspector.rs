//! The inspector: the selected machine's name, badges and power controls over its sections.

use std::time::SystemTime;

use baud_core::{Action, DenyReason, PowerOp, PowerState, Verdict};
use baud_engine::{AppState, Command, VmRow};
use rune::{El, col, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Collapsible, ControlSize, DescriptionList,
    DescriptionListLayout, Kit,
};

use crate::{State, format};

pub(super) fn inspector(
    selected: Option<&VmRow>,
    s: &State,
    k: &Kit,
    now: SystemTime,
    layer: &mut Vec<El>,
) -> El {
    let app = &*s.app;
    let c = &k.c;
    let Some(r) = selected else {
        if let Some(g) = s.selected_group() {
            return super::group::inspector(g, s, k, now, layer);
        }
        return col().key("details").w_full().padding(16.0).child(
            text("Select a machine")
                .font(k.ty.small)
                .color(c.text_muted)
                .wrap(),
        );
    };
    let vm = &r.vm;
    let conn = app
        .connection(vm.r#ref.conn)
        .map_or("", |c| c.name.as_str());

    // Coloured as the table's dot.
    let mut badges = row().key("badges").gap(6.0).flex_wrap().child(
        Badge::new(vm.power.label())
            .variant(match vm.power {
                PowerState::On => BadgeVariant::Success,
                PowerState::Off | PowerState::Unknown => BadgeVariant::Neutral,
                PowerState::Failed => BadgeVariant::Danger,
                _ => BadgeVariant::Warning,
            })
            .build(k)
            .key("power-badge"),
    );
    if read_only(r, app) {
        badges = badges.child(
            Badge::new("Read only")
                .variant(BadgeVariant::Subtle)
                .build(k)
                .key("read-only"),
        );
    }
    if vm.owned_by_me == Some(false) {
        let owner = crate::power::owner(vm).unwrap_or("someone else");
        badges = badges.child(
            Badge::new(format!("Owned by {owner}"))
                .variant(BadgeVariant::Subtle)
                .build(k),
        );
    }

    let sections = [
        Some(details(r, s, k, now)),
        super::group::vapp(r, s, k, now, layer),
        Some(crate::about::section(r, s, k)),
        crate::usage::section(r, s, k),
        crate::snapshots::section(r, s, k, layer),
        crate::network::section(r, s, k, layer),
        crate::history::section(r, s, k),
        crate::agents::section(r, s, k),
    ];
    let controls = match app.permission_error(&vm.r#ref) {
        Some(why) => permissions_failed(&vm.r#ref, why, k),
        None => crate::power::controls(r, &s.app, &s.ui.popup, k, layer),
    };

    let mut out = col()
        .key("details")
        .w_full()
        .padding(16.0)
        .gap(16.0)
        .child(
            col()
                .gap(4.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .child(
                            text(vm.name.clone())
                                .key("details-name")
                                .font(k.ty.body_medium)
                                .color(c.text_base)
                                .wrap()
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0),
                        )
                        .child(crate::favorites::button(s, &vm.r#ref, k).key("details-favorite")),
                )
                .child(text(conn.to_owned()).font(k.ty.small).color(c.text_muted)),
        )
        .child(badges)
        .child(controls);
    // Sections a platform doesn't offer are left out.
    let mut list = col().key("sections").w_full().gap(8.0);
    for sec in sections.into_iter().flatten() {
        list = list.child(sec);
    }
    out = out.child(list);
    out
}

fn permissions_failed(vm: &baud_core::ObjectRef, why: &str, k: &Kit) -> El {
    let retry = Command::Load(vm.clone(), baud_engine::Facet::Permissions);
    row()
        .key("permissions-failed")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            text("Couldn’t check permissions")
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap()
                .grow(1.0)
                .help(why.to_owned()),
        )
        .child(
            Button::new("Retry")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut State| s.dispatch(retry.clone()))
                .build(k)
                .key("permissions-retry"),
        )
}

/// The inspector's collapsible sections, under the machine's name and power controls. Each
/// section's content lives in its own module, which loads its data only while it's open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    Details,
    Usage,
    Snapshots,
    Network,
    History,
    /// Notes and facts.
    About,
    /// What agents may do to it, and their last calls.
    Agents,
}

impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Section::Details => "Details",
            Section::Usage => "Usage",
            Section::Snapshots => "Snapshots",
            Section::Network => "Network",
            Section::History => "History",
            Section::About => "About",
            Section::Agents => "Agents",
        }
    }
    /// Closed until the user opens it.
    pub fn closed_by_default(self) -> bool {
        matches!(self, Section::History | Section::About)
    }
}

/// Whether `section` is open. The choice holds across machines.
pub fn is_open(s: &State, section: Section) -> bool {
    s.ui.sections
        .get(&section)
        .copied()
        .unwrap_or(!section.closed_by_default())
}

/// A section of the inspector: its title row (with `trailing` controls beside it, such as a
/// "Take snapshot" button) and, while open, `body()`.
pub fn section(
    s: &State,
    k: &Kit,
    section: Section,
    trailing: Option<El>,
    body: impl FnOnce() -> El,
) -> El {
    let open = is_open(s, section);
    let mut c = Collapsible::new(section.title(), open)
        .ghost()
        .arrow_always()
        .on_toggle(move |s: &mut State| {
            let open = is_open(s, section);
            s.ui.sections.insert(section, !open);
        });
    if let Some(t) = trailing {
        c = c.trailing(t);
    }
    if open {
        c = c.child(col().w_full().pt(4.0).pb(8.0).child(body()));
    }
    // A hairline over each section keeps a long stack of them apart.
    col()
        .key(format!("section/{section:?}"))
        .w_full()
        .pt(4.0)
        .border_sides([0.5, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(c.build(k))
}

/// The inspector's facts, each a label over its value: Details, a group's, the vApp card's.
pub fn facts() -> DescriptionList {
    DescriptionList::new()
        .layout(DescriptionListLayout::Stacked)
        .row_gap(16.0)
}

/// A fact's value as `DescriptionList::item` draws it, for one built by hand.
pub fn fact(value: impl Into<String>, k: &Kit) -> El {
    let value = text(value.into()).font(k.ty.ui).color(k.c.text_base);
    value.wrap().selectable(true)
}

/// A fact's value with its button beside it, if any (Edit…, Renew).
pub fn with_action(value: El, action: Option<El>) -> El {
    let Some(action) = action else {
        return value;
    };
    let value = value.grow(1.0).shrink().min_w(0.0);
    let line = row().w_full().gap(12.0).center_y();
    line.child(value).child(action)
}

/// The Details section: what the machine is, with the guest's status, boot settings and
/// media from their own modules.
fn details(r: &VmRow, s: &State, k: &Kit, now: SystemTime) -> El {
    let vm = &r.vm;
    let ips = if vm.ips.is_empty() {
        "Unknown".into()
    } else {
        vm.ips
            .iter()
            .map(|ip| ip.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let guest_os = vm.guest_os.clone().unwrap_or_else(|| "Unknown".into());
    let list = crate::guest::tools(facts(), r, s, k)
        .item("Location", vm.location.join(" / "))
        .item("Guest OS", guest_os)
        .item_el("Hardware", hardware(r, &s.app, k));
    let list = crate::boot::row(list, r, s, k);
    let mut list = crate::media::rows(list, r, s, k).item("IP addresses", ips);
    // In a vApp, the leases are the vApp's, in its section.
    if !super::group::vapp_section(s, r) {
        list = crate::lease::rows(list, r, s, k, now);
    }
    let thumbnail = crate::guest::thumbnail(r, s, k);
    section(s, k, Section::Details, None, move || {
        let body = col().w_full().gap(16.0).children(thumbnail);
        body.child(list.build(k))
    })
}

/// The hardware summary, with an Edit button where the platform can change it: dimmed with
/// the platform's reason when the user may not, and working while a change runs.
fn hardware(r: &VmRow, app: &AppState, k: &Kit) -> El {
    let summary = fact(format::hardware([&r.vm]), k);
    let verdict = app
        .actions(&r.vm.r#ref)
        .map(|a| a.verdict(Action::Reconfigure));
    let denied = match &verdict {
        Some(Verdict::Denied(DenyReason::NotSupported)) => return summary,
        Some(Verdict::Denied(reason)) => Some(reason.message()),
        None => Some(
            app.permission_error(&r.vm.r#ref)
                .map_or_else(|| "Checking permissions…".into(), str::to_owned),
        ),
        Some(_) => None,
    };
    let busy = app.busy(&r.vm.r#ref, baud_engine::Op::Reconfigure);
    let unsettled =
        app.pending_power(&r.vm.r#ref).is_some() || r.vm.power == PowerState::Transitioning;
    let mut b = Button::new(if busy { "Applying…" } else { "Edit…" })
        .variant(if busy {
            ButtonVariant::Loading
        } else {
            ButtonVariant::Neutral
        })
        .control_size(ControlSize::Small)
        .disabled(denied.is_some() || busy || unsettled);
    b = b.help(denied.unwrap_or_else(|| "Edit CPUs, memory and disks".into()));
    let (vm, name) = (r.vm.r#ref.clone(), r.vm.name.clone());
    let button = b
        .on_press(move |s: &mut State| crate::hardware::open(s, vm.clone(), name.clone()))
        .build(k)
        .key("edit-hardware");
    with_action(summary, Some(button)).key("hardware")
}

/// True when the platform answered and every power operation is denied for lack of permission.
fn read_only(r: &VmRow, app: &AppState) -> bool {
    let Some(set) = app.actions(&r.vm.r#ref) else {
        return false;
    };
    let mut any = false;
    for op in PowerOp::ALL {
        match set.verdict(Action::Power(op)) {
            Verdict::Denied(DenyReason::NoPermission { .. }) => any = true,
            Verdict::Denied(_) => {}
            _ => return false,
        }
    }
    any
}
