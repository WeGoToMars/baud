//! The slices of PVE's JSON we read. Every reply is wrapped in `{"data": …}`, which the client
//! strips. PVE is loose with types (`port` comes as a string, flags as 0/1), so the few fields
//! that vary are read leniently.

use std::collections::HashMap;

use secrecy::SecretString;
use serde::{Deserialize, Deserializer};

/// `0`, `1`, `"0"`, `"1"`, `true`, `false` or missing → bool.
fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        Some(serde_json::Value::Bool(b)) => b,
        Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(serde_json::Value::String(s)) => s == "1" || s == "true",
        _ => false,
    })
}

/// A number or a numeric string.
fn lenient_u64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        Some(serde_json::Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)),
        Some(serde_json::Value::String(s)) => s.parse().ok(),
        _ => None,
    })
}

#[derive(Debug, Deserialize)]
pub struct Version {
    pub version: String,
}

#[derive(Debug, Deserialize)]
pub struct TicketReply {
    pub ticket: SecretString,
    #[serde(rename = "CSRFPreventionToken")]
    pub csrf: Option<SecretString>,
    #[serde(rename = "NeedTFA", default, deserialize_with = "flag")]
    pub need_tfa: bool,
}

/// One guest row of `GET /cluster/resources?type=vm`. Only the fields that describe the guest
/// are kept: usage counters (cpu, mem, netin, uptime…) change on every poll and would make the
/// change feed report every guest every time.
#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct Resource {
    /// `qemu/100`, `lxc/200`.
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub vmid: Option<u32>,
    pub name: Option<String>,
    pub node: Option<String>,
    /// `running`, `stopped`, `unknown` (node offline).
    pub status: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    pub template: bool,
    pub maxcpu: Option<f64>,
    pub maxmem: Option<u64>,
    pub maxdisk: Option<u64>,
    pub pool: Option<String>,
    /// `backup`, `clone`, `migrate`, `snapshot`, `suspended`, …
    pub lock: Option<String>,
    pub hastate: Option<String>,
}

/// `GET /nodes/{node}/{qemu|lxc}/{vmid}/status/current`.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct GuestStatus {
    pub status: Option<String>,
    /// qemu only: `running`, `paused`, `prelaunch`, `suspended`, …
    pub qmpstatus: Option<String>,
    pub lock: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    pub template: bool,
    pub uptime: Option<u64>,
    #[serde(rename = "running-qemu")]
    pub running_qemu: Option<String>,
    #[serde(rename = "running-machine")]
    pub running_machine: Option<String>,
    /// qemu: the guest agent is enabled in the config (not that it answers).
    #[serde(default, deserialize_with = "flag")]
    pub agent: bool,
}

/// `GET /nodes/{node}/tasks/{upid}/status`.
#[derive(Debug, Deserialize, Clone)]
pub struct TaskStatus {
    pub upid: String,
    /// `running` or `stopped`.
    pub status: String,
    /// `OK`, `WARNINGS: 2`, or the error message, once stopped.
    pub exitstatus: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub id: Option<String>,
    pub starttime: Option<i64>,
}

/// One row of `GET /cluster/tasks` (recent tasks on every node).
#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct ClusterTask {
    pub upid: String,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub id: Option<String>,
    pub starttime: Option<i64>,
    pub endtime: Option<i64>,
    /// The exit status; missing while the task runs.
    pub status: Option<String>,
}

/// `GET …/snapshot`: every snapshot plus a pseudo-entry `current` whose parent is the
/// snapshot the guest runs from.
#[derive(Debug, Deserialize, Clone)]
pub struct SnapshotEntry {
    pub name: String,
    pub description: Option<String>,
    pub parent: Option<String>,
    pub snaptime: Option<i64>,
    #[serde(default, deserialize_with = "flag")]
    pub vmstate: bool,
}

/// `POST …/vncproxy`. `ticket` authenticates the websocket; with `generate-password=1`,
/// `password` is the VNC password (otherwise the ticket doubles as it).
#[derive(Deserialize)]
pub struct VncProxy {
    #[serde(deserialize_with = "lenient_u64")]
    pub port: Option<u64>,
    pub ticket: String,
    pub password: Option<String>,
}

