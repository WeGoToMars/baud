//! Lease end dates (Cloud Director): the inspector's rows next to Renew, the color a lease end
//! takes as it nears, and the notice once one has less than a day left.

use std::collections::HashSet;
use std::time::SystemTime;

use baud_core::tuning::LEASE_NOTICE;
use baud_core::{Action, ExpiryKind, LeaseInfo, ObjectRef};
use baud_engine::{AppState, Op, VmRow};
use rune::{Color, El, Tx, icon};
use rune_kit::{Button, ButtonVariant, ControlSize, DescriptionList, Kit, Toast, glyphs};

use crate::format::{self, Urgency};
use crate::view::{fact, skeleton, with_action};
use crate::{State, row_key};

/// The lease notices of this run: each lease end gets one, so a renewed lease that later
/// drops under a day again gets another. Kept in memory only.
#[derive(Default)]
pub struct LeaseUi {
    /// Every lease end noticed so far, by vApp (or VM, outside one).
    seen: HashSet<(ObjectRef, SystemTime)>,
    /// The notices up, oldest first.
    shown: Vec<Notice>,
}

/// A notice up for the lease of `vm`'s vApp that ends `at`.
struct Notice {
    vm: ObjectRef,
    at: SystemTime,
    /// It came while a dialog was up, and waits for it to close.
    held: bool,
}

/// The color a lease end shows in: `normal`, the warning color under a day, the error
/// color once run out.
pub fn color(urgency: Urgency, k: &Kit, normal: Color) -> Color {
    match urgency {
        Urgency::Later => normal,
        Urgency::Soon => k.c.warning.fg,
        Urgency::Over => k.c.danger.fg,
    }
}

/// The lease rows of `r` (in a vApp, the vApp's), added to `list` where the platform has leases:
/// each lease it has (its runtime lease only while its clock runs), Renew beside the last.
pub fn rows(
    mut list: DescriptionList,
    r: &VmRow,
    s: &State,
    k: &Kit,
    now: SystemTime,
) -> DescriptionList {
    let vm = &r.vm.r#ref;
    if !s.app.platform(vm.conn).is_some_and(|p| p.leases) {
        return list;
    }
    let rows = match s.app.leases(vm).map(|c| &c.result) {
        Some(Ok(info)) => dates(info)
            .into_iter()
            .map(|(name, key, at)| {
                let (value, tone) = match at {
                    Some(at) => (format::lease_end(at, now), format::urgency(at, now)),
                    None => ("Never".into(), Urgency::Later),
                };
                let value = fact(value, k).key(key);
                (name, value.color(color(tone, k, k.c.text_base)))
            })
            .collect(),
        Some(Err(why)) => {
            let value = fact("Unknown", k).key("lease-unknown");
            vec![("Lease", value.color(k.c.text_muted).help(why.clone()))]
        }
        // Runtime and Storage, as most have.
        None => {
            let runtime = skeleton::loading("lease-loading", skeleton::value(k));
            let storage = skeleton::value(k);
            vec![("Runtime lease", runtime), ("Storage lease", storage)]
        }
    };
    let (mut renew, last) = (renew(r, &s.app, k), rows.len().saturating_sub(1));
    for (i, (name, value)) in rows.into_iter().enumerate() {
        let action = if i == last { renew.take() } else { None };
        list = list.item_el(name, with_action(value, action));
    }
    list
}

/// The leases `info` shows, by row name and key: the end date, or `None` for one that never
/// ends. A lease with a length but no date isn't running (an off vApp's runtime lease).
fn dates(info: &LeaseInfo) -> Vec<(&'static str, &'static str, Option<SystemTime>)> {
    let runtime = (info.runtime_expires_at, info.runtime_lease);
    let storage = (info.storage_expires_at, info.storage_lease);
    let leases = [
        ("Runtime lease", "lease-runtime", runtime),
        ("Storage lease", "lease-storage", storage),
    ];
    leases
        .into_iter()
        .filter(|(_, _, (at, length))| at.is_some() || length.is_none())
        .map(|(name, key, (at, _))| (name, key, at))
        .collect()
}

