//! PVE JSON → the platform-neutral model. Pure functions, tested against replies captured
//! from the lab node (`fixtures/`).

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use baud_core::{
    Action, ActionSet, ConnectionId, DELETE_NEEDS_OFF, DenyReason, Error, ErrorCtx,
    GuestAgentState, ObjectKind, ObjectRef, OsFamily, PowerOp, PowerState, RemoteError, Revision,
    Snapshot, TaskInfo, TaskRef, TaskState, Verdict, VmGroup, VmSummary,
};

use crate::model::{
    AgentInterfaces, ClusterTask, LxcInterface, Resource, SnapshotEntry, TaskStatus,
};

pub fn ctx(op: &'static str) -> ErrorCtx {
    ErrorCtx::new(op)
}

/// QEMU VM or LXC container; the two share most of the API under different path segments.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum GuestType {
    Qemu,
    Lxc,
}

impl GuestType {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "qemu" => Some(Self::Qemu),
            "lxc" => Some(Self::Lxc),
            _ => None,
        }
    }

    /// The path segment: `/nodes/{node}/{qemu|lxc}/{vmid}`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qemu => "qemu",
            Self::Lxc => "lxc",
        }
    }

    pub fn object_kind(self) -> ObjectKind {
        match self {
            Self::Qemu => ObjectKind::Vm,
            Self::Lxc => ObjectKind::Container,
        }
    }
}

/// `qemu/100` → (Qemu, 100). The node is deliberately not part of the id: guests migrate.
pub fn parse_guest_id(id: &str) -> Option<(GuestType, u32)> {
    let (t, n) = id.split_once('/')?;
    Some((GuestType::parse(t)?, n.parse().ok()?))
}

pub fn guest_id(t: GuestType, vmid: u32) -> String {
    format!("{}/{vmid}", t.as_str())
}

/// Snapshots are `qemu/100@name` (PVE snapshot names can't contain `@` or `/`).
pub fn snapshot_id(guest: &str, name: &str) -> String {
    format!("{guest}@{name}")
}

pub fn parse_snapshot_id(id: &str) -> Option<(&str, &str)> {
    let (guest, name) = id.split_once('@')?;
    parse_guest_id(guest)?;
    (!name.is_empty()).then_some((guest, name))
}

/// Percent-encodes one path segment (UPIDs contain `:`, `@` and `!`).
pub fn seg(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

pub fn guest_path(node: &str, t: GuestType, vmid: u32) -> String {
    format!("nodes/{}/{}/{vmid}", seg(node), t.as_str())
}

/// `DELETE` here removes the guest with the disks its config lists, its jobs and ACL entries. Other
/// disks named after its id stay: another guest may use them, or someone may have kept them.
pub fn destroy_path(node: &str, t: GuestType, vmid: u32) -> String {
    format!("{}?purge=1", guest_path(node, t, vmid))
}

const BUSY: &str = "The guest is busy (locked by a running job)";

/// Why a guest in `state` can't be deleted, or `None` when it's off. `Unknown` isn't refused
/// here: the server decides.
pub fn delete_refusal(state: PowerState) -> Option<&'static str> {
    match state {
        PowerState::Off | PowerState::Unknown => None,
        PowerState::Transitioning => Some(BUSY),
        _ => Some(DELETE_NEEDS_OFF),
    }
}

/// `status` is `running`/`stopped` (`paused` for a paused QEMU VM in `/cluster/resources`),
/// `qmpstatus` comes from `status/current`, and a lock means a job owns the guest.
pub fn power_state(
    status: Option<&str>,
    qmpstatus: Option<&str>,
    lock: Option<&str>,
) -> PowerState {
    match lock {
        // Hibernated: RAM saved to disk, the VM is off until started again.
        Some("suspended") => return PowerState::Suspended,
        // `suspending` and the job locks: backup, clone, migrate, snapshot, rollback, create…
        Some(l) if !l.is_empty() => return PowerState::Transitioning,
        _ => {}
    }
    match (status.unwrap_or(""), qmpstatus) {
        (_, Some("paused" | "suspended")) | ("paused", _) => PowerState::Paused,
        (
            _,
            Some(
                "prelaunch" | "inmigrate" | "postmigrate" | "finish-migrate" | "save-vm"
                | "restore-vm",
            ),
        ) => PowerState::Transitioning,
        ("running", _) => PowerState::On,
        ("stopped", _) => PowerState::Off,
        _ => PowerState::Unknown,
    }
}

