//! `vm_get` and `group_get`: one machine or group with the parts asked for, read as the
//! inspector reads them, and what an agent may do to it under the owner's settings.

use std::sync::Arc;
use std::time::{Duration, Instant};

use baud_core::tuning::{
    ABOUT_STALE, GUEST_STATUS_STALE, HISTORY_SHOWN, HISTORY_STALE, NETWORK_STALE,
    PERMISSIONS_FRESH, SNAPSHOTS_FRESH,
};
use baud_core::{
    ActionSet, BootConfig, CdDrive, DenyReason, Error, GuestStatus, HardwareConfig, LeaseInfo,
    Metric, MetricKind, NetworkConfig, ObjectRef, Provider, Snapshot, Verdict, VmDetail,
};
use baud_engine::{AppState, Cached, Command, Facet, VmRow, no_hardware};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::ToolError;
use super::bridge::{self, Bridge};
use super::machines::{self, Detail, cut};
use super::policy::{self, Call, Key, Policy, Target};
use super::read::{revision, snake, stamp, task, tidy};

/// How long `vm_get` and `group_get` wait for what they read: shorter in tests.
pub(super) const PART_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    baud_core::tuning::PART_WAIT
};

/// `vm_get`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VmGetParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    /// The parts to add to its summary; none unless given.
    pub include: Option<Vec<Part>>,
    /// "concise" unless given; "full" adds the less used fields.
    pub detail: Option<Detail>,
}

/// A part of a machine that `vm_get` adds to its summary.
#[derive(Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Actions,
    About,
    Hardware,
    Boot,
    Media,
    Network,
    Snapshots,
    History,
    Guest,
    Leases,
    Usage,
}

impl Part {
    /// What the answer calls it.
    fn name(self) -> String {
        format!("{self:?}").to_lowercase()
    }

    /// The facets the engine reads for it. Hardware and usage are read as their dialog and
    /// chart read them, so that the window's own reads are left alone.
    fn facets(self, networking: bool) -> &'static [Facet] {
        match self {
            // The network key's verdict is the adapters' rules.
            Part::Actions if networking => &[Facet::Permissions, Facet::Network],
            Part::Actions => &[Facet::Permissions],
            Part::About => &[Facet::About],
            Part::Boot => &[Facet::Boot],
            Part::Media => &[Facet::Media],
            Part::Network => &[Facet::Network],
            Part::Snapshots => &[Facet::Snapshots],
            Part::History => &[Facet::History],
            Part::Guest => &[Facet::Guest],
            Part::Leases => &[Facet::Leases],
            Part::Hardware | Part::Usage => &[],
        }
    }
}

