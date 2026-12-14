//! VIM request bodies. Each function returns the method element that goes inside
//! `<soapenv:Body>`; the client wraps it. Pure, so the shapes are unit-tested.

use std::fmt::Write as _;

use baud_core::tuning::VSPHERE_FEED_BATCH;

use crate::xml::esc;

/// A managed object reference: `VirtualMachine:vm-42`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MoRef {
    pub kind: String,
    pub value: String,
}

impl MoRef {
    pub fn new(kind: &str, value: &str) -> Self {
        Self {
            kind: kind.into(),
            value: value.into(),
        }
    }

    /// `<tag type="Kind">value</tag>`.
    pub fn xml(&self, tag: &str) -> String {
        format!(
            "<{tag} type=\"{}\">{}</{tag}>",
            esc(&self.kind),
            esc(&self.value)
        )
    }
}

/// `<Method xmlns="urn:vim25"><_this …/>{rest}</Method>`.
fn call(method: &str, this: &MoRef, rest: &str) -> String {
    format!(
        "<{method} xmlns=\"urn:vim25\">{}{rest}</{method}>",
        this.xml("_this")
    )
}

fn el(tag: &str, text: &str) -> String {
    format!("<{tag}>{}</{tag}>", esc(text))
}

pub fn envelope(body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\
         <soapenv:Body>{body}</soapenv:Body></soapenv:Envelope>"
    )
}

pub fn retrieve_service_content() -> String {
    call(
        "RetrieveServiceContent",
        &MoRef::new("ServiceInstance", "ServiceInstance"),
        "",
    )
}

/// Holds the password; never log or put it in an error.
pub fn login(session_manager: &MoRef, user: &str, password: &str) -> String {
    call(
        "Login",
        session_manager,
        &format!("{}{}", el("userName", user), el("password", password)),
    )
}

/// Holds a one-time ticket, as good as a password while it lasts; never log it.
pub fn clone_session(session_manager: &MoRef, ticket: &str) -> String {
    call("CloneSession", session_manager, &el("cloneTicket", ticket))
}

pub fn logout(session_manager: &MoRef) -> String {
    call("Logout", session_manager, "")
}

/// A recursive view of every object of `types` under `root`, for bulk reads.
pub fn create_container_view(view_manager: &MoRef, root: &MoRef, types: &[&str]) -> String {
    let mut rest = root.xml("container");
    for t in types {
        rest.push_str(&el("type", t));
    }
    rest.push_str("<recursive>true</recursive>");
    call("CreateContainerView", view_manager, &rest)
}

pub fn destroy_view(view: &MoRef) -> String {
    call("DestroyView", view, "")
}

/// Which properties to read from objects of one type.
pub struct PropSpec<'a> {
    pub kind: &'a str,
    pub paths: &'a [&'a str],
}

