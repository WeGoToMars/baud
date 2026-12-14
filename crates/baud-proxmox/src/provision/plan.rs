//! What a new VM is made of, worked out without the server: the guest choices, names and
//! refs, the places `options` offers, and the create form.

use std::collections::HashMap;

use baud_core::{
    Choice, Error, Firmware, GuestOs, ImageStore, IsoImage, ObjectKind, ObjectRef, Place, Result,
};
use serde_json::Value;

use super::invalid;
use crate::convert;
use crate::model::{ContentItem, ImportMetadata, NetIface, NodeEntry, StorageEntry, Vnet};

/// Arguments of `import-metadata` that are only defaults: the package's own value wins.
const PACKAGE_WINS: [&str; 1] = ["scsihw"];

/// `8.4.1` → (8, 4).
fn major_minor(version: &str) -> (u32, u32) {
    let mut p = version
        .split(['.', '-'])
        .map(|n| n.parse::<u32>().unwrap_or(0));
    (p.next().unwrap_or(0), p.next().unwrap_or(0))
}

/// PVE 8.4 (libpve-storage-perl 8.3.6) takes qcow2, raw and VMDK uploads into `import` storage.
pub(super) fn uploads_disk_images(version: &str) -> bool {
    major_minor(version) >= (8, 4)
}

/// A storage that can stage imports: `import` content on a file-based storage (an `esxi`
/// storage lists `import` too, but is a read-only view of an ESXi host).
pub(super) fn imports(s: &StorageEntry) -> bool {
    s.active && s.holds("import") && s.kind != "esxi"
}

/// A storage type with a directory (`path`): the only kind PVE unpacks an OVA on, and where
/// VM disks are files in a format of our choosing.
pub(super) fn file_based(s: &StorageEntry) -> bool {
    ["dir", "nfs", "cifs", "cephfs", "glusterfs", "btrfs"].contains(&s.kind.as_str())
}

/// Where PVE unpacks an OVA's disks before importing them, a file storage with `images`
/// content: the import storage when it is one (`None`), else the one on the node with the most
/// room (PVE lists storages in no set order), sent as `import-working-storage`.
pub(super) fn unpack_store(
    import: &StorageEntry,
    storages: &[StorageEntry],
    node: &str,
) -> Result<Option<String>> {
    let unpacks = |s: &StorageEntry| s.active && s.holds("images") && file_based(s);
    if unpacks(import) {
        return Ok(None);
    }
    let fits = storages.iter().filter(|s| unpacks(s));
    match fits.max_by_key(|s| s.avail.unwrap_or(0)) {
        Some(s) => Ok(Some(s.storage.clone())),
        None => Err(invalid(format!(
            "Add 'Disk image' content to '{}' on {node}",
            import.storage
        ))),
    }
}

/// The refusal for a disk image or OVA on a server or node that can't import it.
pub(super) fn needs_import(version: &str, node: &str) -> Error {
    let detail = if uploads_disk_images(version) {
        format!("Add 'Import' content to a file storage on {node}")
    } else {
        format!("This server runs {version}")
    };
    invalid(format!(
        "Needs Proxmox VE 8.4+ with an import storage. {detail}."
    ))
}

/// Refuses a file that won't fit where it's going, before the upload; a storage that doesn't
/// report its free space passes.
pub(super) fn needs_room(what: &str, storage: &str, avail: Option<u64>, bytes: u64) -> Result<()> {
    match avail {
        Some(avail) if avail < bytes => Err(invalid(format!(
            "The {what} needs {} on storage '{storage}', which has {} free",
            baud_core::size_label(bytes),
            baud_core::size_label(avail)
        ))),
        _ => Ok(()),
    }
}

pub(crate) fn guest_os() -> Vec<GuestOs> {
    convert::GUEST_OS
        .iter()
        .map(|&(id, label, family)| GuestOs {
            id: id.into(),
            label: label.into(),
            family,
        })
        .collect()
}

/// Windows guests have no virtio drivers until they're installed: SATA disks and e1000 NICs.
fn windows(ostype: &str) -> bool {
    ostype.starts_with('w')
}

pub(super) fn disk_bus(ostype: &str) -> &'static str {
    if windows(ostype) { "sata" } else { "scsi" }
}

pub(super) fn nic_model(ostype: &str) -> &'static str {
    if windows(ostype) { "e1000" } else { "virtio" }
}