pub async fn vm_get(b: &Bridge, p: VmGetParams) -> Result<Value, ToolError> {
    let app = b.app();
    let vm = bridge::machine(&app, &p.vm)?.vm.r#ref.clone();
    // A part or facet named twice is read once: the engine doesn't start a read on its way.
    let parts = p.include.unwrap_or_default();
    let full = p.detail == Some(Detail::Full);
    let networking = app.platform(vm.conn).is_some_and(|pl| pl.networking);
    let facets: Vec<Facet> = parts
        .iter()
        .flat_map(|p| p.facets(networking))
        .copied()
        .collect();
    let wants = |part| parts.contains(&part);
    let hw = async {
        let v = vm.clone();
        let read = move |pr: Arc<dyn Provider>| async move {
            pr.hardware().ok_or_else(no_hardware)?.get(&v).await
        };
        match wants(Part::Hardware) {
            true => Some(b.fetch(vm.conn, PART_WAIT, read).await),
            false => None,
        }
    };
    let used = async {
        let v = vm.clone();
        let read = move |pr: Arc<dyn Provider>| async move {
            let metrics = pr.metrics().ok_or(Error::Unsupported { what: "usage" })?;
            metrics.current(&v).await
        };
        match wants(Part::Usage) {
            true => Some(b.fetch(vm.conn, PART_WAIT, read).await),
            false => None,
        }
    };
    let read = read(b, &vm, &facets);
    let (read, hw, used) = tokio::join!(read, hw, used);
    let mut policy = read?;

    let app = b.app();
    let Some(r) = app.row(&vm) else {
        return Err(ToolError(format!(
            "{} is no longer listed; call vm_list.",
            p.vm
        )));
    };
    let ids = bridge::short_ids(&app);
    let summary = machines::machine(&app, &ids, r, p.detail.unwrap_or_default());
    let mut out = serde_json::to_value(summary).expect("a plain struct");
    let mut errors = Map::new();
    for part in parts {
        let got = match part {
            Part::Actions => {
                let set = app.vm(&vm).and_then(|v| v.permissions.as_ref());
                if let Err(why) = shown(set, |_| Value::Null) {
                    errors.insert(part.name(), why.into());
                }
                let set = set.and_then(Cached::ok);
                let verdict = |key| match key {
                    Key::Network => network(&app, &vm, networking),
                    key => Some(set?.verdict(action(key)?)),
                };
                let keys = Key::ALL.into_iter().filter(|k| on_machine(*k));
                Ok(actions(&app, &mut policy, Target::Vm(&vm), keys, verdict))
            }
            Part::About => shown(app.about(&vm), |d| about(d, full)),
            Part::Hardware => fetched(&hw, |h| hardware(h, full)),
            Part::Boot => shown(app.boot(&vm), |c| boot(c, full)),
            Part::Media => shown(app.media(&vm), |d| media(d, full)),
            Part::Network => shown(app.network(&vm), |c| adapters(c, full)),
            Part::Snapshots => shown(app.snapshots(&vm), |list| {
                json!(list.iter().map(|s| snapshot(s, full)).collect::<Vec<_>>())
            }),
            Part::History => history(&app, &vm, full),
            Part::Guest => shown(app.guest(&vm), guest),
            Part::Leases => shown(app.leases(&vm), leases),
            Part::Usage => fetched(&used, |m| usage(m)),
        };
        match got {
            Ok(v) => out[part.name()] = v,
            Err(why) => _ = errors.insert(part.name(), why.into()),
        }
    }
    if !errors.is_empty() {
        out["errors"] = errors.into();
    }
    Ok(tidy(out))
}

/// Reads the `facets` of `vm` that the window would read again now, and waits up to
/// [`PART_WAIT`] for them all. Also copies the owner's settings in the same hop to the UI
/// thread, for `actions` to decide on.
pub(super) async fn read(
    b: &Bridge,
    vm: &ObjectRef,
    facets: &[Facet],
) -> Result<Policy, ToolError> {
    let (v, f) = (vm.clone(), facets.to_vec());
    let (asked_at, policy) = b
        .on_ui(move |s, _| {
            let now = Instant::now();
            if let Some(r) = s.app.row(&v) {
                for facet in f.into_iter().filter(|f| due(&s.app, r, *f, now)) {
                    s.dispatch(Command::Load(v.clone(), facet));
                }
            }
            (revision(s), s.mcp.settings.policy.clone())
        })
        .await?;
    if !facets.is_empty() {
        let done = |app: &AppState| {
            app.revision >= asked_at
                && (app.row(vm).is_none() || facets.iter().all(|f| ready(app, vm, *f)))
        };
        let say = |_: &AppState| "Reading the machine".to_owned();
        b.wait(PART_WAIT, done, say).await?;
    }
    Ok(policy)
}

/// What a dialog's read of the platform gave, as `show` gives it, or why it failed.
fn fetched<T>(
    read: &Option<Result<T, ToolError>>,
    show: impl FnOnce(&T) -> Value,
) -> Result<Value, String> {
    match read {
        Some(Ok(t)) => Ok(show(t)),
        Some(Err(why)) => Err(cut(&why.0)),
        None => Err(still()),
    }
}

/// "Still reading", for a part not read in time.
fn still() -> String {
    format!("Still reading after {} s: call again.", PART_WAIT.as_secs())
}

