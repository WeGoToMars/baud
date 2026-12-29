//! The agent server's settings and what agents may do (`crate::mcp::policy`): the `[mcp]` table
//! of the connections file. baud writes the mode, the connections' modes and the rules itself,
//! keeping the rest of the file and its comments; it only reads the others. YOLO, timed console
//! access and one-time answers are never written.
//!
//! ```toml
//! [mcp]
//! enabled = true                       # start the server at launch; off by default
//! port = 2283                          # always on 127.0.0.1
//! token_file = "~/.secrets/baud-mcp"   # optional: the token from a file, not the keychain
//! mode = "ask"                         # "read-only", "ask", "approve-most" or "full"
//!
//! [mcp.connection_modes]               # a connection's own mode, by its id
//! 8c01e2aa-5e6f-4a1b-9c3d-2e4f6a8b0c1d = "full"
//!
//! [[mcp.rule]]
//! key = "power_off"             # an action key, "console" or "others"
//! value = "allow"               # "allow", "ask" or "deny"
//! scope = "vm"                  # "all", "connection" or "vm"
//! connection = "3f2a9c1d-…"     # for "connection" and "vm"
//! vm = "qemu/100"               # for "vm": the platform's id of the machine or group
//! name = "ubuntu-22"            # shown in baud; not matched on
//! identity = 1764921600         # Proxmox: the rule ends with the machine
//! ```
//!
//! A wrong value is reported at launch and takes its default; a rule or connection mode baud
//! can't read, or one given twice, is reported and skipped. While anything in `[mcp]` can't be
//! read, agents start at Read only everywhere, with only the rules that block, so a mistyped
//! Deny or mode never gives them more than the file says, and baud writes nothing to `[mcp]`
//! until it's fixed. An inline `rule = [{…}]` list reads as `[[mcp.rule]]` tables.

use std::path::{Path, PathBuf};

use baud_core::tuning::PORT;
use baud_core::{ConnectionId, ObjectKind, ObjectRef};
use serde::Deserialize;
use serde::de::IntoDeserializer;
use toml_edit::{DocumentMut, Item, Table, TableLike, Value as Toml, value};

use super::write;
use crate::mcp::policy::{Key, Mode, Policy, Rule, Scope, Value};

/// The `[mcp]` settings, their defaults where the file has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Start the server at launch.
    pub enabled: bool,
    /// The port on 127.0.0.1.
    pub port: u16,
    /// The file holding the bearer token, in place of the keychain's.
    pub token_file: Option<PathBuf>,
    /// What agents may do; the app keeps it here, where the server reaches it.
    pub policy: Policy,
    /// `policy` as the file last held it, as far as baud knows: read at launch, then each
    /// save that worked. What differs from it while a save fails is shown as not saved.
    pub saved: Policy,
    /// What baud couldn't read in `[mcp]` at launch. Then agents start at Read only
    /// everywhere, with no connection's own mode and only the rules that block, changes to
    /// their settings aren't written, and Setup says why.
    pub unreadable: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: PORT,
            token_file: None,
            policy: Policy::default(),
            saved: Policy::default(),
            unreadable: Vec::new(),
        }
    }
}

/// The `[mcp]` settings of `doc`, the file at `path`. A relative `token_file` is taken from the
/// file's folder, as profiles' paths are.
pub(super) fn read(doc: &DocumentMut, path: &Path, problems: &mut Vec<String>) -> Settings {
    let mut s = Settings::default();
    s.policy.file = Some(path.to_owned());
    let start = problems.len();
    entries(doc, path, &mut s, problems);
    s.unreadable = problems[start..].to_vec();
    if !s.unreadable.is_empty() {
        block(&mut s);
    }
    s.saved = s.policy.clone();
    s
}

/// The settings of a file baud can't read at all, for `why`.
pub(super) fn unread(why: String) -> Settings {
    let mut s = Settings {
        unreadable: vec![why],
        ..Settings::default()
    };
    block(&mut s);
    s.saved = s.policy.clone();
    s
}

/// Read only everywhere, with only the rules that block, and nothing written back.
fn block(s: &mut Settings) {
    // A skipped Deny or mode would leave agents more than the file gives them, and so would
    // a rule that allows or asks where the skipped one blocked. Nothing is written back
    // either: that would put this stand-in over what the owner wrote.
    s.policy.mode = Mode::ReadOnly;
    s.policy.connection_modes.clear();
    s.policy.rules.retain(|r| r.value == Value::Deny);
    s.policy.file = None;
}