/// Renew, once the permissions are read: dimmed with the platform's reason when the user may
/// not, and working while a renewal runs.
fn renew(r: &VmRow, app: &AppState, k: &Kit) -> Option<El> {
    let denied = crate::power::offer(app.actions(&r.vm.r#ref)?.verdict(Action::RenewLease))?;
    let renewing = app.busy(&r.vm.r#ref, Op::Renew);
    let vm = r.vm.r#ref.clone();
    let b = Button::new(if renewing { "Renewing…" } else { "Renew" })
        .variant(if renewing {
            ButtonVariant::Loading
        } else {
            ButtonVariant::Neutral
        })
        .control_size(ControlSize::Small)
        .disabled(denied.is_some() || renewing)
        .help(denied.unwrap_or_else(|| "Restart the lease clock, keeping its length".into()))
        .on_press(move |s: &mut State| renew_now(s, &vm));
    Some(b.build(k).key("renew-lease"))
}

/// Restarts the lease clock of `vm`'s vApp; a failure shows as a notice.
fn renew_now(s: &State, vm: &ObjectRef) {
    if let Some(e) = &s.engine {
        e.renew_lease(vm.clone(), s.app.seen(vm), |_| {});
    }
}

/// Puts up a notice for each listed lease end (of a VM not someone else's) with less than a
/// day left at `wall`, once per end, and takes down those whose end moved or went. Asks to be
/// woken when the next one drops under a day, on the wall clock: setting the clock or waking
/// the computer moves the wake with it. True when the notices changed.
pub fn poll(s: &mut State, wall: SystemTime, tx: &mut Tx) -> bool {
    let held = crate::view::dialog_open(s);
    let (app, ui) = (&s.app, &mut s.ui.leases);
    let before = ui.shown.len();
    ui.shown.retain(|n| ends(app, &n.vm) == Some(n.at));
    for n in ui.shown.iter_mut() {
        n.held &= held;
    }
    let mut changed = ui.shown.len() != before;
    let mut next = None::<SystemTime>;
    for r in app.vms().iter().filter(|r| r.vm.owned_by_me != Some(false)) {
        let Some(e) = &r.vm.expiry else { continue };
        // This runs every frame: the far-off leases, most of them, cost no lookup.
        if format::urgency(e.at, wall) == Urgency::Later {
            let due = e.at - LEASE_NOTICE;
            next = Some(next.map_or(due, |n| n.min(due)));
            continue;
        }
        let lease = r.vm.group.as_ref().map_or(&r.vm.r#ref, |g| &g.r#ref);
        if ui.seen.insert((lease.clone(), e.at)) {
            let vm = r.vm.r#ref.clone();
            ui.shown.push(Notice { vm, at: e.at, held });
            changed = true;
        }
    }
    crate::wake_at(tx, crate::Wake::Lease, next);
    changed
}

/// When the listed `vm`'s lease ends, as its summary says.
fn ends(app: &AppState, vm: &ObjectRef) -> Option<SystemTime> {
    Some(app.row(vm)?.vm.expiry.as_ref()?.at)
}

/// Whether a lease notice is up, so its relative time keeps moving.
pub fn showing(s: &State) -> bool {
    !s.ui.leases.shown.is_empty()
}

/// The notices up, as toasts with Renew, but for those waiting for the open dialog.
pub fn toasts(s: &State, k: &Kit) -> Vec<El> {
    let now = s.ui.now;
    let dialog = crate::view::dialog_open(s);
    let notice = |n: &Notice| {
        if n.held && dialog {
            return None;
        }
        let r = s.app.row(&n.vm)?;
        let kind = match r.vm.expiry.as_ref()?.kind {
            ExpiryKind::RuntimeLease => "The runtime lease",
            ExpiryKind::StorageLease => "The storage lease",
        };
        // The vApp's, where the table shows it as a group.
        let whose = match r.vm.group.as_ref() {
            Some(g) if s.ui.row_at.contains_key(&row_key(&g.r#ref)) => format!("vApp {}", g.name),
            _ => r.vm.name.clone(),
        };
        let urgency = format::urgency(n.at, now);
        let (title, lead, verb) = match urgency {
            Urgency::Over => {
                let lead = icon(k.glyph.circle_x, 16.0).color(k.c.danger.icon);
                ("Lease ran out", lead, "ended")
            }
            _ => {
                let lead = icon(&glyphs::WARNING, 16.0).color(k.c.warning.icon);
                ("Lease ends soon", lead, "ends")
            }
        };
        let when = format::lease_end(n.at, now);
        let (vm, at) = (n.vm.clone(), n.at);
        let dismiss = move |s: &mut State| s.ui.leases.shown.retain(|n| (&n.vm, n.at) != (&vm, at));
        let renew = n.vm.clone();
        let toast = Toast::new(format!("lease-notice/{}", row_key(&n.vm)), title)
            .description(format!("{kind} of {whose} {verb} {when}."))
            .lead(lead)
            .action(k, "Renew", true, {
                let dismiss = dismiss.clone();
                move |s: &mut State, _: &mut Tx| {
                    renew_now(s, &renew);
                    dismiss(s);
                }
            })
            .on_close(dismiss);
        Some(toast.build(k))
    };
    s.ui.leases.shown.iter().filter_map(notice).collect()
}

#[cfg(test)]
mod tests;