/// A facet's answer as `show` gives it, why it failed, or that it's still on its way.
fn shown<T>(c: Option<&Cached<T>>, show: impl FnOnce(&T) -> Value) -> Result<Value, String> {
    match c.map(|c| &c.result) {
        Some(Ok(t)) => Ok(show(t)),
        Some(Err(why)) => Err(cut(why)),
        None => Err(still()),
    }
}

/// Whether the window would read `facet` of `r` again now: it's missing, failed, or older than
/// the inspector lets it get; the guest's tools, the adapters and boot also go with the power
/// state they were read in. Drives and leases are read again by what changes them.
fn due(app: &AppState, r: &VmRow, facet: Facet, now: Instant) -> bool {
    let vm = &r.vm.r#ref;
    let other_power = |power| power != r.vm.power;
    match facet {
        Facet::Permissions => {
            let cached = app.vm(vm).and_then(|v| v.permissions.as_ref());
            aged(cached, PERMISSIONS_FRESH, now)
        }
        Facet::About => aged(app.about(vm), ABOUT_STALE, now),
        Facet::Boot => aged(app.boot(vm), Duration::MAX, now) || crate::boot::stale(app, r),
        Facet::Media => aged(app.media(vm), Duration::MAX, now),
        Facet::Leases => aged(app.leases(vm), Duration::MAX, now),
        Facet::Snapshots => aged(app.snapshots(vm), SNAPSHOTS_FRESH, now),
        Facet::Network => {
            let cached = app.network(vm);
            aged(cached, NETWORK_STALE, now) || cached.is_some_and(|c| other_power(c.power))
        }
        Facet::Guest => {
            let cached = app.guest(vm);
            aged(cached, GUEST_STATUS_STALE, now) || cached.is_some_and(|c| other_power(c.power))
        }
        Facet::History => app.history(vm).is_none_or(|h| {
            let old = |at: Instant| now.duration_since(at) >= HISTORY_STALE;
            !h.unsupported && (h.error.is_some() || h.read_at.is_none_or(old))
        }),
        Facet::Usage | Facet::Thumbnail => false,
    }
}

/// A cached answer that is missing, failed, or older than `fresh`.
fn aged<T>(c: Option<&Cached<T>>, fresh: Duration, now: Instant) -> bool {
    c.is_none_or(|c| c.ok().is_none() || now.duration_since(c.at) >= fresh)
}

/// Whether `facet` of `vm` has an answer and no read of it is on its way.
fn ready(app: &AppState, vm: &ObjectRef, facet: Facet) -> bool {
    let Some(v) = app.vm(vm) else {
        return false;
    };
    !v.loading(facet)
        && match facet {
            Facet::Permissions => v.permissions.is_some(),
            Facet::About => v.about.is_some(),
            Facet::Boot => v.boot.is_some(),
            Facet::Media => v.media.is_some(),
            Facet::Network => v.network.is_some(),
            Facet::Snapshots => v.snapshots.is_some(),
            Facet::Guest => v.guest.is_some(),
            Facet::Leases => v.leases.is_some(),
            Facet::History => (v.history.as_ref())
                .is_some_and(|h| h.read_at.is_some() || h.error.is_some() || h.unsupported),
            Facet::Usage | Facet::Thumbnail => true,
        }
}

/// The keys of what an agent can do to one machine: all but a group's own, a new machine, an
/// upload, and `others`, which is checked on top of the others.
fn on_machine(key: Key) -> bool {
    !matches!(
        key,
        Key::DiscardSuspended
            | Key::Rename
            | Key::EditLease
            | Key::ChangeOwner
            | Key::CreateVm
            | Key::CancelTransfer
            | Key::UploadLocal
            | Key::Others
    )
}

/// The keys of what an agent can do to a group: `group_change`'s.
fn on_group(key: Key) -> bool {
    matches!(
        key,
        Key::Power(_)
            | Key::SnapshotCreate
            | Key::SnapshotRevert
            | Key::SnapshotDelete
            | Key::DiscardSuspended
            | Key::Rename
            | Key::RenewLease
            | Key::EditLease
            | Key::ChangeOwner
            | Key::Delete
    )
}

