//! VM hardware through the VM's `VmSpecSection` (API 32.0+).
//!
//! - Read: `GET /api/vApp/vm-<uuid>` and take its `VmSpecSection` (CPUs, cores per socket,
//!   memory, disks with size, bus and storage policy) and `vmCapabilities` (hot-add).
//! - Write: `POST …/action/reconfigureVm` with a `Vm` holding only that section, marked
//!   `modified`. VCD changes nothing it isn't sent ("Sections not included in the request body
//!   will not be updated"), so CPUs, memory and disks change in one task; a new disk is a
//!   `diskSettings` entry without a `diskId`.
//!
//! - Guest OS type: the section's `osType`, sent the same way. Any id goes: VCD checks it.
//! - Hardware virtualization: the VM's own `nestedHypervisorEnabled`, set by POSTing to its
//!   `action/enableNestedHypervisor` or `…/disableNestedHypervisor` link, which VCD offers only
//!   while the VM is off.
//!
//! - Video memory: Cloud Director shows tenants no video card, so it's VMware's `svga.vramSize`
//!   ExtraConfig (bytes) in the XML `virtualHardwareSection`: read there, and set by PUTting the
//!   section back with the entry. That needs a right most tenant roles lack: VCD answers
//!   `400 Missing right to use ExtraConfig svga.vramSize.`, which becomes a plain refusal.
//!   Without the entry the VM has the default, 4 MiB for VMs made in VCD.
//!
//! Not `virtualHardwareSection/{cpu,memory,disks}`: those are three separate tasks with OVF RASD
//! bodies (bytes in `virtualQuantity`, wrapped `{value: …}` fields), and their `edit` links
//! only exist in the XML form of the VM, while `reconfigureVm` is a plain link in the JSON we
//! already read. Its absence is how VCD says "no right to edit this VM".

use baud_core::{
    Error, GuestOs, Hardware, HardwareChange, HardwareConfig, HardwareLimits, ObjectRef,
    PowerState, Result, TaskHandle, VMWARE_VIDEO_MEMORY_MIB, VirtualDisk, fit_cores_per_socket,
};
use serde_json::{Value, json};

use crate::facet::{SPEC_TYPE, has_link, power, section, text, uint};
use crate::model::TaskJson;
use crate::{VcdProvider, ctx, facet};

/// The link VCD offers when the user may edit the VM.
pub(crate) const RECONFIGURE_REL: &str = "reconfigureVm";
pub(crate) const VM_CONTENT_TYPE: &str = "application/vnd.vmware.vcloud.vm+json;version=39.1";
/// What a task says it did.
pub(crate) const OPERATION: &str = "Edit hardware";

/// VCD defaults that a VDC's policies can narrow; guest OS options are populated on read.
pub(crate) const LIMITS: HardwareLimits = HardwareLimits {
    max_cpus: 128,
    max_memory_mib: 6 * 1024 * 1024,
    memory_step_mib: 4,
    // vSphere's largest virtual disk, 62 TB.
    max_disk_mib: 62 * 1024 * 1024,
    can_add_disk: true,
    video_memory_mib: VMWARE_VIDEO_MEMORY_MIB,
    guest_os: Vec::new(),
};

/// The ExtraConfig key for video memory, in bytes.
pub(crate) const VRAM_KEY: &str = "svga.vramSize";
const HW_SECTION_XML: &str = "application/vnd.vmware.vcloud.virtualHardwareSection+xml";
const XML_ACCEPT: &str = "application/*+xml;version=39.1";
/// What VCD says when the role can't set ExtraConfig, and what we say instead.
const MISSING_RIGHT: &str = "Missing right to use ExtraConfig";
pub(crate) const VIDEO_RIGHT_NEEDED: &str =
    "Your role can't change video memory. It needs the ExtraConfig svga.vramSize right.";

/// Video memory in MiB from the hardware section's `svga.vramSize` (bytes), rounded up.
pub(crate) fn video_memory(section_xml: &str) -> Option<u64> {
    let bytes: u64 = baud_image::ovf::edit::extra_config(section_xml, VRAM_KEY)?
        .trim()
        .parse()
        .ok()?;
    Some(bytes.div_ceil(1024 * 1024))
}

