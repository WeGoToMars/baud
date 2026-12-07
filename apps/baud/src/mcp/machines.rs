//! The connection and machine tools: `connection_list`, `vm_list` and `wait_for`. Each reads
//! the newest snapshot, so it sees what the window lists.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant, SystemTime};

use baud_core::{ConnectionId, ExpiryKind, GuestAgentState, ObjectRef, PowerState};
use baud_engine::{AppState, ConnStatus, Op, Platform, VmRow};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ToolError;
use super::bridge::{self, Bridge};

/// Text longer than this is cut, so one long field can't fill an agent's context.
const LONGEST: usize = 2000;

/// `vm_list`'s page size, unless the call gives one, and the largest it may give.
pub(super) const PAGE: u32 = 50;
pub(super) const MOST: u32 = 200;

/// `connection_list`'s answer.
#[derive(Serialize)]
pub struct Connections {
    /// Whose machines baud lists, as its window does: "mine" or "everyone's".
    pub scope: Scope,
    pub connections: Vec<Connection>,
}

#[derive(Serialize)]
pub enum Scope {
    #[serde(rename = "mine")]
    Mine,
    #[serde(rename = "everyone's")]
    Everyone,
}

#[derive(Serialize)]
pub struct Connection {
    /// What tools take as `connection`, and what machine ids start with.
    pub id: String,
    pub name: String,
    /// "Cloud Director", "vSphere" or "Proxmox VE".
    pub platform: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub user: String,
    pub status: Status,
    /// Why it isn't ready, when it isn't. Signing in again takes a person, in baud.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// What its platform offers beyond power and notes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub offers: Vec<String>,
    /// How many of its machines are listed.
    pub machines: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    SigningIn,
    Ready,
    NeedsSignIn,
    Failed,
    CertificateChanged,
}