/// Reads `[mcp]` into `s`, reporting each entry it can't read.
fn entries(doc: &DocumentMut, path: &Path, s: &mut Settings, problems: &mut Vec<String>) {
    let Some(item) = doc.get("mcp") else {
        return;
    };
    let Some(table) = item.as_table_like() else {
        problems.push("[mcp] should be a table; the agent server stays off".into());
        return;
    };
    for (key, item) in table.iter() {
        let (read, what) = match key {
            "enabled" => (item.as_bool().map(|on| s.enabled = on), "true or false"),
            "port" => {
                let port = item.as_integer().and_then(|p| u16::try_from(p).ok());
                let read = port.filter(|&p| p != 0).map(|p| s.port = p);
                (read, "a port number from 1 to 65535")
            }
            "token_file" => {
                let f = item.as_str().filter(|f| !f.trim().is_empty());
                let f = f.map(|f| super::resolve(Path::new(f), path.parent()));
                (f.map(|f| s.token_file = Some(f)), "a path to a file")
            }
            "mode" => {
                let mode = item.as_str().and_then(Mode::named);
                let read = mode.map(|mode| s.policy.mode = mode);
                (read, r#""read-only", "ask", "approve-most" or "full""#)
            }
            "connection_modes" => {
                let modes = item.as_table_like();
                let read = modes.map(|t| connection_modes(t, &mut s.policy, problems));
                (read, "a table of connection ids and modes")
            }
            "rule" => {
                let tables = rule_tables(item);
                let read = tables.map(|a| rules(&a, &mut s.policy, problems));
                (read, "[[mcp.rule]] tables")
            }
            _ => {
                problems.push(format!("In [mcp], {key} isn't an agent server setting"));
                continue;
            }
        };
        if read.is_none() {
            problems.push(format!(
                "In [mcp], {key} should be {what}; using the default"
            ));
        }
    }
}

/// The `[[mcp.rule]]` tables, or an inline `rule = [{…}]` list as tables.
fn rule_tables(item: &Item) -> Option<Vec<Table>> {
    if let Some(tables) = item.as_array_of_tables() {
        return Some(tables.iter().cloned().collect());
    }
    let inline = item
        .as_array()?
        .iter()
        .map(|v| v.as_inline_table().cloned());
    inline.map(|t| Some(t?.into_table())).collect()
}

fn connection_modes(t: &dyn TableLike, p: &mut Policy, problems: &mut Vec<String>) {
    for (key, item) in t.iter() {
        match connection_mode(key, item) {
            // The same id written twice, in another case, would leave one mode in doubt.
            Some((conn, mode)) if !p.connection_modes.contains_key(&conn) => {
                p.connection_modes.insert(conn, mode);
            }
            _ => problems.push(format!(
                "In [mcp.connection_modes], {key} should be a connection's id, once, = a mode; skipped"
            )),
        }
    }
}

fn rules(a: &[Table], p: &mut Policy, problems: &mut Vec<String>) {
    for (i, table) in a.iter().enumerate() {
        let n = i + 1;
        match rule(table) {
            // A second rule for the same key and place leaves the owner's choice in doubt.
            Some(r) if (p.rules.iter()).any(|o| o.key == r.key && o.scope.is(&r.scope)) => {
                problems.push(format!(
                    "mcp.rule {n}: another rule sets its key there; skipped"
                ));
            }
            // Not `put`: what the file says isn't a change to save.
            Some(r) => p.rules.push(r),
            None => problems.push(format!(
                "mcp.rule {n}: its key, value or scope isn't one baud knows; skipped"
            )),
        }
    }
}

fn connection(id: &str) -> Option<ConnectionId> {
    ConnectionId::deserialize(Toml::from(id).into_deserializer()).ok()
}

/// One `[mcp.connection_modes]` entry.
fn connection_mode(key: &str, item: &Item) -> Option<(ConnectionId, Mode)> {
    Some((connection(key)?, item.as_str().and_then(Mode::named)?))
}

/// One `[[mcp.rule]]` table.
fn rule(t: &Table) -> Option<Rule> {
    let text = |key| t.get(key).and_then(Item::as_str);
    let conn = || connection(text("connection")?);
    let scope = match text("scope")? {
        "all" => Scope::All,
        "connection" => Scope::Connection(conn()?),
        "vm" => Scope::Machine {
            // A group's rule reads as a machine's: an id names one object whatever its kind.
            vm: ObjectRef::new(
                conn()?,
                ObjectKind::Vm,
                text("vm").filter(|v| !v.is_empty())?,
            ),
            identity: match t.get("identity") {
                Some(i) => Some(u64::try_from(i.as_integer()?).ok()?),
                None => None,
            },
            name: text("name").unwrap_or_default().to_owned(),
        },
        _ => return None,
    };
    Some(Rule {
        key: Key::named(text("key")?)?,
        value: Value::named(text("value")?)?,
        scope,
        until: None,
    })
}

/// Writes what baud changed of `p` ([`Policy::touched`]) into `file`: its mode, connection
/// modes and lasting rules. The rest stays as the owner has it, with what they changed there by
/// hand and the entries baud can't read; the returned work writes it, off
/// the UI thread ([`write::edit`]).
pub fn save(file: &Path, p: &Policy) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    let touched = p.touched.clone();
    let mode = touched.mode.then(|| p.mode.name());
    let mut modes: Vec<_> = (touched.connection_modes.iter())
        .map(|conn| (*conn, p.connection_modes.get(conn).map(|m| m.name())))
        .collect();
    modes.sort_by_key(|(conn, _)| conn.0);
    let lasting = (p.rules.iter()).filter(|r| r.until.is_none() && touched.rule(r.key, &r.scope));
    let mut rules: Vec<(Key, Scope, Table)> = lasting
        .map(|r| (r.key, r.scope.clone(), table(r)))
        .collect();
    write::edit(file, move |doc| {
        let mcp = write::table_mut(doc.as_table_mut(), "mcp")?;
        if let Some(mode) = mode {
            write::set(mcp, "mode", mode);
        }
        let conns = write::table_mut(mcp, "connection_modes")?;
        for (conn, mode) in modes {
            let id = conn.0.to_string();
            // The owner may have written the id in another case.
            conns.retain(|key, _| connection(key) != Some(conn) || mode.is_some() && key == id);
            if let Some(mode) = mode {
                write::set(conns, &id, mode);
            }
        }
        if conns.is_empty() {
            mcp.remove("connection_modes");
        }
        let old = match mcp.get("rule") {
            // Writing over it would drop what the owner meant, a Deny included.
            Some(item) => rule_tables(item).ok_or("mcp.rule should be [[mcp.rule]] tables")?,
            None => Vec::new(),
        };
        // A changed rule keeps its place and the comment above it.
        let mut tables = Vec::new();
        for t in old {
            let Some(r) = rule(&t).filter(|r| touched.rule(r.key, &r.scope)) else {
                tables.push(t);
                continue;
            };
            let changed = rules
                .iter()
                .position(|(key, scope, _)| *key == r.key && scope.is(&r.scope));
            if let Some(i) = changed {
                let mut new = rules.remove(i).2;
                *new.decor_mut() = t.decor().clone();
                tables.push(new);
            }
        }
        tables.extend(rules.into_iter().map(|(.., t)| t));
        write::set_tables(mcp, "rule", tables);
        Ok(())
    })
}

