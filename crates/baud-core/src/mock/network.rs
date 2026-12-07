//! The demo provider's network adapters: a few made-up NICs per VM on Cloud Director–style
//! networks, editable on your own VMs with the same rules [`NetworkConfig::check`] applies.

use super::{MockProvider, refuse_unowned};
use crate::error::{Error, Result};
use crate::ids::ObjectRef;
use crate::network::{
    IpMode, NetworkChoice, NetworkConfig, Networking, Nic, NicChange, NicRules, NicSpec,
};
use crate::task::{Change, ChangeHint, TaskHandle};
use crate::vm::{PowerState, VmSummary};

impl MockProvider {
    /// How many times [`Networking::nics`] was called.
    pub fn nic_reads(&self) -> u32 {
        self.lock().nic_reads
    }
}

/// What the task of every change says it did.
pub const OPERATION: &str = "Edit network";

/// Networks in the VM's vApp, then ones in its VDC that could be added.
const ATTACHED: [(&str, &str); 2] = [
    ("vCloud_Internet", "Bridged to vCloud_Internet"),
    ("lab-isolated", "Isolated"),
];
const OTHERS: [&str; 3] = ["Blue_Team", "Lessons", "Red_Team"];
const ADAPTERS: [&str; 3] = ["VMXNET3", "E1000E", "E1000"];

fn mac(vm: &ObjectRef, n: usize) -> String {
    let h = vm
        .id
        .as_str()
        .bytes()
        .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
    format!(
        "00:50:56:01:{:02x}:{:02x}",
        (h >> 8) as u8,
        (h as u8).wrapping_add(n as u8)
    )
}

fn rules(vm: &VmSummary) -> NicRules {
    if vm.owned_by_me == Some(false) {
        return NicRules::read_only("Owned by someone else");
    }
    NicRules {
        editable: true,
        read_only_reason: None,
        can_add: true,
        max_nics: 10,
        ip_modes: IpMode::ALL.to_vec(),
        adapters: ADAPTERS.iter().map(|a| (*a).to_owned()).collect(),
        adapter_change: false,
        adapter_while_on: false,
        add_while_on: true,
        remove_while_on: false,
    }
}

/// One adapter per VM on the lab network, plus a second on an isolated network for
/// ubuntu-26 and pfsense-edge (with a third, unplugged, on pfsense-edge).
fn demo_config(vm: &VmSummary) -> NetworkConfig {
    let r = &vm.r#ref;
    let nic = |n: usize, net: Option<&str>, mode, ip: Option<String>, adapter: &str| Nic {
        id: n.to_string(),
        name: format!("NIC {n}"),
        network: net.map(Into::into),
        connected: net.is_some(),
        ip_mode: Some(mode),
        ip,
        mac: Some(mac(r, n)),
        adapter: Some(adapter.into()),
        primary: n == 0,
    };
    let guest_ip = vm.ips.first().map(|ip| ip.to_string());
    let adapter = if vm
        .guest_os
        .as_deref()
        .is_some_and(|os| os.starts_with("Windows"))
    {
        "E1000E"
    } else {
        "VMXNET3"
    };
    let mut nics = vec![nic(
        0,
        Some("vCloud_Internet"),
        IpMode::Dhcp,
        guest_ip,
        adapter,
    )];
    match r.id.as_str() {
        "vm-ubuntu-26" => nics.push(nic(
            1,
            Some("lab-isolated"),
            IpMode::Manual,
            Some("10.10.0.26".into()),
            "VMXNET3",
        )),
        "vm-pfsense" => {
            nics.push(nic(
                1,
                Some("lab-isolated"),
                IpMode::Manual,
                Some("10.10.0.1".into()),
                "VMXNET3",
            ));
            nics.push(nic(2, None, IpMode::None, None, "E1000E"));
        }
        "vm-pve-test" => {
            nics[0] = nic(
                0,
                Some("Lessons"),
                IpMode::Pool,
                Some("192.168.1.2".into()),
                "VMXNET3",
            )
        }
        _ => {}
    }
    NetworkConfig {
        nics,
        rules: rules(vm),
    }
}