/// The platform's action a key stands for; the network key has none, and the rest act on a
/// connection or are checked on top.
pub(super) fn action(key: Key) -> Option<baud_core::Action> {
    use baud_core::Action as A;
    Some(match key {
        Key::Power(op) => A::Power(op),
        Key::SnapshotCreate => A::SnapshotCreate,
        Key::SnapshotRevert => A::SnapshotRevert,
        Key::SnapshotDelete => A::SnapshotDelete,
        Key::Reconfigure => A::Reconfigure,
        Key::EditBoot => A::EditBoot,
        Key::BootIntoSetup => A::BootIntoSetup,
        Key::EditNotes => A::EditNotes,
        Key::InsertMedia => A::InsertMedia,
        Key::EjectMedia => A::EjectMedia,
        Key::InstallGuestTools => A::InstallGuestTools,
        Key::Rename => A::Rename,
        Key::RenewLease => A::RenewLease,
        Key::EditLease => A::EditLease,
        Key::DiscardSuspended => A::DiscardSuspended,
        Key::ChangeOwner => A::ChangeOwner,
        Key::Delete => A::Delete,
        Key::Console => A::OpenConsole,
        Key::Network | Key::CreateVm | Key::CancelTransfer | Key::UploadLocal | Key::Others => {
            return None;
        }
    })
}

/// The network key's verdict: the adapters' rules, as the network editor reads them. Rules
/// that forbid changes without a reason mean the platform only shows adapters.
pub(super) fn network(app: &AppState, vm: &ObjectRef, networking: bool) -> Option<Verdict> {
    if !networking {
        return Some(Verdict::Denied(DenyReason::NotSupported));
    }
    let rules = &app.network(vm)?.ok()?.rules;
    Some(match (rules.editable, rules.read_only_reason.as_deref()) {
        (true, _) => Verdict::Allowed,
        (false, Some(why)) if !why.is_empty() => Verdict::Denied(DenyReason::Blocked(why.into())),
        (false, _) => Verdict::Denied(DenyReason::NotSupported),
    })
}

/// Each of `keys` on `target`: the platform's verdict (`None` when it isn't known), the key's
/// class, and what the owner's settings would do with a call for it. It asks no one: `policy`
/// is a copy, decided on as each action tool decides before it asks.
fn actions(
    app: &AppState,
    policy: &mut Policy,
    target: Target,
    keys: impl Iterator<Item = Key>,
    verdict: impl Fn(Key) -> Option<Verdict>,
) -> Value {
    let base = Call::on(app, Key::Console, target, Vec::new());
    let now = Instant::now();
    let mut out = Map::new();
    for key in keys {
        let mut a = match verdict(key) {
            Some(Verdict::Allowed) => json!({"verdict": "allowed"}),
            Some(Verdict::Denied(why)) => json!({"verdict": "denied", "why": why.message()}),
            Some(Verdict::Unknown) | None => json!({"verdict": "unknown"}),
        };
        a["class"] = format!("{:?}", key.class()).to_lowercase().into();
        let call = Call {
            key,
            ..base.clone()
        };
        a["settings"] = match policy::decide(&call, policy, now).value() {
            policy::Value::Allow => "runs",
            policy::Value::Ask => "asks",
            policy::Value::Deny => "blocked",
        }
        .into();
        out.insert(key.name().into(), a);
    }
    out.into()
}

fn about(d: &VmDetail, full: bool) -> Value {
    let mut out = json!({
        "notes": d.notes.as_deref().map(cut),
        "snapshots": d.snapshots_count,
    });
    stamp(&mut out, "created", d.created_at);
    if full {
        let facts = d
            .facts
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(cut(v))));
        out["facts"] = facts.collect::<Map<_, _>>().into();
    }
    out
}

