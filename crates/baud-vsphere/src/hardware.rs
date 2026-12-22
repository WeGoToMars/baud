//! Reads and reconfigures VM hardware via the VIM API.
//!
//! - Read: fetches `config.hardware`, hot-add flags, `guestId`, `nestedHVEnabled`, power state,
//!   snapshots, and host guest OS options from `environmentBrowser`.
//! - Write: sends a single `ReconfigVM_Task` with updated CPU/memory, grown disks, guest OS,
//!   and `nestedHVEnabled`.
//!
//! Guest OS and hardware virtualization edits require the VM to be off; disks with snapshots
//! cannot be grown. Adding new disks and editing video memory are not supported here.

use baud_core::{
    Error, Hardware, HardwareChange, HardwareConfig, HardwareLimits, ObjectRef, Result, TaskHandle,
    VirtualDisk, fit_cores_per_socket,
};

use crate::convert::{self, ctx};
use crate::provision::guests::{self, ConfigOption};
use crate::provision::{FALLBACK_MAX_CPUS, FALLBACK_MAX_MEMORY_MIB};
use crate::vim::{self, ObjSpec, PropSpec};
use crate::xml::{Node, esc};
use crate::{VsphereProvider, vm_moref};

const OPERATION: &str = "Edit hardware";

/// Properties retrieved for the hardware editor.
const PROPS: &[&str] = &[
    "config.hardware",
    "config.cpuHotAddEnabled",
    "config.memoryHotAddEnabled",
    "config.guestId",
    "config.nestedHVEnabled",
    "runtime.powerState",
    "rootSnapshot",
    "environmentBrowser",
];

/// Retrieved `(path, value)` pairs for one object.
type Props<'a> = [(&'a str, Option<&'a Node>)];

fn prop<'a>(props: &Props<'a>, name: &str) -> Option<&'a Node> {
    props.iter().find(|(n, _)| *n == name).and_then(|(_, v)| *v)
}

/// A controller type's bus as people name it.
fn bus(controller: &str) -> &'static str {
    match controller {
        "VirtualIDEController" => "IDE",
        "VirtualAHCIController" => "SATA",
        "VirtualNVMEController" => "NVMe",
        _ => "SCSI",
    }
}

/// The disks among `config.hardware`'s devices, in the order the VM lists them.
fn disks(hw: &Node, snapshots: bool) -> Vec<VirtualDisk> {
    let devices: Vec<&Node> = hw.children("device").collect();
    let controller = |key: Option<i32>| {
        let c = devices
            .iter()
            .find(|d| key.is_some() && d.parse_of::<i32>("key") == key)?;
        Some((
            bus(c.xsi_type()?),
            c.parse_of::<u32>("busNumber").unwrap_or(0),
        ))
    };
    devices
        .iter()
        .filter(|d| d.xsi_type() == Some("VirtualDisk"))
        .filter_map(|d| {
            let id = d.text_of("key")?.trim().to_owned();
            let size_mib = match d.parse_of::<u64>("capacityInBytes") {
                Some(b) => b.div_ceil(1 << 20),
                None => d.parse_of::<u64>("capacityInKB")?.div_ceil(1024),
            };
            let (bus, n) = controller(d.parse_of("controllerKey")).unwrap_or(("Disk", 0));
            let unit = d.parse_of::<u32>("unitNumber").unwrap_or(0);
            // `[datastore1] web/web.vmdk` lives on datastore1.
            let datastore = d.path(&["backing", "fileName"]).and_then(|f| {
                let rest = f.text.trim().strip_prefix('[')?;
                Some(rest.split_once(']')?.0.to_owned())
            });
            Some(VirtualDisk {
                name: d
                    .path(&["deviceInfo", "label"])
                    .map_or_else(|| format!("Disk {id}"), |l| l.text.trim().to_owned()),
                id,
                slot: Some(format!("{bus} {n}:{unit}")),
                size_mib,
                storage_policy: datastore,
                can_grow: !snapshots,
                grows_while_on: matches!(bus, "SCSI" | "NVMe"),
            })
        })
        .collect()
}