/// Options for a disk on `bus`: an I/O thread with `virtio-scsi-single`, and on a file storage
/// (BTRFS aside) qcow2, the GUI's choice there, which grows and takes snapshots; an imported
/// disk would otherwise keep its upload's VMDK format, which PVE can't resize.
pub(super) fn disk_opts(key: &str, file: bool) -> String {
    let thread = if key.starts_with("scsi") {
        ",iothread=1"
    } else {
        ""
    };
    let format = if file { ",format=qcow2" } else { "" };
    format!("{thread}{format}")
}

/// A VM name PVE takes (a DNS name): `.`-separated labels of letters, digits and inner `-`.
/// Spaces and `_` become `-`; anything else is dropped.
pub(crate) fn vm_name(name: &str) -> Result<String> {
    let labels: Vec<String> = baud_core::clean_name(name, 128)
        .split('.')
        .map(|label| {
            let l: String = label
                .chars()
                .filter_map(|c| match c {
                    ' ' | '_' | '-' => Some('-'),
                    c if c.is_ascii_alphanumeric() => Some(c),
                    _ => None,
                })
                .collect();
            l.trim_matches('-').to_owned()
        })
        .filter(|l| !l.is_empty())
        .collect();
    let mut out = labels.join(".");
    out.truncate(63);
    let out = out.trim_end_matches(['-', '.']).to_owned();
    if out.is_empty() {
        return Err(invalid("A VM name needs letters or digits"));
    }
    Ok(out)
}

/// PVE's `normalize_content_filename`: anything but `[A-Za-z0-9_.-]` becomes `_`.
pub(crate) fn file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    base.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// An ISO's file name in `iso` content, which must end in `.iso` or `.img`.
pub(crate) fn iso_file_name(name: &str) -> String {
    let n = file_name(name);
    let lower = n.to_ascii_lowercase();
    if lower.ends_with(".iso") || lower.ends_with(".img") {
        n
    } else {
        format!("{n}.iso")
    }
}

/// An upload's target: `Datastore` ref `{node}/{storage}`.
pub(crate) fn store_ref(conn: baud_core::ConnectionId, node: &str, storage: &str) -> ObjectRef {
    ObjectRef::new(conn, ObjectKind::Datastore, format!("{node}/{storage}"))
}

pub(super) fn parse_store(r: &ObjectRef) -> Result<(String, String)> {
    r.id.as_str()
        .split_once('/')
        .filter(|(n, s)| r.kind == ObjectKind::Datastore && !n.is_empty() && !s.is_empty())
        .map(|(n, s)| (n.to_owned(), s.to_owned()))
        .ok_or_else(|| invalid("not a Proxmox storage"))
}

/// An uploaded ISO: `Media` ref `{node}/{volid}`, e.g. `pve1/local:iso/debian.iso`. The node
/// says where a node-local storage is.
pub(crate) fn iso_ref(conn: baud_core::ConnectionId, node: &str, volid: &str) -> ObjectRef {
    ObjectRef::new(conn, ObjectKind::Media, format!("{node}/{volid}"))
}

/// (node, volid) from an ISO's id ([`iso_ref`]).
pub(crate) fn parse_iso(id: &str) -> Option<(&str, &str)> {
    id.split_once('/').filter(|(node, _)| !node.contains(':'))
}

/// `storage`'s `iso` content on `node` as ISOs a new VM there can boot.
pub(crate) fn isos_in(
    conn: baud_core::ConnectionId,
    node: &str,
    storage: &str,
    items: Vec<ContentItem>,
) -> Vec<IsoImage> {
    items
        .into_iter()
        .map(|c| IsoImage {
            r#ref: iso_ref(conn, node, &c.volid),
            name: c
                .volid
                .split_once(":iso/")
                .map_or(c.volid.as_str(), |(_, n)| n)
                .to_owned(),
            catalog: Some(storage.to_owned()),
            size_bytes: c.size,
        })
        .collect()
}

pub(super) fn volid_storage(volid: &str) -> Option<&str> {
    volid
        .split_once(':')
        .map(|(s, _)| s)
        .filter(|s| !s.is_empty())
}

/// `local-lvm:vm-100-disk-0,iothread=1,size=32G` → bytes.
pub(crate) fn disk_size(spec: &str) -> Option<u64> {
    let v = spec.split(',').find_map(|kv| kv.strip_prefix("size="))?;
    let (num, unit) = v.split_at(
        v.find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(v.len()),
    );
    let n: f64 = num.parse().ok()?;
    let mult = match unit {
        "" => 1u64,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => return None,
    };
    Some((n * mult as f64) as u64)
}