fn hardware(h: &HardwareConfig, full: bool) -> Value {
    let disk = |d: &baud_core::VirtualDisk| {
        let mut out = json!({"id": d.id, "name": cut(&d.name), "size_mib": d.size_mib});
        if full {
            out["slot"] = d.slot.clone().into();
            out["storage_policy"] = d.storage_policy.as_deref().map(cut).into();
            out["can_grow"] = d.can_grow.into();
            out["grows_while_on"] = d.grows_while_on.into();
        }
        out
    };
    let mut out = json!({
        "cpus": h.cpus,
        "memory_mib": h.memory_mib,
        "disks": h.disks.iter().map(disk).collect::<Vec<_>>(),
        "video_memory_mib": h.video_memory_mib,
        "guest_os": h.guest_os.as_deref().map(cut),
        "nested_virtualization": h.nested_virtualization,
    });
    if full {
        let l = &h.limits;
        out["cores_per_socket"] = h.cores_per_socket.into();
        out["cpu_hot_add"] = h.cpu_hot_add.into();
        out["memory_hot_add"] = h.memory_hot_add.into();
        out["limits"] = json!({
            "max_cpus": l.max_cpus,
            "max_memory_mib": l.max_memory_mib,
            "memory_step_mib": l.memory_step_mib,
            "max_disk_mib": l.max_disk_mib,
            "can_add_disk": l.can_add_disk,
            "video_memory_mib": l.video_memory_mib,
        });
    }
    out
}

fn boot(c: &BootConfig, full: bool) -> Value {
    let device = |d: &baud_core::BootDevice| json!({"id": d.id, "label": cut(&d.label)});
    let mut out = json!({
        "firmware": c.firmware.map(|f| snake(f.label())),
        "secure_boot": c.secure_boot,
        "delay_ms": c.delay_ms,
        "setup_on_next_boot": c.enter_setup,
        "order": c.order.as_ref().map(|o| o.iter().map(device).collect::<Vec<_>>()),
    });
    if full {
        let r = &c.rules;
        out["rules"] = json!({
            "max_delay_ms": r.max_delay_ms,
            "delay_needs_off": r.delay_needs_off,
            "secure_boot_needs_off": r.secure_boot_needs_off,
            "order_needs_off": r.order_needs_off,
        });
    }
    out
}

pub(super) fn media(drives: &[CdDrive], full: bool) -> Value {
    let drive = |d: &CdDrive| {
        let mut out = json!({
            "id": d.id,
            "slot": d.slot,
            "iso": d.inserted.as_ref().map(|m| cut(&m.name)),
        });
        if full {
            let iso = d.inserted.as_ref().and_then(|m| m.media.as_ref());
            out["iso_id"] = iso.map(|m| m.id.as_str()).into();
        }
        out
    };
    json!(drives.iter().map(drive).collect::<Vec<_>>())
}

pub(super) fn adapters(c: &NetworkConfig, full: bool) -> Value {
    let nic = |n: &baud_core::Nic| {
        let mut out = json!({
            "id": n.id,
            "name": cut(&n.name),
            "network": n.network.as_deref().map(cut),
            "connected": n.connected,
            "ip": n.ip,
            "primary": n.primary,
        });
        if full {
            out["ip_mode"] = n.ip_mode.map(|m| snake(m.label())).into();
            out["mac"] = n.mac.clone().into();
            out["adapter"] = n.adapter.clone().into();
        }
        out
    };
    let mut out = json!({"nics": c.nics.iter().map(nic).collect::<Vec<_>>()});
    if full {
        let r = &c.rules;
        let modes: Vec<String> = r.ip_modes.iter().map(|m| snake(m.label())).collect();
        out["rules"] = json!({
            "editable": r.editable,
            "read_only_reason": r.read_only_reason,
            "can_add": r.can_add,
            "max_nics": r.max_nics,
            "ip_modes": modes,
            "adapters": r.adapters,
            "adapter_change": r.adapter_change,
            "adapter_while_on": r.adapter_while_on,
            "add_while_on": r.add_while_on,
            "remove_while_on": r.remove_while_on,
        });
    }
    out
}