/// A pool as a group: `pool/<name>`, the id `/cluster/resources?type=pool` uses.
pub fn pool_ref(conn: ConnectionId, pool: &str) -> ObjectRef {
    ObjectRef::new(conn, ObjectKind::VmGroup, format!("pool/{pool}"))
}

pub fn summary(r: &Resource, conn: ConnectionId, now: SystemTime) -> Option<VmSummary> {
    let (t, vmid) = parse_guest_id(&r.id)?;
    Some(VmSummary {
        r#ref: ObjectRef::new(conn, t.object_kind(), guest_id(t, vmid)),
        name: r.name.clone().unwrap_or_else(|| vmid.to_string()),
        power: power_state(r.status.as_deref(), None, r.lock.as_deref()),
        is_template: r.template,
        guest_os: None,
        // LXC may have a fractional CPU limit; round up to what the guest can use.
        cpus: r.maxcpu.map(|c| c.ceil() as u32),
        memory_mib: r.maxmem.map(|b| b >> 20),
        storage_bytes: r.maxdisk.filter(|b| *b > 0),
        ips: Vec::new(),
        agent: GuestAgentState::Unknown,
        location: r
            .node
            .iter()
            .cloned()
            .chain(r.pool.iter().cloned())
            .collect(),
        group: r.pool.as_deref().map(|p| VmGroup {
            r#ref: pool_ref(conn, p),
            name: p.to_owned(),
        }),
        owner: None,
        // PVE has no per-guest owner.
        owned_by_me: None,
        expiry: None,
        fetched_at: now,
    })
}

/// QEMU `ostype` values, most used first: (id, label, family).
pub const GUEST_OS: [(&str, &str, OsFamily); 13] = [
    ("l26", "Linux (2.6+ kernel)", OsFamily::Linux),
    ("win11", "Windows 11/2022/2025", OsFamily::Windows),
    ("win10", "Windows 10/2016/2019", OsFamily::Windows),
    ("win8", "Windows 8/2012/2012r2", OsFamily::Windows),
    ("win7", "Windows 7/2008r2", OsFamily::Windows),
    ("w2k8", "Windows 2008", OsFamily::Windows),
    ("wvista", "Windows Vista/2008", OsFamily::Windows),
    ("w2k3", "Windows 2003", OsFamily::Windows),
    ("wxp", "Windows XP", OsFamily::Windows),
    ("w2k", "Windows 2000", OsFamily::Windows),
    ("l24", "Linux (2.4 kernel)", OsFamily::Linux),
    ("solaris", "Solaris", OsFamily::Other),
    ("other", "Other", OsFamily::Other),
];

/// `ostype` from the guest config → a readable name.
pub fn os_label(t: GuestType, ostype: &str) -> String {
    let known = GUEST_OS.iter().find(|(id, ..)| *id == ostype);
    if let (GuestType::Qemu, Some((_, label, _))) = (t, known) {
        return (*label).into();
    }
    // LXC: `alpine`, `debian`, `ubuntu`, `centos`, `archlinux`, … → capitalized.
    let mut c = ostype.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// `creation-qemu=8.1.5,ctime=1796251043` → the creation time.
pub fn ctime_from_meta(meta: &str) -> Option<SystemTime> {
    meta.split(',')
        .find_map(|kv| kv.strip_prefix("ctime="))
        .and_then(|s| s.parse::<u64>().ok())
        .map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s))
}

/// The guest's state for a change that can't be undone: the start of the SHA-1 PVE sends with
/// every config, a container's too. Only a whole digest counts. It says what the config holds,
/// not which guest it is: a container made again from the very same config reads the same, and
/// PVE gives nothing that tells the two apart (a VM's creation time does,
/// [`baud_core::ActionSet::identity`]).
pub fn revision(config: Option<&HashMap<String, serde_json::Value>>) -> Revision {
    config
        .and_then(|c| c.get("digest")?.as_str())
        .filter(|d| d.len() == 40 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|d| u64::from_str_radix(&d[..16], 16).ok())
        .map_or(Revision::Unreadable, Revision::At)
}

/// The guest's name in its config: a VM's `name`, a container's `hostname`.
pub fn config_name(config: &HashMap<String, serde_json::Value>) -> Option<String> {
    match config.get("name").or_else(|| config.get("hostname"))? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn epoch(secs: Option<i64>) -> Option<SystemTime> {
    secs.and_then(|s| u64::try_from(s).ok())
        .map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s))
}