/// The hardware in one retrieve of [`PROPS`], with the guest types and limits `opt` gives.
pub(crate) fn config(props: &Props<'_>, opt: &ConfigOption) -> Result<HardwareConfig> {
    let hw = prop(props, "config.hardware")
        .ok_or_else(|| Error::Protocol("the VM has no hardware".into()))?;
    let flag = |name| prop(props, name).and_then(|n| crate::xml::parse_bool(&n.text));
    let snapshots = prop(props, "rootSnapshot").is_some_and(|s| !s.children.is_empty());
    Ok(HardwareConfig {
        cpus: hw.parse_of("numCPU").unwrap_or(1),
        cores_per_socket: hw.parse_of("numCoresPerSocket"),
        memory_mib: hw.parse_of("memoryMB").unwrap_or(0),
        disks: disks(hw, snapshots),
        cpu_hot_add: flag("config.cpuHotAddEnabled").unwrap_or(false),
        memory_hot_add: flag("config.memoryHotAddEnabled").unwrap_or(false),
        video_memory_mib: None,
        guest_os: prop(props, "config.guestId").map(|g| g.text.trim().to_owned()),
        nested_virtualization: Some(flag("config.nestedHVEnabled").unwrap_or(false)),
        limits: HardwareLimits {
            max_cpus: opt.max_cpus.unwrap_or(FALLBACK_MAX_CPUS),
            max_memory_mib: opt.max_memory_mib.unwrap_or(FALLBACK_MAX_MEMORY_MIB),
            memory_step_mib: 4,
            // vSphere's largest virtual disk, 62 TB.
            max_disk_mib: 62 * 1024 * 1024,
            can_add_disk: false,
            video_memory_mib: &[],
            guest_os: guests::guest_list(opt),
        },
    })
}

/// The inside of the `ReconfigVM_Task` spec for `change` (checked and trimmed), in schema
/// order; `hw` is `config.hardware` as read, whose disks grow as they are.
pub(crate) fn reconfig_spec(hw: &Node, now: &HardwareConfig, change: &HardwareChange) -> String {
    let mut s = String::new();
    if let Some(g) = &change.guest_os {
        s += &format!("<guestId>{}</guestId>", esc(g));
    }
    if let Some(cpus) = change.cpus {
        s += &format!("<numCPUs>{cpus}</numCPUs>");
        // Only when it changes: vSphere takes no socket layout while the VM runs, even when
        // CPU hot-add lets the count grow.
        let cores = fit_cores_per_socket(cpus, now.cores_per_socket.unwrap_or(1));
        if now.cores_per_socket != Some(cores) {
            s += &format!("<numCoresPerSocket>{cores}</numCoresPerSocket>");
        }
    }
    if let Some(mib) = change.memory_mib {
        s += &format!("<memoryMB>{mib}</memoryMB>");
    }
    for (id, mib) in &change.grow_disks {
        let disk = hw.children("device").find(|d| {
            d.xsi_type() == Some("VirtualDisk") && d.text_of("key").map(str::trim) == Some(id)
        });
        if let Some(d) = disk {
            s += &crate::provision::spec::disk_edit(d, mib * 1024);
        }
    }
    if let Some(on) = change.nested_virtualization {
        s += &format!("<nestedHVEnabled>{on}</nestedHVEnabled>");
    }
    s
}

impl VsphereProvider {
    /// Fetches [`PROPS`] for `vm`.
    async fn hardware_props(&self, vm: &ObjectRef, op: &'static str) -> Result<Node> {
        let m = vm_moref(vm)?;
        let spec = vim::filter_spec(
            &[PropSpec {
                kind: "VirtualMachine",
                paths: PROPS,
            }],
            &[ObjSpec::One(&m)],
        );
        self.inner.retrieve(&spec, None, op).await
    }
}

