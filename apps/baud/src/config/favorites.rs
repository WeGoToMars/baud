//! The favorites: the `[favorites]` table of the connections file (its format is in
//! [`super`]). They stay on this computer; nothing syncs them. A star changes only its
//! connection's line, keeping the rest of the file and its comments.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use baud_core::{ConnectionId, ObjectKind, ObjectRef};
use serde::Deserialize;
use serde::de::IntoDeserializer;
use toml_edit::{Array, DocumentMut, Value};

/// The starred machines and groups, as read at launch and changed since.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Favorites {
    /// On every connection, listed now or not.
    pub stars: HashSet<ObjectRef>,
    /// The file they were read from and are saved to. `None` saves nothing: headless runs, and
    /// a system with no config folder.
    pub file: Option<PathBuf>,
}

/// What a star can be, as the file names it.
const KINDS: [(ObjectKind, &str); 3] = [
    (ObjectKind::Vm, "vm"),
    (ObjectKind::Container, "container"),
    (ObjectKind::VmGroup, "group"),
];

/// The `[favorites]` of `doc`, the file at `path`. An entry baud can't read is a problem and is
/// skipped.
pub(super) fn read(doc: &DocumentMut, path: &Path, problems: &mut Vec<String>) -> Favorites {
    let mut f = Favorites {
        file: Some(path.to_owned()),
        ..Favorites::default()
    };
    let Some(item) = doc.get("favorites") else {
        return f;
    };
    let Some(table) = item.as_table_like() else {
        problems.push("[favorites] should be a table; no favorites were read".into());
        return f;
    };
    for (key, item) in table.iter() {
        let conn = ConnectionId::deserialize(Value::from(key).into_deserializer()).ok();
        let (Some(conn), Some(list)) = (conn, item.as_array()) else {
            problems.push(format!(
                r#"In [favorites], {key} should be a connection's id = ["kind:id", …]"#
            ));
            continue;
        };
        for v in list {
            match v.as_str().and_then(|v| star(conn, v)) {
                Some(obj) => _ = f.stars.insert(obj),
                None => problems.push(format!("In [favorites], {v} isn't a machine or group")),
            }
        }
    }
    f
}

/// `kind:id` as a star on `conn`.
fn star(conn: ConnectionId, entry: &str) -> Option<ObjectRef> {
    let (kind, id) = entry.split_once(':')?;
    let kind = KINDS.iter().find(|(_, k)| *k == kind)?.0;
    (!id.is_empty()).then(|| ObjectRef::new(conn, kind, id))
}

/// Saves `stars` as `conn`'s line, dropping it when there are none; the returned work writes
/// it, off the UI thread ([`super::write::save`]).
pub fn save<'a>(
    file: &Path,
    conn: ConnectionId,
    stars: impl Iterator<Item = &'a ObjectRef>,
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    let mut entries: Vec<String> = stars
        .filter_map(|obj| {
            let kind = KINDS.iter().find(|(k, _)| *k == obj.kind)?.1;
            Some(format!("{kind}:{}", obj.id))
        })
        .collect();
    entries.sort();
    let value = (!entries.is_empty()).then(|| Value::Array(Array::from_iter(entries)));
    super::write::save(file, "favorites", conn.0.to_string(), value)
}
