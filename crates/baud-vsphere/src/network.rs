//! A VM's network adapters, read-only: one `RetrievePropertiesEx` of `config.hardware.device`
//! (every `VirtualEthernetCard`: its key, label, MAC, `connectable.connected` and backing) and
//! `guest.net` (what VMware Tools reports per adapter: the network's name and addresses,
//! matched by `deviceConfigId`).
//!
//! The network is the standard backing's `deviceName`; a distributed port group's backing only
//! names its key (its MoRef), so the same read takes the names of the VM's networks. The
//! guest's report is preferred when there is one. vSphere has no IP modes or primary adapter.
//! The fixture is shaped after the vim25 schema, not captured.

use baud_core::{NetworkConfig, Networking, Nic, NicRules, ObjectRef, Result};

use crate::VsphereProvider;
use crate::convert::{self, Props};
use crate::vim::{self, ObjSpec, PropSpec};
use crate::xml::{Node, entity_name};

const PROPS: &[&str] = &["config.hardware.device", "guest.net"];

/// `VirtualVmxnet3` → "VMXNET3", `VirtualE1000e` → "E1000E"; `None` for devices that aren't
/// network adapters.
pub(crate) fn model(xsi: &str) -> Option<String> {
    let m = match xsi {
        "VirtualVmxnet3" => "VMXNET3",
        "VirtualVmxnet3Vrdma" => "VMXNET3 RDMA",
        "VirtualVmxnet2" => "VMXNET2",
        "VirtualVmxnet" => "VMXNET",
        "VirtualE1000e" => "E1000E",
        "VirtualE1000" => "E1000",
        "VirtualPCNet32" => "PCNet32",
        "VirtualSriovEthernetCard" => "SR-IOV",
        _ => return None,
    };
    Some(m.to_owned())
}

/// The adapters in a `RetrievePropertiesEx` reply, in device order.
fn nics_from(resp: &Node) -> Vec<Nic> {
    let (objs, _) = convert::retrieve_result(resp);
    fn prop<'a>(o: &Props<'a>, name: &str) -> Option<&'a Node> {
        o.props
            .iter()
            .find(|(p, _)| *p == name)
            .and_then(|(_, v)| *v)
    }
    let Some(o) = objs.iter().find(|o| o.obj.kind == "VirtualMachine") else {
        return Vec::new();
    };
    let network_name = |key: &str| {
        let net = (objs.iter()).find(|n| n.obj.kind != "VirtualMachine" && n.obj.value == key)?;
        Some(prop(net, "name")?.text.as_str())
    };
    let guest: Vec<&Node> = prop(o, "guest.net")
        .map(|v| v.children.iter().collect())
        .unwrap_or_default();
    prop(o, "config.hardware.device")
        .map(|v| v.children.iter().collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|d| {
            let adapter = model(d.xsi_type()?)?;
            let key = d.text_of("key")?.trim().to_owned();
            let reported = guest
                .iter()
                .find(|g| g.text_of("deviceConfigId").map(str::trim) == Some(key.as_str()));
            let backing = d.child("backing");
            let network = reported
                .and_then(|g| g.text_of("network"))
                .or_else(|| backing.and_then(|b| b.text_of("deviceName")))
                .or_else(|| {
                    backing
                        .and_then(|b| b.path(&["port", "portgroupKey"]))
                        .map(|p| p.text.as_str())
                        .filter(|t| !t.is_empty())
                        .map(|key| network_name(key).unwrap_or(key))
                })
                .or_else(|| backing.and_then(|b| b.text_of("opaqueNetworkId")))
                .map(entity_name);
            // IPv4 first; link-local IPv6 isn't worth a line.
            let mut ips: Vec<&str> = reported
                .map(|g| {
                    g.children("ipAddress")
                        .map(|a| a.text.trim())
                        .filter(|a| !a.starts_with("fe80:"))
                        .collect()
                })
                .unwrap_or_default();
            ips.sort_by_key(|a| a.contains(':'));
            Some(Nic {
                name: d
                    .path(&["deviceInfo", "label"])
                    .map(|l| l.text.clone())
                    .unwrap_or_else(|| format!("Adapter {key}")),
                id: key,
                connected: d
                    .path(&["connectable", "connected"])
                    .and_then(|c| crate::xml::parse_bool(&c.text))
                    .unwrap_or(false),
                network,
                ip_mode: None,
                ip: ips.first().map(|a| (*a).to_owned()),
                mac: d.text_of("macAddress").map(str::to_owned),
                adapter: Some(adapter),
                primary: false,
            })
        })
        .collect()
}

#[async_trait::async_trait]
impl Networking for VsphereProvider {
    async fn nics(&self, vm: &ObjectRef) -> Result<NetworkConfig> {
        let m = crate::vm_moref(vm)?;
        let spec = vim::filter_spec(
            &[
                PropSpec {
                    kind: "VirtualMachine",
                    paths: PROPS,
                },
                PropSpec {
                    kind: "Network",
                    paths: &["name"],
                },
            ],
            &[ObjSpec::One(&m), ObjSpec::Networks(&m)],
        );
        let resp = self.inner.retrieve(&spec, None, "get vm network").await?;
        Ok(NetworkConfig {
            nics: nics_from(&resp),
            rules: NicRules::display_only(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ethernet_cards_with_the_guests_report() {
        let doc = crate::xml::parse(include_str!("../fixtures/vc_nics.xml")).unwrap();
        let resp = doc.path(&["Envelope", "Body"]).unwrap().children[0].clone();
        let n = nics_from(&resp);
        assert_eq!(n.len(), 2, "the IDE controller isn't an adapter");
        assert_eq!(
            (
                n[0].id.as_str(),
                n[0].name.as_str(),
                n[0].adapter.as_deref()
            ),
            ("4000", "Network adapter 1", Some("VMXNET3"))
        );
        assert_eq!(
            (n[0].network.as_deref(), n[0].ip.as_deref(), n[0].connected),
            (Some("VM Network"), Some("10.0.0.42"), true)
        );
        assert_eq!(n[0].mac.as_deref(), Some("00:50:56:aa:bb:01"));
        // A distributed port group without a guest report: its name, unplugged.
        assert_eq!(
            (
                n[1].network.as_deref(),
                n[1].adapter.as_deref(),
                n[1].connected
            ),
            (Some("DC0/DVPG0"), Some("E1000E"), false)
        );
        assert_eq!(n[1].ip, None);
    }
}