/// Extracts the first object's properties from a retrieve response, or returns `NotFound`.
fn first<'a>(resp: &'a Node, op: &'static str) -> Result<Vec<(&'a str, Option<&'a Node>)>> {
    let (objs, _) = convert::retrieve_result(resp);
    let obj = objs.into_iter().next();
    obj.map(|o| o.props).ok_or(Error::NotFound { ctx: ctx(op) })
}

#[async_trait::async_trait]
impl Hardware for VsphereProvider {
    async fn get(&self, vm: &ObjectRef) -> Result<HardwareConfig> {
        let op = "get vm hardware";
        let resp = self.hardware_props(vm, op).await?;
        let props = first(&resp, op)?;
        let browser = prop(&props, "environmentBrowser").and_then(convert::moref);
        let opt = self.inner.config_option(browser.as_ref()).await;
        config(&props, &opt)
    }

    /// Re-fetches the VM so rules validate against current state and host limits.
    async fn apply(&self, vm: &ObjectRef, change: &HardwareChange) -> Result<TaskHandle> {
        let op = "edit hardware";
        self.inner.writable("changing hardware")?;
        let resp = self.hardware_props(vm, op).await?;
        let props = first(&resp, op)?;
        let browser = prop(&props, "environmentBrowser").and_then(convert::moref);
        let now = config(&props, &self.inner.config_option(browser.as_ref()).await)?;
        let change = now.trim(change);
        let on = prop(&props, "runtime.powerState").map(|p| p.text.trim()) == Some("poweredOn");
        if let Some(p) = now.check(&change, on).into_iter().next() {
            return Err(Error::InvalidState {
                message: p.message,
                ctx: ctx(op),
            });
        }
        if change.is_empty() {
            return Err(Error::Invalid {
                message: "Nothing to change.".into(),
                ctx: ctx(op),
            });
        }
        let hw = prop(&props, "config.hardware")
            .ok_or_else(|| Error::Protocol("the VM has no hardware".into()))?;
        let spec = reconfig_spec(hw, &now, &change);
        let resp = (self.inner.client)
            .call(&vim::reconfig_vm(&vm_moref(vm)?, &spec), op)
            .await?;
        self.inner.task_handle(&resp, OPERATION, Some(vm)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xml::response;

    /// A reply for [`PROPS`] in ESXi 8.0.3's shape, trimmed: two CPUs as one socket, a PVSCSI
    /// disk, a SATA disk and a CD drive; a snapshot; hardware virtualization on.
    const REPLY: &str = r#"<?xml version="1.0"?><soapenv:Envelope xmlns:soapenv="http://schemas.xmlsoap.org/soap/envelope/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><soapenv:Body><RetrievePropertiesExResponse xmlns="urn:vim25"><returnval><objects><obj type="VirtualMachine">1</obj>
<propSet><name>config.cpuHotAddEnabled</name><val xsi:type="xsd:boolean">false</val></propSet>
<propSet><name>config.guestId</name><val xsi:type="xsd:string">vmkernel8Guest</val></propSet>
<propSet><name>config.hardware</name><val xsi:type="VirtualHardware"><numCPU>2</numCPU><numCoresPerSocket>2</numCoresPerSocket><memoryMB>8192</memoryMB>
<device xsi:type="ParaVirtualSCSIController"><key>1000</key><deviceInfo><label>SCSI controller 0</label></deviceInfo><busNumber>0</busNumber></device>
<device xsi:type="VirtualAHCIController"><key>15000</key><busNumber>0</busNumber></device>
<device xsi:type="VirtualDisk"><key>2000</key><deviceInfo><label>Hard disk 1</label></deviceInfo><backing xsi:type="VirtualDiskFlatVer2BackingInfo"><fileName>[datastore1] esx/esx.vmdk</fileName><diskMode>persistent</diskMode></backing><controllerKey>1000</controllerKey><unitNumber>0</unitNumber><capacityInKB>33554432</capacityInKB><capacityInBytes>34359738368</capacityInBytes><shares><shares>1000</shares><level>normal</level></shares><storageIOAllocation><limit>-1</limit><shares><shares>1000</shares><level>normal</level></shares><reservation>0</reservation></storageIOAllocation></device>
<device xsi:type="VirtualDisk"><key>16000</key><deviceInfo><label>Hard disk 2</label></deviceInfo><backing xsi:type="VirtualDiskFlatVer2BackingInfo"><fileName>[nfs] esx/esx_1.vmdk</fileName></backing><controllerKey>15000</controllerKey><unitNumber>1</unitNumber><capacityInKB>1048576</capacityInKB></device>
<device xsi:type="VirtualCdrom"><key>16001</key><controllerKey>15000</controllerKey><unitNumber>0</unitNumber></device>
</val></propSet>
<propSet><name>config.memoryHotAddEnabled</name><val xsi:type="xsd:boolean">false</val></propSet>
<propSet><name>config.nestedHVEnabled</name><val xsi:type="xsd:boolean">true</val></propSet>
<propSet><name>environmentBrowser</name><val type="EnvironmentBrowser" xsi:type="ManagedObjectReference">envbrowser-1</val></propSet>
<propSet><name>rootSnapshot</name><val xsi:type="ArrayOfManagedObjectReference"><ManagedObjectReference type="VirtualMachineSnapshot" xsi:type="ManagedObjectReference">1-snapshot-1</ManagedObjectReference></val></propSet>
<propSet><name>runtime.powerState</name><val xsi:type="VirtualMachinePowerState">poweredOff</val></propSet>
</objects></returnval></RetrievePropertiesExResponse></soapenv:Body></soapenv:Envelope>"#;

    #[test]
    fn reads_the_vm_and_sends_only_what_changes() {
        let resp = response(REPLY);
        let props = first(&resp, "test").unwrap();
        let c = config(&props, &ConfigOption::default()).unwrap();
        assert_eq!(
            (c.cpus, c.cores_per_socket, c.memory_mib),
            (2, Some(2), 8192)
        );
        assert_eq!(c.guest_os.as_deref(), Some("vmkernel8Guest"));
        assert_eq!(c.nested_virtualization, Some(true));
        let disks: Vec<_> = (c.disks.iter())
            .map(|d| {
                let slot = d.slot.as_deref().unwrap_or_default();
                (d.id.as_str(), d.name.as_str(), slot, d.size_mib, d.can_grow)
            })
            .collect();
        assert_eq!(
            disks,
            [
                ("2000", "Hard disk 1", "SCSI 0:0", 32768, false),
                ("16000", "Hard disk 2", "SATA 0:1", 1024, false),
            ],
            "a VM with snapshots grows no disk"
        );
        assert_eq!(c.disks[0].storage_policy.as_deref(), Some("datastore1"));

        let change = HardwareChange {
            cpus: Some(3),
            guest_os: Some("otherGuest64".into()),
            nested_virtualization: Some(false),
            grow_disks: vec![("2000".into(), 65536)],
            ..Default::default()
        };
        let hw = prop(&props, "config.hardware").unwrap();
        let spec = reconfig_spec(hw, &c, &change);
        assert!(
            spec.starts_with(
                "<guestId>otherGuest64</guestId><numCPUs>3</numCPUs>\
                 <numCoresPerSocket>1</numCoresPerSocket><deviceChange><operation>edit</operation>"
            ),
            "{spec}"
        );
        assert!(
            spec.contains("<capacityInKB>67108864</capacityInKB>") && !spec.contains("shares"),
            "{spec}"
        );
        assert!(
            spec.contains("<fileName>[datastore1] esx/esx.vmdk</fileName>"),
            "{spec}"
        );
        assert!(
            spec.ends_with("<nestedHVEnabled>false</nestedHVEnabled>"),
            "{spec}"
        );
        // A count the socket layout still fits leaves the layout out, so CPU hot-add works.
        let more = HardwareChange {
            cpus: Some(4),
            ..Default::default()
        };
        assert_eq!(reconfig_spec(hw, &c, &more), "<numCPUs>4</numCPUs>");
    }
}