/// The last `(12.34%)` in a task log line (`qemu-img convert -p`).
pub(crate) fn percent(line: &str) -> Option<u64> {
    let end = line.rfind("%)")?;
    let start = line[..end].rfind('(')? + 1;
    line[start..end]
        .trim()
        .parse::<f64>()
        .ok()
        .map(|p| p.clamp(0.0, 100.0) as u64)
}

fn kind_label(kind: &str) -> &str {
    match kind {
        "dir" => "Directory",
        "lvmthin" => "LVM-thin",
        "lvm" => "LVM",
        "zfspool" => "ZFS",
        "rbd" => "Ceph RBD",
        "cephfs" => "CephFS",
        "nfs" => "NFS",
        "cifs" => "SMB/CIFS",
        "btrfs" => "BTRFS",
        "iscsi" | "iscsidirect" => "iSCSI",
        other => other,
    }
}

/// What `options` reads about one node.
pub(crate) struct NodeFacts {
    pub node: NodeEntry,
    pub storages: Vec<StorageEntry>,
    pub bridges: Vec<NetIface>,
    /// ACL path → the user's privileges there; `None` when they couldn't be read.
    pub privs: HashMap<String, Option<Vec<String>>>,
}

impl NodeFacts {
    /// Unreadable privileges count as allowed: the server has the last word.
    fn may(&self, path: &str, privilege: &str) -> bool {
        match self.privs.get(path) {
            Some(Some(ps)) => ps.iter().any(|p| p == privilege),
            _ => true,
        }
    }
}

pub(super) fn storage_acl(storage: &str) -> String {
    format!("/storage/{storage}")
}

/// Plain bridges are in the `localnetwork` zone; VNets in theirs.
pub(super) fn bridge_acl(bridge: &str, vnets: &[Vnet]) -> String {
    let zone = vnets
        .iter()
        .find(|v| v.vnet == bridge)
        .and_then(|v| v.zone.as_deref())
        .unwrap_or("localnetwork");
    format!("/sdn/zones/{zone}/{bridge}")
}

