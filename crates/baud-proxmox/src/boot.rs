//! Boot options of QEMU guests, from `GET /nodes/{node}/qemu/{vmid}/config`:
//!
//! - Firmware: `bios` is `ovmf` (EFI) or `seabios` (BIOS, also when absent).
//! - Boot order: `boot: order=scsi0;ide2;net0`. Only the listed devices boot. The legacy form
//!   (`boot: cdn` with `bootdisk`) and a missing `boot` are read as the devices the config has,
//!   disks, then CD/DVD drives, then network adapters, which is what saving turns them into.
//! - Write: `POST …/config` with `boot=order=…` and the `digest` read, so a change made
//!   meanwhile isn't overwritten. A running guest takes it at its next start (Proxmox keeps it
//!   as a pending change, which `GET …/config` already shows).
//!
//! Proxmox has no boot delay, no "enter setup on next boot", and Secure Boot is part of the
//! EFI disk (`pre-enrolled-keys`), not a switch, so those are `None`. LXC containers have no
//! firmware at all.

use std::collections::HashMap;

use baud_core::{
    Boot, BootChange, BootConfig, BootDevice, BootRules, DenyReason, Error, Firmware, ObjectRef,
    PowerState, Result, TaskHandle, Verdict,
};
use serde_json::Value;

use crate::ProxmoxProvider;
use crate::convert::{GuestType, ctx};
use crate::node::on_node;

type Config = HashMap<String, Value>;

const RULES: BootRules = BootRules {
    max_delay_ms: 0,
    delay_needs_off: false,
    secure_boot_needs_off: false,
    order_needs_off: false,
};
pub(crate) const OPERATION: &str = "Edit boot options";
const DISK_BUSES: [&str; 4] = ["ide", "sata", "scsi", "virtio"];

/// Whether the user may change a guest's boot order: QEMU only, with `VM.Config.Options`.
pub(crate) fn verdict(
    t: GuestType,
    template: bool,
    state: PowerState,
    privs: Option<&[String]>,
) -> Verdict {
    if t != GuestType::Qemu || template {
        return Verdict::Denied(DenyReason::NotSupported);
    }
    if state == PowerState::Transitioning {
        return Verdict::Denied(DenyReason::WrongState {
            hint: "The guest is busy (locked by a running job)",
        });
    }
    match privs {
        None => Verdict::Unknown,
        Some(ps) if ps.iter().any(|p| p == "VM.Config.Options") => Verdict::Allowed,
        Some(_) => Verdict::Denied(DenyReason::NoPermission {
            detail: Some("VM.Config.Options".into()),
        }),
    }
}

fn text(cfg: &Config, key: &str) -> Option<String> {
    cfg.get(key).and_then(|v| v.as_str().map(str::to_owned))
}

/// What a device key holds: `Some("cd")` for a CD/DVD drive, `Some("disk")`, `Some("net")`, or
/// `None` for keys that aren't bootable devices (`scsihw`, `ide2` with nothing usable…).
fn kind(cfg: &Config, key: &str) -> Option<&'static str> {
    let (bus, n) = key.split_at(key.find(|c: char| c.is_ascii_digit())?);
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value = text(cfg, key)?;
    match bus {
        "net" => Some("net"),
        b if DISK_BUSES.contains(&b) => Some(if value.split(',').any(|kv| kv == "media=cdrom") {
            "cd"
        } else {
            "disk"
        }),
        _ => None,
    }
}

fn label(cfg: &Config, key: &str) -> String {
    match kind(cfg, key) {
        Some("cd") => format!("CD/DVD drive ({key})"),
        Some("net") => format!("Network adapter ({key})"),
        _ => format!("Hard disk ({key})"),
    }
}

