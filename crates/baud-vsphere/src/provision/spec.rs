//! Pure builders for provisioning: the `VirtualMachineConfigSpec` of a blank VM, edits to the
//! import spec `CreateImportSpec` returns, the disk-grow edit, datastore and NFC URLs, ISO ids,
//! and the networks an OVF descriptor names.
//!
//! Element order follows the vim25 schema: hostd's deserializer is strict about it, vcsim isn't.

use std::fmt::Write as _;

use baud_core::Firmware;
use url::Url;

use super::inventory::NicBacking;
use crate::xml::{Node, esc};

/// Where uploaded ISOs go on a datastore.
pub const UPLOAD_DIR: &str = "baud-uploads";

/// `VirtualMachineConfigSpec` fields in schema order, up to `nestedHVEnabled`; enough to insert the
/// ones we set in the right place among whatever an import spec already holds.
const CONFIG_ORDER: &[&str] = &[
    "changeVersion",
    "name",
    "version",
    "createDate",
    "uuid",
    "instanceUuid",
    "npivNodeWorldWideName",
    "npivPortWorldWideName",
    "npivWorldWideNameType",
    "npivDesiredNodeWwns",
    "npivDesiredPortWwns",
    "npivTemporaryDisabled",
    "npivOnNonRdmDisks",
    "npivWorldWideNameOp",
    "locationId",
    "guestId",
    "alternateGuestName",
    "annotation",
    "files",
    "tools",
    "flags",
    "consolePreferences",
    "powerOpInfo",
    "rebootPowerOff",
    "numCPUs",
    "vcpuConfig",
    "numCoresPerSocket",
    "memoryMB",
    "memoryHotAddEnabled",
    "cpuHotAddEnabled",
    "cpuHotRemoveEnabled",
    "virtualICH7MPresent",
    "virtualSMCPresent",
    "deviceChange",
    "cpuAllocation",
    "memoryAllocation",
    "latencySensitivity",
    "cpuAffinity",
    "memoryAffinity",
    "networkShaper",
    "cpuFeatureMask",
    "extraConfig",
    "swapPlacement",
    "bootOptions",
    "vAppConfig",
    "ftInfo",
    "repConfig",
    "vAppConfigRemoved",
    "vAssertsEnabled",
    "changeTrackingEnabled",
    "firmware",
    "maxMksConnections",
    "guestAutoLockEnabled",
    "managedBy",
    "memoryReservationLockedToMax",
    "nestedHVEnabled",
];

fn el(tag: &str, text: &str) -> String {
    format!("<{tag}>{}</{tag}>", esc(text))
}

pub fn firmware_word(f: Firmware) -> &'static str {
    match f {
        Firmware::Bios => "bios",
        Firmware::Efi => "efi",
    }
}

/// A blank VM: a SCSI controller with one new thin disk, optionally a CD-ROM with an ISO on
/// the default IDE controller and a VMXNET3 NIC.
pub struct Blank<'a> {
    pub name: &'a str,
    pub guest_id: &'a str,
    pub cpus: u32,
    pub memory_mib: u64,
    pub firmware: Firmware,
    pub datastore_name: &'a str,
    pub disk_kib: u64,
    /// `ParaVirtualSCSIController`, `VirtualLsiLogicSASController`, …
    pub controller: &'a str,
    /// The default IDE controller's key (200 on every ESXi).
    pub ide_key: i32,
    /// `[datastore] path/to.iso`.
    pub iso: Option<&'a str>,
    pub nic: Option<&'a NicBacking>,
    /// Expose hardware virtualization to the guest.
    pub nested: bool,
}

fn nic_backing(b: &NicBacking) -> String {
    match b {
        NicBacking::Standard { name, network } => format!(
            "<backing xsi:type=\"VirtualEthernetCardNetworkBackingInfo\">{}{}</backing>",
            el("deviceName", name),
            network.xml("network")
        ),
        NicBacking::Distributed {
            switch_uuid,
            portgroup_key,
        } => format!(
            "<backing xsi:type=\"VirtualEthernetCardDistributedVirtualPortBackingInfo\"><port>{}{}</port></backing>",
            el("switchUuid", switch_uuid),
            el("portgroupKey", portgroup_key)
        ),
    }
}

