//! VCD JSON → the platform-neutral model.

use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use baud_core::{
    Action, ActionSet, ConnectionId, DenyReason, Expiry, ExpiryKind, GuestAgentState, LeaseInfo,
    LeaseRenewal, ObjectKind, ObjectRef, PowerOp, PowerState, Principal, RemoteError, TaskInfo,
    TaskRef, TaskState, Verdict, VmGroup, VmSummary,
};
use url::Url;

use crate::model::{LeaseSection, Link, TaskJson, TaskRecord, VcdError, VmRecord};

/// Server-side filters for `GET /api/query?type=vm`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VmFilter {
    pub include_templates: bool,
    /// The owner's user href (`…/api/admin/user/<uuid>`). `ownerName` is case-sensitive and
    /// matches the name as the site stores it, which is what the session reports whatever case
    /// was typed at login.
    pub owner: Option<String>,
    /// The VDC href (`…/api/vdc/<uuid>`).
    pub vdc: Option<String>,
    /// One VM by URN (`urn:vcloud:vm:<uuid>`), which the query service accepts as `id==`.
    pub id: Option<String>,
}

/// `api/query?type=vm&format=records&…`, relative to the site. Filter values are
/// percent-encoded, which VCD accepts.
pub fn vm_query_path(f: &VmFilter, page: u32, size: u32) -> String {
    let mut filters = Vec::new();
    if !f.include_templates {
        filters.push("isVAppTemplate==false".to_string());
    }
    if let Some(owner) = &f.owner {
        filters.push(format!("owner=={owner}"));
    }
    if let Some(vdc) = &f.vdc {
        filters.push(format!("vdc=={vdc}"));
    }
    if let Some(id) = &f.id {
        filters.push(format!("id=={id}"));
    }
    let mut url = Url::parse("https://x/api/query").expect("static URL");
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("type", "vm")
            .append_pair("format", "records")
            .append_pair("sortAsc", "name")
            .append_pair("page", &page.to_string())
            .append_pair("pageSize", &size.to_string());
        if !filters.is_empty() {
            qp.append_pair("filter", &filters.join(";"));
        }
    }
    format!("api/query?{}", url.query().unwrap_or_default())
}

/// Whether another page follows page `page` (1-based) of `size` items out of `total`.
pub fn has_next_page(page: u32, size: u32, got: usize, total: Option<u64>) -> bool {
    got > 0 && total.is_some_and(|t| u64::from(page) * u64::from(size) < t)
}

/// The user's href, as it appears in query records' `owner`.
pub fn user_href(base: &Url, user_uuid: &str) -> String {
    site_href(base, &format!("api/admin/user/{user_uuid}"))
}

fn site_href(base: &Url, path: &str) -> String {
    base.join(path)
        .map(String::from)
        .unwrap_or_else(|_| format!("{base}{path}"))
}

/// A VDC given as a bare uuid, `urn:vcloud:vdc:<uuid>` or an href → its href.
pub fn vdc_href(base: &Url, vdc: &str) -> Option<String> {
    let vdc = vdc.trim();
    let uuid = vdc
        .strip_prefix("urn:vcloud:vdc:")
        .or_else(|| href_uuid(vdc, ""))
        .unwrap_or(vdc);
    let ok = uuid.len() == 36 && uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    ok.then(|| site_href(base, &format!("api/vdc/{uuid}")))
}

/// Whether the record's owner is the user with `me_uuid`.
pub fn owned_by(rec: &VmRecord, me_uuid: Option<&str>) -> Option<bool> {
    match (rec.owner.as_deref().and_then(|h| href_uuid(h, "")), me_uuid) {
        (Some(o), Some(me)) => Some(o == me),
        _ => None,
    }
}

/// The numeric `status` on VM and vApp entities.
pub fn power_from_code(code: i32) -> PowerState {
    match code {
        4 => PowerState::On,
        8 | 1 | 0 => PowerState::Off,
        3 => PowerState::Suspended,
        -1 => PowerState::Failed,
        _ => PowerState::Unknown,
    }
}

