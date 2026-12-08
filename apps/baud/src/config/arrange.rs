//! Renaming and reordering the saved connections: the `[[connection]]` entries of the file
//! (its format is in [`super`]). An entry keeps the comment lines right above it when it moves;
//! those above a blank line stay where they were.

use std::path::{Path, PathBuf};

use baud_core::ConnectionId;
use toml_edit::{ArrayOfTables, Table};

/// Renames saved connection `conn` to `name` in the file at `file`. The returned work writes
/// the file off the UI thread ([`super::write::edit`]).
pub fn rename(
    file: &Path,
    conn: ConnectionId,
    name: String,
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    let base = folder(file);
    super::write::edit(file, move |doc| {
        // The entry that loads as this connection: the first with its id.
        let table = super::connections(doc)?
            .iter_mut()
            .find(|t| super::entry(t, base.as_deref()).is_ok_and(|p| p.id == conn))
            .ok_or("This connection is no longer in the connections file")?;
        super::write::set(table, "name", name);
        Ok(())
    })
}

/// Puts the saved connections in the file at `file` in `order`; those it leaves out follow, as
/// they were. Entries baud can't read keep their places. A second entry with an id moves with
/// the first and stays after it. The returned work writes it, off the UI thread
/// ([`super::write::edit`]).
pub fn arrange(
    file: &Path,
    order: Vec<ConnectionId>,
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    let base = folder(file);
    super::write::edit(file, move |doc| {
        let tables = super::connections(doc)?;
        // Each entry baud can read, by its id. A stable sort keeps a second entry with an id
        // after the first, which is the one that loads.
        let ids: Vec<Option<ConnectionId>> = tables
            .iter()
            .map(|t| super::entry(t, base.as_deref()).ok().map(|p| p.id))
            .collect();
        let slots: Vec<usize> = (0..ids.len()).filter(|&i| ids[i].is_some()).collect();
        let rank = |i: &usize| {
            let id = ids[*i].expect("a slot loads");
            order.iter().position(|o| *o == id).unwrap_or(usize::MAX)
        };
        let mut moved = slots.clone();
        moved.sort_by_key(rank);
        if moved == slots {
            return Ok(());
        }
        let old: Vec<Table> = tables.iter().cloned().collect();
        let mut new = old.clone();
        for (&slot, &from) in slots.iter().zip(&moved) {
            let (kept, _) = comment(&old[slot]);
            let (_, own) = comment(&old[from]);
            // A blank line between entries, even where the old one had none.
            let kept = if kept.is_empty() && slot > 0 {
                "\n"
            } else {
                kept
            };
            let mut table = old[from].clone();
            table.decor_mut().set_prefix(format!("{kept}{own}"));
            // The file lists tables by position: the entry takes its slot's.
            table.set_position(old[slot].position());
            new[slot] = table;
        }
        *tables = ArrayOfTables::from_iter(new);
        Ok(())
    })
}

/// `table`'s prefix, split after its last blank line: what stays in its place, and the comment
/// lines that go with the entry.
fn comment(table: &Table) -> (&str, &str) {
    let prefix = table.decor().prefix().and_then(|p| p.as_str());
    let prefix = prefix.unwrap_or_default();
    let (mut at, mut cut) = (0, 0);
    for line in prefix.split_inclusive('\n') {
        at += line.len();
        if line.ends_with('\n') && line.trim().is_empty() {
            cut = at;
        }
    }
    prefix.split_at(cut)
}

/// The folder relative paths in the file at `file` resolve against.
fn folder(file: &Path) -> Option<PathBuf> {
    file.parent().map(Path::to_owned)
}
