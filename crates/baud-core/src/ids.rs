use std::fmt;
use std::sync::Arc;

/// One configured connection (a VCD org login, a Proxmox cluster, a vCenter). Stable across
/// launches: it is the connection profile's id.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, serde::Serialize, serde::Deserialize)]
pub struct ConnectionId(pub uuid::Uuid);

impl ConnectionId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    /// The same id for the same `key` on every launch and machine (FNV-1a, 128-bit), for
    /// profiles that don't name an id of their own.
    pub fn stable(key: &str) -> Self {
        const OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
        const PRIME: u128 = 0x0000000001000000000000000000013b;
        let hash = key
            .bytes()
            .fold(OFFSET, |h, b| (h ^ u128::from(b)).wrapping_mul(PRIME));
        Self(uuid::Uuid::from_u128(hash))
    }
}

impl Default for ConnectionId {
    fn default() -> Self {
        Self::new()
    }
}

/// Provider-defined, opaque and stable across sessions. Never holds a mutable location.
///
/// - VCD: `urn:vcloud:vm:<uuid>` (the href is derived on demand)
/// - vSphere: `vm-123` (a MoRef, scoped by the connection)
/// - Proxmox: `qemu/100` or `lxc/101` (the node is resolved from `/cluster/resources`)
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct NativeId(pub Arc<str>);

impl NativeId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for NativeId {
    fn from(s: &str) -> Self {
        Self(Arc::from(s))
    }
}

impl From<String> for NativeId {
    fn from(s: String) -> Self {
        Self(Arc::from(s))
    }
}

impl fmt::Display for NativeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What kind of object a reference points at. Hierarchy kinds differ per platform; the core
/// never interprets them beyond display.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ObjectKind {
    Vm,
    /// Proxmox LXC.
    Container,
    /// VCD vApp, vSphere vApp, Proxmox pool.
    VmGroup,
    Snapshot,
    Media,
    Vdc,
    Catalog,
    Datacenter,
    Cluster,
    Host,
    Node,
    ResourcePool,
    Folder,
    Datastore,
    Network,
}

/// A fully qualified pointer to one object on one connection. The id is unique within the
/// connection, so it alone is the object's identity: `kind` takes no part in equality.
#[derive(Clone, Debug)]
pub struct ObjectRef {
    pub conn: ConnectionId,
    pub kind: ObjectKind,
    pub id: NativeId,
}

impl PartialEq for ObjectRef {
    fn eq(&self, other: &Self) -> bool {
        (self.conn, &self.id) == (other.conn, &other.id)
    }
}

impl Eq for ObjectRef {}

impl std::hash::Hash for ObjectRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.conn, &self.id).hash(state);
    }
}

impl ObjectRef {
    pub fn new(conn: ConnectionId, kind: ObjectKind, id: impl Into<NativeId>) -> Self {
        Self {
            conn,
            kind,
            id: id.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_ids_are_stable_and_distinct() {
        assert_eq!(ConnectionId::stable("vcd|a"), ConnectionId::stable("vcd|a"));
        assert_ne!(ConnectionId::stable("vcd|a"), ConnectionId::stable("vcd|b"));
        // Pinned, so a change of algorithm is noticed: ids are persisted.
        assert_eq!(
            ConnectionId::stable("").0.as_u128(),
            0x6c62272e07bb014262b821756295c58d
        );
    }
}
