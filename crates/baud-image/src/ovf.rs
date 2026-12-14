//! OVF descriptors and OVA archives.
//!
//! Descriptors come from VMware, VirtualBox and others, with OVF 1.x or 2.x namespaces under
//! whatever prefixes the exporter chose, so elements and attributes are matched on local names.
//! An OVA is a tar; its members are found by walking the tar headers and read (or streamed by
//! [`crate::FileBody`]) at their offsets inside it, never extracted.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use crate::util::Src;
use crate::xml::{Node, escape};
use baud_core::tuning::{OVF_DEPTH, OVF_DESCRIPTOR_BYTES};
use baud_core::{
    Appliance, ApplianceHardware, ApplianceSize, ApplianceVm, Compression, Firmware, ImageKind,
    LocalImage, Result, VmdkVariant,
};

pub mod edit;
mod product;

pub use product::environment;

/// The `ovf:format` of a stream-optimized VMDK, which VCD and vSphere require.
pub const STREAM_OPTIMIZED_FORMAT: &str =
    "http://www.vmware.com/interfaces/specifications/vmdk.html#streamOptimized";

/// A parsed OVF package, wherever its files are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    /// The descriptor's text, as found.
    pub descriptor: String,
    /// The files the descriptor's `References` section names, in order.
    pub files: Vec<PackageFile>,
    pub appliance: baud_core::Appliance,
    /// The disks, with which file backs each, for platforms that want them one by one.
    pub disks: Vec<PackageDisk>,
}

/// One file of a package, and where its bytes are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageFile {
    /// `ovf:id`.
    pub id: String,
    /// `ovf:href`, as the descriptor names it.
    pub href: String,
    /// Where it is: the OVA itself (with `offset`) or a file next to the OVF.
    pub path: PathBuf,
    pub offset: u64,
    pub size: u64,
    /// When it is a disk: what kind (usually a stream-optimized VMDK). For a file the
    /// descriptor says is compressed, what the descriptor's disk format says.
    pub disk_kind: Option<baud_core::ImageKind>,
    /// `ovf:compression="gzip"`: the file as stored is gzip-compressed.
    pub compression: Option<Compression>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageDisk {
    /// `ovf:fileRef`, a [`PackageFile::id`]; empty for a blank disk the platform creates.
    pub file_id: String,
    pub capacity_bytes: u64,
}

/// Reads an OVF (and checks its files exist) or an OVA (and finds its members' offsets).
pub fn read(image: &LocalImage) -> Result<Package> {
    if image.compression.is_some() {
        return Err(crate::probe::compressed_error(&image.path));
    }
    match image.kind {
        ImageKind::Ova => read_ova(&image.path),
        ImageKind::Ovf => read_ovf(&image.path),
        k => Err(crate::local(format!(
            "{} is a {}, not an OVF package.",
            image.file_name(),
            k.label()
        ))),
    }
}

fn read_ova(path: &Path) -> Result<Package> {
    let src = Src::open(path)?;
    let name = src
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let members = crate::tar::members(&src)?;
    let desc = members
        .iter()
        .find(|m| m.name.to_ascii_lowercase().ends_with(".ovf"))
        .ok_or_else(|| crate::local(format!("{name} is a tar archive without an OVF descriptor; extract it and pick the disk image inside.")))?;
    if desc.size > OVF_DESCRIPTOR_BYTES {
        return Err(src.bad("its OVF descriptor is too large"));
    }
    let descriptor = text(&src.read_vec(desc.offset, desc.size as usize)?);
    let parsed = parse(&descriptor)
        .map_err(|e| crate::local(format!("{name}: its OVF descriptor can't be read ({e}).")))?;
    let mut files = Vec::new();
    for f in &parsed.files {
        let m = members.iter().find(|m| crate::tar::plain(&m.name) == crate::tar::plain(&f.href)).ok_or_else(|| {
            crate::local(format!("{name} doesn't contain {}, which its descriptor names. Download or export it again.", f.href))
        })?;
        files.push(package_file(
            &src,
            f,
            &parsed,
            src.path.clone(),
            m.offset,
            m.size,
            &name,
        )?);
    }
    Ok(Package {
        descriptor,
        files,
        appliance: parsed.appliance,
        disks: parsed.disks,
    })
}