/// Addresses worth showing: not loopback, not IPv6 link-local.
fn useful(addr: &IpAddr) -> bool {
    match addr {
        IpAddr::V4(a) => !a.is_loopback() && !a.is_unspecified() && !a.is_link_local(),
        IpAddr::V6(a) => {
            !a.is_loopback() && !a.is_unspecified() && (a.segments()[0] & 0xffc0) != 0xfe80
        }
    }
}

/// The QEMU guest agent's `network-get-interfaces` reply.
pub fn agent_ips(ifaces: &AgentInterfaces) -> Vec<IpAddr> {
    ifaces
        .result
        .iter()
        .flat_map(|i| i.ip_addresses.iter())
        .filter_map(|a| a.ip_address.parse::<IpAddr>().ok())
        .filter(useful)
        .collect()
}

/// `GET /nodes/{node}/lxc/{vmid}/interfaces`: `inet` is `addr/prefix`.
pub fn lxc_ips(ifaces: &[LxcInterface]) -> Vec<IpAddr> {
    ifaces
        .iter()
        .flat_map(|i| i.inet.iter().chain(i.inet6.iter()))
        .flat_map(|s| s.split([' ', ',']))
        .filter_map(|cidr| cidr.split('/').next()?.parse::<IpAddr>().ok())
        .filter(useful)
        .collect()
}

/// The `status/*` endpoint for an operation, or `None` where the guest type can't do it.
pub fn power_path(t: GuestType, op: PowerOp) -> Option<&'static str> {
    Some(match (t, op) {
        (_, PowerOp::On) => "status/start",
        (_, PowerOp::Off) => "status/stop",
        (_, PowerOp::Shutdown) => "status/shutdown",
        (_, PowerOp::Reboot) => "status/reboot",
        (GuestType::Qemu, PowerOp::Reset) => "status/reset",
        // Pause in RAM; hibernation (`todisk=1`) needs a state storage and isn't offered.
        (GuestType::Qemu, PowerOp::Suspend) => "status/suspend",
        (GuestType::Qemu, PowerOp::Resume) => "status/resume",
        // LXC has no reset, and its suspend (CRIU freeze) is experimental and usually fails.
        (GuestType::Lxc, PowerOp::Reset | PowerOp::Suspend | PowerOp::Resume) => return None,
    })
}

/// Resuming a hibernated VM is a start, not a resume.
pub fn effective_op(state: PowerState, op: PowerOp) -> PowerOp {
    if op == PowerOp::Resume && state == PowerState::Suspended {
        PowerOp::On
    } else {
        op
    }
}

/// Whether `op` makes sense for a guest in `state` (independent of permissions).
pub fn fits_state(state: PowerState, op: PowerOp) -> bool {
    use PowerOp as O;
    use PowerState as S;
    matches!(
        (state, op),
        (S::Off, O::On)
            | (S::Suspended, O::On | O::Resume)
            | (
                S::On,
                O::Off | O::Shutdown | O::Reboot | O::Reset | O::Suspend
            )
            | (S::Paused, O::Resume | O::Off | O::Reset)
    )
}

fn hint(op: PowerOp) -> &'static str {
    match op {
        PowerOp::On => "The guest is already running",
        PowerOp::Resume => "The guest isn't paused or suspended",
        _ => "The guest must be running",
    }
}

