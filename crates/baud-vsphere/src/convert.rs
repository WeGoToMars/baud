//! Pure conversions from VIM replies to `baud_core` types. Unit-tested against replies
//! captured from vcsim (govmomi's simulator) in both vCenter and ESXi mode.

mod actions;
mod tasks;

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::SystemTime;

use baud_core::{
    AuthError, ConnectionId, Error, ErrorCtx, GuestAgentState, ObjectKind, ObjectRef, PowerState,
    Snapshot, VmGroup, VmSummary, parse_rfc3339,
};
use secrecy::{ExposeSecret, SecretString};

use crate::vim::MoRef;
use crate::xml::{Node, entity_name};

pub use actions::{
    CHECKED_PRIVILEGES, PRIV_DELETE, Platform, actions, parent_denies_delete, power_method,
    privileges,
};
pub use tasks::{sync_task, task};

pub fn ctx(op: &'static str) -> ErrorCtx {
    ErrorCtx::new(op)
}

pub fn moref(node: &Node) -> Option<MoRef> {
    let value = node.text.trim();
    if value.is_empty() {
        return None;
    }
    Some(MoRef::new(crate::xml::moref_type(node)?, value))
}

// ---------------------------------------------------------------------------------------------
// Service content and login

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct About {
    pub name: String,
    pub version: String,
    pub build: String,
    /// `VirtualCenter` or `HostAgent` (standalone ESXi).
    pub api_type: String,
    pub api_version: String,
}