fn read_ovf(path: &Path) -> Result<Package> {
    let src = Src::open(path)?;
    let name = src
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if src.len > OVF_DESCRIPTOR_BYTES {
        return Err(src.bad("the descriptor is too large"));
    }
    let descriptor = text(&src.read_vec(0, src.len as usize)?);
    let parsed = parse(&descriptor)
        .map_err(|e| crate::local(format!("{name} can't be read as an OVF descriptor ({e}).")))?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut files = Vec::new();
    for f in &parsed.files {
        // No root, drive, parent or URL, whichever platform's separators it uses.
        if f.href.contains(':')
            || !Path::new(&f.href.replace('\\', "/"))
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err(crate::local(format!(
                "{name} names {}, which isn't a file next to it; baud only reads files in the OVF's folder.",
                f.href
            )));
        }
        let file = dir.join(&f.href);
        let size = std::fs::metadata(&file)
            .map_err(|_| crate::local(format!("{name} needs {}, which isn't next to it. Keep the package's files in one folder.", f.href)))?
            .len();
        let file_src = Src::open(&file)?;
        files.push(package_file(&file_src, f, &parsed, file, 0, size, &name)?);
    }
    Ok(Package {
        descriptor,
        files,
        appliance: parsed.appliance,
        disks: parsed.disks,
    })
}

/// Checks a referenced file's size and works out its disk kind from its first bytes.
fn package_file(
    src: &Src,
    f: &FileRef,
    parsed: &Parsed,
    path: PathBuf,
    offset: u64,
    size: u64,
    package: &str,
) -> Result<PackageFile> {
    if f.chunked {
        return Err(crate::local(format!(
            "{package} stores {} in chunks, which baud can't import yet. Re-export it as one file.",
            f.href
        )));
    }
    if let Some(declared) = f.size
        && declared != size
    {
        return Err(crate::local(format!(
            "{} is {size} bytes, but {package} says {declared}; it looks damaged or incomplete. Download or export it again.",
            f.href
        )));
    }
    let disk = parsed
        .disk_formats
        .iter()
        .find(|(file_id, _)| *file_id == f.id);
    let disk_kind = match disk {
        None => None,
        Some((_, format)) if f.compression.is_some() => Some(kind_of_format(format)),
        Some((_, format)) => {
            let mut head = [0u8; 512];
            src.read_upto(offset, &mut head[..size.min(512) as usize])?;
            let declared = kind_of_format(format);
            Some(match crate::probe::sniff(&head).0 {
                // A VMDK of either kind starts with its header: a file without one (and no
                // VMDK descriptor) is raw, whatever some exporters write as every disk's format.
                ImageKind::Raw
                    if matches!(declared, ImageKind::Vmdk(_))
                        && !head.starts_with(crate::disk::vmdk::DESCRIPTOR_START) =>
                {
                    ImageKind::Raw
                }
                ImageKind::Raw => declared,
                kind => kind,
            })
        }
    };
    Ok(PackageFile {
        id: f.id.clone(),
        href: f.href.clone(),
        path,
        offset,
        size,
        disk_kind,
        compression: f.compression,
    })
}

fn kind_of_format(format: &str) -> ImageKind {
    let f = format.to_ascii_lowercase();
    if f.contains("vmdk") {
        ImageKind::Vmdk(if f.contains("streamoptimized") {
            VmdkVariant::StreamOptimized
        } else {
            VmdkVariant::Sparse
        })
    } else if f.contains("qcow") {
        ImageKind::Qcow2
    } else if f.contains("vhdx") {
        ImageKind::Vhdx
    } else if f.contains("vhd") {
        ImageKind::Vhd
    } else {
        ImageKind::Raw
    }
}

/// UTF-8 text, without a byte order mark.
fn text(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b);
    s.strip_prefix('\u{feff}').unwrap_or(&s).to_owned()
}

/// A `File` of the `References` section.
#[derive(Debug)]
struct FileRef {
    id: String,
    href: String,
    size: Option<u64>,
    compression: Option<Compression>,
    chunked: bool,
}