/// Zero seconds means "never expires" (or, for an org's limit, no limit).
pub(crate) fn lease_secs(s: Option<i64>) -> Option<Duration> {
    s.filter(|s| *s > 0).map(|s| Duration::from_secs(s as u64))
}

pub fn lease_info(l: &LeaseSection) -> LeaseInfo {
    LeaseInfo {
        runtime_expires_at: l
            .deployment_lease_expiration
            .as_deref()
            .and_then(parse_time),
        storage_expires_at: l.storage_lease_expiration.as_deref().and_then(parse_time),
        runtime_lease: lease_secs(l.deployment_lease_in_seconds),
        storage_lease: lease_secs(l.storage_lease_in_seconds),
    }
}

/// The body that renews a lease: the section as read, with new lengths where asked and the
/// read-only parts (links, expiry dates) dropped. VCD restarts the clock on any PUT.
pub fn lease_renewal_body(
    mut section: serde_json::Value,
    renewal: &LeaseRenewal,
) -> serde_json::Value {
    if let Some(obj) = section.as_object_mut() {
        for key in [
            "link",
            "deploymentLeaseExpiration",
            "storageLeaseExpiration",
        ] {
            obj.remove(key);
        }
        // The GET reports the XML media type; a JSON PUT must not claim it.
        obj.insert(
            "type".into(),
            "application/vnd.vmware.vcloud.leaseSettingsSection+json".into(),
        );
        if let Some(d) = renewal.runtime_lease {
            obj.insert("deploymentLeaseInSeconds".into(), d.as_secs().into());
        }
        if let Some(d) = renewal.storage_lease {
            obj.insert("storageLeaseInSeconds".into(), d.as_secs().into());
        }
    }
    section
}

/// The uuid at the end of a legacy href: `…/api/vApp/vm-<uuid>` → `<uuid>`.
pub fn href_uuid<'a>(href: &'a str, prefix: &str) -> Option<&'a str> {
    let last = href.trim_end_matches('/').rsplit('/').next()?;
    last.strip_prefix(prefix)
}

pub fn vm_urn(uuid: &str) -> String {
    format!("urn:vcloud:vm:{uuid}")
}

/// `urn:vcloud:vm:<uuid>` → `api/vApp/vm-<uuid>` (relative to the site).
pub fn vm_path(urn: &str) -> Option<String> {
    urn.strip_prefix("urn:vcloud:vm:")
        .map(|u| format!("api/vApp/vm-{u}"))
}

pub fn vapp_path(urn: &str) -> Option<String> {
    urn.strip_prefix("urn:vcloud:vapp:")
        .map(|u| format!("api/vApp/vapp-{u}"))
}

/// `urn:vcloud:vapp:<uuid>` for the vApp href in a record's `container`.
pub fn vapp_urn_of(container_href: &str) -> Option<String> {
    href_uuid(container_href, "vapp-").map(|u| format!("urn:vcloud:vapp:{u}"))
}

pub fn task_path(id: &str) -> String {
    format!("api/task/{id}")
}

/// VCD timestamps look like `2026-12-02T15:34:49.239-0600`.
pub use baud_core::parse_rfc3339 as parse_time;

pub fn power_state(status: Option<&str>, busy: bool) -> PowerState {
    if busy {
        return PowerState::Transitioning;
    }
    match status.unwrap_or("") {
        "POWERED_ON" => PowerState::On,
        "POWERED_OFF" | "RESOLVED" | "UNRESOLVED" => PowerState::Off,
        "SUSPENDED" => PowerState::Suspended,
        "MIXED" | "PARTIALLY_POWERED_OFF" | "PARTIALLY_SUSPENDED" => PowerState::Partial,
        "FAILED_CREATION" => PowerState::Failed,
        "WAITING_FOR_INPUT" | "UNRECOGNIZED" | "UNKNOWN" | "" => PowerState::Unknown,
        _ => PowerState::Unknown,
    }
}

