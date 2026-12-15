//! The sidebar's connections in edit mode: the pencil beside Add turns each row into a grip and
//! a name field. Dragging the grip (or Alt+↑/↓ on it) moves the row at once; the names change
//! when editing ends, with Done or Return.

use std::collections::HashMap;

use baud_core::ConnectionId;
use baud_engine::{AppState, Command};
use rune::{Cursor, El, Icon, TextEdit, icon, row};
use rune_kit::{
    IconButton, IconButtonVariant, Kit, SortableItem, SortableKeyboardMode, SortableList,
    SortableMove, SortableState, TextInput, glyphs,
};

use crate::State;
use crate::config::{self, arrange};

static PENCIL: Icon = Icon {
    name: "baud-pencil",
    view: 16.0,
    body: r#"<path d="M10.6 2.9a1.4 1.4 0 0 1 2 0l.5.5a1.4 1.4 0 0 1 0 2L6 12.5 2.8 13.2l.7-3.2z" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round" fill="none"/><path d="M9.4 4.1l2.5 2.5" stroke="currentColor" stroke-width="1.2" fill="none"/>"#,
};

/// Six dots: the row moves by it.
static GRIP: Icon = Icon {
    name: "baud-grip",
    view: 16.0,
    body: r#"<circle cx="6" cy="4" r="1.1" fill="currentColor"/><circle cx="10" cy="4" r="1.1" fill="currentColor"/><circle cx="6" cy="8" r="1.1" fill="currentColor"/><circle cx="10" cy="8" r="1.1" fill="currentColor"/><circle cx="6" cy="12" r="1.1" fill="currentColor"/><circle cx="10" cy="12" r="1.1" fill="currentColor"/>"#,
};

/// What edit mode keeps between frames.
#[derive(Default)]
pub struct Editing {
    /// The order shown. A drag changes it at once, before the engine's next state arrives.
    order: Vec<ConnectionId>,
    /// The name fields, by connection: one added meanwhile gets its field on first edit.
    names: HashMap<ConnectionId, TextEdit>,
    sort: SortableState,
}

/// The pencil, or Done while editing.
pub fn toggle(s: &State, k: &Kit) -> El {
    let editing = s.ui.conn_edit.is_some();
    let (glyph, label) = match editing {
        true => (&glyphs::CHECK, "Done"),
        false => (&PENCIL, "Edit connections"),
    };
    IconButton::new(glyph)
        .variant(IconButtonVariant::GhostMuted)
        .label(label)
        .on_press(move |s: &mut State| match editing {
            true => finish(s),
            false => start(s),
        })
        .build(k)
        .key("conn/edit")
}

pub(crate) fn start(s: &mut State) {
    let conns = &s.app.connections;
    s.ui.conn_edit = Some(Editing {
        order: conns.iter().map(|c| c.id).collect(),
        names: conns
            .iter()
            .map(|c| (c.id, TextEdit::new(c.name.clone())))
            .collect(),
        sort: SortableState::default(),
    });
}

/// Ends editing and applies the names changed. One left empty keeps its old name.
pub fn finish(s: &mut State) {
    let Some(e) = s.ui.conn_edit.take() else {
        return;
    };
    for (id, edit) in e.names {
        let name = edit.text.trim();
        let old = s.app.connection(id).map(|c| c.name.as_str());
        if !name.is_empty() && old.is_some_and(|old| old != name) {
            rename(s, id, name.to_owned());
        }
    }
}

/// Shows connection `conn` as `name` and saves the name in its profile, if it has one. A failed
/// save puts the old name back, unless a newer one came since.
fn rename(s: &mut State, conn: ConnectionId, name: String) {
    s.dispatch(Command::RenameConnection(conn, name.clone()));
    let Some(p) = s.profiles.iter_mut().find(|p| p.id == conn) else {
        return;
    };
    let old = std::mem::replace(&mut p.name, name.clone());
    if let Some(file) = config::config_path() {
        let work = arrange::rename(&file, conn, name.clone());
        let undo = move |s: &mut State| {
            let same = |p: &&mut config::Profile| p.id == conn && p.name == name;
            let Some(p) = s.profiles.iter_mut().find(same) else {
                return;
            };
            p.name = old.clone();
            s.dispatch(Command::RenameConnection(conn, old));
        };
        s.off_thread_or("Couldn't save the connection's name", work, undo);
    }
}