#[derive(Debug)]
struct Parsed {
    files: Vec<FileRef>,
    disks: Vec<PackageDisk>,
    /// `(file id, ovf:format)` of each disk backed by a file.
    disk_formats: Vec<(String, String)>,
    appliance: Appliance,
}

fn parse(xml: &str) -> std::result::Result<Parsed, String> {
    let root = crate::xml::parse(xml, OVF_DEPTH)?;
    let env = root.child("Envelope").ok_or("it has no Envelope element")?;
    let mut files = Vec::new();
    for f in env.children("References").flat_map(|r| r.children("File")) {
        let compression = match f.attr("compression") {
            None | Some("identity") => None,
            Some("gzip") => Some(Compression::Gzip),
            Some(other) => {
                return Err(format!(
                    "file {} uses {other} compression, which OVF doesn't define",
                    f.attr("href").unwrap_or("?")
                ));
            }
        };
        files.push(FileRef {
            id: f.attr("id").ok_or("a File has no id")?.to_owned(),
            href: f.attr("href").ok_or("a File has no href")?.to_owned(),
            size: f.attr("size").and_then(|s| s.trim().parse().ok()),
            compression,
            chunked: f.attr("chunkSize").is_some(),
        });
    }
    let mut disks = Vec::new();
    let mut disk_formats = Vec::new();
    let mut capacities = HashMap::new();
    for d in env.children("DiskSection").flat_map(|s| s.children("Disk")) {
        let id = d.attr("diskId").ok_or("a Disk has no diskId")?.to_owned();
        let capacity: u64 = d
            .attr("capacity")
            .and_then(|c| c.trim().parse().ok())
            .ok_or_else(|| format!("disk {id} has no usable capacity"))?;
        let unit = d
            .attr("capacityAllocationUnits")
            .map_or(Some(1), unit_bytes)
            .ok_or_else(|| format!("disk {id} has unknown capacity units"))?;
        let file_id = d.attr("fileRef").unwrap_or_default().to_owned();
        if !file_id.is_empty() {
            disk_formats.push((
                file_id.clone(),
                d.attr("format").unwrap_or_default().to_owned(),
            ));
        }
        capacities.insert(id, capacity.saturating_mul(unit));
        disks.push(PackageDisk {
            file_id,
            capacity_bytes: capacity.saturating_mul(unit),
        });
    }
    let mut systems = Vec::new();
    let mut name = None;
    collect_systems(env, &mut systems, &mut name);
    let sizes = product::sizes(env);
    let vms: Vec<ApplianceVm> = (systems.into_iter())
        .map(|vs| vm(vs, &capacities, &sizes))
        .collect();
    let name = name.or_else(|| vms.first().map(|v| v.name.clone()));
    Ok(Parsed {
        files,
        disks,
        disk_formats,
        appliance: Appliance {
            name,
            vms,
            sizes,
            properties: product::properties(env),
        },
    })
}

/// The `VirtualSystem`s, also inside (nested) collections; the outermost collection's name.
fn collect_systems<'a>(node: &'a Node, out: &mut Vec<&'a Node>, name: &mut Option<String>) {
    for c in &node.children {
        match c.name.as_str() {
            "VirtualSystem" => out.push(c),
            "VirtualSystemCollection" => {
                if name.is_none() {
                    *name = c.text_of("Name").or(c.attr("id")).map(str::to_owned);
                }
                collect_systems(c, out, name);
            }
            _ => {}
        }
    }
}