impl Settings {
    /// Writes whether the server starts at launch, and its port; nothing without a file.
    pub fn save_server(&self) -> crate::mcp::policy::Save {
        let Some(file) = &self.policy.file else {
            return Box::new(|| Ok(()));
        };
        let (on, port) = (self.enabled, i64::from(self.port));
        Box::new(write::edit(file, move |doc| {
            let mcp = write::table_mut(doc.as_table_mut(), "mcp")?;
            write::set(mcp, "enabled", on);
            write::set(mcp, "port", port);
            Ok(())
        }))
    }
}

/// One `[[mcp.rule]]` table for `r`.
fn table(r: &Rule) -> Table {
    let mut t = Table::new();
    t["key"] = value(r.key.name());
    t["value"] = value(r.value.name());
    match &r.scope {
        Scope::All => t["scope"] = value("all"),
        Scope::Connection(conn) => {
            t["scope"] = value("connection");
            t["connection"] = value(conn.0.to_string());
        }
        Scope::Machine { vm, identity, name } => {
            t["scope"] = value("vm");
            t["connection"] = value(vm.conn.0.to_string());
            t["vm"] = value(vm.id.as_str());
            if !name.is_empty() {
                t["name"] = value(name.as_str());
            }
            if let Some(identity) = identity.and_then(|i| i64::try_from(i).ok()) {
                t["identity"] = value(identity);
            }
        }
    }
    t
}

/// The bearer token in `file`, without surrounding whitespace. A file others could read or
/// change is refused: whoever holds the token can drive the VMs.
pub fn read_token(file: &Path) -> Result<String, String> {
    let shown = file.display();
    let text = std::fs::read_to_string(file)
        .map_err(|e| format!("couldn't read the token file {shown} ({})", e.kind()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(file).map_or(0, |m| m.permissions().mode());
        if mode & 0o077 != 0 {
            return Err(format!(
                "others can read or change the token file {shown}; make it yours alone (chmod 600)"
            ));
        }
    }
    let token = text.trim();
    match token.is_empty() {
        true => Err(format!("the token file {shown} is empty")),
        false => Ok(token.to_owned()),
    }
}

#[cfg(test)]
mod tests;