pub(crate) fn agent(status: Option<&str>) -> GuestAgentState {
    // VCD reports the tools *version* status, not whether they're running.
    match status {
        Some("guestToolsNotInstalled") => GuestAgentState::NotInstalled,
        _ => GuestAgentState::Unknown,
    }
}

pub fn summary(
    rec: &VmRecord,
    conn: ConnectionId,
    me_uuid: Option<&str>,
    now: SystemTime,
) -> Option<VmSummary> {
    let uuid = href_uuid(&rec.href, "vm-")?;
    let owned_by_me = owned_by(rec, me_uuid);
    let group = rec
        .container
        .as_deref()
        .and_then(vapp_urn_of)
        .map(|urn| VmGroup {
            name: rec.container_name.clone().unwrap_or_else(|| urn.clone()),
            r#ref: ObjectRef::new(conn, ObjectKind::VmGroup, urn),
        });
    let ips = rec
        .ip_address
        .as_deref()
        .and_then(|ip| ip.parse::<IpAddr>().ok())
        .map(|addr| vec![addr])
        .unwrap_or_default();
    // A deployed vApp's runtime lease ends first; an undeployed one has only its storage lease.
    let lease = |date: &Option<String>, kind| {
        let at = parse_time(date.as_deref()?)?;
        Some(Expiry { at, kind })
    };
    let expiry = lease(&rec.auto_undeploy_date, ExpiryKind::RuntimeLease)
        .or_else(|| lease(&rec.auto_delete_date, ExpiryKind::StorageLease));
    let location = [rec.vdc_name.clone(), rec.container_name.clone()]
        .into_iter()
        .flatten()
        .collect();
    Some(VmSummary {
        r#ref: ObjectRef::new(conn, ObjectKind::Vm, vm_urn(uuid)),
        name: rec.name.clone(),
        power: power_state(rec.status.as_deref(), rec.is_busy.unwrap_or(false)),
        is_template: rec.is_vapp_template.unwrap_or(false),
        guest_os: rec
            .detected_guest_os
            .clone()
            .or_else(|| rec.guest_os.clone()),
        cpus: rec.number_of_cpus,
        memory_mib: rec.memory_mb,
        storage_bytes: rec.total_storage_allocated_mb.map(|mb| mb << 20),
        ips,
        agent: agent(rec.vm_tools_status.as_deref()),
        location,
        group,
        owner: rec
            .owner_name
            .clone()
            .map(|name| Principal { name, realm: None }),
        owned_by_me,
        expiry,
        fetched_at: now,
    })
}

/// Whether `op` makes sense for a VM in `state` (independent of permissions).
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
            | (S::Partial, _)
    )
}

pub(crate) fn rel_for(op: PowerOp) -> &'static str {
    match op {
        PowerOp::On | PowerOp::Resume => "power:powerOn",
        PowerOp::Off => "power:powerOff",
        PowerOp::Shutdown => "power:shutdown",
        PowerOp::Reboot => "power:reboot",
        PowerOp::Reset => "power:reset",
        PowerOp::Suspend => "power:suspend",
    }
}

pub fn action_path(op: PowerOp) -> &'static str {
    match op {
        PowerOp::On | PowerOp::Resume => "power/action/powerOn",
        PowerOp::Off => "power/action/powerOff",
        PowerOp::Shutdown => "power/action/shutdown",
        PowerOp::Reboot => "power/action/reboot",
        PowerOp::Reset => "power/action/reset",
        PowerOp::Suspend => "power/action/suspend",
    }
}