/// Parses a `VirtualSystem` and its hardware across `sizes` (or a single hardware entry if unsized).
fn vm(vs: &Node, capacities: &HashMap<String, u64>, sizes: &[ApplianceSize]) -> ApplianceVm {
    let mut out = ApplianceVm {
        name: vs
            .text_of("Name")
            .or(vs.attr("id"))
            .unwrap_or("VM")
            .to_owned(),
        ..Default::default()
    };
    let hw = vs.child("VirtualHardwareSection");
    out.hardware = match sizes {
        [] => vec![hardware(hw, capacities, None)],
        _ => (sizes.iter())
            .map(|s| hardware(hw, capacities, Some(&s.id)))
            .collect(),
    };
    if let Some(hw) = hw {
        out.firmware = hw
            .descendants()
            .filter(|c| {
                matches!(c.name.as_str(), "Config" | "ExtraConfig")
                    && c.attr("key") == Some("firmware")
            })
            .find_map(|c| firmware(c.attr("value")?));
    }
    if out.firmware.is_none() {
        // VirtualBox: <vbox:Machine> … <Firmware type="EFI"/>.
        out.firmware = vs
            .descendants()
            .filter(|c| c.name == "Firmware")
            .find_map(|c| firmware(c.attr("type")?));
    }
    if let Some(os) = vs.child("OperatingSystemSection") {
        out.os = os
            .attr("osType")
            .or_else(|| os.text_of("Description"))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }
    out
}

/// Sums the hardware items applicable to `size`, ignoring min/max bound ranges.
fn hardware(
    hw: Option<&Node>,
    capacities: &HashMap<String, u64>,
    size: Option<&str>,
) -> ApplianceHardware {
    let mut out = ApplianceHardware::default();
    let items = hw.map_or(&[][..], |h| &h.children[..]).iter().filter(|c| {
        matches!(c.name.as_str(), "Item" | "EthernetPortItem" | "StorageItem")
            && product::at_size(c, size)
            && !matches!(c.attr("bound"), Some("min" | "max"))
    });
    for item in items {
        let quantity = item
            .text_of("VirtualQuantity")
            .and_then(|q| q.trim().parse::<u64>().ok());
        match item.text_of("ResourceType").map(str::trim) {
            Some("3") => out.cpus = quantity.and_then(|q| u32::try_from(q).ok()),
            Some("4") => {
                let unit = item
                    .text_of("AllocationUnits")
                    .map_or(Some(1 << 20), unit_bytes);
                out.memory_mib = quantity.zip(unit).map(|(q, u)| q.saturating_mul(u) >> 20);
            }
            Some("10") => out.nics += 1,
            Some("17") => {
                // `ovf:/disk/<diskId>`; a disk backed straight by a file has no capacity here.
                let host = item.text_of("HostResource").unwrap_or_default();
                let id = host.trim().rsplit_once("/disk/").map(|(_, id)| id);
                if let Some(bytes) = id.and_then(|id| capacities.get(id)) {
                    out.disk_bytes.push(*bytes);
                }
            }
            _ => {}
        }
    }
    out
}

fn firmware(v: &str) -> Option<Firmware> {
    let v = v.to_ascii_lowercase();
    if v.starts_with("efi") {
        Some(Firmware::Efi)
    } else if v == "bios" {
        Some(Firmware::Bios)
    } else {
        None
    }
}

/// Bytes per unit of an allocation unit: `byte`, `byte * 2^20`, `byte * 10^9`, `MegaBytes`…
fn unit_bytes(s: &str) -> Option<u64> {
    let compact: String = s
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    let mut parts = compact.split('*');
    let mut n: u64 = match parts.next()? {
        "byte" | "bytes" | "" => 1,
        "kilobyte" | "kilobytes" | "kb" | "kib" => 1 << 10,
        "megabyte" | "megabytes" | "mb" | "mib" => 1 << 20,
        "gigabyte" | "gigabytes" | "gb" | "gib" => 1 << 30,
        "terabyte" | "terabytes" | "tb" | "tib" => 1 << 40,
        _ => return None,
    };
    for p in parts {
        let factor = match p.split_once('^') {
            Some((base, exp)) => base.parse::<u64>().ok()?.checked_pow(exp.parse().ok()?)?,
            None => p.parse().ok()?,
        };
        n = n.checked_mul(factor)?;
    }
    Some(n)
}

