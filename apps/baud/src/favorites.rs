//! Favorites: the machines and groups the user starred, which the sidebar's Favorites row
//! lists ([`crate::rows::Filter::Favorites`]) through the table's usual rules. The star is
//! toggled beside a name at the top of the inspector and in a machine's vApp card, and shows
//! after the name in the table. Stars are saved in the connections file (`config::favorites`).
//! One on something not listed now (its connection is offline, Mine hides it) stays, unseen;
//! one on what baud deletes goes with it, so a machine made again under its id (Proxmox reuses
//! them) isn't a favorite.

use std::collections::HashSet;

use baud_core::{ConnectionId, GroupChange, ObjectRef, VmSummary};
use baud_engine::{AppState, Op, VmRow};
use rune::{El, icon};
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit, glyphs};

use crate::State;

/// Whether the Favorites page lists `vm`: it's starred, or its group is.
pub fn shows(s: &State, vm: &VmSummary) -> bool {
    let stars = &s.ui.favorites.stars;
    let group = vm.group.as_ref();
    stars.contains(&vm.r#ref) || group.is_some_and(|g| stars.contains(&g.r#ref))
}

/// Stars `obj`, a machine or a group, or takes its star off, and saves its connection's stars.
/// A failed save is a notice; the star still changes until baud quits.
pub fn toggle(s: &mut State, obj: &ObjectRef) {
    let stars = &mut s.ui.favorites.stars;
    if !stars.remove(obj) {
        stars.insert(obj.clone());
    }
    save(s, obj.conn);
    s.reindex();
}

/// Drops the stars on `conn`, a connection being removed.
pub fn forget(s: &mut State, conn: ConnectionId) {
    let before = s.ui.favorites.stars.len();
    s.ui.favorites.stars.retain(|o| o.conn != conn);
    if s.ui.favorites.stars.len() < before {
        save(s, conn);
    }
}

/// Before the snapshot `new` replaces the state's: drops the stars of what baud deleted.
pub fn on_snapshot(s: &mut State, new: &AppState) {
    let old = &*s.app;
    let stars = s.ui.favorites.stars.iter();
    let gone: Vec<ObjectRef> = stars.filter(|o| deleted(old, new, o)).cloned().collect();
    for obj in &gone {
        s.ui.favorites.stars.remove(obj);
    }
    for conn in gone.iter().map(|o| o.conn).collect::<HashSet<_>>() {
        save(s, conn);
    }
}

/// Whether `obj` went from `old` to `new` because baud deleted it: a machine its own Delete or
/// its vApp's held, a group whose Delete ran, or a Cloud Director vApp its last machine's
/// Delete took. The engine drops them as soon as the delete's task succeeds; a failed one
/// leaves them listed.
pub(crate) fn deleted(old: &AppState, new: &AppState, obj: &ObjectRef) -> bool {
    let deleting = |g: &ObjectRef| {
        let change = old.group(g).and_then(|v| v.pending.as_ref());
        change == Some(&GroupChange::Delete)
    };
    match old.row(obj) {
        Some(r) => {
            let vapp = r.vm.group.as_ref().is_some_and(|g| deleting(&g.r#ref));
            (old.busy(obj, Op::Delete) || vapp) && new.row(obj).is_none()
        }
        None => {
            let took = |r: &VmRow| {
                r.vm.group.as_ref().is_some_and(|g| g.r#ref == *obj)
                    && old.busy(&r.vm.r#ref, Op::Delete)
                    && new.row(&r.vm.r#ref).is_none()
                    && crate::power::deleted_with(old, r).is_some()
            };
            (deleting(obj) && new.group(obj).is_none()) || old.vms().iter().any(took)
        }
    }
}

/// Saves `conn`'s stars in the connections file, off the UI thread.
fn save(s: &State, conn: ConnectionId) {
    let Some(file) = &s.ui.favorites.file else {
        return;
    };
    let stars = s.ui.favorites.stars.iter().filter(|o| o.conn == conn);
    let work = crate::config::favorites::save(file, conn, stars);
    s.off_thread("Couldn't save the favorites", work);
}

/// The star beside the name of `obj`, a machine or a group: a toggle named "Favorite", pressed
/// while it's starred.
pub fn button(s: &State, obj: &ObjectRef, k: &Kit) -> El {
    let on = s.ui.favorites.stars.contains(obj);
    let obj = obj.clone();
    IconButton::new(if on {
        &glyphs::STAR_FILLED
    } else {
        &glyphs::STAR
    })
    .variant(IconButtonVariant::GhostMuted)
    .control_size(ControlSize::Small)
    .pressed(on)
    .label("Favorite")
    .on_press(move |s: &mut State| toggle(s, &obj))
    .build(k)
}

/// The small filled star after a favorite's name in the table, named so its row reads as one.
pub fn mark(k: &Kit) -> El {
    let star = icon(&glyphs::STAR_FILLED, 11.0).color(k.c.icon_muted);
    star.label("Favorite")
}