/// A new VMXNET3 adapter, connected at power-on.
fn nic_change(b: &NicBacking, key: i32) -> String {
    format!(
        "<deviceChange><operation>add</operation><device xsi:type=\"VirtualVmxnet3\"><key>{key}</key>{}\
         <connectable><startConnected>true</startConnected><allowGuestControl>true</allowGuestControl>\
         <connected>false</connected></connectable><addressType>generated</addressType></device></deviceChange>",
        nic_backing(b)
    )
}

/// The inside of the `VirtualMachineConfigSpec` for `CreateVM_Task`.
pub fn blank_config(b: &Blank<'_>) -> String {
    const CONTROLLER: i32 = -100;
    let mut s = el("name", b.name);
    s.push_str(&el("guestId", b.guest_id));
    let _ = write!(
        s,
        "<files>{}</files>",
        el("vmPathName", &format!("[{}]", b.datastore_name))
    );
    let _ = write!(
        s,
        "<numCPUs>{}</numCPUs><memoryMB>{}</memoryMB>",
        b.cpus, b.memory_mib
    );
    let _ = write!(
        s,
        "<deviceChange><operation>add</operation><device xsi:type=\"{}\"><key>{CONTROLLER}</key>\
         <busNumber>0</busNumber><sharedBus>noSharing</sharedBus></device></deviceChange>",
        esc(b.controller)
    );
    // An empty file name lets the server name the disk after the VM, in the VM's folder.
    let _ = write!(
        s,
        "<deviceChange><operation>add</operation><fileOperation>create</fileOperation><device xsi:type=\"VirtualDisk\">\
         <key>-101</key><backing xsi:type=\"VirtualDiskFlatVer2BackingInfo\"><fileName></fileName>\
         <diskMode>persistent</diskMode><thinProvisioned>true</thinProvisioned></backing>\
         <controllerKey>{CONTROLLER}</controllerKey><unitNumber>0</unitNumber><capacityInKB>{}</capacityInKB></device></deviceChange>",
        b.disk_kib
    );
    if let Some(iso) = b.iso {
        let _ = write!(
            s,
            "<deviceChange><operation>add</operation><device xsi:type=\"VirtualCdrom\"><key>-102</key>\
             <backing xsi:type=\"VirtualCdromIsoBackingInfo\">{}</backing>\
             <connectable><startConnected>true</startConnected><allowGuestControl>true</allowGuestControl>\
             <connected>false</connected></connectable><controllerKey>{}</controllerKey><unitNumber>0</unitNumber>\
             </device></deviceChange>",
            el("fileName", iso),
            b.ide_key
        );
    }
    if let Some(n) = b.nic {
        s.push_str(&nic_change(n, -103));
    }
    s.push_str(&el("firmware", firmware_word(b.firmware)));
    if b.nested {
        s.push_str(&el("nestedHVEnabled", "true"));
    }
    s
}

/// What the user set over an appliance's own hardware and properties.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Overrides<'a> {
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub guest_id: Option<&'a str>,
    pub firmware: Option<Firmware>,
    /// Remove the descriptor's network adapters (the user chose no network).
    pub drop_nics: bool,
    /// Expose hardware virtualization to the guest.
    pub nested: bool,
    /// The size to deploy; `None` is the OVF's default.
    pub size: Option<&'a str>,
    /// Property id → value, for the properties the user set.
    pub properties: &'a [(&'a str, &'a str)],
    /// The OVF environment to give the guest as `guestinfo.ovfEnv`, where the host doesn't
    /// deliver it.
    pub ovf_env: Option<&'a str>,
}

/// The `extraConfig` key a guest reads its OVF environment from (VMware Tools'
/// `vmtoolsd --cmd "info-get guestinfo.ovfEnv"`).
const OVF_ENV_KEY: &str = "guestinfo.ovfEnv";

/// An `extraConfig` `OptionValue` with a string value.
fn extra_config(key: &str, value: &str) -> Node {
    let string = Node {
        name: "value".into(),
        attrs: vec![("xsi:type".into(), "xsd:string".into())],
        text: value.into(),
        children: Vec::new(),
    };
    Node {
        name: "extraConfig".into(),
        attrs: vec![("xsi:type".into(), "OptionValue".into())],
        text: String::new(),
        children: vec![Node::leaf("key", key), string],
    }
}