/// VCD offers a link only when the user may do it *and* the state allows it. A missing link
/// for an operation that fits the state therefore means "no permission".
pub fn actions(links: &[Link], state: PowerState, owned_by_me: Option<bool>) -> ActionSet {
    let has = |rel: &str| links.iter().any(|l| l.rel == rel);
    let mut set = ActionSet::default();
    for op in PowerOp::ALL {
        let verdict = if !fits_state(state, op) {
            Verdict::Denied(DenyReason::WrongState { hint: hint(op) })
        } else if has(rel_for(op)) {
            Verdict::Allowed
        } else {
            Verdict::Denied(DenyReason::NoPermission { detail: None })
        };
        set = set.with(Action::Power(op), verdict);
    }
    let console = if has("screen:acquireMksTicket") {
        Verdict::Allowed
    } else if state == PowerState::On {
        Verdict::Denied(DenyReason::NoPermission { detail: None })
    } else {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The VM must be powered on",
        })
    };
    set = set.with(Action::OpenConsole, console);
    // Lease renewal is decided on the vApp; owners can renew.
    let renew = match owned_by_me {
        Some(true) => Verdict::Allowed,
        Some(false) => Verdict::Denied(DenyReason::NoPermission {
            detail: Some("not your vApp".into()),
        }),
        None => Verdict::Unknown,
    };
    set.with(Action::RenewLease, renew)
}

fn hint(op: PowerOp) -> &'static str {
    match op {
        PowerOp::On => "The VM is already on",
        PowerOp::Resume => "The VM isn't suspended",
        _ => "The VM must be powered on",
    }
}

fn op_label(code: &str) -> Option<&'static str> {
    Some(match code {
        "vappDeploy" | "vmDeploy" | "vappPowerOn" | "vmPowerOn" => "Power on",
        "vappPowerOff"
        | "vmPowerOff"
        | "vappUndeployPowerOff"
        | "vmUndeployPowerOff"
        | "vappUndeploy" => "Power off",
        "vappShutdownGuest" | "vmShutdown" | "vappUndeployShutdown" => "Shut down",
        "vappRebootGuest" | "vmReboot" => "Reboot",
        "vappReset" | "vmReset" => "Reset",
        "vappSuspend" | "vmSuspend" | "vappUndeploySuspend" => "Suspend",
        "vappDiscardSuspendedState" => "Discard suspended state",
        "vappUpdateVm" | "vmUpdate" | "vdcUpdateVm" => "Update VM",
        "vappInsertCdFloppy" => "Insert media",
        "vappEjectCdFloppy" => "Eject media",
        "vappCreateSnapshot" => "Create snapshot",
        "vappRevertToSnapshot" | "vappUpdateSpecificSnapshot" => "Revert to snapshot",
        "vappRemoveSnapshot" | "vappRemoveAllSnapshots" => "Delete snapshots",
        "vappRemoveSpecificSnapshot" => "Remove snapshot",
        "vappInstallTools" => "Install VMware Tools",
        "vappUpgradeHwVersion" => "Upgrade hardware version",
        "vappConsolidateVm" | "vmConsolidate" => "Consolidate disks",
        "vappRelocateVm" | "vmRelocate" => "Move VM",
        "vappAnswerVmQuestion" => "Answer question",
        "vdcDeleteVm" | "vmDelete" => "Delete VM",
        "vdcComposeVapp" | "vdcInstantiateVapp" => "Create vApp",
        "vdcRecomposeVapp" => "Recompose vApp",
        "vdcCopyVapp" => "Copy vApp",
        "vdcDeleteVapp" => "Delete vApp",
        "vdcUpdateVapp" | "vappUpdateLeaseSettings" | "vappUpdate" => "Update vApp",
        "vdcCaptureTemplate" => "Capture template",
        "jobAcquireScreenTicket" => "Open console",
        _ => return None,
    })
}

/// A task's operation in plain words: a known code's label, else the code spelled out
/// (`vappFooBar` → "Foo bar"). On a vApp, power operations say so.
pub fn operation(code: Option<&str>, on_vapp: bool) -> String {
    let Some(code) = code.filter(|c| !c.is_empty()) else {
        return "Task".into();
    };
    let Some(label) = op_label(code) else {
        return spell_out(code);
    };
    match label {
        "Power on" | "Power off" | "Shut down" | "Reboot" | "Reset" | "Suspend" if on_vapp => {
            format!("{label} vApp")
        }
        _ => label.into(),
    }
}