/// The devices in boot order.
fn order(cfg: &Config) -> Vec<BootDevice> {
    let boot = text(cfg, "boot").unwrap_or_default();
    let keys: Vec<String> = match boot.strip_prefix("order=") {
        Some(list) => list
            .split(';')
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_owned)
            .collect(),
        None => {
            let mut keys: Vec<&String> = cfg.keys().filter(|k| kind(cfg, k).is_some()).collect();
            keys.sort_by_key(|k| {
                let rank = match kind(cfg, k) {
                    Some("disk") => 0,
                    Some("cd") => 1,
                    _ => 2,
                };
                // `bootdisk` first among the disks, as the legacy form meant.
                let preferred = text(cfg, "bootdisk").as_deref() != Some(k.as_str());
                (rank, preferred, (*k).clone())
            });
            keys.into_iter().cloned().collect()
        }
    };
    keys.into_iter()
        .map(|k| BootDevice {
            label: label(cfg, &k),
            id: k,
        })
        .collect()
}

/// The boot options in a QEMU guest's config.
pub(crate) fn config(cfg: &Config) -> BootConfig {
    let firmware = if text(cfg, "bios").as_deref() == Some("ovmf") {
        Firmware::Efi
    } else {
        Firmware::Bios
    };
    BootConfig {
        firmware: Some(firmware),
        secure_boot: None,
        delay_ms: None,
        enter_setup: None,
        order: Some(order(cfg)),
        rules: RULES,
    }
}

/// The form fields for `change`: `boot=order=…` and the digest read with the config.
pub(crate) fn form(cfg: &Config, change: &BootChange) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if let Some(ids) = &change.order {
        out.push(("boot", format!("order={}", ids.join(";"))));
    }
    if let Some(d) = text(cfg, "digest") {
        out.push(("digest", d));
    }
    out
}

impl ProxmoxProvider {
    async fn qemu_config(&self, vm: &ObjectRef, op: &'static str) -> Result<(String, Config)> {
        on_node(&self.inner, vm, |at| async move {
            if at.t != GuestType::Qemu {
                return Err(Error::Unsupported {
                    what: "boot options of containers",
                });
            }
            let path = format!("{}/config", at.path());
            let cfg: Config = self.inner.client.get(&path, op).await?;
            Ok((path, cfg))
        })
        .await
    }
}

#[async_trait::async_trait]
impl Boot for ProxmoxProvider {
    async fn get(&self, vm: &ObjectRef) -> Result<BootConfig> {
        Ok(config(&self.qemu_config(vm, "get boot options").await?.1))
    }

    async fn apply(&self, vm: &ObjectRef, change: &BootChange) -> Result<TaskHandle> {
        let (path, cfg) = self.qemu_config(vm, "edit boot options").await?;
        let current = config(&cfg);
        let change = current.trim(change);
        if let Some(p) = current.check(&change, false).into_iter().next() {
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
        let data = self
            .inner
            .client
            .call(
                reqwest::Method::POST,
                &path,
                &form(&cfg, &change),
                "edit boot options",
            )
            .await?;
        Ok(self.inner.handle(data, OPERATION, self.inner.target(vm)))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn cfg(v: Value) -> Config {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn reads_the_order_with_cd_and_network_and_efi() {
        let c = cfg(json!({
            "bios": "ovmf",
            "boot": "order=ide2;scsi0;net0",
            "ide2": "local:iso/debian.iso,media=cdrom,size=600M",
            "scsi0": "local-lvm:vm-101-disk-0,size=8G",
            "net0": "virtio=BC:24:11:00:00:01,bridge=vmbr0",
            "digest": "abc"
        }));
        let b = config(&c);
        assert_eq!(b.firmware, Some(Firmware::Efi));
        let labels: Vec<String> = b.order.unwrap().into_iter().map(|d| d.label).collect();
        assert_eq!(
            labels,
            [
                "CD/DVD drive (ide2)",
                "Hard disk (scsi0)",
                "Network adapter (net0)"
            ]
        );
        let change = BootChange {
            order: Some(vec!["scsi0".into(), "ide2".into(), "net0".into()]),
            ..Default::default()
        };
        assert_eq!(
            form(&c, &change),
            [
                ("boot", "order=scsi0;ide2;net0".to_owned()),
                ("digest", "abc".to_owned())
            ]
        );
    }
}