/// Sets a text child of a config spec, inserting it in schema order when it's missing.
fn set_config(config: &mut Node, name: &str, text: &str) {
    if let Some(c) = config.child_mut(name) {
        c.text = text.into();
        c.children.clear();
        return;
    }
    add_config(config, Node::leaf(name, text));
}

/// Adds a child to a config spec after the ones of its name and those before it in schema
/// order.
fn add_config(config: &mut Node, node: Node) {
    let name = node.name.clone();
    let rank = |n: &str| {
        CONFIG_ORDER
            .iter()
            .position(|x| *x == n)
            .unwrap_or(CONFIG_ORDER.len())
    };
    let at = config
        .children
        .iter()
        .position(|c| rank(&c.name) > rank(&name))
        .unwrap_or(config.children.len());
    config.children.insert(at, node);
}

/// The VM's import spec within what `CreateImportSpec` returned: itself, or the one VM inside
/// a `VirtualSystemCollection`'s spec.
pub fn vm_import_spec(spec: &Node) -> Option<&Node> {
    if spec.xsi_type() == Some("VirtualMachineImportSpec") {
        return Some(spec);
    }
    spec.children.iter().find_map(vm_import_spec)
}

/// Applies the user's choices to an import spec's `configSpec`.
pub fn apply_overrides(spec: &mut Node, o: &Overrides<'_>) {
    let Some(config) = spec.child_mut("configSpec") else {
        return;
    };
    if let Some(g) = o.guest_id {
        set_config(config, "guestId", g);
    }
    if let Some(n) = o.cpus {
        set_config(config, "numCPUs", &n.to_string());
        if let Some(cores) = config.parse_of::<u32>("numCoresPerSocket") {
            set_config(
                config,
                "numCoresPerSocket",
                &baud_core::fit_cores_per_socket(n, cores).to_string(),
            );
        }
    }
    if let Some(m) = o.memory_mib {
        set_config(config, "memoryMB", &m.to_string());
    }
    if let Some(f) = o.firmware {
        set_config(config, "firmware", firmware_word(f));
    }
    if o.nested {
        set_config(config, "nestedHVEnabled", "true");
    }
    if let Some(env) = o.ovf_env {
        add_config(config, extra_config(OVF_ENV_KEY, env));
    }
    if o.drop_nics {
        config.children.retain(|c| {
            c.name != "deviceChange"
                || c.child("device")
                    .and_then(Node::xsi_type)
                    .and_then(crate::network::model)
                    .is_none()
        });
    }
}

/// `ReconfigVM_Task` spec growing the VM's first disk to `kib`, built from the disk as the VM
/// reports it (`config.hardware.device`). `None` when it's already that big or has no disk.
pub fn grow_first_disk(devices: &Node, kib: u64) -> Option<String> {
    let disk = devices
        .children
        .iter()
        .find(|d| d.xsi_type() == Some("VirtualDisk"))?;
    if disk
        .parse_of::<u64>("capacityInKB")
        .is_some_and(|c| c >= kib)
    {
        return None;
    }
    Some(disk_edit(disk, kib))
}

/// A `deviceChange` growing `disk`, as the VM reports it, to `kib`. Its I/O shares and limits are
/// left out, which keeps them: ESXi lets only its vCenter send those.
pub fn disk_edit(disk: &Node, kib: u64) -> String {
    let mut disk = disk.clone();
    disk.children
        .retain(|c| !matches!(c.name.as_str(), "shares" | "storageIOAllocation"));
    if let Some(c) = disk.child_mut("capacityInKB") {
        c.text = kib.to_string();
    }
    if let Some(c) = disk.child_mut("capacityInBytes") {
        c.text = (kib * 1024).to_string();
    }
    let mut s = String::from("<deviceChange><operation>edit</operation>");
    crate::xml::write(&disk, "device", &mut s);
    s.push_str("</deviceChange>");
    s
}