/// What [`single_disk`] describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SingleDisk<'a> {
    pub vm_name: &'a str,
    pub cpus: u32,
    pub memory_mib: u64,
    /// VMware guest id, e.g. "otherLinux64Guest".
    pub os_type: &'a str,
    pub firmware: Firmware,
    /// The stream-optimized VMDK's file name in the package, its size and its disk's capacity.
    pub disk_href: &'a str,
    pub disk_file_bytes: u64,
    pub capacity_bytes: u64,
    /// A network name for one NIC, or none. The NIC is VMXNET3, or E1000E for Windows guests
    /// (which have no VMXNET3 driver until VMware Tools are installed).
    pub network: Option<&'a str>,
}

/// An OVF 1.0 descriptor for one VM with one disk, as VCD (`uploadVAppTemplate`) and vSphere
/// (`OvfManager.CreateImportSpec`) import it.
///
/// - Hardware version vmx-13 (ESXi 6.5 and later, so every supported vSphere and VCD): new
///   enough for EFI and Secure Boot, old enough not to be refused by an older host or by a
///   VCD provider VDC capped below the newest version.
/// - The disk is on a SCSI controller guests boot from without extra drivers: LSI Logic SAS
///   for Windows (in-box since Vista/2008), LSI Logic parallel for everything else (`mptspi`
///   is in every mainstream Linux kernel).
/// - An IDE CD drive, empty, so an ISO can be inserted later.
/// - `rasd` elements are in the schema's (alphabetical) order, which VCD validates.
pub fn single_disk(spec: &SingleDisk<'_>) -> String {
    let windows = spec.os_type.to_ascii_lowercase().starts_with("win");
    let (controller, nic) = if windows {
        ("lsilogicsas", "E1000e")
    } else {
        ("lsilogic", "VmxNet3")
    };
    let name = escape(spec.vm_name);
    let os = escape(spec.os_type);
    let href = escape(spec.disk_href);
    let (capacity, units) = capacity_units(spec.capacity_bytes);
    let mut x = String::new();
    x.push_str(r#"<?xml version="1.0" encoding="UTF-8"?>
<Envelope xmlns="http://schemas.dmtf.org/ovf/envelope/1" xmlns:cim="http://schemas.dmtf.org/wbem/wscim/1/common" xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1" xmlns:rasd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData" xmlns:vmw="http://www.vmware.com/schema/ovf" xmlns:vssd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_VirtualSystemSettingData" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
"#);
    x.push_str(&format!(
        r#"  <References>
    <File ovf:href="{href}" ovf:id="file1" ovf:size="{size}"/>
  </References>
  <DiskSection>
    <Info>Virtual disk information</Info>
    <Disk ovf:capacity="{capacity}" ovf:capacityAllocationUnits="{units}" ovf:diskId="vmdisk1" ovf:fileRef="file1" ovf:format="{STREAM_OPTIMIZED_FORMAT}"/>
  </DiskSection>
"#,
        size = spec.disk_file_bytes,
    ));
    if let Some(net) = spec.network {
        let net = escape(net);
        x.push_str(&format!(
            r#"  <NetworkSection>
    <Info>The list of logical networks</Info>
    <Network ovf:name="{net}">
      <Description>The {net} network</Description>
    </Network>
  </NetworkSection>
"#
        ));
    }
    x.push_str(&format!(
        r#"  <VirtualSystem ovf:id="{name}">
    <Info>A virtual machine</Info>
    <Name>{name}</Name>
    <OperatingSystemSection ovf:id="1" vmw:osType="{os}">
      <Info>The kind of installed guest operating system</Info>
    </OperatingSystemSection>
    <VirtualHardwareSection>
      <Info>Virtual hardware requirements</Info>
      <System>
        <vssd:ElementName>Virtual Hardware Family</vssd:ElementName>
        <vssd:InstanceID>0</vssd:InstanceID>
        <vssd:VirtualSystemIdentifier>{name}</vssd:VirtualSystemIdentifier>
        <vssd:VirtualSystemType>vmx-13</vssd:VirtualSystemType>
      </System>
      <Item>
        <rasd:AllocationUnits>hertz * 10^6</rasd:AllocationUnits>
        <rasd:Description>Number of Virtual CPUs</rasd:Description>
        <rasd:ElementName>{cpus} virtual CPU(s)</rasd:ElementName>
        <rasd:InstanceID>1</rasd:InstanceID>
        <rasd:ResourceType>3</rasd:ResourceType>
        <rasd:VirtualQuantity>{cpus}</rasd:VirtualQuantity>
      </Item>
      <Item>
        <rasd:AllocationUnits>byte * 2^20</rasd:AllocationUnits>
        <rasd:Description>Memory Size</rasd:Description>
        <rasd:ElementName>{mem}MB of memory</rasd:ElementName>
        <rasd:InstanceID>2</rasd:InstanceID>
        <rasd:ResourceType>4</rasd:ResourceType>
        <rasd:VirtualQuantity>{mem}</rasd:VirtualQuantity>
      </Item>
      <Item>
        <rasd:Address>0</rasd:Address>
        <rasd:Description>SCSI Controller</rasd:Description>
        <rasd:ElementName>SCSI Controller 0</rasd:ElementName>
        <rasd:InstanceID>3</rasd:InstanceID>
        <rasd:ResourceSubType>{controller}</rasd:ResourceSubType>
        <rasd:ResourceType>6</rasd:ResourceType>
      </Item>
      <Item>
        <rasd:Address>0</rasd:Address>
        <rasd:Description>IDE Controller</rasd:Description>
        <rasd:ElementName>IDE Controller 0</rasd:ElementName>
        <rasd:InstanceID>4</rasd:InstanceID>
        <rasd:ResourceType>5</rasd:ResourceType>
      </Item>
      <Item>
        <rasd:AddressOnParent>0</rasd:AddressOnParent>
        <rasd:ElementName>Hard Disk 1</rasd:ElementName>
        <rasd:HostResource>ovf:/disk/vmdisk1</rasd:HostResource>
        <rasd:InstanceID>5</rasd:InstanceID>
        <rasd:Parent>3</rasd:Parent>
        <rasd:ResourceType>17</rasd:ResourceType>
      </Item>
      <Item ovf:required="false">
        <rasd:AddressOnParent>0</rasd:AddressOnParent>
        <rasd:AutomaticAllocation>false</rasd:AutomaticAllocation>
        <rasd:ElementName>CD/DVD Drive 1</rasd:ElementName>
        <rasd:InstanceID>6</rasd:InstanceID>
        <rasd:Parent>4</rasd:Parent>
        <rasd:ResourceSubType>vmware.cdrom.remotepassthrough</rasd:ResourceSubType>
        <rasd:ResourceType>15</rasd:ResourceType>
      </Item>
"#,
        cpus = spec.cpus.max(1),
        mem = spec.memory_mib.max(4),
    ));
    if let Some(net) = spec.network {
        x.push_str(&format!(
            r#"      <Item>
        <rasd:AddressOnParent>7</rasd:AddressOnParent>
        <rasd:AutomaticAllocation>true</rasd:AutomaticAllocation>
        <rasd:Connection>{net}</rasd:Connection>
        <rasd:Description>{nic} ethernet adapter on "{net}"</rasd:Description>
        <rasd:ElementName>Network adapter 1</rasd:ElementName>
        <rasd:InstanceID>7</rasd:InstanceID>
        <rasd:ResourceSubType>{nic}</rasd:ResourceSubType>
        <rasd:ResourceType>10</rasd:ResourceType>
      </Item>
"#,
            net = escape(net),
        ));
    }
    let fw = match spec.firmware {
        Firmware::Efi => "efi",
        Firmware::Bios => "bios",
    };
    x.push_str(&format!(
        r#"      <vmw:Config ovf:required="false" vmw:key="firmware" vmw:value="{fw}"/>
    </VirtualHardwareSection>
  </VirtualSystem>
</Envelope>
"#
    ));
    x
}

/// A capacity in the largest whole binary unit, as VMware's own exports write it.
fn capacity_units(bytes: u64) -> (u64, &'static str) {
    if bytes > 0 && bytes.is_multiple_of(1 << 30) {
        (bytes >> 30, "byte * 2^30")
    } else if bytes > 0 && bytes.is_multiple_of(1 << 20) {
        (bytes >> 20, "byte * 2^20")
    } else {
        (bytes, "byte")
    }
}

#[cfg(test)]
mod tests;