/// The privileges the user holds on `/vms/{vmid}`, as `/access/permissions?path=…` returns
/// them (already resolved through inheritance and pools).
pub fn privileges_for(perms: &crate::model::Permissions, path: &str) -> Vec<String> {
    perms
        .get(path)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

/// What the user may do with one guest. `privs` is `None` when the privileges couldn't be
/// read (then every state-valid action is `Unknown`); `snapshot_ok` is the storage's answer to
/// `feature?feature=snapshot`.
pub fn actions(
    t: GuestType,
    is_template: bool,
    state: PowerState,
    privs: Option<&[String]>,
    snapshot_ok: Option<bool>,
) -> ActionSet {
    let has = |p: &str| -> Verdict {
        match privs {
            None => Verdict::Unknown,
            Some(ps) if ps.iter().any(|x| x == p) => Verdict::Allowed,
            Some(_) => Verdict::Denied(DenyReason::NoPermission {
                detail: Some(p.into()),
            }),
        }
    };
    let mut set = ActionSet::default();
    for op in PowerOp::ALL {
        let verdict = if power_path(t, op).is_none() {
            Verdict::Denied(DenyReason::NotSupported)
        } else if is_template {
            Verdict::Denied(DenyReason::WrongState {
                hint: "Templates can't be powered on",
            })
        } else if state == PowerState::Transitioning {
            Verdict::Denied(DenyReason::WrongState { hint: BUSY })
        } else if state == PowerState::Unknown {
            match has("VM.PowerMgmt") {
                Verdict::Allowed => Verdict::Unknown,
                v => v,
            }
        } else if !fits_state(state, op) {
            Verdict::Denied(DenyReason::WrongState { hint: hint(op) })
        } else {
            has("VM.PowerMgmt")
        };
        set = set.with(Action::Power(op), verdict);
    }
    let console = if is_template {
        Verdict::Denied(DenyReason::WrongState {
            hint: "Templates have no console",
        })
    } else if matches!(state, PowerState::On | PowerState::Paused) {
        has("VM.Console")
    } else {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The guest must be running",
        })
    };
    set = set.with(Action::OpenConsole, console);
    if !is_template {
        let create = match snapshot_ok {
            Some(false) => Verdict::Denied(DenyReason::NotSupported),
            _ if state == PowerState::Transitioning => {
                Verdict::Denied(DenyReason::WrongState { hint: BUSY })
            }
            _ => has("VM.Snapshot"),
        };
        set = set
            .with(Action::SnapshotCreate, create)
            .with(Action::SnapshotRevert, has("VM.Snapshot.Rollback"))
            .with(Action::SnapshotDelete, has("VM.Snapshot"));
    }
    // Notes (the description) change in any power state, but not while a job holds the guest.
    let notes = match state {
        PowerState::Transitioning => Verdict::Denied(DenyReason::WrongState { hint: BUSY }),
        _ => has("VM.Config.Options"),
    };
    set = set.with(Action::EditNotes, notes);
    // `DELETE /nodes/{node}/{type}/{vmid}` checks `VM.Allocate` on `/vms/{vmid}`.
    let delete = match (delete_refusal(state), state) {
        (Some(hint), _) => Verdict::Denied(DenyReason::WrongState { hint }),
        (None, PowerState::Unknown) => match has("VM.Allocate") {
            Verdict::Allowed => Verdict::Unknown,
            v => v,
        },
        (None, _) => has("VM.Allocate"),
    };
    set.with(Action::Delete, delete)
}

/// `UPID:node:pid:pstart:starttime:type:id:user:` — the parts we use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upid<'a> {
    pub node: &'a str,
    pub starttime: Option<i64>,
    pub kind: &'a str,
    pub id: &'a str,
    pub user: &'a str,
}

pub fn parse_upid(upid: &str) -> Option<Upid<'_>> {
    let mut p = upid.strip_prefix("UPID:")?.split(':');
    let node = p.next()?;
    let _pid = p.next()?;
    let _pstart = p.next()?;
    let starttime = i64::from_str_radix(p.next()?, 16).ok();
    let kind = p.next()?;
    let id = p.next()?;
    let user = p.next()?;
    (!node.is_empty()).then_some(Upid {
        node,
        starttime,
        kind,
        id,
        user,
    })
}

/// A task type's label, else "Task": types run words together (`qmconfig`), so they can't be
/// spelled out.
fn task_label(kind: &str) -> &'static str {
    match kind {
        "qmstart" | "vzstart" => "Power on",
        "qmstop" | "vzstop" => "Power off",
        "qmshutdown" | "vzshutdown" => "Shut down",
        "qmreboot" | "vzreboot" => "Reboot",
        "qmreset" => "Reset",
        "qmpause" | "qmsuspend" | "vzsuspend" => "Suspend",
        "qmresume" | "vzresume" => "Resume",
        "qmsnapshot" | "vzsnapshot" => "Create snapshot",
        "qmrollback" | "vzrollback" => "Revert to snapshot",
        "qmdelsnapshot" | "vzdelsnapshot" => "Delete snapshot",
        "qmcreate" | "vzcreate" => "Create",
        "qmclone" | "vzclone" => "Clone",
        "qmdestroy" | "vzdestroy" => "Delete",
        "qmigrate" | "vzmigrate" => "Migrate",
        "qmtemplate" | "vztemplate" => "Convert to template",
        "qmconfig" => "Reconfigure",
        "qmmove" | "move_volume" => "Move disk",
        "resize" => "Resize disk",
        "qmrestore" | "vzrestore" => "Restore",
        "vzmount" => "Mount filesystem",
        "vzumount" => "Unmount filesystem",
        "vzdump" => "Backup",
        "imgcopy" => "Copy image",
        "download" => "Download file",
        "startall" => "Power on all machines",
        "stopall" => "Shut down all machines",
        "suspendall" => "Suspend all machines",
        "migrateall" => "Migrate all machines",
        // A guest under HA starts, stops and migrates through the HA manager. Its stop serves
        // both Shut down and Power off, so it's "Stop", as Proxmox's own task list says.
        "hastart" => "Power on",
        "hastop" => "Stop",
        "hamigrate" => "Migrate",
        "vncproxy" | "vncshell" | "termproxy" | "spiceproxy" => "Open console",
        _ => "Task",
    }
}