/// The bridges and VNets a NIC can join, by name.
pub(super) fn networks(bridges: &[NetIface], vnets: &[Vnet]) -> Vec<Choice> {
    let mut out: Vec<Choice> = bridges
        .iter()
        .filter(|b| matches!(b.kind.as_str(), "bridge" | "OVSBridge" | "vnet"))
        .map(|b| {
            let vnet = vnets.iter().find(|v| v.vnet == b.iface);
            let detail = match (
                b.comments
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty()),
                vnet,
                b.kind.as_str(),
            ) {
                (Some(c), _, _) => c.to_owned(),
                (None, Some(v), _) => vnet_detail(v),
                (None, None, "OVSBridge") => "Open vSwitch bridge".into(),
                (None, None, _) => match b.bridge_ports.as_deref().filter(|p| !p.is_empty()) {
                    Some(p) => format!("Linux bridge on {p}"),
                    None => "Linux bridge, no uplink".into(),
                },
            };
            Choice {
                id: b.iface.clone(),
                name: b.iface.clone(),
                detail: Some(detail),
                free_bytes: None,
            }
        })
        .collect();
    for v in vnets {
        if out.iter().any(|c| c.id == v.vnet) {
            continue;
        }
        out.push(Choice {
            id: v.vnet.clone(),
            name: v.vnet.clone(),
            detail: Some(vnet_detail(v)),
            free_bytes: None,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn vnet_detail(v: &Vnet) -> String {
    let zone = v
        .zone
        .as_deref()
        .map(|z| format!(" in zone {z}"))
        .unwrap_or_default();
    match v.alias.as_deref().filter(|a| !a.is_empty()) {
        Some(a) => format!("{a} (SDN VNet{zone})"),
        None => format!("SDN VNet{zone}"),
    }
}

/// One node as a place for new VMs, from what [`NodeFacts`] read. Its `import` storages stage
/// disk images and OVAs when the server is `version` 8.4 or later.
pub(crate) fn place(
    conn: baud_core::ConnectionId,
    f: &NodeFacts,
    vnets: &[Vnet],
    version: &str,
) -> Place {
    let node = &f.node.node;
    let mut list: Vec<&StorageEntry> = f.storages.iter().filter(|s| s.active).collect();
    list.sort_by(|a, b| a.storage.cmp(&b.storage));
    let free = |s: &StorageEntry| {
        s.avail
            .map(|b| format!(" · {} free", baud_core::size_label(b)))
            .unwrap_or_default()
    };
    let storages = list
        .iter()
        .filter(|s| s.holds("images") && f.may(&storage_acl(&s.storage), "Datastore.AllocateSpace"))
        .map(|s| Choice {
            id: s.storage.clone(),
            name: s.storage.clone(),
            detail: Some(format!(
                "{}{}{}",
                kind_label(&s.kind),
                if s.shared { ", shared" } else { "" },
                free(s)
            )),
            free_bytes: s.avail,
        })
        .collect();
    let stages = |s: &StorageEntry| imports(s) && uploads_disk_images(version);
    let stores = list
        .iter()
        .filter(|s| {
            (s.holds("iso") || stages(s))
                && f.may(&storage_acl(&s.storage), "Datastore.AllocateTemplate")
        })
        .map(|s| ImageStore {
            r#ref: store_ref(conn, node, &s.storage),
            name: s.storage.clone(),
            isos: s.holds("iso"),
            disks: stages(s),
            free_bytes: s.avail,
        })
        .collect();
    let networks = networks(&f.bridges, vnets)
        .into_iter()
        .filter(|c| f.may(&bridge_acl(&c.id, vnets), "SDN.Use"))
        .collect();
    let cpus = f
        .node
        .maxcpu
        .map(|c| format!(" · {c} CPUs"))
        .unwrap_or_default();
    let mem = f
        .node
        .maxmem
        .map(|m| format!(" · {} RAM", baud_core::size_label(m)))
        .unwrap_or_default();
    Place {
        r#ref: ObjectRef::new(conn, ObjectKind::Node, node.as_str()),
        name: node.clone(),
        detail: Some(format!("Proxmox node{cpus}{mem}")),
        storages,
        networks,
        stores,
        groups: Vec::new(),
    }
}

/// The new VM's hardware.
pub(crate) struct Hardware<'a> {
    pub cpus: u32,
    pub memory_mib: u64,
    pub ostype: &'a str,
    pub firmware: Firmware,
    /// For the EFI vars and TPM state.
    pub storage: &'a str,
    pub network: Option<&'a str>,
    pub nic_model: &'a str,
}

/// `POST /nodes/{node}/qemu` arguments. `disks` are (`scsi0`, value) in boot order.
pub(crate) fn create_form(
    vmid: u32,
    name: &str,
    hw: &Hardware<'_>,
    disks: &[(String, String)],
    cdrom: Option<&str>,
) -> Vec<(String, String)> {
    let mut f: Vec<(String, String)> = vec![
        ("vmid".into(), vmid.to_string()),
        ("name".into(), name.into()),
        ("cores".into(), hw.cpus.max(1).to_string()),
        ("sockets".into(), "1".into()),
        ("memory".into(), hw.memory_mib.max(16).to_string()),
        ("ostype".into(), hw.ostype.into()),
        // PVE 8's default for new VMs; distributions built for x86-64-v2 don't start on kvm64.
        ("cpu".into(), "x86-64-v2-AES".into()),
        ("scsihw".into(), "virtio-scsi-single".into()),
        ("agent".into(), "1".into()),
    ];
    if hw.firmware == Firmware::Efi {
        let keys = if windows(hw.ostype) { 1 } else { 0 };
        f.push(("bios".into(), "ovmf".into()));
        f.push(("machine".into(), "q35".into()));
        f.push((
            "efidisk0".into(),
            format!("{}:1,efitype=4m,pre-enrolled-keys={keys}", hw.storage),
        ));
    }
    if hw.ostype == "win11" {
        f.push(("tpmstate0".into(), format!("{}:1,version=v2.0", hw.storage)));
    }
    let mut order: Vec<&str> = disks.iter().map(|(k, _)| k.as_str()).collect();
    f.extend(disks.iter().cloned());
    if let Some(iso) = cdrom {
        f.push(("ide2".into(), format!("{iso},media=cdrom")));
        order.push("ide2");
    }
    if let Some(bridge) = hw.network {
        f.push(("net0".into(), format!("{},bridge={bridge}", hw.nic_model)));
        order.push("net0");
    }
    if !order.is_empty() {
        f.push(("boot".into(), format!("order={}", order.join(";"))));
    }
    f
}

/// Adds `import-metadata`'s `create-args` to `form`: arguments it doesn't set, and the
/// package's own value for [`PACKAGE_WINS`]. Disks, NICs and the boot order are ours.
pub(crate) fn merge_package_args(form: &mut Vec<(String, String)>, args: &HashMap<String, Value>) {
    let ours = |k: &str| {
        k == "boot"
            || k == "bootdisk"
            || k.starts_with("net")
            || k.starts_with("efidisk")
            || ["ide", "sata", "scsi", "virtio"]
                .iter()
                .any(|b| k.strip_prefix(b).is_some_and(|n| n.parse::<u32>().is_ok()))
    };
    let text = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "1" } else { "0" }.into()),
        _ => None,
    };
    let mut keys: Vec<&String> = args.keys().collect();
    keys.sort();
    for k in keys {
        let Some(v) = text(&args[k]) else { continue };
        match form.iter_mut().find(|(fk, _)| fk == k) {
            Some(slot) if PACKAGE_WINS.contains(&k.as_str()) => slot.1 = v,
            Some(_) => {}
            None if !ours(k) => form.push((k.clone(), v)),
            None => {}
        }
    }
}