/// `vappFooBarVm` → "Foo bar VM": the object prefix dropped, camel case split.
fn spell_out(code: &str) -> String {
    let rest = ["vapp", "vdc", "vm", "job", "org", "catalog"]
        .iter()
        .find_map(|p| {
            code.strip_prefix(p)
                .filter(|r| r.starts_with(|c: char| c.is_ascii_uppercase()))
        })
        .unwrap_or(code);
    let mut words: Vec<String> = Vec::new();
    for ch in rest.chars() {
        match words.last_mut() {
            Some(w) if !ch.is_ascii_uppercase() => w.push(ch),
            _ => words.push(ch.to_string()),
        }
    }
    let words: Vec<String> = words
        .into_iter()
        .enumerate()
        .map(|(i, w)| match w.to_ascii_lowercase().as_str() {
            "vm" => "VM".into(),
            "vapp" => "vApp".into(),
            "cd" => "CD".into(),
            lower if i == 0 => w[..1].to_uppercase() + &lower[1..],
            lower => lower.to_owned(),
        })
        .collect();
    words.join(" ")
}

pub(crate) fn task_state(status: &str) -> TaskState {
    match status {
        "queued" | "preRunning" => TaskState::Queued,
        // Waiting on an answer to a VM question (e.g. a guest-locked CD door): not finished.
        "running" | "expectingAction" => TaskState::Running,
        "success" => TaskState::Succeeded,
        "error" | "aborted" => TaskState::Failed,
        "canceled" => TaskState::Cancelled,
        _ => TaskState::Unknown,
    }
}

/// The server's message without the request id VCD puts in front (`[ <uuid> ] Unable to …`).
pub fn clean_message(msg: &str) -> String {
    let msg = msg.trim();
    let rest = msg
        .strip_prefix('[')
        .and_then(|r| r.split_once(']'))
        .map(|(_, rest)| rest.trim_start());
    rest.unwrap_or(msg).to_owned()
}

pub fn remote_error(e: &VcdError) -> RemoteError {
    RemoteError {
        message: clean_message(e.message.as_deref().unwrap_or_default()),
        code: e.minor_error_code.clone(),
    }
}

/// The href the task query's `object` filter takes, for a VM or vApp.
pub fn object_href(base: &Url, obj: &ObjectRef) -> Option<String> {
    let path = vm_path(obj.id.as_str()).or_else(|| vapp_path(obj.id.as_str()))?;
    Some(site_href(base, &path))
}

/// `api/query?type=task&format=records&…`: the tasks on any of `objects` (hrefs), newest
/// first, without console tickets.
pub fn task_query_path(objects: &[String], page: u32, size: u32) -> String {
    let on = objects
        .iter()
        .map(|o| format!("object=={o}"))
        .collect::<Vec<_>>()
        .join(",");
    let on = if objects.len() > 1 {
        format!("({on})")
    } else {
        on
    };
    let mut url = Url::parse("https://x/api/query").expect("static URL");
    url.query_pairs_mut()
        .append_pair("type", "task")
        .append_pair("format", "records")
        .append_pair("sortDesc", "startDate")
        .append_pair("page", &page.to_string())
        .append_pair("pageSize", &size.to_string())
        .append_pair("filter", &format!("{on};name!=jobAcquireScreenTicket"));
    format!("api/query?{}", url.query().unwrap_or_default())
}