impl About {
    pub fn is_vcenter(&self) -> bool {
        self.api_type == "VirtualCenter"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceContent {
    pub about: About,
    pub root_folder: MoRef,
    pub property_collector: MoRef,
    pub view_manager: MoRef,
    pub session_manager: MoRef,
    /// vCenter's only: standalone ESXi `hostd` answers privilege checks with `NotSupported` and
    /// records a failed task per call, so there the server "can't say".
    pub authorization_manager: Option<MoRef>,
    pub task_manager: Option<MoRef>,
    pub license_manager: Option<MoRef>,
    pub file_manager: Option<MoRef>,
    pub ovf_manager: Option<MoRef>,
}

/// `RetrieveServiceContentResponse` → the parts we use.
pub fn service_content(resp: &Node) -> Option<ServiceContent> {
    let rv = resp.child("returnval")?;
    let a = rv.child("about")?;
    let s = |n: &str| a.text_of(n).unwrap_or_default().to_owned();
    let m = |n: &str| rv.child(n).and_then(moref);
    let about = About {
        name: s("name"),
        version: s("version"),
        build: s("build"),
        api_type: s("apiType"),
        api_version: s("apiVersion"),
    };
    Some(ServiceContent {
        authorization_manager: m("authorizationManager").filter(|_| about.is_vcenter()),
        about,
        root_folder: m("rootFolder")?,
        property_collector: m("propertyCollector")?,
        view_manager: m("viewManager")?,
        session_manager: m("sessionManager")?,
        task_manager: m("taskManager"),
        license_manager: m("licenseManager"),
        file_manager: m("fileManager"),
        ovf_manager: m("ovfManager"),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserSession {
    /// The session key `HasPrivilegeOnEntities` wants. Not the cookie, but keep it private.
    pub key: String,
    pub user_name: String,
}

pub fn user_session(resp: &Node) -> Option<UserSession> {
    let rv = resp.child("returnval")?;
    Some(UserSession {
        key: rv.text_of("key")?.to_owned(),
        user_name: rv.text_of("userName").unwrap_or_default().to_owned(),
    })
}

/// `VSPHERE.LOCAL\alice` or `alice@vsphere.local` → name and domain.
pub fn principal(user: &str) -> baud_core::Principal {
    if let Some((domain, name)) = user.split_once('\\') {
        return baud_core::Principal {
            name: name.into(),
            realm: Some(domain.into()),
        };
    }
    match user.rsplit_once('@') {
        Some((name, domain)) => baud_core::Principal {
            name: name.into(),
            realm: Some(domain.into()),
        },
        None => baud_core::Principal {
            name: user.into(),
            realm: None,
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Faults

#[derive(Clone, Debug, PartialEq)]
pub struct Fault {
    /// The VIM fault type: `InvalidLogin`, `NoPermission`, `InvalidPowerState`, …
    pub kind: String,
    pub message: String,
    pub detail: Option<Node>,
}

/// `<soapenv:Body><soapenv:Fault>…` → the fault, if the body is one.
pub fn fault(body: &Node) -> Option<Fault> {
    let f = body.child("Fault")?;
    let detail = f.child("detail").and_then(|d| d.children.first()).cloned();
    let kind = detail
        .as_ref()
        .and_then(|d| {
            d.xsi_type()
                .map(str::to_owned)
                .or_else(|| d.name.strip_suffix("Fault").map(str::to_owned))
        })
        .unwrap_or_else(|| "Fault".into());
    let message = f.text_of("faultstring").unwrap_or_default().to_owned();
    Some(Fault {
        kind,
        message,
        detail,
    })
}

/// A message a person can read. vcsim (and some real faults) leave `faultstring` empty or set
/// it to a Go type name, so fall back to what the fault type says.
pub fn fault_message(kind: &str, message: &str, detail: Option<&Node>) -> String {
    let m = message.trim();
    if !m.is_empty() && !m.starts_with("*types.") {
        return m.to_owned();
    }
    match kind {
        "InvalidPowerState" => match detail.and_then(|d| d.text_of("existingState")) {
            Some(s) => format!("the VM is {}", power_word(s)),
            None => "the VM is not in the right power state".into(),
        },
        "ToolsUnavailable" => "VMware Tools isn't running in the guest".into(),
        "TaskInProgress" => "another task is running on this object".into(),
        "RestrictedVersion" => "the host's license doesn't allow changes through the API".into(),
        "NoPermission" => match detail.and_then(|d| d.text_of("privilegeId")) {
            Some(p) => format!("missing privilege {p}"),
            None => "permission denied".into(),
        },
        _ => kind.to_owned(),
    }
}

fn power_word(s: &str) -> &str {
    match s {
        "poweredOn" => "powered on",
        "poweredOff" => "powered off",
        "suspended" => "suspended",
        other => other,
    }
}

pub fn map_fault(f: &Fault, ctx: ErrorCtx) -> Error {
    let detail = f.detail.as_ref();
    let message = fault_message(&f.kind, &f.message, detail);
    match f.kind.as_str() {
        "InvalidLogin" => AuthError::InvalidCredentials.into(),
        "NotAuthenticated" => AuthError::SessionExpired.into(),
        "NoPermission" => Error::Forbidden {
            detail: Some(
                detail
                    .and_then(|d| d.text_of("privilegeId"))
                    .map_or(message, str::to_owned),
            ),
            ctx,
        },
        "ManagedObjectNotFound" => Error::NotFound { ctx },
        "InvalidPowerState" | "InvalidState" | "TaskInProgress" | "ToolsUnavailable"
        | "InvalidHostState" | "VmConfigFault" | "FileLocked" | "SnapshotFault"
        | "NotEnoughLicenses" => Error::InvalidState { message, ctx },
        "MethodNotFound" | "NotSupported" | "NotImplemented" => Error::Unsupported {
            what: ctx.operation,
        },
        // Free ESXi: the API is read-only.
        "RestrictedVersion" => Error::Unsupported {
            what: ctx.operation,
        },
        "InvalidArgument" | "InvalidRequest" | "InvalidType" | "InvalidProperty"
        | "InvalidName" => Error::Invalid { message, ctx },
        "RequestCanceled" => Error::Cancelled,
        _ => Error::Server {
            status: 500,
            code: Some(f.kind.clone()),
            message,
            ctx,
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Property collector results

/// One object from `RetrievePropertiesEx` or an update: its MoRef and `(path, value)` pairs.
/// A `None` value means the property was unset or removed.
pub struct Props<'a> {
    pub obj: MoRef,
    pub props: Vec<(&'a str, Option<&'a Node>)>,
}

/// `RetrievePropertiesEx`/`ContinueRetrievePropertiesEx` response → objects and the paging
/// token. An empty result has no `returnval` at all.
pub fn retrieve_result(resp: &Node) -> (Vec<Props<'_>>, Option<String>) {
    let Some(rv) = resp.child("returnval") else {
        return (Vec::new(), None);
    };
    let objects = rv
        .children("objects")
        .filter_map(|o| {
            let obj = moref(o.child("obj")?)?;
            let props = o
                .children("propSet")
                .filter_map(|p| Some((p.text_of("name")?, p.child("val"))))
                .collect();
            Some(Props { obj, props })
        })
        .collect();
    (objects, rv.text_of("token").map(str::to_owned))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateKind {
    Enter,
    Modify,
    Leave,
}

pub struct ObjectUpdate<'a> {
    pub kind: UpdateKind,
    pub props: Props<'a>,
}

/// `WaitForUpdatesEx` response → the new version, whether more of it follows (`truncated`), and
/// object updates. `None` when the wait timed out with nothing new (the response is empty).
pub fn update_set(resp: &Node) -> Option<(String, bool, Vec<ObjectUpdate<'_>>)> {
    let rv = resp.child("returnval")?;
    let version = rv.text_of("version").unwrap_or_default().to_owned();
    let truncated = rv.bool_of("truncated") == Some(true);
    let mut out = Vec::new();
    for fs in rv.children("filterSet") {
        for os in fs.children("objectSet") {
            let Some(obj) = os.child("obj").and_then(moref) else {
                continue;
            };
            let kind = match os.text_of("kind") {
                Some("enter") => UpdateKind::Enter,
                Some("leave") => UpdateKind::Leave,
                _ => UpdateKind::Modify,
            };
            let props = os
                .children("changeSet")
                .filter_map(|c| {
                    let name = c.text_of("name")?;
                    let val = match c.text_of("op") {
                        Some("remove" | "indirectRemove") => None,
                        _ => c.child("val"),
                    };
                    Some((name, val))
                })
                .collect();
            out.push(ObjectUpdate {
                kind,
                props: Props { obj, props },
            });
        }
    }
    Some((version, truncated, out))
}

// ---------------------------------------------------------------------------------------------
// VMs

/// What the list reads for each VM. Kept small: `config.*` beyond these is large.
pub const LIST_PROPS: &[&str] = &[
    "name",
    "runtime.powerState",
    "runtime.connectionState",
    "runtime.host",
    "config.template",
    "config.guestFullName",
    "summary.config.numCpu",
    "summary.config.memorySizeMB",
    "summary.storage.committed",
    "summary.storage.uncommitted",
    "guest.net",
    "guest.ipAddress",
    "guest.toolsRunningStatus",
    "guest.toolsVersionStatus2",
    "parentVApp",
];

/// The list plus what the detail view and the permission check need.
pub const DETAIL_PROPS: &[&str] = &[
    "name",
    "runtime.powerState",
    "runtime.connectionState",
    "runtime.host",
    "config.template",
    "config.guestFullName",
    "summary.config.numCpu",
    "summary.config.memorySizeMB",
    "summary.storage.committed",
    "summary.storage.uncommitted",
    "guest.net",
    "guest.ipAddress",
    "guest.toolsRunningStatus",
    "guest.toolsVersionStatus2",
    "parent",
    "parentVApp",
    "config.annotation",
    "config.createDate",
    "config.version",
    "config.instanceUuid",
    "disabledMethod",
    "rootSnapshot",
];

/// The properties of one VM we've seen, built from a retrieve or a stream of updates.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VmRecord {
    pub id: String,
    pub name: Option<String>,
    pub power: Option<String>,
    pub connection: Option<String>,
    pub host: Option<String>,
    pub template: Option<bool>,
    pub guest_os: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub committed: Option<u64>,
    pub uncommitted: Option<u64>,
    pub nic_ips: Vec<IpAddr>,
    pub primary_ip: Option<IpAddr>,
    pub tools_running: Option<String>,
    pub tools_version: Option<String>,
    /// The VM's folder; unset for a VM in a vApp.
    pub parent: Option<String>,
    pub parent_vapp: Option<String>,
    pub annotation: Option<String>,
    pub created: Option<SystemTime>,
    pub hw_version: Option<String>,
    pub instance_uuid: Option<String>,
    /// `None` until `disabledMethod` was read.
    pub disabled: Option<Vec<String>>,
    pub has_snapshots: Option<bool>,
}

fn text(v: Option<&Node>) -> Option<String> {
    v.map(|n| n.text.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

fn num<T: std::str::FromStr>(v: Option<&Node>) -> Option<T> {
    v?.text.trim().parse().ok()
}

/// Addresses from `guest.net[].ipAddress`, minus IPv6 link-local ones nobody can use.
fn nic_ips(v: Option<&Node>) -> Vec<IpAddr> {
    let Some(v) = v else { return Vec::new() };
    let mut out = Vec::new();
    for nic in v.children("GuestNicInfo") {
        for a in nic.children("ipAddress") {
            if let Ok(ip) = a.text.trim().parse::<IpAddr>()
                && !is_link_local_v6(&ip)
                && !out.contains(&ip)
            {
                out.push(ip);
            }
        }
    }
    out
}

fn is_link_local_v6(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80)
}

impl VmRecord {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            ..Default::default()
        }
    }

    pub fn from_props(p: &Props<'_>) -> Self {
        let mut r = Self::new(&p.obj.value);
        r.apply(&p.props);
        r
    }

    pub fn apply(&mut self, props: &[(&str, Option<&Node>)]) {
        for (path, val) in props {
            self.set(path, *val);
        }
    }

    pub fn set(&mut self, path: &str, v: Option<&Node>) {
        match path {
            "name" => self.name = text(v).map(|n| entity_name(&n)),
            "runtime.powerState" => self.power = text(v),
            "runtime.connectionState" => self.connection = text(v),
            "runtime.host" => self.host = text(v),
            "config.template" => self.template = v.and_then(|n| crate::xml::parse_bool(&n.text)),
            "config.guestFullName" => self.guest_os = text(v),
            "summary.config.numCpu" => self.cpus = num(v),
            "summary.config.memorySizeMB" => self.memory_mib = num(v),
            "summary.storage.committed" => self.committed = num(v),
            "summary.storage.uncommitted" => self.uncommitted = num(v),
            "guest.net" => self.nic_ips = nic_ips(v),
            "guest.ipAddress" => self.primary_ip = num(v),
            "guest.toolsRunningStatus" => self.tools_running = text(v),
            "guest.toolsVersionStatus2" => self.tools_version = text(v),
            "parent" => self.parent = text(v),
            "parentVApp" => self.parent_vapp = text(v),
            // As written: notes round-trip, so no trimming.
            "config.annotation" => {
                self.annotation = v.map(|n| n.text.clone()).filter(|t| !t.trim().is_empty())
            }
            "config.createDate" => self.created = text(v).as_deref().and_then(parse_rfc3339),
            "config.version" => self.hw_version = text(v),
            "config.instanceUuid" => self.instance_uuid = text(v),
            "disabledMethod" => {
                self.disabled = Some(
                    v.map(|n| n.children.iter().map(|c| c.text.clone()).collect())
                        .unwrap_or_default(),
                );
            }
            "rootSnapshot" => self.has_snapshots = Some(v.is_some_and(|n| !n.children.is_empty())),
            _ => {}
        }
    }

    pub fn is_template(&self) -> bool {
        self.template == Some(true)
    }

    /// What holds the VM in the inventory: its folder, or its vApp.
    pub fn parent_entity(&self) -> Option<MoRef> {
        match (&self.parent, &self.parent_vapp) {
            (Some(f), _) => Some(MoRef::new("Folder", f)),
            (None, Some(v)) => Some(MoRef::new("VirtualApp", v)),
            (None, None) => None,
        }
    }

    pub fn power_state(&self) -> PowerState {
        if self.connection.as_deref().is_some_and(|c| c != "connected") {
            return PowerState::Unknown;
        }
        match self.power.as_deref() {
            Some("poweredOn") => PowerState::On,
            Some("poweredOff") => PowerState::Off,
            Some("suspended") => PowerState::Suspended,
            _ => PowerState::Unknown,
        }
    }

    pub fn agent(&self) -> GuestAgentState {
        if self.tools_version.as_deref() == Some("guestToolsNotInstalled") {
            return GuestAgentState::NotInstalled;
        }
        match self.tools_running.as_deref() {
            Some("guestToolsRunning" | "guestToolsExecutingScripts") => GuestAgentState::Running,
            Some("guestToolsNotRunning") => GuestAgentState::NotRunning,
            _ => GuestAgentState::Unknown,
        }
    }

    pub fn ips(&self) -> Vec<IpAddr> {
        let mut ips = self.nic_ips.clone();
        if let Some(ip) = self.primary_ip
            && !ips.contains(&ip)
        {
            ips.insert(0, ip);
        }
        ips
    }
}

pub fn summary(
    r: &VmRecord,
    conn: ConnectionId,
    location: Vec<String>,
    now: SystemTime,
) -> VmSummary {
    let storage = match (r.committed, r.uncommitted) {
        (None, None) => None,
        (c, u) => Some(c.unwrap_or(0) + u.unwrap_or(0)),
    };
    VmSummary {
        r#ref: ObjectRef::new(conn, ObjectKind::Vm, r.id.as_str()),
        name: r.name.clone().unwrap_or_else(|| r.id.clone()),
        power: r.power_state(),
        is_template: r.is_template(),
        guest_os: r.guest_os.clone(),
        cpus: r.cpus,
        memory_mib: r.memory_mib,
        storage_bytes: storage,
        ips: r.ips(),
        agent: r.agent(),
        location,
        // The VM's properties name only the vApp's MoRef, which stands in for its name.
        group: r.parent_vapp.as_deref().map(|v| VmGroup {
            r#ref: ObjectRef::new(conn, ObjectKind::VmGroup, v),
            name: v.to_owned(),
        }),
        owner: None,
        owned_by_me: None,
        expiry: None,
        fetched_at: now,
    }
}

/// Host and cluster names → a breadcrumb per host MoRef: `[cluster, host]` or `[host]`.
pub fn host_locations(objects: &[Props<'_>]) -> HashMap<String, Vec<String>> {
    let name_of = |p: &Props<'_>| {
        p.props
            .iter()
            .find(|(k, _)| *k == "name")
            .and_then(|(_, v)| text(*v).map(|n| entity_name(&n)))
    };
    let clusters: HashMap<&str, String> = objects
        .iter()
        .filter(|p| p.obj.kind == "ClusterComputeResource")
        .filter_map(|p| Some((p.obj.value.as_str(), name_of(p)?)))
        .collect();
    objects
        .iter()
        .filter(|p| p.obj.kind == "HostSystem")
        .filter_map(|p| {
            let host = name_of(p)?;
            let parent = p
                .props
                .iter()
                .find(|(k, _)| *k == "parent")
                .and_then(|(_, v)| v.and_then(moref));
            let cluster = parent
                .filter(|m| m.kind == "ClusterComputeResource")
                .and_then(|m| clusters.get(m.value.as_str()));
            let crumb = match cluster {
                Some(c) => vec![c.clone(), host],
                None => vec![host],
            };
            Some((p.obj.value.clone(), crumb))
        })
        .collect()
}

pub fn facts(r: &VmRecord, about: &About) -> Vec<(String, String)> {
    let mut f = Vec::new();
    if let Some(v) = &r.hw_version {
        f.push(("Hardware version".into(), v.clone()));
    }
    let tools = match r.agent() {
        GuestAgentState::Running => Some("Running"),
        GuestAgentState::NotRunning => Some("Not running"),
        GuestAgentState::NotInstalled => Some("Not installed"),
        GuestAgentState::Unknown => None,
    };
    if let Some(t) = tools {
        f.push(("VMware Tools".into(), t.into()));
    }
    if let Some(u) = &r.instance_uuid {
        f.push(("Instance UUID".into(), u.clone()));
    }
    f.push(("Managed object".into(), r.id.clone()));
    f.push((
        "Server".into(),
        if about.is_vcenter() {
            "vCenter".into()
        } else {
            "ESXi (standalone)".into()
        },
    ));
    f
}

// ---------------------------------------------------------------------------------------------
// Licensing, snapshots, console

/// The free ESXi license ("vSphere Hypervisor", edition `esxBasic`) makes the API read-only:
/// every write fails with `RestrictedVersion`. Returns the reason to show when every license
/// on the host is a free one. Evaluation mode is writable.
pub fn read_only_license(licenses: Option<&Node>) -> Option<String> {
    let infos: Vec<&Node> = licenses?.children("LicenseManagerLicenseInfo").collect();
    let free = |i: &&Node| {
        let edition = i.text_of("editionKey").unwrap_or_default();
        let name = i.text_of("name").unwrap_or_default();
        edition.starts_with("esxBasic") || (name.contains("Hypervisor") && edition != "eval")
    };
    if infos.is_empty() || !infos.iter().all(free) {
        return None;
    }
    let name = infos[0].text_of("name").unwrap_or("free ESXi");
    Some(format!(
        "this host's license ({name}) makes the API read-only"
    ))
}

/// `VirtualMachineSnapshotInfo` → a flat list with parents, in tree order.
pub fn snapshots(info: Option<&Node>, conn: ConnectionId) -> Vec<Snapshot> {
    let Some(info) = info else { return Vec::new() };
    let current = info
        .child("currentSnapshot")
        .and_then(moref)
        .map(|m| m.value);
    let mut out = Vec::new();
    fn walk(
        tree: &Node,
        parent: Option<&ObjectRef>,
        current: Option<&str>,
        conn: ConnectionId,
        out: &mut Vec<Snapshot>,
    ) {
        let Some(id) = tree.child("snapshot").and_then(moref) else {
            return;
        };
        let me = ObjectRef::new(conn, ObjectKind::Snapshot, id.value.as_str());
        out.push(Snapshot {
            r#ref: me.clone(),
            name: tree.text_of("name").unwrap_or_default().to_owned(),
            description: tree.text_of("description").map(str::to_owned),
            parent: parent.cloned(),
            created_at: tree.text_of("createTime").and_then(parse_rfc3339),
            // A snapshot of a running VM without memory is recorded as powered off.
            includes_memory: tree.text_of("state").map(|s| s == "poweredOn"),
            is_current: current == Some(id.value.as_str()),
            size_bytes: None,
        });
        for child in tree.children("childSnapshotList") {
            walk(child, Some(&me), current, conn, out);
        }
    }
    for root in info.children("rootSnapshotList") {
        walk(root, None, current.as_deref(), conn, &mut out);
    }
    out
}

/// The parts of a `VirtualMachineTicket` a WebMKS viewer needs.
#[derive(Clone, Debug)]
pub struct MksTicket {
    pub ticket: SecretString,
    pub host: Option<String>,
    pub port: Option<u16>,
    /// Newer servers send the full `wss://` URL.
    pub url: Option<SecretString>,
    /// `(hash algorithm, thumbprint)` pairs, e.g. `("sha256", "AA:…")`.
    pub cert_thumbprints: Vec<(String, String)>,
    /// The console host's SHA-1 thumbprint, all vCenter 9.1 sends.
    pub ssl_thumbprint: Option<String>,
}

pub fn mks_ticket(resp: &Node) -> Option<MksTicket> {
    let rv = resp.child("returnval")?;
    Some(MksTicket {
        ticket: rv.text_of("ticket")?.into(),
        host: rv.text_of("host").map(str::to_owned),
        port: rv.parse_of("port").filter(|p| *p != 0),
        url: rv.text_of("url").map(SecretString::from),
        cert_thumbprints: rv
            .children("certThumbprintList")
            .filter_map(|c| {
                Some((
                    c.text_of("hashAlgorithm")?.to_owned(),
                    c.text_of("thumbprint")?.to_owned(),
                ))
            })
            .collect(),
        ssl_thumbprint: rv.text_of("sslThumbprint").map(str::to_owned),
    })
}

/// Builds `wss://{host}:{port}/ticket/{ticket}`.
/// Behind vCenter, prefers the ticket's `host` because `url` often contains an unresolvable
/// hostname (e.g. `localhost.localdomain` on vCenter 9.1 when added by IP). On standalone ESXi,
/// always uses the connected `endpoint` host and preserves tunnel ports when the ticket reports 443.
pub fn webmks_url(t: &MksTicket, endpoint: &url::Url, vcenter: bool) -> Option<String> {
    let has_host = t.host.as_deref().is_some_and(|h| !h.is_empty());
    if let Some(u) = &t.url
        && vcenter
        && !has_host
        && u.expose_secret().starts_with("wss://")
    {
        return Some(u.expose_secret().to_owned());
    }
    let (host, port) = match t.host.as_deref().filter(|h| vcenter && !h.is_empty()) {
        Some(h) if h.contains(':') && !h.starts_with('[') => (format!("[{h}]"), t.port),
        Some(h) => (h.to_owned(), t.port),
        None => {
            let port = match (endpoint.port(), t.port) {
                (Some(p), None | Some(443)) => Some(p),
                (_, p) => p,
            };
            // `host_str` already brackets an IPv6 address.
            (endpoint.host_str()?.to_owned(), port)
        }
    };
    let port = port.unwrap_or(443);
    let mut url = url::Url::parse(&format!("wss://{host}:{port}/")).ok()?;
    url.path_segments_mut()
        .ok()?
        .clear()
        .push("ticket")
        .push(t.ticket.expose_secret());
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use baud_core::{Action, DenyReason, PowerOp, Verdict};

    use super::actions::PRIV_TOOLS_INSTALL;
    use super::tasks::operation_label;
    use super::*;
    use crate::xml::{parse, response};

    fn conn() -> ConnectionId {
        ConnectionId(Default::default())
    }

    fn on_vm() -> VmRecord {
        VmRecord {
            id: "vm-1".into(),
            power: Some("poweredOn".into()),
            connection: Some("connected".into()),
            template: Some(false),
            tools_running: Some("guestToolsRunning".into()),
            disabled: Some(Vec::new()),
            has_snapshots: Some(false),
            ..Default::default()
        }
    }

    #[test]
    fn privileges_and_state_decide_actions() {
        let p = privileges(&response(include_str!("../fixtures/vc_has_privs.xml")));
        assert_eq!(p.get("VirtualMachine.Interact.PowerOn"), Some(&true));
        let vc = Platform {
            vcenter: true,
            read_only: None,
        };

        let mut privs: HashMap<String, bool> = CHECKED_PRIVILEGES
            .iter()
            .map(|p| (p.to_string(), true))
            .collect();
        privs.insert("VirtualMachine.Interact.Reset".into(), false);
        let set = actions(&on_vm(), Some(&privs), &vc);
        assert_eq!(set.verdict(Action::Power(PowerOp::Off)), Verdict::Allowed);
        assert_eq!(
            set.verdict(Action::Power(PowerOp::Shutdown)),
            Verdict::Allowed
        );
        assert!(matches!(
            set.verdict(Action::Power(PowerOp::On)),
            Verdict::Denied(DenyReason::WrongState { .. })
        ));
        assert!(matches!(
            set.verdict(Action::Power(PowerOp::Reboot)),
            Verdict::Denied(DenyReason::NoPermission { detail: Some(d) }) if d == "VirtualMachine.Interact.Reset"
        ));
        assert_eq!(set.verdict(Action::OpenConsole), Verdict::Allowed);
        assert_eq!(set.verdict(Action::SnapshotCreate), Verdict::Allowed);
        assert!(matches!(
            set.verdict(Action::SnapshotRevert),
            Verdict::Denied(DenyReason::WrongState { .. })
        ));
        assert_eq!(set.verdict(Action::Clone), Verdict::Allowed);

        // No privilege answer: state still decides, permission is unknown.
        let set = actions(&on_vm(), None, &vc);
        assert_eq!(set.verdict(Action::Power(PowerOp::Off)), Verdict::Unknown);
        assert!(!set.allows(Action::Power(PowerOp::On)));
    }

    #[test]
    fn tools_install_needs_a_running_vm_and_the_privilege() {
        let vc = Platform {
            vcenter: true,
            read_only: None,
        };
        let all: HashMap<String, bool> = CHECKED_PRIVILEGES
            .iter()
            .map(|p| (p.to_string(), true))
            .collect();
        assert_eq!(
            actions(&on_vm(), Some(&all), &vc).verdict(Action::InstallGuestTools),
            Verdict::Allowed
        );
        assert_eq!(
            actions(&on_vm(), None, &vc).verdict(Action::InstallGuestTools),
            Verdict::Unknown
        );
        let mut without = all.clone();
        without.insert(PRIV_TOOLS_INSTALL.into(), false);
        assert_eq!(
            actions(&on_vm(), Some(&without), &vc).verdict(Action::InstallGuestTools),
            Verdict::Denied(DenyReason::NoPermission {
                detail: Some(PRIV_TOOLS_INSTALL.into())
            })
        );
        let off = VmRecord {
            power: Some("poweredOff".into()),
            ..on_vm()
        };
        assert_eq!(
            actions(&off, Some(&all), &vc).verdict(Action::InstallGuestTools),
            Verdict::Denied(DenyReason::WrongState {
                hint: "The VM must be powered on"
            })
        );
        let busy = VmRecord {
            disabled: Some(vec!["MountToolsInstaller".into()]),
            ..on_vm()
        };
        assert!(!actions(&busy, Some(&all), &vc).allows(Action::InstallGuestTools));
        let read_only = Platform {
            vcenter: false,
            read_only: Some("free ESXi".into()),
        };
        assert!(!actions(&on_vm(), Some(&all), &read_only).allows(Action::InstallGuestTools));
    }

    #[test]
    fn delete_checks_the_folder_or_vapp() {
        let folder = VmRecord {
            parent: Some("group-v4".into()),
            ..on_vm()
        };
        assert_eq!(
            folder.parent_entity(),
            Some(MoRef::new("Folder", "group-v4"))
        );
        let vapp = VmRecord {
            parent_vapp: Some("resgroup-v9".into()),
            ..on_vm()
        };
        assert_eq!(
            vapp.parent_entity(),
            Some(MoRef::new("VirtualApp", "resgroup-v9"))
        );
        assert_eq!(on_vm().parent_entity(), None);
        assert!(matches!(
            parent_denies_delete(&MoRef::new("VirtualApp", "resgroup-v9")),
            Verdict::Denied(DenyReason::NoPermission { detail: Some(d) }) if d.ends_with("on the VM's vApp")
        ));

        let mut rec = VmRecord::new("vm-1");
        let doc = parse(r#"<val type="Folder">group-v4</val>"#).unwrap();
        rec.set("parent", doc.child("val"));
        assert_eq!(rec.parent.as_deref(), Some("group-v4"));
        assert!(DETAIL_PROPS.contains(&"parent"));
        assert_eq!(
            operation_label(Some("VirtualMachine.destroy"), Some("Destroy_Task")),
            "Delete"
        );
        // An unlisted operation reads as words, never the method's name.
        assert_eq!(
            operation_label(Some("VirtualMachine.unregister"), Some("UnregisterVM")),
            "Unregister VM"
        );
    }

    #[test]
    fn esxi_has_no_clone_and_free_esxi_is_read_only() {
        let esx = Platform {
            vcenter: false,
            read_only: None,
        };
        assert_eq!(
            actions(&on_vm(), None, &esx).verdict(Action::Clone),
            Verdict::Denied(DenyReason::NotSupported)
        );

        let free = Platform {
            vcenter: false,
            read_only: Some("this host's license (…) makes the API read-only".into()),
        };
        let set = actions(&on_vm(), None, &free);
        assert!(
            matches!(set.verdict(Action::Power(PowerOp::Off)), Verdict::Denied(DenyReason::NoPermission { detail: Some(d) }) if d.contains("read-only"))
        );
        assert!(!set.allows(Action::SnapshotCreate));
        // Looking is still fine.
        assert_eq!(set.verdict(Action::OpenConsole), Verdict::Unknown);
    }

    #[test]
    fn snapshot_tree_flattens_with_parents() {
        let doc = response(include_str!("../fixtures/vc_snapshots.xml"));
        let (objs, _) = retrieve_result(&doc);
        let info = objs[0]
            .props
            .iter()
            .find(|(k, _)| *k == "snapshot")
            .unwrap()
            .1;
        let snaps = snapshots(info, conn());
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].name, "snap1");
        assert_eq!(snaps[0].description.as_deref(), Some("first"));
        assert_eq!(snaps[0].parent, None);
        assert_eq!(snaps[0].includes_memory, Some(false));
        assert!(!snaps[0].is_current);
        assert_eq!(snaps[1].name, "snap2");
        assert_eq!(snaps[1].parent.as_ref().unwrap().id.as_str(), "snapshot-77");
        assert_eq!(snaps[1].includes_memory, Some(true));
        assert!(snaps[1].is_current);
        assert_eq!(snaps[1].description, None);
    }
}