/// The new adapter (or the changed one), with an address for the modes that hand one out.
fn apply_spec(nic: &mut Nic, spec: &NicSpec, n: usize) {
    nic.network = spec.network.clone();
    nic.connected = spec.connected;
    let mode_changed = nic.ip_mode != Some(spec.ip_mode);
    nic.ip_mode = Some(spec.ip_mode);
    nic.ip = match spec.ip_mode {
        IpMode::Manual => spec.ip.as_deref().map(|ip| ip.trim().to_owned()),
        IpMode::Pool if mode_changed || nic.ip.is_none() => Some(format!("192.168.1.{}", 10 + n)),
        IpMode::None => None,
        _ if mode_changed => None,
        _ => nic.ip.clone(),
    };
    if let Some(a) = &spec.adapter {
        nic.adapter = Some(a.clone());
    }
}

#[async_trait::async_trait]
impl Networking for MockProvider {
    async fn nics(&self, vm: &ObjectRef) -> Result<NetworkConfig> {
        let summary = self.find(vm)?;
        self.reply(super::Call::Nics, Some(vm), || {
            let mut inner = self.lock();
            inner.nic_reads += 1;
            let config = inner
                .network
                .entry(vm.clone())
                .or_insert_with(|| demo_config(&summary));
            config.rules = rules(&summary);
            Ok(config.clone())
        })
        .await
    }

    async fn networks(&self, vm: &ObjectRef) -> Result<Vec<NetworkChoice>> {
        self.find(vm)?;
        let attached = ATTACHED.iter().map(|(n, d)| NetworkChoice {
            name: (*n).into(),
            detail: Some((*d).into()),
            attached: true,
        });
        let others = OTHERS.iter().map(|n| NetworkChoice {
            name: (*n).into(),
            detail: Some("Org network".into()),
            attached: false,
        });
        Ok(attached.chain(others).collect())
    }

    async fn apply(&self, vm: &ObjectRef, change: &NicChange) -> Result<TaskHandle> {
        let ctx = || Self::ctx("edit network");
        let summary = self.find(vm)?;
        refuse_unowned(&summary, "edit network")?;
        if summary.power == PowerState::Suspended {
            return Err(Error::InvalidState {
                message: "Resume or power off the VM first".into(),
                ctx: ctx(),
            });
        }
        let mut inner = self.lock();
        let config = inner
            .network
            .entry(vm.clone())
            .or_insert_with(|| demo_config(&summary));
        if let Some(p) = config
            .check(change, summary.power == PowerState::On)
            .into_iter()
            .next()
        {
            return Err(Error::InvalidState {
                message: p.message,
                ctx: ctx(),
            });
        }
        let known = |net: &Option<String>| {
            net.as_deref()
                .is_none_or(|n| ATTACHED.iter().any(|(a, _)| *a == n) || OTHERS.contains(&n))
        };
        let primary = match change {
            NicChange::Update { nic, spec } => {
                if !known(&spec.network) {
                    return Err(Error::NotFound { ctx: ctx() });
                }
                let n = config
                    .nics
                    .iter()
                    .position(|x| &x.id == nic)
                    .ok_or(Error::NotFound { ctx: ctx() })?;
                apply_spec(&mut config.nics[n], spec, n);
                spec.primary.then(|| nic.clone())
            }
            NicChange::Add(spec) => {
                if !known(&spec.network) {
                    return Err(Error::NotFound { ctx: ctx() });
                }
                let n = config
                    .nics
                    .iter()
                    .filter_map(|x| x.id.parse::<usize>().ok())
                    .max()
                    .map_or(0, |m| m + 1);
                let mut nic = Nic {
                    id: n.to_string(),
                    name: format!("NIC {n}"),
                    network: None,
                    connected: false,
                    ip_mode: None,
                    ip: None,
                    mac: Some(mac(vm, n)),
                    adapter: Some(ADAPTERS[0].into()),
                    primary: false,
                };
                apply_spec(&mut nic, spec, n);
                let id = nic.id.clone();
                config.nics.push(nic);
                (spec.primary || config.nics.len() == 1).then_some(id)
            }
            NicChange::Remove { nic } => {
                config.nics.retain(|x| &x.id != nic);
                let has_primary = config.nics.iter().any(|x| x.primary);
                config
                    .nics
                    .first()
                    .filter(|_| !has_primary)
                    .map(|x| x.id.clone())
            }
        };
        if let Some(p) = primary {
            for n in &mut config.nics {
                n.primary = n.id == p;
            }
        }
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Summary(Box::new(summary.clone())),
        };
        let info = Self::finish(&mut inner, vm, &summary.name, OPERATION, change);
        Ok(TaskHandle { info })
    }
}