/// Which guest a task acted on, from its type and id (`qmstart` + `100` → `qemu/100`).
fn task_target(kind: &str, id: &str, conn: ConnectionId) -> Option<ObjectRef> {
    let vmid: u32 = id.parse().ok()?;
    let t = if kind.starts_with("qm") || matches!(kind, "vncproxy" | "spiceproxy" | "resize") {
        GuestType::Qemu
    } else if kind.starts_with("vz") || kind == "move_volume" {
        GuestType::Lxc
    } else {
        return None;
    };
    Some(ObjectRef::new(conn, t.object_kind(), guest_id(t, vmid)))
}

/// The guest id an HA task acted on (`hastop` + `200` → 200). Its type doesn't say VM or
/// container, so the guest list has to.
pub fn ha_guest(upid: &str) -> Option<u32> {
    let u = parse_upid(upid)?;
    let ha = matches!(u.kind, "hastart" | "hastop" | "hamigrate");
    ha.then(|| u.id.parse().ok()).flatten()
}

/// `OK` and `WARNINGS: n` are success; a stopped task's other exit strings are its error.
fn exit_state(exit: Option<&str>) -> (TaskState, Option<RemoteError>) {
    match exit {
        // A node's task list says RUNNING for a task in its active list.
        None | Some("RUNNING") => (TaskState::Running, None),
        Some("OK") => (TaskState::Succeeded, None),
        Some(w) if w.starts_with("WARNINGS") => (TaskState::Succeeded, None),
        Some(m) if m.contains("interrupted by signal") => (TaskState::Canceled, None),
        Some(m) => (
            TaskState::Failed,
            Some(RemoteError {
                message: m.to_owned(),
                code: None,
            }),
        ),
    }
}

fn task_info(
    upid: &str,
    kind: Option<&str>,
    id: Option<&str>,
    start: Option<i64>,
    end: Option<i64>,
    exit: Option<&str>,
    conn: ConnectionId,
) -> TaskInfo {
    let parsed = parse_upid(upid);
    let kind = kind.or(parsed.as_ref().map(|u| u.kind)).unwrap_or("");
    let id = id.or(parsed.as_ref().map(|u| u.id)).unwrap_or("");
    let (state, error) = exit_state(exit);
    // The UPID names the token too (`baud@pve!tok`); the task list's `user` drops it.
    let user = parsed.as_ref().map(|u| u.user.to_owned());
    TaskInfo {
        r#ref: TaskRef {
            conn,
            id: upid.into(),
        },
        operation: task_label(kind).into(),
        target: task_target(kind, id, conn),
        target_name: None,
        state,
        progress: None,
        started_at: epoch(start.or(parsed.and_then(|u| u.starttime))),
        finished_at: epoch(end),
        cancellable: !state.is_terminal(),
        error,
        noise: matches!(kind, "vncproxy" | "vncshell" | "termproxy" | "spiceproxy"),
        user,
    }
}

pub fn task_from_status(s: &TaskStatus, conn: ConnectionId) -> TaskInfo {
    let exit = if s.status == "running" {
        None
    } else {
        Some(s.exitstatus.as_deref().unwrap_or("unknown"))
    };
    task_info(
        &s.upid,
        s.kind.as_deref(),
        s.id.as_deref(),
        s.starttime,
        None,
        exit,
        conn,
    )
}

/// `nodes/{node}/tasks?…`: one guest's tasks on `node`, finished and running, from offset
/// `start`.
pub fn guest_tasks_path(node: &str, vmid: u32, start: u32, limit: u32) -> String {
    format!(
        "nodes/{}/tasks?vmid={vmid}&source=all&start={start}&limit={limit}",
        seg(node)
    )
}