/// Why Proxmox VE refuses an appliance's size and property values, and the New VM dialog
/// offers neither: PVE's import ignores sizes, and a PVE guest has no OVF environment.
pub(crate) const NO_SIZES_OR_PROPERTIES: &str = "Proxmox VE imports an appliance as its OVF describes it, without a size or properties. To pick them, create the VM on Cloud Director or vSphere.";

/// What a source adds to the VM.
#[derive(Default)]
pub(super) struct Plan {
    /// (`scsi0`, value) in boot order.
    pub(super) disks: Vec<(String, String)>,
    pub(super) cdrom: Option<String>,
    /// The first disk's capacity, and what to grow it to.
    pub(super) grow: Option<(String, u64)>,
    /// The create task converts disks (`import-from`).
    pub(super) importing: bool,
    /// `import-working-storage`: where PVE unpacks an OVA, when not on the import storage.
    pub(super) working_storage: Option<String>,
    /// From the appliance.
    pub(super) cpus: Option<u32>,
    pub(super) memory_mib: Option<u64>,
    pub(super) ostype: Option<String>,
    pub(super) firmware: Option<Firmware>,
    pub(super) nic_model: Option<String>,
    pub(super) package_args: HashMap<String, Value>,
}

/// The VM PVE describes in `import-metadata`, with its disks imported into `storage`.
pub(super) fn plan_from_metadata(meta: &ImportMetadata, storage: &str, file: bool) -> Plan {
    let arg = |k: &str| {
        meta.create_args.get(k).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
    };
    let mut keys: Vec<&String> = meta.disks.keys().filter(|k| *k != "efidisk0").collect();
    // Boot order: the package's own (`order=scsi0;ide0`), then the rest by bus and number.
    let boot: Vec<&str> = meta
        .create_args
        .get("boot")
        .and_then(Value::as_str)
        .and_then(|b| b.strip_prefix("order="))
        .map_or_else(Vec::new, |o| o.split(';').collect());
    keys.sort_by_key(|k| {
        (
            boot.iter()
                .position(|b| b == &k.as_str())
                .unwrap_or(boot.len()),
            k.trim_end_matches(|c: char| c.is_ascii_digit()).to_owned(),
            k.trim_start_matches(|c: char| !c.is_ascii_digit())
                .parse::<u32>()
                .unwrap_or(0),
        )
    });
    let disks = keys
        .into_iter()
        .filter_map(|k| {
            let src = meta.disks[k].get("volid")?.as_str()?;
            let disk = format!("{storage}:0,import-from={src}{}", disk_opts(k, file));
            Some((k.clone(), disk))
        })
        .collect();
    let efi = meta.disks.contains_key("efidisk0")
        || meta.create_args.get("bios").and_then(Value::as_str) == Some("ovmf");
    Plan {
        disks,
        importing: true,
        cpus: arg("cores").map(|c| (c * arg("sockets").unwrap_or(1)) as u32),
        memory_mib: arg("memory"),
        ostype: meta
            .create_args
            .get("ostype")
            .and_then(Value::as_str)
            .map(str::to_owned),
        firmware: Some(if efi { Firmware::Efi } else { Firmware::Bios }),
        nic_model: meta
            .net
            .get("net0")
            .and_then(|n| n.get("model"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        package_args: meta.create_args.clone(),
        ..Plan::default()
    }
}