/// The connections in the order shown: edit mode's, then any added since it began.
fn shown(e: &Editing, app: &AppState) -> Vec<ConnectionId> {
    let listed = |id: &ConnectionId| app.connection(*id).is_some();
    let mut order: Vec<_> = e.order.iter().copied().filter(listed).collect();
    let new = app.connections.iter().map(|c| c.id);
    let new: Vec<_> = new.filter(|id| !order.contains(id)).collect();
    order.extend(new);
    order
}

/// A drop: the new order shows at once, and the profiles and the file follow. A failed save
/// puts the old order back, unless a newer one came since.
fn moved(s: &mut State, mv: SortableMove) {
    let Some(e) = &s.ui.conn_edit else { return };
    let mut order = shown(e, &s.app);
    if mv.from_index >= order.len() {
        return;
    }
    let before = order.clone();
    let id = order.remove(mv.from_index);
    order.insert(mv.to_index.min(order.len()), id);
    editing(s).order = order.clone();
    s.dispatch(Command::ArrangeConnections(order.clone()));
    let rank = |id: &ConnectionId| order.iter().position(|o| o == id);
    s.profiles
        .sort_by_key(|p| rank(&p.id).unwrap_or(usize::MAX));
    if let Some(file) = config::config_path() {
        let saved: Vec<_> = s.profiles.iter().map(|p| p.id).collect();
        let work = arrange::arrange(&file, saved.clone());
        let undo = move |s: &mut State| {
            if !s.profiles.iter().map(|p| p.id).eq(saved) {
                return;
            }
            let rank = |id: &ConnectionId| before.iter().position(|o| o == id);
            s.profiles
                .sort_by_key(|p| rank(&p.id).unwrap_or(usize::MAX));
            if let Some(e) = &mut s.ui.conn_edit {
                e.order = before.clone();
            }
            s.dispatch(Command::ArrangeConnections(before));
        };
        s.off_thread_or("Couldn't save the connection order", work, undo);
    }
}

fn editing(s: &mut State) -> &mut Editing {
    s.ui.conn_edit
        .as_mut()
        .expect("edit mode's handlers run only while it shows")
}

/// The rows in edit mode: a grip and a name field each.
pub fn list(s: &State, e: &Editing, k: &Kit) -> El {
    let items = shown(e, &s.app).into_iter().filter_map(|id| {
        let c = s.app.connection(id)?;
        let fresh;
        let edit = match e.names.get(&id) {
            Some(edit) => edit,
            None => {
                fresh = TextEdit::new(c.name.clone());
                &fresh
            }
        };
        let field = TextInput::new(edit)
            .label(format!("Name of {}", c.name))
            .on_edit(move |s: &mut State| {
                let name = s.app.connection(id).map(|c| c.name.clone());
                let names = &mut editing(s).names;
                names
                    .entry(id)
                    .or_insert_with(|| TextEdit::new(name.unwrap_or_default()))
            })
            .on_submit(|s: &mut State, _| finish(s))
            .build(k)
            .key(format!("conn/{}/name", id.0))
            .grow(1.0);
        // Only the grip drags, so a press in the name field selects text instead.
        let grip = icon(&GRIP, 14.0)
            .key(format!("conn/{}/grip", id.0))
            .label(format!("Move {}", c.name))
            .color(k.c.text_faint)
            .cursor(Cursor::Grab);
        let item = SortableItem::with_handle(id.0.to_string(), c.name.clone(), move |handle| {
            row()
                .key(format!("conn/{}/edit", id.0))
                .w_full()
                .h(36.0)
                .px(4.0)
                .gap(4.0)
                .center_y()
                .child(handle.bind(grip))
                .child(field)
        });
        Some(item)
    });
    SortableList::new("conn-order")
        .label("Connections")
        .items(items.collect::<Vec<_>>())
        .gap(2.0)
        .scrollable(false)
        .keyboard_mode(SortableKeyboardMode::AltArrowsOnly)
        .state(&e.sort, |s: &mut State| &mut editing(s).sort)
        .on_move(moved)
        .build(k)
}