/// A snapshot of a machine or a group. Its id is what `vm_snapshot` takes, as is its name.
pub(super) fn snapshot(s: &Snapshot, full: bool) -> Value {
    let mut out = json!({
        "id": s.r#ref.id.as_str(),
        "name": cut(&s.name),
        "current": s.is_current,
    });
    stamp(&mut out, "created", s.created_at);
    if full {
        out["description"] = s.description.as_deref().map(cut).into();
        out["parent"] = s.parent.as_ref().map(|p| p.id.as_str()).into();
        out["memory"] = s.includes_memory.into();
        out["size_bytes"] = s.size_bytes.into();
    }
    out
}

/// The machine's newest tasks, as the History section lists them.
fn history(app: &AppState, vm: &ObjectRef, full: bool) -> Result<Value, String> {
    let h = app.history(vm).ok_or_else(still)?;
    if h.unsupported {
        return Err("This platform keeps no history of a machine's tasks.".into());
    }
    if let Some(why) = &h.error {
        return Err(cut(why));
    }
    if h.read_at.is_none() {
        return Err(still());
    }
    let shown = if full { h.tasks.len() } else { HISTORY_SHOWN };
    let tasks: Vec<Value> = h.tasks.iter().take(shown).map(|t| task(t, full)).collect();
    let more = h.tasks.len() > shown || h.next.is_some();
    Ok(json!({"tasks": tasks, "more": more}))
}

fn guest(g: &GuestStatus) -> Value {
    json!({
        "tools": g.kind.label(),
        "state": snake(g.state.label()),
        "version": g.version,
        "version_status": g.version_status.map(|v| snake(v.label())),
        "hostname": g.hostname,
        "os": g.os.as_deref().map(cut),
    })
}

/// When each lease ends, or "never"; a lease with a length but no end isn't running (an off
/// vApp's runtime lease), as the lease rows show. Lengths in days; zero never ends.
fn leases(info: &LeaseInfo) -> Value {
    let mut out = json!({});
    let both = [
        ("runtime", info.runtime_expires_at, info.runtime_lease),
        ("storage", info.storage_expires_at, info.storage_lease),
    ];
    for (lease, ends, length) in both {
        match (ends, length) {
            (Some(at), _) => stamp(&mut out, &format!("{lease}_ends"), Some(at)),
            (None, None) => out[format!("{lease}_ends")] = "never".into(),
            (None, Some(_)) => {}
        }
        out[format!("{lease}_lease_days")] = match length.filter(|l| !l.is_zero()) {
            Some(l) => ((l.as_secs_f64() / 864.0).round() / 100.0).into(),
            None => "never".into(),
        };
    }
    out
}

/// The current values, as the Usage section shows them.
fn usage(metrics: &[Metric]) -> Value {
    let mut out = Map::new();
    for m in metrics {
        let key = match m.kind {
            MetricKind::Cpu => "cpu_percent",
            MetricKind::Memory => "memory_percent",
            MetricKind::DiskUsed => "disk_used_bytes",
            MetricKind::DiskProvisioned => "disk_provisioned_bytes",
            MetricKind::DiskRead => "disk_read_bytes_per_s",
            MetricKind::DiskWrite => "disk_write_bytes_per_s",
            MetricKind::NetRx => "net_received_bytes_per_s",
            MetricKind::NetTx => "net_sent_bytes_per_s",
        };
        let value = match m.kind {
            MetricKind::Cpu | MetricKind::Memory => json!((m.value * 10.0).round() / 10.0),
            _ => json!(m.value.max(0.0).round() as u64),
        };
        out.insert(key.into(), value);
    }
    out.into()
}

/// `group_get`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupGetParams {
    /// The group: its id ("3f2a9c1d/vapp-web"), or its exact name as vm_list shows it.
    pub group: String,
}