/// `nodes/{node}/tasks?…`: `user`'s tasks on `node` (under their password or any of their
/// tokens: the filter matches part of the name) that started at or after `since`, running
/// ones included.
pub fn own_tasks_path(node: &str, user: &str, since: u64) -> String {
    format!(
        "nodes/{}/tasks?source=all&userfilter={}&since={since}&limit=500",
        seg(node),
        seg(user)
    )
}

pub fn task_from_cluster(t: &ClusterTask, conn: ConnectionId) -> TaskInfo {
    task_info(
        &t.upid,
        t.kind.as_deref(),
        t.id.as_deref(),
        t.starttime,
        t.endtime,
        t.status.as_deref(),
        conn,
    )
}

/// For calls that answer synchronously (`data: null`): an already-finished task.
pub fn done_task(
    conn: ConnectionId,
    operation: &str,
    target: Option<(ObjectRef, String)>,
) -> TaskInfo {
    let now = SystemTime::now();
    let (target, target_name) = target.map(|(r, n)| (Some(r), Some(n))).unwrap_or_default();
    TaskInfo {
        r#ref: TaskRef {
            conn,
            id: format!(
                "sync:{}",
                now.duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            )
            .into(),
        },
        operation: operation.into(),
        target,
        target_name,
        state: TaskState::Succeeded,
        progress: None,
        started_at: Some(now),
        finished_at: Some(now),
        cancellable: false,
        error: None,
        noise: false,
        user: None,
    }
}

/// The snapshot list minus the `current` pseudo-entry. The current snapshot is the one
/// `current` hangs off.
pub fn snapshots(list: &[SnapshotEntry], conn: ConnectionId, guest: &str) -> Vec<Snapshot> {
    let current = list
        .iter()
        .find(|s| s.name == "current")
        .and_then(|s| s.parent.as_deref());
    let snap_ref =
        |name: &str| ObjectRef::new(conn, ObjectKind::Snapshot, snapshot_id(guest, name));
    list.iter()
        .filter(|s| s.name != "current")
        .map(|s| Snapshot {
            r#ref: snap_ref(&s.name),
            name: s.name.clone(),
            description: s.description.clone().filter(|d| !d.trim().is_empty()),
            parent: s.parent.as_deref().map(snap_ref),
            created_at: epoch(s.snaptime),
            includes_memory: Some(s.vmstate),
            is_current: current == Some(s.name.as_str()),
            size_bytes: None,
        })
        .collect()
}

/// `wss://host:port/api2/json/nodes/{node}/{type}/{vmid}/vncwebsocket?port=…&vncticket=…`.
pub fn vnc_websocket_url(
    api: &url::Url,
    node: &str,
    t: GuestType,
    vmid: u32,
    port: u64,
    ticket: &str,
) -> String {
    let mut u = api.clone();
    let _ = u.set_scheme("wss");
    let path = format!("{}{}/vncwebsocket", u.path(), guest_path(node, t, vmid));
    u.set_path(&path);
    u.query_pairs_mut()
        .clear()
        .append_pair("port", &port.to_string())
        .append_pair("vncticket", ticket);
    u.into()
}