/// `GET …/feature?feature=snapshot`.
#[derive(Debug, Deserialize)]
pub struct Feature {
    #[serde(rename = "hasFeature", default, deserialize_with = "flag")]
    pub has_feature: bool,
}

/// QEMU guest agent `network-get-interfaces`: `{"result": [...]}`.
#[derive(Debug, Deserialize, Default)]
pub struct AgentInterfaces {
    #[serde(default)]
    pub result: Vec<AgentInterface>,
}

#[derive(Debug, Deserialize)]
pub struct AgentInterface {
    #[serde(rename = "ip-addresses", default)]
    pub ip_addresses: Vec<AgentIp>,
}

#[derive(Debug, Deserialize)]
pub struct AgentIp {
    #[serde(rename = "ip-address")]
    pub ip_address: String,
}

/// `GET /nodes/{node}/lxc/{vmid}/interfaces` (running containers only).
#[derive(Debug, Deserialize)]
pub struct LxcInterface {
    /// `10.0.0.2/24`.
    pub inet: Option<String>,
    pub inet6: Option<String>,
}

/// `GET /access/permissions[?path=…]`: path → privilege → propagate flag.
pub type Permissions = HashMap<String, HashMap<String, serde_json::Value>>;

/// One row of `GET /nodes`.
#[derive(Debug, Deserialize, Clone)]
pub struct NodeEntry {
    pub node: String,
    /// `online`, `offline`, `unknown`.
    pub status: Option<String>,
    pub maxcpu: Option<f64>,
    pub maxmem: Option<u64>,
}

/// One row of `GET /nodes/{node}/storage`: the storages the user can see from that node.
#[derive(Debug, Deserialize, Clone)]
pub struct StorageEntry {
    pub storage: String,
    /// `dir`, `lvmthin`, `zfspool`, `nfs`, `rbd`, `esxi`, …
    #[serde(rename = "type")]
    pub kind: String,
    /// Comma-separated: `images,rootdir`, `iso,vztmpl,backup`, `import`, …
    #[serde(default)]
    pub content: String,
    #[serde(default, deserialize_with = "flag")]
    pub active: bool,
    #[serde(default, deserialize_with = "flag")]
    pub shared: bool,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub avail: Option<u64>,
}

impl StorageEntry {
    pub fn holds(&self, content: &str) -> bool {
        self.content.split(',').any(|c| c.trim() == content)
    }
}

/// One row of `GET /nodes/{node}/network?type=any_bridge`.
#[derive(Debug, Deserialize, Clone)]
pub struct NetIface {
    pub iface: String,
    /// `bridge`, `OVSBridge`, or `vnet` for an SDN VNet.
    #[serde(rename = "type")]
    pub kind: String,
    pub bridge_ports: Option<String>,
    pub comments: Option<String>,
}

/// One row of `GET /cluster/sdn/vnets`.
#[derive(Debug, Deserialize, Clone)]
pub struct Vnet {
    pub vnet: String,
    pub zone: Option<String>,
    pub alias: Option<String>,
}

/// One row of `GET /nodes/{node}/storage/{storage}/content`.
#[derive(Debug, Deserialize, Clone)]
pub struct ContentItem {
    pub volid: String,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub size: Option<u64>,
}

/// One line of `GET /nodes/{node}/tasks/{upid}/log`.
#[derive(Debug, Deserialize, Clone)]
pub struct TaskLogLine {
    pub n: u64,
    #[serde(default)]
    pub t: String,
}

/// `GET /nodes/{node}/storage/{storage}/import-metadata?volume=…` (PVE 8.3+ for OVAs): the
/// `qm create` arguments for an importable guest, and where its disks are. Its `warnings`
/// aren't read.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct ImportMetadata {
    #[serde(rename = "create-args", default)]
    pub create_args: HashMap<String, serde_json::Value>,
    /// `scsi0` → `{"volid": "local:import/x.ova/disk1.vmdk", "size": 33554432}` (the API schema
    /// says a plain volid; 8.4.21 sends this); `efidisk0` → `1` when the guest used EFI.
    #[serde(default)]
    pub disks: HashMap<String, serde_json::Value>,
    /// `net0` → `{"model": "vmxnet3", "macaddr": …}`.
    #[serde(default)]
    pub net: HashMap<String, serde_json::Value>,
}
