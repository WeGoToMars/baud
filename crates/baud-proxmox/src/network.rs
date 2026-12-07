//! A guest's network adapters, read-only, from its config (`GET …/{qemu,lxc}/<vmid>/config`).
//!
//! - QEMU: `netN: <model>=<MAC>,bridge=<bridge>[,tag=<vlan>][,link_down=1][,firewall=1]`, with
//!   the address mode from the cloud-init `ipconfigN: ip=dhcp|<cidr>[,gw=…]` when there is one.
//! - LXC: `netN: name=eth0,bridge=…,hwaddr=<MAC>[,ip=dhcp|manual|<cidr>][,tag=…][,link_down=1],type=veth`.
//!
//! The "network" is the bridge, with its VLAN tag. Proxmox has no primary adapter.

use std::collections::HashMap;

use baud_core::{IpMode, NetworkConfig, Networking, Nic, NicRules, ObjectRef, Result};
use serde_json::Value;

use crate::ProxmoxProvider;
use crate::convert::GuestType;
use crate::node::on_node;

/// QEMU's NIC models, which name the key holding the MAC.
const MODELS: [&str; 7] = [
    "virtio", "e1000", "e1000e", "rtl8139", "vmxnet3", "ne2k_pci", "pcnet",
];

fn options(spec: &str) -> Vec<(&str, &str)> {
    spec.split(',')
        .filter_map(|kv| kv.split_once('='))
        .collect()
}

/// The mode and static address in an `ip=` value (`dhcp`, `manual`, `10.0.0.5/24`).
fn ip_setting(ip: Option<&str>) -> (Option<IpMode>, Option<String>) {
    match ip {
        None => (None, None),
        Some("dhcp") => (Some(IpMode::Dhcp), None),
        Some("manual") => (Some(IpMode::None), None),
        Some(cidr) => (
            Some(IpMode::Manual),
            Some(cidr.split('/').next().unwrap_or(cidr).to_owned()),
        ),
    }
}

/// One `netN` value as an adapter.
pub(crate) fn nic(t: GuestType, key: &str, spec: &str, ipconfig: Option<&str>) -> Nic {
    let opts = options(spec);
    let get = |k: &str| opts.iter().find(|(name, _)| *name == k).map(|(_, v)| *v);
    let (adapter, mac) = match t {
        GuestType::Qemu => match opts.iter().find(|(k, _)| MODELS.contains(k)) {
            Some((model, mac)) => (Some((*model).to_owned()), Some((*mac).to_owned())),
            None => (opts.first().map(|(k, _)| (*k).to_owned()), None),
        },
        GuestType::Lxc => (
            get("type").map(str::to_owned),
            get("hwaddr").map(str::to_owned),
        ),
    };
    let ip = match t {
        GuestType::Qemu => ipconfig
            .map(options)
            .and_then(|o| o.iter().find(|(k, _)| *k == "ip").map(|(_, v)| *v)),
        GuestType::Lxc => get("ip"),
    };
    let (ip_mode, ip) = ip_setting(ip);
    let network = get("bridge").map(|b| match get("tag") {
        Some(tag) => format!("{b} · VLAN {tag}"),
        None => b.to_owned(),
    });
    let name = match (t, get("name")) {
        (GuestType::Lxc, Some(n)) => format!("{key} ({n})"),
        _ => key.to_owned(),
    };
    Nic {
        id: key.to_owned(),
        name,
        connected: network.is_some() && get("link_down") != Some("1"),
        network,
        ip_mode,
        ip,
        mac,
        adapter,
        primary: false,
    }
}

/// Every `netN` in a guest's config, by N.
pub(crate) fn nics(t: GuestType, config: &HashMap<String, Value>) -> Vec<Nic> {
    let mut out: Vec<(u32, Nic)> = config
        .iter()
        .filter_map(|(k, v)| {
            let n: u32 = k.strip_prefix("net")?.parse().ok()?;
            let ipconfig = config.get(&format!("ipconfig{n}")).and_then(Value::as_str);
            Some((n, nic(t, k, v.as_str()?, ipconfig)))
        })
        .collect();
    out.sort_by_key(|(n, _)| *n);
    out.into_iter().map(|(_, nic)| nic).collect()
}

#[async_trait::async_trait]
impl Networking for ProxmoxProvider {
    async fn nics(&self, vm: &ObjectRef) -> Result<NetworkConfig> {
        on_node(&self.inner, vm, |at| async move {
            let config: HashMap<String, Value> = self
                .inner
                .client
                .get(&format!("{}/config", at.path()), "get guest config")
                .await?;
            Ok(NetworkConfig {
                nics: nics(at.t, &config),
                rules: NicRules::display_only(),
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vlan_tags_cloud_init_and_containers() {
        let c: HashMap<String, Value> = serde_json::from_value(serde_json::json!({
            "net1": "e1000=BC:24:11:00:00:02,bridge=vmbr1,tag=20,firewall=1",
            "net0": "virtio=BC:24:11:00:00:01,bridge=vmbr0",
            "ipconfig1": "ip=10.20.0.5/24,gw=10.20.0.1",
            "ipconfig0": "ip=dhcp",
            "netx": "ignored",
            "name": "web",
        }))
        .unwrap();
        let n = nics(GuestType::Qemu, &c);
        assert_eq!(
            n.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            ["net0", "net1"]
        );
        assert_eq!((n[0].ip_mode, n[0].connected), (Some(IpMode::Dhcp), true));
        assert_eq!(n[1].network.as_deref(), Some("vmbr1 · VLAN 20"));
        assert_eq!(
            (n[1].ip_mode, n[1].ip.as_deref()),
            (Some(IpMode::Manual), Some("10.20.0.5"))
        );

        let lxc = nic(
            GuestType::Lxc,
            "net0",
            "name=eth0,bridge=vmbr0,hwaddr=BC:24:11:4C:BA:35,ip=dhcp,type=veth",
            None,
        );
        assert_eq!(
            (
                lxc.name.as_str(),
                lxc.adapter.as_deref(),
                lxc.mac.as_deref()
            ),
            ("net0 (eth0)", Some("veth"), Some("BC:24:11:4C:BA:35"))
        );
        assert_eq!(lxc.ip_mode, Some(IpMode::Dhcp));
        let manual = nic(
            GuestType::Lxc,
            "net1",
            "name=eth1,bridge=vmbr0,ip=manual,type=veth",
            None,
        );
        assert_eq!(manual.ip_mode, Some(IpMode::None));
    }
}
