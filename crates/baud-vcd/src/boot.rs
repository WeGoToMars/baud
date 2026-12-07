//! Boot options (API 33.0+ for `bootOptions` on the VM; checked against 39.1).
//!
//! - Read: `GET /api/vApp/vm-<uuid>`. The VM's top-level `bootOptions` holds `bootDelay` (ms),
//!   `enterBIOSSetup`, `efiSecureBootEnabled`, `bootRetryEnabled`, `bootRetryDelay` and
//!   `networkBootProtocol`; its own `link` has `rel: "edit"` to `…/action/bootOptions` only when
//!   the user may change them (a busy VM has no `bootOptions` at all). The firmware is
//!   `VmSpecSection.firmware`: `"bios"` or `"efi"`.
//! - Write: `POST …/action/bootOptions` (a PUT answers 405) with the `bootOptions` object as
//!   read, changed; it answers 202 with a task.
//! - VCD doesn't expose the boot order.
//!
//! Checked on a throwaway VM (39.1): the delay and "enter setup"
//! change while the VM runs; Secure Boot only while it's off (sent while on, the task fails with
//! "Unable to perform this action"); `bootDelay` over 10000 is a 400 ("must be less than or
//! equal to 10000"). After a power-on with "enter setup", the flag still reads set when the
//! power task ends and reads clear a few seconds later. Changing the firmware to EFI depends on
//! the guest OS type (`otherLinux64Guest` can't).

use baud_core::{
    Boot, BootChange, BootConfig, BootRules, Error, Firmware, ObjectRef, PowerState, Result,
    TaskHandle,
};
use serde_json::{Value, json};

use crate::facet::{SPEC_TYPE, has_link, power, section, text};
use crate::model::{Link, TaskJson};
use crate::{VcdProvider, ctx, facet};

const BOOT_TYPE: &str = "application/vnd.vmware.vcloud.bootOptionsSection+json;version=39.1";
/// What a task says it did.
pub(crate) const OPERATION: &str = "Edit boot options";

/// vSphere's own rules, which VCD passes on.
pub(crate) const RULES: BootRules = BootRules {
    // The server's own validation limit.
    max_delay_ms: 10_000,
    delay_needs_off: false,
    secure_boot_needs_off: true,
    order_needs_off: false,
};

/// The links inside the VM's `bootOptions`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct BootLinks {
    #[serde(default)]
    pub link: Vec<Link>,
}

fn firmware(vm: &Value) -> Option<Firmware> {
    match section(vm, SPEC_TYPE)?
        .get("firmware")?
        .as_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "efi" => Some(Firmware::Efi),
        "bios" => Some(Firmware::Bios),
        _ => None,
    }
}

/// Whether the VM's `bootOptions` carry their edit link.
fn editable(vm: &Value) -> bool {
    vm.get("bootOptions").is_some_and(|b| has_link(b, "edit"))
}

/// The boot options in a VM's JSON.
pub(crate) fn config(vm: &Value) -> Result<BootConfig> {
    let boot = vm
        .get("bootOptions")
        .filter(|b| b.is_object())
        .ok_or_else(|| Error::InvalidState {
            message: "The VM is busy; try again in a moment.".into(),
            ctx: ctx("get boot options"),
        })?;
    let firmware = firmware(vm);
    let delay = boot
        .get("bootDelay")
        .and_then(Value::as_u64)
        .map(|d| d.min(u64::from(u32::MAX)) as u32);
    Ok(BootConfig {
        firmware,
        secure_boot: boot.get("efiSecureBootEnabled").and_then(Value::as_bool),
        delay_ms: delay,
        enter_setup: boot.get("enterBIOSSetup").and_then(Value::as_bool),
        order: None,
        rules: RULES,
    })
}

/// The `POST …/action/bootOptions` body: the options as read, minus their links, with
/// `change`'s values. The caller has checked `change`.
pub(crate) fn body(vm: &Value, change: &BootChange) -> Result<Value> {
    let mut boot = vm
        .get("bootOptions")
        .cloned()
        .filter(Value::is_object)
        .ok_or_else(|| Error::Protocol("the VM has no bootOptions".into()))?;
    let obj = boot
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("bootOptions isn't an object".into()))?;
    obj.remove("link");
    obj.remove("href");
    if let Some(ms) = change.delay_ms {
        obj.insert("bootDelay".into(), json!(ms));
    }
    if let Some(e) = change.enter_setup {
        obj.insert("enterBIOSSetup".into(), json!(e));
    }
    if let Some(s) = change.secure_boot {
        obj.insert("efiSecureBootEnabled".into(), json!(s));
    }
    Ok(boot)
}

#[async_trait::async_trait]
impl Boot for VcdProvider {
    async fn get(&self, vm: &ObjectRef) -> Result<BootConfig> {
        config(&self.inner.vm_entity(vm, "get boot options").await?)
    }

    /// Reads the VM again, so the rules are checked against its state now.
    async fn apply(&self, vm: &ObjectRef, change: &BootChange) -> Result<TaskHandle> {
        let json = self.inner.vm_entity(vm, "edit boot options").await?;
        let state = power(&json);
        let what = "change this VM's boot options";
        facet::require(editable(&json), state, false, "edit boot options", what)?;
        let cfg = config(&json)?;
        let change = cfg.trim(change);
        if let Some(p) = cfg
            .check(&change, state == PowerState::On)
            .into_iter()
            .next()
        {
            return Err(Error::InvalidState {
                message: p.message,
                ctx: ctx("edit boot options"),
            });
        }
        if change.is_empty() {
            return Err(Error::Invalid {
                message: "Nothing to change.".into(),
                ctx: ctx("edit boot options"),
            });
        }
        let body = body(&json, &change)?.to_string();
        let path = format!("{}/action/bootOptions", self.inner.vm_path(vm)?);
        let task: TaskJson = self
            .inner
            .client
            .post(&path, Some((BOOT_TYPE, body)), "edit boot options")
            .await?;
        Ok(self.inner.handle(&task, vm, text(&json, "name"), OPERATION))
    }
}