/// Where to start: one object, or the objects a view or a manager property points at.
pub enum ObjSpec<'a> {
    One(&'a MoRef),
    /// Every object in a `ContainerView`.
    View(&'a MoRef),
    /// The objects in `TaskManager.recentTask`.
    RecentTasks(&'a MoRef),
    /// The networks a VM's adapters use (`VirtualMachine.network`), port groups included.
    Networks(&'a MoRef),
}

pub fn filter_spec(props: &[PropSpec<'_>], objs: &[ObjSpec<'_>]) -> String {
    let mut s = String::new();
    for p in props {
        let _ = write!(s, "<propSet>{}", el("type", p.kind));
        for path in p.paths {
            s.push_str(&el("pathSet", path));
        }
        s.push_str("</propSet>");
    }
    for o in objs {
        let (obj, traverse) = match o {
            ObjSpec::One(m) => (*m, None),
            ObjSpec::View(v) => (*v, Some(("ContainerView", "view"))),
            ObjSpec::RecentTasks(tm) => (*tm, Some(("TaskManager", "recentTask"))),
            ObjSpec::Networks(vm) => (*vm, Some(("VirtualMachine", "network"))),
        };
        s.push_str("<objectSet>");
        s.push_str(&obj.xml("obj"));
        if let Some((kind, path)) = traverse {
            let _ = write!(
                s,
                "<skip>true</skip><selectSet xsi:type=\"TraversalSpec\"><name>{path}</name><type>{kind}</type>\
                 <path>{path}</path><skip>false</skip></selectSet>"
            );
        }
        s.push_str("</objectSet>");
    }
    s
}

pub fn retrieve_properties(pc: &MoRef, spec: &str, max_objects: Option<u32>) -> String {
    let options = match max_objects {
        Some(n) => format!("<options><maxObjects>{n}</maxObjects></options>"),
        None => "<options/>".into(),
    };
    call(
        "RetrievePropertiesEx",
        pc,
        &format!("<specSet>{spec}</specSet>{options}"),
    )
}

pub fn continue_retrieve(pc: &MoRef, token: &str) -> String {
    call("ContinueRetrievePropertiesEx", pc, &el("token", token))
}

pub fn create_property_collector(pc: &MoRef) -> String {
    call("CreatePropertyCollector", pc, "")
}

pub fn destroy_property_collector(pc: &MoRef) -> String {
    call("DestroyPropertyCollector", pc, "")
}

pub fn create_filter(pc: &MoRef, spec: &str) -> String {
    call(
        "CreateFilter",
        pc,
        &format!("<spec>{spec}</spec><partialUpdates>false</partialUpdates>"),
    )
}

pub fn wait_for_updates(pc: &MoRef, version: &str, max_wait_secs: u32) -> String {
    call(
        "WaitForUpdatesEx",
        pc,
        &format!(
            "{}<options><maxWaitSeconds>{max_wait_secs}</maxWaitSeconds><maxObjectUpdates>{VSPHERE_FEED_BATCH}</maxObjectUpdates></options>",
            el("version", version)
        ),
    )
}

/// `sessionId` is the `UserSession.key` from login. Works for SSO users without knowing how
/// the server spells their principal.
pub fn has_privilege_on_entities(
    am: &MoRef,
    entities: &[&MoRef],
    session_key: &str,
    privs: &[&str],
) -> String {
    let mut rest: String = entities.iter().map(|e| e.xml("entity")).collect();
    rest.push_str(&el("sessionId", session_key));
    for p in privs {
        rest.push_str(&el("privId", p));
    }
    call("HasPrivilegeOnEntities", am, &rest)
}

/// A method that takes only `_this` (`PowerOnVM_Task`, `ShutdownGuest`, `CancelTask`, …).
pub fn simple(method: &str, this: &MoRef) -> String {
    call(method, this, "")
}

pub fn create_snapshot(
    vm: &MoRef,
    name: &str,
    description: Option<&str>,
    memory: bool,
    quiesce: bool,
) -> String {
    let mut rest = el("name", name);
    if let Some(d) = description {
        rest.push_str(&el("description", d));
    }
    let _ = write!(
        rest,
        "<memory>{memory}</memory><quiesce>{quiesce}</quiesce>"
    );
    call("CreateSnapshot_Task", vm, &rest)
}

pub fn remove_snapshot(snapshot: &MoRef, children: bool) -> String {
    call(
        "RemoveSnapshot_Task",
        snapshot,
        &format!("<removeChildren>{children}</removeChildren>"),
    )
}

/// A task history collector over the tasks run on `entity` itself.
pub fn create_collector_for_tasks(task_manager: &MoRef, entity: &MoRef) -> String {
    let filter = format!(
        "<filter><entity>{}<recursion>self</recursion></entity></filter>",
        entity.xml("entity")
    );
    call("CreateCollectorForTasks", task_manager, &filter)
}

/// `CreateCollectorForTasks` over the tasks `user` started at or after `since` (an
/// `xsd:dateTime`), on any entity.
pub fn create_collector_for_user_tasks(task_manager: &MoRef, user: &str, since: &str) -> String {
    let filter = format!(
        "<filter><time><timeType>startedTime</timeType>{}</time>\
         <userName><systemUser>false</systemUser>{}</userName></filter>",
        el("beginTime", since),
        el("userList", user)
    );
    call("CreateCollectorForTasks", task_manager, &filter)
}

/// How many tasks the collector's `latestPage` holds.
pub fn set_collector_page_size(collector: &MoRef, max: u32) -> String {
    call(
        "SetCollectorPageSize",
        collector,
        &format!("<maxCount>{max}</maxCount>"),
    )
}

pub fn acquire_ticket(vm: &MoRef, kind: &str) -> String {
    call("AcquireTicket", vm, &el("ticketType", kind))
}

/// `Folder.CreateVM_Task`; `config` is the inside of a `VirtualMachineConfigSpec`. `host` is
/// needed in a cluster without DRS.
pub fn create_vm(folder: &MoRef, config: &str, pool: &MoRef, host: Option<&MoRef>) -> String {
    let host = host.map(|h| h.xml("host")).unwrap_or_default();
    call(
        "CreateVM_Task",
        folder,
        &format!("<config>{config}</config>{}{host}", pool.xml("pool")),
    )
}

/// `VirtualMachine.ReconfigVM_Task`; `spec` is the inside of a `VirtualMachineConfigSpec`.
pub fn reconfig_vm(vm: &MoRef, spec: &str) -> String {
    call("ReconfigVM_Task", vm, &format!("<spec>{spec}</spec>"))
}

/// `FileManager.MakeDirectory` for `[ds] dir`.
pub fn make_directory(file_manager: &MoRef, name: &str, datacenter: &MoRef) -> String {
    let rest = format!(
        "{}{}<createParentDirectories>true</createParentDirectories>",
        el("name", name),
        datacenter.xml("datacenter")
    );
    call("MakeDirectory", file_manager, &rest)
}

/// `FileManager.DeleteDatastoreFile_Task` for `[ds] path`.
pub fn delete_datastore_file(file_manager: &MoRef, name: &str, datacenter: &MoRef) -> String {
    call(
        "DeleteDatastoreFile_Task",
        file_manager,
        &format!("{}{}", el("name", name), datacenter.xml("datacenter")),
    )
}

/// `FileManager.MoveDatastoreFile_Task` within one datacenter, failing with
/// `FileAlreadyExists` rather than replacing `to`.
pub fn move_datastore_file(
    file_manager: &MoRef,
    from: &str,
    to: &str,
    datacenter: &MoRef,
) -> String {
    let rest = format!(
        "{}{}{}{}<force>false</force>",
        el("sourceName", from),
        datacenter.xml("sourceDatacenter"),
        el("destinationName", to),
        datacenter.xml("destinationDatacenter"),
    );
    call("MoveDatastoreFile_Task", file_manager, &rest)
}

/// `HostDatastoreBrowser.SearchDatastoreSubFolders_Task` from the root of datastore `ds`:
/// files matching any of `patterns` in every folder, with their type and size.
pub fn search_datastore(browser: &MoRef, ds: &str, patterns: &[&str]) -> String {
    let mut rest = el("datastorePath", &format!("[{ds}]"));
    rest.push_str(
        "<searchSpec><details><fileType>true</fileType><fileSize>true</fileSize>\
         <modification>false</modification><fileOwner>false</fileOwner></details>\
         <searchCaseInsensitive>true</searchCaseInsensitive>",
    );
    for p in patterns {
        rest.push_str(&el("matchPattern", p));
    }
    rest.push_str("</searchSpec>");
    call("SearchDatastoreSubFolders_Task", browser, &rest)
}

/// `EnvironmentBrowser.QueryConfigOption` for the default hardware version: guest OS
/// descriptors, hardware limits and the devices every new VM gets.
pub fn query_config_option(environment_browser: &MoRef) -> String {
    call("QueryConfigOption", environment_browser, "")
}

/// What `OvfManager.CreateImportSpec` is asked for, besides the descriptor.
pub struct ImportParams<'a> {
    pub entity_name: &'a str,
    pub host: Option<&'a MoRef>,
    /// OVF network name → network.
    pub networks: &'a [(String, MoRef)],
    /// The size to deploy (a `Configuration` id); `None` is the OVF's default.
    pub deployment_option: Option<&'a str>,
    /// Property id (`class.key.instance`) → value, for the properties the user set.
    pub properties: &'a [(&'a str, &'a str)],
}

pub fn create_import_spec(
    ovf_manager: &MoRef,
    descriptor: &str,
    pool: &MoRef,
    datastore: &MoRef,
    p: &ImportParams<'_>,
) -> String {
    // OvfCreateImportSpecParams, in schema order.
    let mut params = format!(
        "<locale></locale>{}{}",
        el("deploymentOption", p.deployment_option.unwrap_or_default()),
        el("entityName", p.entity_name)
    );
    if let Some(h) = p.host {
        params.push_str(&h.xml("hostSystem"));
    }
    for (name, net) in p.networks {
        let _ = write!(
            params,
            "<networkMapping>{}{}</networkMapping>",
            el("name", name),
            net.xml("network")
        );
    }
    for (key, value) in p.properties {
        let _ = write!(
            params,
            "<propertyMapping>{}{}</propertyMapping>",
            el("key", key),
            el("value", value)
        );
    }
    params.push_str("<diskProvisioning>thin</diskProvisioning>");
    let rest = format!(
        "{}{}{}<cisp xsi:type=\"OvfCreateImportSpecParams\">{params}</cisp>",
        el("ovfDescriptor", descriptor),
        pool.xml("resourcePool"),
        datastore.xml("datastore"),
    );
    call("CreateImportSpec", ovf_manager, &rest)
}

/// `ResourcePool.ImportVApp`; `spec` is a whole `<spec xsi:type=…>` element.
pub fn import_vapp(pool: &MoRef, spec: &str, folder: &MoRef, host: Option<&MoRef>) -> String {
    let host = host.map(|h| h.xml("host")).unwrap_or_default();
    call(
        "ImportVApp",
        pool,
        &format!("{spec}{}{host}", folder.xml("folder")),
    )
}

pub fn lease_progress(lease: &MoRef, percent: u8) -> String {
    call(
        "HttpNfcLeaseProgress",
        lease,
        &format!("<percent>{}</percent>", percent.min(100)),
    )
}
