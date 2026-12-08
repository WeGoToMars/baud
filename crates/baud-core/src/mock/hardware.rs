//! The demo provider's hardware: made up from each VM's summary the first time it's read.

use std::time::SystemTime;

use crate::error::{Error, Result};
use crate::hardware::{Hardware, HardwareChange, HardwareConfig, HardwareLimits, VirtualDisk};
use crate::ids::ObjectRef;
use crate::task::{Change, ChangeHint, TaskHandle};
use crate::vm::{PowerState, VmSummary};

use super::provisioning::{guest_id, guest_label, guest_os};
use super::{Call, MockProvider, reconfigure_verdict, refuse};

/// Made-up hardware matching a demo VM's summary: one disk the size of its storage (two for
/// `pve-test`), hot-add only on `agentbox`, and no hardware virtualization.
pub(super) fn demo_hardware(vm: &VmSummary) -> HardwareConfig {
    let cpus = vm.cpus.unwrap_or(1);
    let total = vm.storage_bytes.map_or(16 * 1024, |b| b >> 20);
    let disks = if vm.r#ref.id.as_str() == "vm-pve-test" {
        vec![disk(1, total / 2), disk(2, total / 2)]
    } else {
        vec![disk(1, total)]
    };
    let hot = vm.r#ref.id.as_str() == "vm-agentbox";
    HardwareConfig {
        cpus,
        cores_per_socket: Some(1),
        memory_mib: vm.memory_mib.unwrap_or(1024),
        disks,
        cpu_hot_add: hot,
        memory_hot_add: hot,
        video_memory_mib: None,
        guest_os: Some(guest_id(vm.guest_os.as_deref()).into()),
        nested_virtualization: Some(false),
        limits: HardwareLimits {
            max_cpus: 32,
            max_memory_mib: 256 * 1024,
            memory_step_mib: 4,
            max_disk_mib: 4 << 20,
            can_add_disk: true,
            video_memory_mib: crate::hardware::VMWARE_VIDEO_MEMORY_MIB,
            guest_os: guest_os(),
        },
    }
}

/// Hard disk `n` (from 1) at SCSI 0:`n - 1`.
fn disk(n: u32, size_mib: u64) -> VirtualDisk {
    VirtualDisk {
        id: format!("{}", 2000 + n - 1),
        name: format!("Hard disk {n}"),
        slot: Some(format!("SCSI 0:{}", n - 1)),
        size_mib,
        storage_policy: Some("Lab storage".into()),
        can_grow: true,
        grows_while_on: true,
    }
}

/// Changes apply at once; the summary follows (CPUs, memory, total storage).
#[async_trait::async_trait]
impl Hardware for MockProvider {
    async fn get(&self, vm: &ObjectRef) -> Result<HardwareConfig> {
        let summary = self.find(vm)?;
        let mut inner = self.lock();
        Ok(inner
            .hardware
            .entry(vm.clone())
            .or_insert_with(|| demo_hardware(&summary))
            .clone())
    }

    async fn apply(&self, vm: &ObjectRef, change: &HardwareChange) -> Result<TaskHandle> {
        self.reply(Call::HardwareApply, Some(vm), || {
            self.apply_hardware(vm, change)
        })
        .await
    }
}

impl MockProvider {
    fn apply_hardware(&self, vm: &ObjectRef, change: &HardwareChange) -> Result<TaskHandle> {
        let ctx = || Self::ctx("edit hardware");
        let summary = self.find(vm)?;
        refuse(reconfigure_verdict(&summary), "edit hardware")?;
        let mut inner = self.lock();
        let config = inner
            .hardware
            .entry(vm.clone())
            .or_insert_with(|| demo_hardware(&summary));
        if let Some(p) = config
            .check(change, summary.power == PowerState::On)
            .first()
        {
            return Err(Error::InvalidState {
                message: p.message.clone(),
                ctx: ctx(),
            });
        }
        let os = (change.guest_os.as_deref())
            .map(|id| guest_label(id, "edit hardware"))
            .transpose()?;
        if let Some(id) = &change.guest_os {
            config.guest_os = Some(id.clone());
        }
        if let Some(on) = change.nested_virtualization {
            config.nested_virtualization = Some(on);
        }
        if let Some(cpus) = change.cpus {
            config.cpus = cpus;
        }
        if let Some(mib) = change.memory_mib {
            config.memory_mib = mib;
        }
        if let Some(mib) = change.video_memory_mib {
            config.video_memory_mib = Some(mib);
        }
        for (id, size) in &change.grow_disks {
            if let Some(d) = config.disks.iter_mut().find(|d| &d.id == id) {
                d.size_mib = *size;
            }
        }
        if let Some(size) = change.add_disk_mib {
            let n = config.disks.len() as u32 + 1;
            config.disks.push(disk(n, size));
        }
        let (cpus, memory, storage) = (
            config.cpus,
            config.memory_mib,
            config.disks.iter().map(|d| d.size_mib << 20).sum(),
        );
        let Some(row) = inner.vms.iter_mut().find(|v| &v.r#ref == vm) else {
            return Err(Error::NotFound { ctx: ctx() });
        };
        row.cpus = Some(cpus);
        row.memory_mib = Some(memory);
        row.storage_bytes = Some(storage);
        if let Some(os) = os {
            row.guest_os = Some(os.into());
        }
        row.fetched_at = SystemTime::now();
        let name = row.name.clone();
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Summary(Box::new(row.clone())),
        };
        let info = Self::finish(&mut inner, vm, &name, "Edit hardware", change);
        Ok(TaskHandle { info })
    }
}