/// `api/query?type=task…`: a page of the tasks the user named `owner` started, newest first,
/// without console tickets: those not finished (`ended` `None`), or those that ended at or
/// after `ended`. A task's `owner` is what it acted on; `ownerName` is case-sensitive.
pub fn own_tasks_path(owner: &str, ended: Option<SystemTime>, size: u32) -> String {
    let which = match ended {
        // The query service refuses a date without milliseconds.
        Some(t) => format!(
            "endDate=ge={}",
            baud_core::rfc3339_utc(t).replace('Z', ".000Z")
        ),
        None => {
            let unfinished = ["queued", "preRunning", "running", "expectingAction"];
            format!("({})", unfinished.map(|s| format!("status=={s}")).join(","))
        }
    };
    let filter = format!("ownerName=={owner};name!=jobAcquireScreenTicket;{which}");
    let mut url = Url::parse("https://x/api/query").expect("static URL");
    url.query_pairs_mut()
        .append_pair("type", "task")
        .append_pair("format", "records")
        .append_pair("sortDesc", "startDate")
        .append_pair("pageSize", &size.to_string())
        .append_pair("filter", &filter);
    format!("api/query?{}", url.query().unwrap_or_default())
}

/// A query record → a task. A failure carries only the first line of its message; callers
/// fetch the task for the rest.
pub fn task_from_record(r: &TaskRecord, conn: ConnectionId) -> TaskInfo {
    let state = task_state(&r.status);
    let href = r.object.as_deref().unwrap_or_default();
    let target = if let Some(u) = href_uuid(href, "vm-") {
        Some(ObjectRef::new(conn, ObjectKind::Vm, vm_urn(u)))
    } else {
        href_uuid(href, "vapp-")
            .map(|u| ObjectRef::new(conn, ObjectKind::VmGroup, format!("urn:vcloud:vapp:{u}")))
    };
    let on_vapp = r.object_type.as_deref() == Some("vapp");
    let message = r
        .message
        .as_deref()
        .map(clean_message)
        .filter(|m| !m.is_empty());
    TaskInfo {
        r#ref: TaskRef {
            conn,
            id: href_uuid(&r.href, "").unwrap_or(&r.href).into(),
        },
        operation: operation(r.name.as_deref(), on_vapp),
        target,
        target_name: r.object_name.clone(),
        state,
        progress: r.progress,
        started_at: r.start_date.as_deref().and_then(parse_time),
        finished_at: r.end_date.as_deref().and_then(parse_time),
        cancellable: false,
        error: (state == TaskState::Failed).then(|| RemoteError {
            message: message.unwrap_or_default(),
            code: None,
        }),
        noise: r.name.as_deref() == Some("jobAcquireScreenTicket"),
        user: r.owner_name.clone(),
    }
}

pub fn task(t: &TaskJson, conn: ConnectionId, target: Option<(ObjectRef, String)>) -> TaskInfo {
    let state = task_state(&t.status);
    let id = href_uuid(&t.href, "").unwrap_or(&t.href).to_owned();
    let on_vapp = t
        .owner
        .as_ref()
        .and_then(|o| o.href.as_deref())
        .is_some_and(|h| href_uuid(h, "vapp-").is_some());
    let operation = operation(t.operation_name.as_deref(), on_vapp);
    let (target, target_name) = match target {
        Some((r, n)) => (Some(r), Some(n)),
        None => {
            let r = t
                .owner
                .as_ref()
                .and_then(|o| o.href.as_deref())
                .and_then(|h| href_uuid(h, "vm-"))
                .map(|u| ObjectRef::new(conn, ObjectKind::Vm, vm_urn(u)));
            (r, t.owner.as_ref().and_then(|o| o.name.clone()))
        }
    };
    TaskInfo {
        r#ref: TaskRef {
            conn,
            id: id.into(),
        },
        operation,
        target,
        target_name,
        state,
        progress: t.progress,
        started_at: t.start_time.as_deref().and_then(parse_time),
        finished_at: t.end_time.as_deref().and_then(parse_time),
        cancellable: t.link.iter().any(|l| l.rel == "task:cancel"),
        error: t.error.as_ref().map(remote_error),
        noise: t.operation_name.as_deref() == Some("jobAcquireScreenTicket"),
        user: t.user.as_ref().and_then(|u| u.name.clone()),
    }
}