/// The hardware section with video memory set to `mib`.
pub(crate) fn with_video_memory(section_xml: &str, mib: u64) -> Result<String> {
    baud_image::ovf::edit::set_extra_config(section_xml, VRAM_KEY, &(mib * 1024 * 1024).to_string())
}

/// VCD's `adapterType` codes.
fn bus_name(adapter: &str) -> &'static str {
    match adapter {
        "1" => "IDE",
        "2" | "3" | "4" | "5" => "SCSI",
        "6" => "SATA",
        "7" => "NVMe",
        _ => "Disk",
    }
}

/// The disk's adapter code. JSON spells it `{"name": "SCSIPARAVIRTUAL", "value": "5"}`.
fn adapter(d: &Value) -> String {
    let v = d.get("adapterType");
    match v.and_then(|a| a.get("value")).or(v) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// `adapterType` as VCD's JSON writes it, for a disk of kind `code`.
fn adapter_json(code: &str) -> Value {
    let name = match code {
        "1" => "IDE",
        "2" => "BUSLOGIC",
        "3" => "LSILOGIC",
        "4" => "LSILOGICSAS",
        "6" => "SATA",
        "7" => "NVME",
        _ => "SCSIPARAVIRTUAL",
    };
    json!({ "name": name, "value": code })
}

fn slot_key(d: &Value) -> (String, u64, u64) {
    (
        adapter(d),
        uint(d, "busNumber").unwrap_or(0),
        uint(d, "unitNumber").unwrap_or(0),
    )
}

/// Disks in bus order, the order vSphere names them in.
fn disk_settings(spec: &Value) -> Vec<&Value> {
    let mut disks: Vec<&Value> = spec
        .pointer("/diskSection/diskSettings")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    disks.sort_by_key(|d| slot_key(d));
    disks
}

fn name_of(v: Option<&Value>) -> Option<String> {
    text(v?, "name").map(str::to_owned)
}

/// The hardware in a VM's JSON.
pub(crate) fn config(vm: &Value) -> Result<HardwareConfig> {
    let spec = section(vm, SPEC_TYPE)
        .ok_or_else(|| Error::Protocol("the VM has no VmSpecSection".into()))?;
    let cpus = uint(spec, "numCpus")
        .ok_or_else(|| Error::Protocol("VmSpecSection has no numCpus".into()))?;
    let memory = spec
        .pointer("/memoryResourceMb/configured")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| Error::Protocol("VmSpecSection has no memory".into()))?;
    let vm_policy = name_of(vm.get("storageProfile"));
    let disks = disk_settings(spec)
        .into_iter()
        .enumerate()
        .filter_map(|(i, d)| {
            let (adapter, bus, unit) = slot_key(d);
            let own_policy = d.get("overrideVmDefault").and_then(Value::as_bool) == Some(true);
            Some(VirtualDisk {
                id: d.get("diskId")?.as_str()?.to_owned(),
                name: format!("Hard disk {}", i + 1),
                slot: Some(format!("{} {bus}:{unit}", bus_name(&adapter))),
                size_mib: uint(d, "sizeMb")?,
                storage_policy: name_of(d.get("storageProfile"))
                    .filter(|_| own_policy)
                    .or_else(|| vm_policy.clone()),
                can_grow: d.get("resizable").and_then(Value::as_bool) != Some(false),
                grows_while_on: adapter != "1",
            })
        })
        .collect();
    let caps = vm.get("vmCapabilities");
    let flag = |key: &str| {
        caps.and_then(|c| c.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    Ok(HardwareConfig {
        cpus: cpus as u32,
        cores_per_socket: uint(spec, "numCoresPerSocket").map(|c| c as u32),
        memory_mib: memory,
        disks,
        cpu_hot_add: flag("cpuHotAddEnabled"),
        memory_hot_add: flag("memoryHotAddEnabled"),
        // Only in the XML hardware section; `Hardware::get` fills it in.
        video_memory_mib: None,
        guest_os: text(spec, "osType").map(str::to_owned),
        nested_virtualization: Some(
            (vm.get("nestedHypervisorEnabled").and_then(Value::as_bool)).unwrap_or(false),
        ),
        limits: LIMITS,
    })
}

/// A free bus and unit, on `bus` if it has one, of the controller type of adapter `kind`: where
/// no disk or CD/DVD drive in `spec` sits. SCSI's unit 7 is its controller.
fn free_slot(spec: &Value, kind: &str, bus: u64) -> Option<(u64, u64)> {
    let ty = bus_name(kind);
    let drives = spec
        .pointer("/mediaSection/mediaSettings")
        .and_then(Value::as_array);
    let taken: Vec<(u64, u64)> = disk_settings(spec)
        .into_iter()
        .chain(drives.into_iter().flatten())
        .map(slot_key)
        .filter(|(a, ..)| bus_name(a) == ty)
        .map(|(_, b, u)| (b, u))
        .collect();
    let (buses, units) = match ty {
        "IDE" => (2, 2),
        "SCSI" => (4, 16),
        "NVMe" => (4, 15),
        _ => (4, 30),
    };
    std::iter::once(bus)
        .chain(0..buses)
        .flat_map(|b| (0..units).map(move |u| (b, u)))
        .find(|s| !(ty == "SCSI" && s.1 == 7) && !taken.contains(s))
}

/// The `reconfigureVm` body for `change`: the VM's name and its `VmSpecSection` as read,
/// marked modified, with the new values. The caller has checked `change`.
pub(crate) fn reconfigure_body(
    vm: &Value,
    cfg: &HardwareConfig,
    change: &HardwareChange,
) -> Result<Value> {
    let mut spec = section(vm, SPEC_TYPE)
        .cloned()
        .ok_or_else(|| Error::Protocol("the VM has no VmSpecSection".into()))?;
    let obj = spec
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("VmSpecSection isn't an object".into()))?;
    obj.insert("modified".into(), json!(true));
    if let Some(cpus) = change.cpus {
        obj.insert("numCpus".into(), json!(cpus));
        let cps = fit_cores_per_socket(cpus, cfg.cores_per_socket.unwrap_or(1));
        obj.insert("numCoresPerSocket".into(), json!(cps));
    }
    if let Some(mib) = change.memory_mib {
        let mem = obj.entry("memoryResourceMb").or_insert_with(|| json!({}));
        if let Some(m) = mem.as_object_mut() {
            m.insert("configured".into(), json!(mib));
        }
    }
    if let Some(os) = &change.guest_os {
        obj.insert("osType".into(), json!(os));
    }
    let new_disk = match change.add_disk_mib {
        Some(size) => {
            let existing = disk_settings(&spec);
            // Beside the first disk that isn't IDE, so the new one can grow while on.
            let near = existing
                .iter()
                .find(|d| adapter(d) != "1")
                .or(existing.first());
            let (kind, bus) = near
                .map(|d| (adapter(d), slot_key(d).1))
                .unwrap_or_else(|| ("5".into(), 0));
            let (bus, unit) = free_slot(&spec, &kind, bus).ok_or_else(|| Error::Invalid {
                message: "There's no free slot for another disk.".into(),
                ctx: ctx("edit hardware"),
            })?;
            let thin = near
                .and_then(|d| d.get("thinProvisioned"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            // The neighbour's own spelling, which the server just gave us.
            let kind_json = near
                .and_then(|d| d.get("adapterType"))
                .filter(|a| a.is_object())
                .cloned()
                .unwrap_or_else(|| adapter_json(&kind));
            Some(json!({
                "sizeMb": size,
                "unitNumber": unit,
                "busNumber": bus,
                "adapterType": kind_json,
                "thinProvisioned": thin,
                "overrideVmDefault": false,
            }))
        }
        None => None,
    };
    let section = spec
        .as_object_mut()
        .and_then(|o| o.get_mut("diskSection"))
        .and_then(Value::as_object_mut);
    match section {
        Some(section) => {
            let list = section.entry("diskSettings").or_insert_with(|| json!([]));
            let Some(list) = list.as_array_mut() else {
                return Err(Error::Protocol("diskSettings isn't a list".into()));
            };
            for (id, size) in &change.grow_disks {
                let disk = list
                    .iter_mut()
                    .find(|d| d.get("diskId").and_then(Value::as_str) == Some(id.as_str()));
                let Some(disk) = disk.and_then(Value::as_object_mut) else {
                    return Err(Error::Invalid {
                        message: "This disk is gone.".into(),
                        ctx: ctx("edit hardware"),
                    });
                };
                disk.insert("sizeMb".into(), json!(size));
                // Read-only views of the old size.
                disk.remove("virtualQuantity");
                disk.remove("virtualQuantityUnit");
            }
            list.extend(new_disk);
        }
        None if change.grow_disks.is_empty() => {
            if let Some(d) = new_disk {
                spec["diskSection"] = json!({ "diskSettings": [d] });
            }
        }
        None => return Err(Error::Protocol("VmSpecSection has no disks".into())),
    }
    let name = vm.get("name").cloned().unwrap_or(Value::Null);
    Ok(json!({ "name": name, "section": [spec] }))
}

/// The link in the VM JSON `vm` that turns hardware virtualization on (`on`) or off for its
/// guest. A missing link is an error: the VM's power state or the user's rights forbid the
/// change. VCD offers neither link while the VM runs.
pub(crate) fn nested_link(vm: &Value, on: bool) -> Result<String> {
    let action = if on {
        "enableNestedHypervisor"
    } else {
        "disableNestedHypervisor"
    };
    let link = crate::provisioning::action_link(vm, action);
    let what = "change hardware virtualization on this VM";
    facet::require(link.is_some(), power(vm), false, "edit hardware", what)?;
    Ok(link.unwrap_or_default())
}

impl VcdProvider {
    /// Guest OS types supported by the VM's VDC at its hardware version.
    async fn guest_os(&self, vm: &ObjectRef) -> Result<Vec<GuestOs>> {
        let rec = self.inner.record(vm).await?;
        let (Some(vdc), Some(version)) = (rec.vdc, rec.hardware_version) else {
            return Err(Error::Protocol(
                "the VM's record has no VDC or hardware version".into(),
            ));
        };
        let (client, version) = (&self.inner.client, format!("vmx-{version}"));
        let hwv = crate::provisioning::hardware_version(client, &vdc, &version);
        Ok(crate::provisioning::guest_os(&hwv.await?))
    }

    /// The VM's `virtualHardwareSection` as VCD's XML: the only form with ExtraConfig.
    async fn hardware_section_xml(&self, vm: &ObjectRef) -> Result<String> {
        let href = format!("{}/virtualHardwareSection/", self.inner.vm_path(vm)?);
        let (_, body) = self
            .inner
            .client
            .get_bytes(&href, XML_ACCEPT, "get vm hardware section")
            .await?;
        String::from_utf8(body)
            .map_err(|_| Error::Protocol("the hardware section isn't UTF-8".into()))
    }

    /// PUTs the hardware section back with video memory set; returns VCD's task.
    async fn put_video_memory(&self, vm: &ObjectRef, mib: u64) -> Result<TaskJson> {
        let xml = with_video_memory(&self.hardware_section_xml(vm).await?, mib)?;
        let href = format!("{}/virtualHardwareSection/", self.inner.vm_path(vm)?);
        self.inner
            .client
            .put(&href, (HW_SECTION_XML, xml), "edit video memory")
            .await
            .map_err(|e| match e {
                Error::Invalid { message, ctx }
                | Error::Forbidden {
                    detail: Some(message),
                    ctx,
                } if message.contains(MISSING_RIGHT) => Error::Forbidden {
                    detail: Some(VIDEO_RIGHT_NEEDED.into()),
                    ctx,
                },
                e => e,
            })
    }
}

#[async_trait::async_trait]
impl Hardware for VcdProvider {
    async fn get(&self, vm: &ObjectRef) -> Result<HardwareConfig> {
        let mut cfg = config(&self.inner.vm_entity(vm, "get vm hardware").await?)?;
        let (section, types) = futures::join!(self.hardware_section_xml(vm), self.guest_os(vm));
        // Neither is worth failing the editor over. Unknown video memory reads as the default,
        // and without the list the editor hides the guest OS picker.
        cfg.video_memory_mib = section.ok().and_then(|x| video_memory(&x));
        cfg.limits.guest_os = types.unwrap_or_default();
        Ok(cfg)
    }

    /// Re-fetches the VM so rules validate against current state; refuses shrinking disks or
    /// edits that require the VM to be off.
    async fn apply(&self, vm: &ObjectRef, change: &HardwareChange) -> Result<TaskHandle> {
        let json = self.inner.vm_entity(vm, "get vm hardware").await?;
        let editable = has_link(&json, RECONFIGURE_REL);
        let what = "edit this VM's hardware";
        facet::require(editable, power(&json), false, "edit hardware", what)?;
        let mut cfg = config(&json)?;
        if change.video_memory_mib.is_some() {
            cfg.video_memory_mib = video_memory(&self.hardware_section_xml(vm).await?);
        }
        let change = cfg.trim(change);
        if change.guest_os.is_some() {
            cfg.limits.guest_os = self.guest_os(vm).await?;
        }
        if let Some(p) = cfg
            .check(&change, power(&json) == PowerState::On)
            .into_iter()
            .next()
        {
            return Err(Error::InvalidState {
                message: p.message,
                ctx: ctx("edit hardware"),
            });
        }
        if change.is_empty() {
            return Err(Error::Invalid {
                message: "Nothing to change.".into(),
                ctx: ctx("edit hardware"),
            });
        }
        // Video memory goes first. Most roles can't change it, so a refusal leaves everything
        // as it was. The other changes follow in one reconfigure, where VCD checks the guest OS
        // type (it takes any id). Hardware virtualization goes last, as its own action. Its link
        // is checked before anything is sent, and a refusal leaves the setting as it was. Each
        // step waits for the one before, and the last step's task stands for the whole change.
        let nested = (change.nested_virtualization)
            .map(|on| nested_link(&json, on))
            .transpose()?;
        let rest = HardwareChange {
            video_memory_mib: None,
            nested_virtualization: None,
            ..change.clone()
        };
        let mut task: Option<TaskJson> = None;
        if let Some(mib) = change.video_memory_mib {
            task = Some(self.put_video_memory(vm, mib).await?);
        }
        if !rest.is_empty() {
            if let Some(t) = task.take() {
                self.inner.finish(&t).await?;
            }
            let body = reconfigure_body(&json, &cfg, &rest)?.to_string();
            let path = format!("{}/action/reconfigureVm", self.inner.vm_path(vm)?);
            let sent =
                self.inner
                    .client
                    .post(&path, Some((VM_CONTENT_TYPE, body)), "edit hardware");
            task = Some(sent.await?);
        }
        if let Some(href) = nested {
            if let Some(t) = task.take() {
                self.inner.finish(&t).await?;
            }
            task = Some(self.inner.client.post(&href, None, "edit hardware").await?);
        }
        let task = task.ok_or_else(|| Error::Protocol("no step for the change".into()))?;
        Ok(self.inner.handle(&task, vm, text(&json, "name"), OPERATION))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_core::{HardwarePart, SHUT_DOWN_FIRST};

    /// The parts of a real `GET /api/vApp/vm-…` (API 39.1) the editor reads, trimmed.
    fn vm() -> Value {
        json!({
            "name": "web",
            "status": 8,
            "nestedHypervisorEnabled": true,
            "link": [{"rel": "reconfigureVm", "href": "https://vcd.example/api/vApp/vm-1/action/reconfigureVm"}],
            "storageProfile": {"name": "Lab storage", "href": "https://vcd.example/api/vdcStorageProfile/x"},
            "vmCapabilities": {"memoryHotAddEnabled": false, "cpuHotAddEnabled": true},
            "section": [
                {"_type": "OperatingSystemSectionType", "id": 94},
                {
                    "_type": "VmSpecSectionType",
                    "modified": false,
                    "osType": "otherLinux64Guest",
                    "numCpus": 4,
                    "numCoresPerSocket": 2,
                    "memoryResourceMb": {"configured": 4096},
                    "diskSection": {"diskSettings": [
                        {"diskId": "2001", "sizeMb": 2048, "unitNumber": 1, "busNumber": 0, "adapterType": {"name": "SCSIPARAVIRTUAL", "value": "5"},
                         "thinProvisioned": true, "overrideVmDefault": false, "virtualQuantity": 2147483648_u64,
                         "virtualQuantityUnit": "byte", "resizable": true},
                        {"diskId": "2000", "sizeMb": 16384, "unitNumber": 0, "busNumber": 0, "adapterType": {"name": "SCSIPARAVIRTUAL", "value": "5"},
                         "thinProvisioned": true, "overrideVmDefault": true,
                         "storageProfile": {"name": "Fast", "href": "https://vcd.example/api/vdcStorageProfile/y"},
                         "resizable": true},
                        {"diskId": "3000", "sizeMb": 1024, "unitNumber": 0, "busNumber": 0, "adapterType": {"name": "IDE", "value": "1"},
                         "thinProvisioned": false, "resizable": false}
                    ]},
                    "hardwareVersion": {"_type": "HardwareVersionType", "content": "vmx-19"}
                }
            ]
        })
    }

    #[test]
    fn reads_cpus_memory_disks_and_hot_add() {
        let c = config(&vm()).unwrap();
        assert_eq!(
            (c.cpus, c.cores_per_socket, c.memory_mib),
            (4, Some(2), 4096)
        );
        assert!(c.cpu_hot_add && !c.memory_hot_add);
        assert_eq!(
            (c.guest_os.as_deref(), c.nested_virtualization),
            (Some("otherLinux64Guest"), Some(true))
        );
        let disks: Vec<String> = c
            .disks
            .iter()
            .map(|d| {
                let (slot, policy) = (
                    d.slot.as_deref().unwrap_or("?"),
                    d.storage_policy.as_deref().unwrap_or("?"),
                );
                format!(
                    "{} {} {slot} {} {policy} grow={} hot={}",
                    d.id, d.name, d.size_mib, d.can_grow, d.grows_while_on
                )
            })
            .collect();
        assert_eq!(
            disks,
            [
                "3000 Hard disk 1 IDE 0:0 1024 Lab storage grow=false hot=false",
                "2000 Hard disk 2 SCSI 0:0 16384 Fast grow=true hot=true",
                "2001 Hard disk 3 SCSI 0:1 2048 Lab storage grow=true hot=true",
            ]
        );
        assert_eq!(power(&vm()), PowerState::Off);
    }

    #[test]
    fn the_body_changes_only_what_was_asked() {
        let vm = vm();
        let cfg = config(&vm).unwrap();
        let change = HardwareChange {
            cpus: Some(6),
            memory_mib: Some(8192),
            grow_disks: vec![("2001".into(), 4096)],
            add_disk_mib: Some(10240),
            ..Default::default()
        };
        let body = reconfigure_body(&vm, &cfg, &change).unwrap();
        assert_eq!(body["name"], "web");
        let sections = body["section"].as_array().unwrap();
        assert_eq!(sections.len(), 1, "only VmSpecSection is sent");
        let s = &sections[0];
        assert_eq!(
            (s["_type"].as_str(), s["modified"].as_bool()),
            (Some(SPEC_TYPE), Some(true))
        );
        assert_eq!(
            (s["numCpus"].as_u64(), s["numCoresPerSocket"].as_u64()),
            (Some(6), Some(2))
        );
        assert_eq!(s["memoryResourceMb"]["configured"], 8192);
        assert_eq!(
            s["osType"], "otherLinux64Guest",
            "the rest goes back as read"
        );
        let disks = s["diskSection"]["diskSettings"].as_array().unwrap();
        assert_eq!(disks.len(), 4);
        let grown = disks.iter().find(|d| d["diskId"] == "2001").unwrap();
        assert_eq!(grown["sizeMb"], 4096);
        assert!(grown.get("virtualQuantity").is_none());
        let added = disks.iter().find(|d| d.get("diskId").is_none()).unwrap();
        assert_eq!(added["sizeMb"], 10240);
        // SCSI 0:0 and 0:1 are taken; it goes next to them.
        assert_eq!(
            added["adapterType"],
            json!({"name": "SCSIPARAVIRTUAL", "value": "5"})
        );
        assert_eq!(
            (added["busNumber"].as_u64(), added["unitNumber"].as_u64()),
            (Some(0), Some(2))
        );
        // 2 cores per socket fit 6 CPUs; they don't fit 5, which falls back to 1. A guest OS
        // type goes in the same section.
        let odd = reconfigure_body(
            &vm,
            &cfg,
            &HardwareChange {
                cpus: Some(5),
                guest_os: Some("vmkernel8Guest".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(odd["section"][0]["numCoresPerSocket"], 1);
        assert_eq!(odd["section"][0]["osType"], "vmkernel8Guest");
    }

    /// A new disk takes a slot no disk and no CD/DVD drive holds. VCD refuses one on
    /// the drive's slot ("bus number 0 and unit number 1 combination is unavailable"), and an
    /// IDE bus has two units.
    #[test]
    fn a_new_disk_avoids_the_cd_drives_slot() {
        let slot = |adapter: &str, disk: u64, cd: u64| {
            let at = |unit| json!({"busNumber": 0, "unitNumber": unit, "adapterType": {"value": adapter}});
            let mut disk = at(disk);
            disk["diskId"] = json!("16000");
            disk["sizeMb"] = json!(40960);
            let vm = json!({"name": "imported", "status": 8, "section": [{
                "_type": SPEC_TYPE, "numCpus": 2, "memoryResourceMb": {"configured": 4096},
                "mediaSection": {"mediaSettings": [at(cd)]},
                "diskSection": {"diskSettings": [disk]},
            }]});
            let change = HardwareChange {
                add_disk_mib: Some(1024),
                ..Default::default()
            };
            let body = reconfigure_body(&vm, &config(&vm).unwrap(), &change).unwrap();
            let disks = body["section"][0]["diskSection"]["diskSettings"].clone();
            let added = &disks.as_array().unwrap()[1];
            (added["busNumber"].as_u64(), added["unitNumber"].as_u64())
        };
        // A SATA disk at 0:0 and a SATA drive at 0:1, as an OVF from VirtualBox brings them.
        assert_eq!(slot("6", 0, 1), (Some(0), Some(2)));
        assert_eq!(slot("6", 1, 0), (Some(0), Some(2)));
        // IDE 0:0 and 0:1 fill the first IDE bus.
        assert_eq!(slot("1", 0, 1), (Some(1), Some(0)));
    }

    #[test]
    fn running_vms_and_shrinking_are_refused_before_sending() {
        let mut on = vm();
        on["status"] = json!(4);
        let cfg = config(&on).unwrap();
        // Memory hot-add is off on this VM.
        let p = cfg.check(
            &HardwareChange {
                memory_mib: Some(8192),
                ..Default::default()
            },
            power(&on) == PowerState::On,
        );
        assert_eq!(
            (p[0].part.clone(), p[0].message.as_str()),
            (HardwarePart::Memory, SHUT_DOWN_FIRST)
        );
        // The IDE disk can't grow at all (VCD says not resizable).
        let p = cfg.check(
            &HardwareChange {
                grow_disks: vec![("3000".into(), 2048)],
                ..Default::default()
            },
            false,
        );
        assert_eq!(p[0].message, "This disk can't grow right now.");
        let p = cfg.check(
            &HardwareChange {
                grow_disks: vec![("2000".into(), 1024)],
                ..Default::default()
            },
            false,
        );
        assert_eq!(p[0].message, "Disks can only grow.");
    }
}