/// The id an uploaded ISO gets: `[datastore-60] baud-uploads/x.iso`, the datastore path with
/// the datastore's MoRef in place of its name (names repeat across datacenters).
pub fn iso_id(datastore: &str, path: &str) -> String {
    format!("[{datastore}] {path}")
}

/// `[x] a/b.iso` → `("x", "a/b.iso")`.
pub fn split_ds_path(s: &str) -> Option<(&str, &str)> {
    let rest = s.trim().strip_prefix('[')?;
    let (ds, path) = rest.split_once(']')?;
    Some((ds, path.trim_start()))
}

/// A file a datastore search found: its path from the datastore root and its size.
#[derive(Debug, PartialEq, Eq)]
pub struct FoundFile {
    pub path: String,
    pub size: Option<u64>,
}

/// A `SearchDatastoreSubFolders_Task` result (`HostDatastoreBrowserSearchResults[]`) → the
/// `.iso` files in it, any case; folders named `*.iso` are left out.
pub fn found_isos(result: &Node) -> Vec<FoundFile> {
    let mut out = Vec::new();
    for r in result.children("HostDatastoreBrowserSearchResults") {
        // `[ds] dir/` on ESXi, `[ds]/dir` on vcsim, `[ds]` at the root.
        let dir = r
            .text_of("folderPath")
            .and_then(split_ds_path)
            .map_or("", |(_, d)| d.trim_matches('/'));
        for f in r.children("file") {
            let Some(name) = f
                .text_of("path")
                .filter(|n| n.to_ascii_lowercase().ends_with(".iso"))
            else {
                continue;
            };
            if f.xsi_type() == Some("FolderFileInfo") {
                continue;
            }
            let path = if dir.is_empty() {
                name.to_owned()
            } else {
                format!("{dir}/{name}")
            };
            out.push(FoundFile {
                path,
                size: f.parse_of("fileSize"),
            });
        }
    }
    out
}

/// A datastore file over HTTPS: `https://host/folder/<path>?dcPath=<dc>&dsName=<ds>`.
pub fn datastore_url(endpoint: &Url, dc_path: &str, ds_name: &str, path: &str) -> Url {
    let mut u = endpoint.clone();
    u.set_path("/folder");
    u.set_fragment(None);
    u.set_query(None);
    if let Ok(mut segs) = u.path_segments_mut() {
        segs.extend(path.split('/'));
    }
    u.query_pairs_mut()
        .append_pair("dcPath", dc_path)
        .append_pair("dsName", ds_name);
    u
}

/// A lease's device URL with `*` (meaning "the host you asked") replaced by the endpoint's
/// host and port. Holds the lease ticket: never log it.
pub fn device_url(raw: &str, endpoint: &Url) -> Option<Url> {
    let (scheme, rest) = raw.split_once("://")?;
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = endpoint.host_str()?;
    let authority = match authority.strip_prefix('*') {
        Some("") => match endpoint.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_owned(),
        },
        Some(port) if port.starts_with(':') => format!("{host}{port}"),
        _ => authority.to_owned(),
    };
    Url::parse(&format!("{scheme}://{authority}{path}")).ok()
}

/// A file name for an upload: path separators and control characters dropped.
pub fn file_name(name: &str) -> String {
    let kept: String = name
        .chars()
        .map(|c| if matches!(c, '/' | '\\') { '_' } else { c })
        .collect();
    baud_core::clean_name(&kept, 200)
        .trim_start_matches('.')
        .to_owned()
}