/// PVE's status code, reason phrase and parameter errors → `Error`. PVE answers 500 for
/// most failures, so the message decides between "missing", "wrong state" and "broken".
pub fn error(
    status: u16,
    reason: Option<&str>,
    errors: Option<&serde_json::Map<String, serde_json::Value>>,
    op: &'static str,
) -> Error {
    let message = reason
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or(Error::status_reason(status))
        .to_owned();
    let ctx = ctx(op);
    match status {
        400 => {
            let detail = errors
                .map(|m| {
                    let mut v: Vec<String> = m
                        .iter()
                        .map(|(k, e)| format!("{k}: {}", e.as_str().unwrap_or("invalid").trim()))
                        .collect();
                    v.sort();
                    v.join("; ")
                })
                .filter(|d| !d.is_empty());
            Error::Invalid {
                message: detail.unwrap_or(message),
                ctx,
            }
        }
        401 => baud_core::AuthError::SessionExpired.into(),
        // "Permission check failed (/vms/100, VM.PowerMgmt)"
        403 => Error::Forbidden {
            detail: Some(message),
            ctx,
        },
        404 => Error::NotFound { ctx },
        501 => Error::Unsupported { what: op },
        // 595/596: the node couldn't reach the node that owns the guest.
        595 | 596 => Error::Network(message),
        429 => Error::RateLimited { retry_after: None },
        _ => {
            let m = message.to_ascii_lowercase();
            // Only the guest's own configuration says it's gone. A storage or snapshot that
            // doesn't exist keeps the server's words.
            if m.starts_with("configuration file 'nodes/") && m.ends_with(".conf' does not exist") {
                Error::NotFound { ctx }
            } else if m.contains("not running")
                || m.contains("already running")
                || m.contains("is running")
                || m.contains("is locked")
                || m.contains("is a template")
                || m.contains("is paused")
                || m.contains("not paused")
                || m.contains("got timeout")
                // "can't remove VM 100 - protection mode enabled"
                || m.contains("protection mode")
            {
                Error::InvalidState { message, ctx }
            } else {
                Error::Server {
                    status,
                    code: None,
                    message,
                    ctx,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::model::Permissions;

    fn data<T: serde::de::DeserializeOwned>(json: &str) -> T {
        let mut v: serde_json::Value = serde_json::from_str(json).unwrap();
        serde_json::from_value(v["data"].take()).unwrap()
    }

    fn conn() -> ConnectionId {
        ConnectionId::new()
    }

    /// Any guest can be told from another made under its id by its config's digest; one whose
    /// config can't be read can't.
    #[test]
    fn a_guests_revision_is_its_configs_digest() {
        let of =
            |config: serde_json::Value| revision(Some(&serde_json::from_value(config).unwrap()));
        let container = serde_json::json!({
            "hostname": "ct", "digest": "0123456789abcdef0123456789abcdef01234567",
        });
        assert_eq!(of(container), Revision::At(0x0123_4567_89ab_cdef));
        assert_eq!(
            of(serde_json::json!({"hostname": "ct"})),
            Revision::Unreadable
        );
        assert_eq!(revision(None), Revision::Unreadable);
        for cut in [
            "0123456789abcdef",
            "0123456789abcdefzz23456789abcdef01234567",
        ] {
            assert_eq!(of(serde_json::json!({"digest": cut})), Revision::Unreadable);
        }
    }

    #[test]
    fn privileges_gate_actions_by_state() {
        let perms: Permissions = data(include_str!("../fixtures/permissions_vms_100.json"));
        let privs = privileges_for(&perms, "/vms/100");
        assert!(privs.iter().any(|p| p == "VM.PowerMgmt"));
        let set = actions(
            GuestType::Qemu,
            false,
            PowerState::On,
            Some(&privs),
            Some(true),
        );
        assert_eq!(
            set.verdict(Action::Power(PowerOp::Shutdown)),
            Verdict::Allowed
        );
        assert_eq!(
            set.verdict(Action::Power(PowerOp::Suspend)),
            Verdict::Allowed
        );
        assert_eq!(set.verdict(Action::OpenConsole), Verdict::Allowed);
        assert_eq!(set.verdict(Action::SnapshotCreate), Verdict::Allowed);
        assert!(matches!(
            set.verdict(Action::Power(PowerOp::On)),
            Verdict::Denied(DenyReason::WrongState { .. })
        ));

        let paused = actions(
            GuestType::Qemu,
            false,
            PowerState::Paused,
            Some(&privs),
            Some(true),
        );
        assert_eq!(
            paused.verdict(Action::Power(PowerOp::Resume)),
            Verdict::Allowed
        );
        assert!(!paused.allows(Action::Power(PowerOp::Shutdown)));
    }

    #[test]
    fn snapshot_tree() {
        let list: Vec<SnapshotEntry> = data(include_str!("../fixtures/snapshots_qemu101.json"));
        let s = snapshots(&list, conn(), "qemu/101");
        assert_eq!(s.len(), 2);
        let two = s.iter().find(|x| x.name == "baudfixture2").unwrap();
        assert!(two.is_current);
        assert_eq!(
            two.parent.as_ref().unwrap().id.as_str(),
            "qemu/101@baudfixture1"
        );
        assert_eq!(two.description, None);
        let one = s.iter().find(|x| x.name == "baudfixture1").unwrap();
        assert!(!one.is_current);
        assert!(one.parent.is_none());
        assert_eq!(one.description.as_deref(), Some("fixture for baud tests"));
        assert_eq!(one.includes_memory, Some(false));
    }
}