pub async fn connection_list(b: &Bridge) -> Result<Connections, ToolError> {
    let app = b.app();
    let ids = bridge::short_ids(&app);
    let connection = |c: &baud_engine::ConnectionView| {
        let platform = app.platform(c.id);
        Connection {
            id: ids[&c.id].clone(),
            name: cut(&c.name),
            platform: c.kind.label().into(),
            version: platform
                .map(|p| p.version.clone())
                .filter(|v| !v.is_empty()),
            user: cut(&c.user),
            status: match c.status {
                ConnStatus::Loading => Status::SigningIn,
                ConnStatus::Ready => Status::Ready,
                ConnStatus::NeedsSignIn(_) => Status::NeedsSignIn,
                ConnStatus::Failed(_) => Status::Failed,
                ConnStatus::CertificateChanged { .. } => Status::CertificateChanged,
            },
            why: c.status.failure().map(cut),
            offers: platform.map(offers).unwrap_or_default(),
            machines: app.vms().iter().filter(|r| r.vm.r#ref.conn == c.id).count(),
        }
    };
    Ok(Connections {
        scope: if app.show_all_vms {
            Scope::Everyone
        } else {
            Scope::Mine
        },
        connections: app.connections.iter().map(connection).collect(),
    })
}

fn offers(p: &Platform) -> Vec<String> {
    let all = [
        (p.networking, "networks"),
        (p.snapshots.is_some(), "snapshots"),
        (p.guest.is_some(), "guest_tools"),
        (p.metering, "usage"),
        (p.provisioning, "new_vms"),
        (p.owners, "owners"),
        (p.leases, "leases"),
        (p.groups, "group_actions"),
    ];
    let offered = all.into_iter().filter(|(has, _)| *has);
    offered.map(|(_, what)| what.to_owned()).collect()
}

/// `vm_list`'s parameters.
#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct VmListParams {
    /// Only this connection's machines.
    pub connection: Option<String>,
    /// Only machines whose name, group, OS or an IP address contains this, ignoring case.
    pub query: Option<String>,
    /// Only machines in this power state.
    pub power: Option<Power>,
    /// Only machines in this group (vApp or pool), by its name.
    pub group: Option<String>,
    /// Machines per page: 50 unless given, 200 at most.
    #[schemars(range(min = 1, max = 200))]
    pub limit: Option<u32>,
    /// The `next_cursor` of the page before, passed with the same filters.
    pub cursor: Option<String>,
    /// "concise" unless given; "full" adds hardware, OS, location, guest agent and lease.
    pub detail: Option<Detail>,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Detail {
    #[default]
    Concise,
    Full,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Power {
    On,
    Off,
    Suspended,
    Paused,
    /// A vApp whose machines are in mixed states.
    PartlyOn,
    /// Locked by a task, or between states.
    Busy,
    Failed,
    Unknown,
}

impl From<PowerState> for Power {
    fn from(p: PowerState) -> Self {
        match p {
            PowerState::On => Power::On,
            PowerState::Off => Power::Off,
            PowerState::Suspended => Power::Suspended,
            PowerState::Paused => Power::Paused,
            PowerState::Partial => Power::PartlyOn,
            PowerState::Transitioning => Power::Busy,
            PowerState::Failed => Power::Failed,
            PowerState::Unknown => Power::Unknown,
        }
    }
}

/// `vm_list`'s answer.
#[derive(Serialize)]
pub struct MachineList {
    pub machines: Vec<Machine>,
    /// How many machines match, on every page.
    pub total: usize,
    /// Pass it as `cursor`, with the same filters, for the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// How many machines the next pages hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// One listed machine. The fields after `changing` come with `detail: "full"`.
#[derive(Serialize)]
pub struct Machine {
    /// What tools take as `vm`: `<connection>/<native id>`.
    pub id: String,
    pub name: String,
    pub power: Power,
    /// Its vApp or pool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Its IP addresses, as far as the platform knows them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ips: Vec<String>,
    /// Who owns it, when that isn't the signed-in user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Changes baud started that are on their way: "power on", "snapshot", …
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changing: Vec<String>,
    /// The connection's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_bytes: Option<u64>,
    /// "running", "not_running", "not_installed" or "unknown".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_agent: Option<String>,
    /// Where the platform keeps it: "Acme_Default / agent-lab".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
}

/// When a lease runs out: a runtime lease powers the vApp off, a storage lease may delete it.
#[derive(Serialize)]
pub struct Lease {
    /// "runtime" or "storage".
    pub kind: String,
    /// RFC 3339, UTC.
    pub ends: String,
    /// "in 3 days", "2 h 5 min ago".
    pub ends_in: String,
}

pub async fn vm_list(b: &Bridge, p: VmListParams) -> Result<MachineList, ToolError> {
    let app = b.app();
    let ids = bridge::short_ids(&app);
    let conn = p.connection.as_deref().map(|c| bridge::connection(&app, c));
    let conn = conn.transpose()?;
    let query = p.query.as_deref().map(str::to_lowercase);
    let group = p.group.as_deref().map(str::to_lowercase);
    let matches = |r: &&VmRow| {
        let vm = &r.vm;
        let group_name = vm.group.as_ref().map(|g| g.name.to_lowercase());
        let found = |q: &str| {
            let os = vm.guest_os.as_deref().unwrap_or_default().to_lowercase();
            let ip = vm.ips.iter().any(|ip| ip.to_string().contains(q));
            vm.name.to_lowercase().contains(q)
                || os.contains(q)
                || ip
                || group_name.as_ref().is_some_and(|g| g.contains(q))
        };
        conn.is_none_or(|c| vm.r#ref.conn == c)
            && p.power.is_none_or(|power| Power::from(vm.power) == power)
            && group
                .as_ref()
                .is_none_or(|g| group_name.as_ref() == Some(g))
            && query.as_deref().is_none_or(found)
    };
    let mut rows: Vec<(String, &VmRow)> = app
        .vms()
        .iter()
        .filter(matches)
        .map(|r| (order(&r.vm.name, &r.vm.r#ref), r))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = DefaultHasher::new();
    (conn.map(|c| c.0), &query, p.power, &group).hash(&mut hasher);
    let filters = hasher.finish();
    let start = match p.cursor.as_deref() {
        None => 0,
        Some(cursor) => {
            let after = resume(cursor, filters).ok_or_else(|| {
                ToolError(
                    "That cursor comes from another query: repeat the query it came from, or \
                     leave cursor out to start over."
                        .into(),
                )
            })?;
            rows.partition_point(|(key, _)| *key <= after)
        }
    };
    let limit = p.limit.unwrap_or(PAGE).clamp(1, MOST) as usize;
    let page = &rows[start..rows.len().min(start + limit)];
    let left = rows.len() - start - page.len();
    let detail = p.detail.unwrap_or_default();
    let cursor = page.last().filter(|_| left > 0);
    Ok(MachineList {
        machines: page
            .iter()
            .map(|(_, r)| machine(&app, &ids, r, detail))
            .collect(),
        total: rows.len(),
        next_cursor: cursor.map(|(key, _)| format!("{filters:016x}{}", hex(key))),
        left: (left > 0).then_some(left),
        hint: (left > 0).then(|| {
            "Narrow the list with connection, query, power or group, or pass next_cursor for \
             the next page."
                .into()
        }),
    })
}

/// Where a machine sorts: by name, then id and connection, so a page ends at a fixed place
/// however the list changes meanwhile.
fn order(name: &str, vm: &ObjectRef) -> String {
    let conn = vm.conn.0.as_u128();
    format!("{}\0{}\0{conn:032x}", name.to_lowercase(), vm.id)
}

/// The place a cursor resumes after, if it was made for these `filters`.
fn resume(cursor: &str, filters: u64) -> Option<String> {
    let (made_for, after) = (cursor.get(..16)?, cursor.get(16..)?);
    let bytes: Option<Vec<u8>> = (0..after.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(after.get(i..i + 2)?, 16).ok())
        .collect();
    let made_for = u64::from_str_radix(made_for, 16).ok()?;
    (made_for == filters).then_some(String::from_utf8(bytes?).ok()?)
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

/// The changes on their way that `changing` names, besides power.
const CHANGES: [(Op, &str); 9] = [
    (Op::Renew, "lease renewal"),
    (Op::Reconfigure, "hardware change"),
    (Op::Media, "media change"),
    (Op::Network, "network change"),
    (Op::Boot, "boot options change"),
    (Op::Snapshot, "snapshot"),
    (Op::Delete, "delete"),
    (Op::Notes, "notes change"),
    (Op::Group, "group change"),
];

/// How `vm_list` shows the listed machine `r`.
pub(super) fn machine(
    app: &AppState,
    ids: &HashMap<ConnectionId, String>,
    r: &VmRow,
    detail: Detail,
) -> Machine {
    let vm = &r.vm;
    let power = app
        .pending_power(&vm.r#ref)
        .map(|op| op.label().to_lowercase());
    let others = CHANGES.iter().filter(|(op, _)| app.busy(&vm.r#ref, *op));
    let full = detail == Detail::Full;
    let lease = vm.expiry.as_ref().filter(|_| full).map(|e| Lease {
        kind: match e.kind {
            ExpiryKind::RuntimeLease => "runtime".into(),
            ExpiryKind::StorageLease => "storage".into(),
        },
        ends: baud_core::rfc3339_utc(e.at),
        ends_in: crate::format::relative(e.at, SystemTime::now()),
    });
    let only = |v| if full { v } else { None };
    Machine {
        id: bridge::machine_id(ids, &vm.r#ref),
        name: cut(&vm.name),
        power: vm.power.into(),
        group: vm.group.as_ref().map(|g| cut(&g.name)),
        ips: vm.ips.iter().map(ToString::to_string).collect(),
        owner: vm
            .owner
            .as_ref()
            .filter(|_| vm.owned_by_me != Some(true))
            .map(|o| cut(&o.name)),
        changing: power
            .into_iter()
            .chain(others.map(|(_, what)| (*what).into()))
            .collect(),
        connection: only(app.connection(vm.r#ref.conn).map(|c| cut(&c.name))),
        os: only(vm.guest_os.as_deref().map(cut)),
        cpus: vm.cpus.filter(|_| full),
        memory_mib: vm.memory_mib.filter(|_| full),
        storage_bytes: vm.storage_bytes.filter(|_| full),
        guest_agent: only(Some(agent(vm.agent).into())),
        location: only(Some(cut(&vm.location.join(" / "))).filter(|l| !l.is_empty())),
        lease,
    }
}

/// `wait_for`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitForParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    /// What to wait for.
    pub until: Until,
    /// Seconds to wait: 45 unless given, 600 at most. Keep it under your own tool time limit.
    #[schemars(range(max = 600))]
    pub timeout_s: Option<u64>,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Until {
    On,
    Off,
    Suspended,
    /// Its guest agent (VMware Tools, the QEMU agent) runs.
    GuestReady,
    /// It has an IP address.
    HasIp,
    /// It's no longer listed.
    Gone,
}

/// `wait_for`'s answer.
#[derive(Serialize)]
pub struct Waited {
    pub vm: String,
    pub until: Until,
    /// Whether it got there: false after a timeout, or when it left the list first.
    pub reached: bool,
    pub waited_s: u64,
    /// The machine as it is now, while it's listed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now: Option<Machine>,
    /// What happened, and what to do next.
    pub note: String,
}

pub async fn wait_for(b: &Bridge, p: WaitForParams) -> Result<Waited, ToolError> {
    let timeout = timeout(p.timeout_s);
    let until = p.until;
    let app = b.app();
    let vm = match until {
        Until::Gone => bridge::machine_ref(&app, &p.vm)?,
        _ => bridge::machine(&app, &p.vm)?.vm.r#ref.clone(),
    };
    let ids = bridge::short_ids(&app);
    let id = bridge::machine_id(&ids, &vm);
    let name = app
        .row(&vm)
        .map_or_else(|| id.clone(), |r| r.vm.name.clone());
    let start = Instant::now();
    // It got there, or it left the list and can't.
    let settled = |app: &AppState| app.row(&vm).is_none_or(|r| reached(&r.vm, until));
    let say = |app: &AppState| format!("Waiting for {name}: {}", state(app, &vm, until));
    let settled = b.wait(timeout, settled, say).await?;
    let app = b.app();
    let row = app.row(&vm);
    let waited_s = start.elapsed().as_secs();
    let why_gone = || match app.connection(vm.conn) {
        Some(c) if c.status != ConnStatus::Ready => {
            let why = c.status.failure().unwrap_or("signing in again");
            format!(
                " Its connection {} dropped ({why}), so it may still exist.",
                c.name
            )
        }
        None => " Its connection was removed, so it may still exist.".into(),
        Some(_) => String::new(),
    };
    let reached =
        row.is_some_and(|r| reached(&r.vm, until)) || row.is_none() && until == Until::Gone;
    let note = match (row, reached) {
        (None, true) => format!("{name} is no longer listed.{}", why_gone()),
        (None, false) => format!("{name} left the list before it got there.{}", why_gone()),
        (Some(_), true) => format!("{name} got there: {}.", state(&app, &vm, until)),
        (Some(_), false) if settled => {
            format!("{name} hasn't got there: {}.", state(&app, &vm, until))
        }
        (Some(_), false) => format!(
            "Not yet after {waited_s} s: {}. Call wait_for again to keep waiting.",
            state(&app, &vm, until)
        ),
    };
    Ok(Waited {
        vm: id,
        until,
        reached,
        waited_s,
        now: row.map(|r| machine(&app, &ids, r, Detail::Concise)),
        note,
    })
}

/// How long `wait_for` waits: 45 s unless asked, under most clients' own time limit for a call,
/// which progress doesn't extend; 600 s at most.
pub(super) fn timeout(asked: Option<u64>) -> Duration {
    Duration::from_secs(asked.unwrap_or(45).min(600))
}

fn reached(vm: &baud_core::VmSummary, until: Until) -> bool {
    match until {
        Until::On => vm.power == PowerState::On,
        Until::Off => vm.power == PowerState::Off,
        Until::Suspended => vm.power == PowerState::Suspended,
        Until::GuestReady => vm.agent == GuestAgentState::Running,
        Until::HasIp => !vm.ips.is_empty(),
        Until::Gone => false,
    }
}

/// The part of `vm`'s state that `until` is about: "it's off", "no IP address yet".
fn state(app: &AppState, vm: &ObjectRef, until: Until) -> String {
    let Some(r) = app.row(vm) else {
        return "it isn't listed".into();
    };
    match until {
        Until::GuestReady => format!("its guest agent is {}", agent(r.vm.agent).replace('_', " ")),
        Until::HasIp if r.vm.ips.is_empty() => "no IP address yet".into(),
        Until::HasIp => format!("its IP address is {}", r.vm.ips[0]),
        _ => format!("it's {}", r.vm.power.label().to_lowercase()),
    }
}

fn agent(a: GuestAgentState) -> &'static str {
    match a {
        GuestAgentState::Running => "running",
        GuestAgentState::NotRunning => "not_running",
        GuestAgentState::NotInstalled => "not_installed",
        GuestAgentState::Unknown => "unknown",
    }
}

/// `s`, or its first 2,000 characters marked as cut.
pub(super) fn cut(s: &str) -> String {
    match s.char_indices().nth(LONGEST) {
        None => s.to_owned(),
        Some((end, _)) => {
            let more = s[end..].chars().count();
            format!("{}… [cut: {more} more characters]", &s[..end])
        }
    }
}

#[cfg(test)]
mod tests {}