pub async fn group_get(b: &Bridge, p: GroupGetParams) -> Result<Value, ToolError> {
    let app = b.app();
    let group = bridge::group(&app, &p.group)?;
    let (name, group) = (cut(&group.name), group.r#ref);
    let member = |r: &&VmRow| r.vm.group.as_ref().is_some_and(|g| g.r#ref == group);
    // The window reads a group's leases from its first listed machine: they share them.
    let lead = app.vms().iter().find(member).map(|r| r.vm.r#ref.clone());
    let platform = app.platform(group.conn).cloned().unwrap_or_default();
    let (details, leased) = (platform.groups, platform.leases && lead.is_some());
    let (g, l) = (group.clone(), lead.clone());
    let (asked_at, mut policy) = b
        .on_ui(move |s, _| {
            if details {
                s.dispatch(Command::LoadGroup(g));
            }
            let due = |r: &VmRow| due(&s.app, r, Facet::Leases, Instant::now());
            if let Some(lead) = l.filter(|l| leased && s.app.row(l).is_some_and(due)) {
                s.dispatch(Command::Load(lead, Facet::Leases));
            }
            (revision(s), s.mcp.settings.policy.clone())
        })
        .await?;
    let done = |app: &AppState| {
        let read = |v: &baud_engine::GroupView| !v.loading() && v.detail.is_some();
        app.revision >= asked_at
            && (!details || app.group(&group).is_some_and(read))
            && (!leased || lead.as_ref().is_some_and(|l| ready(app, l, Facet::Leases)))
    };
    let say = |_: &AppState| "Reading the group".to_owned();
    b.wait(PART_WAIT, done, say).await?;

    let app = b.app();
    let ids = bridge::short_ids(&app);
    let listed: Vec<&VmRow> = app.vms().iter().filter(member).collect();
    let mut power = Map::new();
    for r in &listed {
        let state = json!(machines::Power::from(r.vm.power));
        let state = state.as_str().unwrap_or_default().to_owned();
        let n = power.get(&state).and_then(Value::as_u64).unwrap_or(0);
        power.insert(state, (n + 1).into());
    }
    let machine = |r: &&VmRow| {
        let power = machines::Power::from(r.vm.power);
        json!({"id": bridge::machine_id(&ids, &r.vm.r#ref), "name": cut(&r.vm.name), "power": power})
    };
    let mut out = json!({
        "id": bridge::machine_id(&ids, &group),
        "name": name,
        "connection": app.connection(group.conn).map(|c| cut(&c.name)),
        "machines": listed.iter().map(machine).collect::<Vec<_>>(),
        "power": power,
    });
    let mut errors = Map::new();
    let detail = app.group_detail(&group);
    if details && let Err(why) = shown(detail, |_| Value::Null) {
        errors.insert("details".into(), why.into());
    }
    if let Some(d) = detail.and_then(Cached::ok) {
        // Members outside the window's scope are counted, not named.
        let unlisted = d.machines.iter().filter(|m| app.row(m).is_none()).count();
        out["unlisted"] = (unlisted > 0).then_some(unlisted).into();
        out["owner"] = d.owner.as_ref().map(|o| cut(&o.name)).into();
        out["description"] = d.description.as_deref().map(cut).into();
        out["snapshot"] = d.snapshot.as_ref().map(|s| snapshot(s, false)).into();
    }
    if let Some(lead) = lead.as_ref().filter(|_| leased) {
        match shown(app.leases(lead), leases) {
            Ok(v) => out["leases"] = v,
            Err(why) => _ = errors.insert("leases".into(), why.into()),
        }
    }
    if details {
        let set: Option<&ActionSet> = detail.and_then(Cached::ok).map(|d| &d.actions);
        let verdict = |key| Some(set?.verdict(action(key)?));
        let keys = Key::ALL.into_iter().filter(|k| on_group(*k));
        out["actions"] = actions(&app, &mut policy, Target::Group(&group), keys, verdict);
    }
    if !errors.is_empty() {
        out["errors"] = errors.into();
    }
    Ok(tidy(out))
}
