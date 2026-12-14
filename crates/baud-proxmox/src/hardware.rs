//! Reads and updates QEMU guest hardware via `/nodes/{node}/qemu/{vmid}/config`.
//!
//! - Reads `sockets`, `cores`, `memory`, `ostype`, and non-CD/DVD disks (`ide`/`sata`/`scsi`/`virtio`).
//! - Writes config changes via `POST …/config` (with `digest` to prevent stale overwrites),
//!   then grows disks via `PUT …/resize`.
//!
//! Proxmox queues live config changes until the next reboot, so baud requires the guest to be
//! powered off before applying non-disk hardware edits. Hardware virtualization follows the
//! `host` CPU type, and new disks / video memory are not exposed here.

use std::collections::HashMap;

use baud_core::tuning::TASK_POLL;
use baud_core::{
    Error, Hardware, HardwareChange, HardwareConfig, HardwareLimits, ObjectRef, PowerState, Result,
    TaskHandle, TaskState, VirtualDisk, fit_cores_per_socket,
};
use futures::StreamExt as _;
use reqwest::Method;
use serde_json::Value;

use crate::convert::{self, GuestType, ctx};
use crate::node::on_node;
use crate::{Inner, ProxmoxProvider};

type Config = HashMap<String, Value>;

pub(crate) const OPERATION: &str = "Edit hardware";

/// Why a new or existing guest can't be given hardware virtualization here.
pub(crate) const NO_NESTED: &str = "Proxmox VE has no hardware virtualization setting. A \
     guest gets it from the CPU type \"host\", which baud doesn't set.";

/// Proxmox's own limits; the node's size has the last word.
const LIMITS: HardwareLimits = HardwareLimits {
    max_cpus: 512,
    max_memory_mib: 4 * 1024 * 1024,
    memory_step_mib: 1,
    max_disk_mib: 64 * 1024 * 1024,
    can_add_disk: false,
    video_memory_mib: &[],
    guest_os: Vec::new(),
};

const DISK_BUSES: [&str; 4] = ["ide", "sata", "scsi", "virtio"];

fn text<'a>(cfg: &'a Config, key: &str) -> Option<&'a str> {
    cfg.get(key).and_then(Value::as_str)
}

/// A number Proxmox writes as one, as a string, or as `current=…` in a property string.
fn number(cfg: &Config, key: &str) -> Option<u64> {
    match cfg.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => {
            let first = s.split(',').next()?;
            first.strip_prefix("current=").unwrap_or(first).parse().ok()
        }
        _ => None,
    }
}

/// The guest's disks in bus order: `(key, storage, size)`.
fn disks(cfg: &Config) -> Vec<(String, String, u64)> {
    let mut out: Vec<(String, String, u64)> = cfg
        .iter()
        .filter_map(|(key, v)| {
            let (bus, n) = key.split_at(key.find(|c: char| c.is_ascii_digit())?);
            if !DISK_BUSES.contains(&bus) || !n.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let v = v.as_str()?;
            if v.split(',').any(|kv| kv == "media=cdrom") {
                return None;
            }
            let mib = crate::provision::disk_size(v)?.div_ceil(1 << 20);
            let storage = v.split(':').next().unwrap_or_default().to_owned();
            Some((key.clone(), storage, mib))
        })
        .collect();
    out.sort_by_key(|(key, ..)| {
        let at = key.find(|c: char| c.is_ascii_digit()).unwrap_or(0);
        let bus = DISK_BUSES.iter().position(|b| *b == &key[..at]);
        (bus, key[at..].parse::<u32>().unwrap_or(0))
    });
    out
}

/// The hardware in a QEMU guest's config.
pub(crate) fn config(cfg: &Config) -> HardwareConfig {
    let (sockets, cores) = (number(cfg, "sockets"), number(cfg, "cores"));
    let cores = cores.unwrap_or(1).max(1) as u32;
    let disks = disks(cfg)
        .into_iter()
        .enumerate()
        .map(|(i, (key, storage, size_mib))| VirtualDisk {
            name: format!("Hard disk {}", i + 1),
            slot: Some(key.clone()),
            id: key,
            size_mib,
            storage_policy: Some(storage).filter(|s| !s.is_empty()),
            can_grow: true,
            grows_while_on: true,
        })
        .collect();
    HardwareConfig {
        cpus: sockets.unwrap_or(1).max(1) as u32 * cores,
        cores_per_socket: Some(cores),
        memory_mib: number(cfg, "memory").unwrap_or(512),
        disks,
        cpu_hot_add: false,
        memory_hot_add: false,
        video_memory_mib: None,
        guest_os: Some(text(cfg, "ostype").unwrap_or("other").to_owned()),
        nested_virtualization: None,
        limits: HardwareLimits {
            guest_os: crate::provision::guest_os(),
            ..LIMITS
        },
    }
}

/// The `POST …/config` fields for `change` (checked and trimmed), with the digest read; empty
/// when only disks grow.
pub(crate) fn form(
    cfg: &Config,
    now: &HardwareConfig,
    change: &HardwareChange,
) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if let Some(cpus) = change.cpus {
        let cores = fit_cores_per_socket(cpus, now.cores_per_socket.unwrap_or(1));
        out.push(("sockets", (cpus / cores).to_string()));
        out.push(("cores", cores.to_string()));
    }
    if let Some(mib) = change.memory_mib {
        out.push(("memory", mib.to_string()));
    }
    if let Some(os) = &change.guest_os {
        out.push(("ostype", os.clone()));
    }
    if let (false, Some(d)) = (out.is_empty(), text(cfg, "digest")) {
        out.push(("digest", d.to_owned()));
    }
    out
}