/// The names in the descriptor's `NetworkSection`.
pub fn ovf_networks(descriptor: &str) -> Vec<String> {
    let Ok(doc) = crate::xml::parse(descriptor) else {
        return Vec::new();
    };
    let Some(env) = doc.children.iter().find(|c| c.name == "Envelope") else {
        return Vec::new();
    };
    env.children("NetworkSection")
        .flat_map(|s| s.children("Network"))
        .filter_map(|n| n.attr("name").map(str::to_owned))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vim::MoRef;
    use crate::xml::response;

    #[test]
    fn blank_vm_config_in_schema_order() {
        let net = NicBacking::Distributed {
            switch_uuid: "fea9".into(),
            portgroup_key: "dvportgroup-12".into(),
        };
        let b = Blank {
            name: "baud-test-x",
            guest_id: "ubuntu64Guest",
            cpus: 2,
            memory_mib: 2048,
            firmware: Firmware::Efi,
            datastore_name: "LocalDS_0",
            disk_kib: 16 << 20,
            controller: "ParaVirtualSCSIController",
            ide_key: 200,
            iso: Some("[LocalDS_0] baud-uploads/a.iso"),
            nic: Some(&net),
            nested: true,
        };
        let s = blank_config(&b);
        let order: Vec<usize> = [
            "<name>",
            "<guestId>",
            "<files>",
            "<numCPUs>",
            "<memoryMB>",
            "<deviceChange>",
            "<firmware>",
        ]
        .iter()
        .map(|t| s.find(t).unwrap())
        .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{s}");
        assert!(s.contains("<capacityInKB>16777216</capacityInKB>"));
        assert!(s.contains("<fileName>[LocalDS_0] baud-uploads/a.iso</fileName>"));
        assert!(s.contains("<controllerKey>200</controllerKey>"));
        assert!(s.contains(
            "<port><switchUuid>fea9</switchUuid><portgroupKey>dvportgroup-12</portgroupKey></port>"
        ));
        assert!(s.ends_with("<firmware>efi</firmware><nestedHVEnabled>true</nestedHVEnabled>"));
        // The body is well-formed once the envelope declares xsi.
        let doc = crate::xml::parse(&format!("<c xmlns:xsi=\"x\">{s}</c>")).unwrap();
        assert_eq!(doc.children[0].children("deviceChange").count(), 4);

        let std = NicBacking::Standard {
            name: "VM Network".into(),
            network: MoRef::new("Network", "network-6"),
        };
        let s = blank_config(&Blank {
            iso: None,
            nic: Some(&std),
            ..b
        });
        assert!(!s.contains("VirtualCdrom"));
        assert!(s.contains(
            "<deviceName>VM Network</deviceName><network type=\"Network\">network-6</network>"
        ));
    }

    #[test]
    fn import_spec_overrides_keep_schema_order() {
        let resp = response(include_str!("../../fixtures/vc_import_spec.xml"));
        let rv = resp.child("returnval").unwrap();
        let mut spec = vm_import_spec(rv.child("importSpec").unwrap())
            .unwrap()
            .clone();
        let o = Overrides {
            cpus: Some(3),
            memory_mib: Some(512),
            guest_id: Some("ubuntu64Guest"),
            firmware: Some(Firmware::Efi),
            drop_nics: true,
            nested: true,
            ovf_env: Some("<Environment/>"),
            ..Overrides::default()
        };
        apply_overrides(&mut spec, &o);
        let config = spec.child("configSpec").unwrap();
        let names: Vec<&str> = config.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "name",
                "version",
                "guestId",
                "files",
                "numCPUs",
                "numCoresPerSocket",
                "memoryMB",
                "deviceChange",
                "deviceChange",
                "extraConfig",
                "vAppConfig",
                "firmware",
                "nestedHVEnabled"
            ]
        );
        assert_eq!(config.text_of("numCPUs"), Some("3"));
        assert_eq!(
            config.text_of("numCoresPerSocket"),
            Some("1"),
            "cores per socket still divide the CPUs"
        );
        assert_eq!(config.text_of("guestId"), Some("ubuntu64Guest"));
        assert!(
            !crate::xml::to_xml(&spec).contains("VirtualVmxnet3"),
            "the NIC is gone"
        );
        let xml = {
            let mut s = String::new();
            crate::xml::write(&spec, "spec", &mut s);
            s
        };
        assert!(xml.starts_with(
            "<spec xsi:type=\"VirtualMachineImportSpec\"><configSpec><name>baud-test-fixture</name>"
        ));
        // The OVF environment as a string option, as `ovftool --X:injectOvfEnv` sets it.
        assert!(xml.contains(
            "<extraConfig xsi:type=\"OptionValue\"><key>guestinfo.ovfEnv</key><value xsi:type=\"xsd:string\">&lt;Environment/&gt;</value></extraConfig>"
        ));
    }
}
