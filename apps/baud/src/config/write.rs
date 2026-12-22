//! Writing the connections file: the new text is staged beside it and then swapped in, so a
//! crash never leaves half a file, and a changed value keeps the comment after it.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};

/// A change to the file's text, made by the next write of that file.
type Edit = Box<dyn FnOnce(&mut DocumentMut) -> Result<(), String> + Send>;

/// How the write that made a change went, for the change's own write if that finds it made.
type Done = Arc<OnceLock<Result<(), String>>>;

/// The changes made since the last write, oldest first, with their files.
static PENDING: Mutex<Vec<(PathBuf, Edit, Done)>> = Mutex::new(Vec::new());

fn pending() -> MutexGuard<'static, Vec<(PathBuf, Edit, Done)>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sets `key = value` in the `[table]` table of `file`, or removes `key` with `None`, leaving
/// the rest of the file as it is; the returned work writes it ([`edit`]).
pub(super) fn save(
    file: &Path,
    table: &'static str,
    key: String,
    value: Option<Value>,
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    edit(file, move |doc| {
        let table = table_mut(doc.as_table_mut(), table)?;
        match value {
            Some(value) => set(table, &key, value),
            None => drop(table.remove(&key)),
        }
        Ok(())
    })
}

/// Makes `change` to `file`; the returned work writes it. Run it off the UI thread. Writes can
/// finish out of order, so each one makes every change queued for its file so far, in order,
/// and the last to run leaves the newest values. One that finds its change made already
/// returns how that write went, so a failure is never reported as saved.
pub(super) fn edit(
    file: &Path,
    change: impl FnOnce(&mut DocumentMut) -> Result<(), String> + Send + 'static,
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    let done = Done::default();
    pending().push((file.to_owned(), Box::new(change), done.clone()));
    let file = file.to_owned();
    move || {
        let _edit = super::PROFILE_EDITS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let changes: Vec<_> = pending().extract_if(.., |(f, ..)| *f == file).collect();
        if !changes.is_empty() {
            let (changes, dones): (Vec<_>, Vec<_>) =
                changes.into_iter().map(|(_, c, d)| (c, d)).unzip();
            let result = write_changes(&file, changes);
            for d in dones {
                _ = d.set(result.clone());
            }
        }
        done.get().cloned().unwrap_or(Ok(()))
    }
}

/// Makes `changes` to `file`, in order, and writes it.
fn write_changes(file: &Path, changes: Vec<Edit>) -> Result<(), String> {
    let (mut doc, _, _) = super::open(file)?;
    for change in changes {
        change(&mut doc)?;
    }
    replace(stage(file, &doc.to_string())?, file)
}

/// The `[key]` table in `parent`, made if it's missing.
pub(super) fn table_mut<'a>(parent: &'a mut Table, key: &str) -> Result<&'a mut Table, String> {
    let item = parent.entry(key).or_insert(Item::Table(Table::new()));
    item.as_table_mut()
        .ok_or_else(|| format!("[{key}] in the connections file should be a table"))
}

/// Replaces the `[[key]]` tables in `parent` with `tables`, or removes them when there are
/// none. The new ones take the old ones' place in the file and the comment above the first;
/// the rest of the file stays as it is.
pub(super) fn set_tables(parent: &mut Table, key: &str, tables: Vec<Table>) {
    let old = parent.get(key).and_then(Item::as_array_of_tables);
    let first = old.and_then(|tables| tables.get(0));
    let prefix = first.and_then(|t| t.decor().prefix()).cloned();
    let position = first.and_then(Table::position);
    if tables.is_empty() {
        parent.remove(key);
        return;
    }
    let mut new = ArrayOfTables::new();
    for (i, mut table) in tables.into_iter().enumerate() {
        let noted = |p: &toml_edit::RawString| p.as_str().is_some_and(|p| p.contains('#'));
        match (i, &prefix) {
            // One that stays keeps the owner's comment above it.
            _ if table.decor().prefix().is_some_and(noted) => {}
            (0, Some(prefix)) => table.decor_mut().set_prefix(prefix.clone()),
            _ => table.decor_mut().set_prefix("\n"),
        }
        // Without a place of its own a table follows the one before it in the file.
        table.set_position(position);
        new.push(table);
    }
    parent.insert(key, Item::ArrayOfTables(new));
}

/// Writes `text` to a temp file beside the file `path` leads to, for [`replace`].
pub(super) fn stage(path: &Path, text: &str) -> Result<tempfile::NamedTempFile, String> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let write_error =
        |e: std::io::Error| format!("Couldn't write the connections file ({})", e.kind());
    std::fs::create_dir_all(dir).map_err(write_error)?;
    let mut file = temp_in(dir).map_err(write_error)?;
    file.write_all(text.as_bytes()).map_err(write_error)?;
    file.as_file().sync_all().map_err(write_error)?;
    Ok(file)
}

/// Puts a staged file in place: through a symlink, in the file it points to.
pub(super) fn replace(file: tempfile::NamedTempFile, path: &Path) -> Result<(), String> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    // Not `NamedTempFile::persist`: on Windows that fails while anything has the file open.
    std::fs::rename(file.into_temp_path(), path)
        .map_err(|e| format!("Couldn't replace the connections file ({})", e.kind()))
}

/// A new temp file in `dir`, only its owner's to read on Unix.
fn temp_in(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    let named = tempfile::Builder::new();
    // Windows would mark it temporary, and it becomes the connections file: backups skip those.
    #[cfg(windows)]
    return named.make_in(dir, |p| {
        let mut new = std::fs::File::options();
        new.read(true).write(true).create_new(true).open(p)
    });
    #[cfg(not(windows))]
    named.tempfile_in(dir)
}

/// Sets `key = value` in `table`, keeping a comment after the old value.
pub(super) fn set(table: &mut Table, key: &str, value: impl Into<Value>) {
    let value = value.into();
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = value;
            *old.decor_mut() = decor;
        }
        None => table[key] = Item::Value(value),
    }
}