impl Inner {
    /// Waits for the task a reply names, when it names one; fails as the task does.
    async fn finish(&self, data: &Value) -> Result<()> {
        let Some(upid) = data.as_str() else {
            return Ok(());
        };
        let mut polls = baud_core::poll_until_done(|| self.task_status(upid), TASK_POLL);
        while let Some(info) = polls.next().await {
            let info = info?;
            match info.state {
                TaskState::Succeeded => return Ok(()),
                s if s.is_terminal() => {
                    return Err(Error::TaskFailed {
                        task: info.r#ref,
                        message: (info.error.map(|e| e.message))
                            .unwrap_or_else(|| "Proxmox VE gave no reason".into()),
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl ProxmoxProvider {
    /// The guest's path, config and power state; QEMU guests only.
    async fn hardware_config(
        &self,
        vm: &ObjectRef,
        op: &'static str,
    ) -> Result<(String, Config, PowerState)> {
        on_node(&self.inner, vm, |at| async move {
            if at.t != GuestType::Qemu {
                return Err(Error::Unsupported {
                    what: "hardware of containers",
                });
            }
            let path = format!("{}/config", at.path());
            let (cfg, status) = futures::join!(
                self.inner.client.get::<Config>(&path, op),
                self.inner.status(&at)
            );
            let state = match status {
                Ok(s) => convert::power_state(
                    s.status.as_deref(),
                    s.qmpstatus.as_deref(),
                    s.lock.as_deref(),
                ),
                Err(_) => self.inner.cached_state(vm).0,
            };
            Ok((at.path(), cfg?, state))
        })
        .await
    }
}

#[async_trait::async_trait]
impl Hardware for ProxmoxProvider {
    async fn get(&self, vm: &ObjectRef) -> Result<HardwareConfig> {
        Ok(config(
            &self.hardware_config(vm, "get vm hardware").await?.1,
        ))
    }

    /// Re-fetches the guest before validating so rules check against current state.
    async fn apply(&self, vm: &ObjectRef, change: &HardwareChange) -> Result<TaskHandle> {
        let op = "edit hardware";
        let (path, cfg, state) = self.hardware_config(vm, op).await?;
        let now = config(&cfg);
        let change = now.trim(change);
        if change.nested_virtualization.is_some() {
            return Err(Error::Invalid {
                message: NO_NESTED.into(),
                ctx: ctx(op),
            });
        }
        if let Some(p) = now
            .check(&change, state == PowerState::On)
            .into_iter()
            .next()
        {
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
        let client = &self.inner.client;
        let form = form(&cfg, &now, &change);
        // Each step waits for the one before it: Proxmox locks the guest while one runs.
        let mut last = None;
        if !form.is_empty() {
            let at = format!("{path}/config");
            last = Some(client.call(Method::POST, &at, &form, op).await?);
        }
        for (disk, mib) in &change.grow_disks {
            if let Some(data) = &last {
                self.inner.finish(data).await?;
            }
            let resize = [("disk", disk.clone()), ("size", format!("{mib}M"))];
            let at = format!("{path}/resize");
            last = Some(client.call(Method::PUT, &at, &resize, op).await?);
        }
        let data = last.unwrap_or(Value::Null);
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

    /// A guest as `GET …/config` gives it (PVE 8.4): CPUs from sockets × cores, disks in bus
    /// order without the CD/DVD drive, and the form for a change keeps the socket layout.
    #[test]
    fn reads_a_guest_and_writes_only_what_changes() {
        let c = cfg(json!({
            "sockets": 2, "cores": 2, "memory": "4096", "ostype": "l26",
            "scsi1": "local-lvm:vm-101-disk-1,size=512M",
            "ide2": "local:iso/debian.iso,media=cdrom,size=600M",
            "scsi0": "local-lvm:vm-101-disk-0,iothread=1,size=32G",
            "sata0": "nfs:101/vm-101-disk-2.qcow2,size=1T",
            "digest": "abc"
        }));
        let h = config(&c);
        assert_eq!(
            (h.cpus, h.cores_per_socket, h.memory_mib),
            (4, Some(2), 4096)
        );
        assert_eq!(h.guest_os.as_deref(), Some("l26"));
        assert_eq!(h.nested_virtualization, None, "not a switch on Proxmox");
        let disks: Vec<_> = (h.disks.iter())
            .map(|d| (d.id.as_str(), d.size_mib, d.storage_policy.as_deref()))
            .collect();
        assert_eq!(
            disks,
            [
                ("sata0", 1 << 20, Some("nfs")),
                ("scsi0", 32768, Some("local-lvm")),
                ("scsi1", 512, Some("local-lvm")),
            ]
        );
        let change = HardwareChange {
            cpus: Some(6),
            guest_os: Some("win11".into()),
            ..Default::default()
        };
        assert_eq!(
            form(&c, &h, &change),
            [
                ("sockets", "3".to_owned()),
                ("cores", "2".to_owned()),
                ("ostype", "win11".to_owned()),
                ("digest", "abc".to_owned()),
            ]
        );
        let grow = HardwareChange {
            grow_disks: vec![("scsi1".into(), 1024)],
            ..Default::default()
        };
        assert!(
            form(&c, &h, &grow).is_empty(),
            "a disk grows with its own call"
        );
        // A config from a newer version writes memory as a property string.
        assert_eq!(
            config(&cfg(json!({"memory": "current=2048"}))).memory_mib,
            2048
        );
    }
}
