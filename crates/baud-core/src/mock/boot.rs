//! The demo provider's boot options: EFI with Secure Boot on the Windows VM, BIOS on the
//! firewall, EFI elsewhere; no delay; a three-device boot order. Changes apply at once, and the
//! "enter setup" flag clears when the VM powers on, as on vSphere.

use crate::boot::{Boot, BootChange, BootConfig, BootDevice, BootRules, Firmware};
use crate::error::{Error, Result};
use crate::ids::ObjectRef;
use crate::task::{Change, ChangeHint, TaskHandle};
use crate::vm::PowerState;

use super::{Inner, MockProvider, reconfigure_verdict, refuse};

/// The demo's rules: like vSphere, only Secure Boot needs the VM off.
pub const DEMO_BOOT_RULES: BootRules = BootRules {
    max_delay_ms: 10_000,
    delay_needs_off: false,
    secure_boot_needs_off: true,
    order_needs_off: false,
};

fn demo_boot(vm: &ObjectRef) -> BootConfig {
    let id = vm.id.as_str();
    let firmware = if id == "vm-pfsense" {
        Firmware::Bios
    } else {
        Firmware::Efi
    };
    let device = |id: &str, label: &str| BootDevice {
        id: id.into(),
        label: label.into(),
    };
    BootConfig {
        firmware: Some(firmware),
        secure_boot: Some(id == "vm-win11"),
        delay_ms: Some(0),
        enter_setup: Some(false),
        order: Some(vec![
            device("disk-2000", "Hard disk 1"),
            device("cd-3000", "CD/DVD drive"),
            device("net-4000", "Network adapter 1"),
        ]),
        rules: DEMO_BOOT_RULES,
    }
}

/// Called when `vm` powers on: the firmware has taken the "enter setup" flag.
pub(super) fn booted(inner: &mut Inner, vm: &ObjectRef) {
    if let Some(c) = inner.boot.get_mut(vm) {
        c.enter_setup = Some(false);
    }
}

#[async_trait::async_trait]
impl Boot for MockProvider {
    async fn get(&self, vm: &ObjectRef) -> Result<BootConfig> {
        self.reply(super::Call::BootGet, Some(vm), || -> Result<BootConfig> {
            self.find(vm)?;
            Ok(self
                .lock()
                .boot
                .entry(vm.clone())
                .or_insert_with(|| demo_boot(vm))
                .clone())
        })
        .await
    }

    async fn apply(&self, vm: &ObjectRef, change: &BootChange) -> Result<TaskHandle> {
        let ctx = || Self::ctx("edit boot options");
        let summary = self.find(vm)?;
        refuse(reconfigure_verdict(&summary), "edit boot options")?;
        let mut inner = self.lock();
        let config = inner
            .boot
            .entry(vm.clone())
            .or_insert_with(|| demo_boot(vm));
        if let Some(p) = config
            .check(change, summary.power == PowerState::On)
            .first()
        {
            return Err(Error::InvalidState {
                message: p.message.clone(),
                ctx: ctx(),
            });
        }
        if let Some(ms) = change.delay_ms {
            config.delay_ms = Some(ms);
        }
        if let Some(e) = change.enter_setup {
            config.enter_setup = Some(e);
        }
        if let Some(s) = change.secure_boot {
            config.secure_boot = Some(s);
        }
        if let (Some(ids), Some(order)) = (&change.order, config.order.as_mut()) {
            order.sort_by_key(|d| ids.iter().position(|id| id == &d.id));
        }
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Summary(Box::new(summary.clone())),
        };
        let info = Self::finish(&mut inner, vm, &summary.name, "Edit boot options", change);
        Ok(TaskHandle { info })
    }
}
