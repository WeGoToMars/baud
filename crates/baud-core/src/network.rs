//! A VM's network adapters: which network each one is on, whether it is connected, how it gets
//! its address, and changing, adding or removing one. [`NetworkConfig::check`] holds the rules
//! every platform shares (an IP address only with a manual mode, adapter types and added or
//! removed adapters only while off where the platform says so), so the UI can explain a refusal
//! before anything is sent and providers refuse the same things on their side.

use std::net::IpAddr;

use crate::error::{Error, Result};
use crate::hardware::{Problem, SHUT_DOWN_FIRST};

/// Why an existing adapter's model can't change, where it's set only when the adapter is added.
pub const ADAPTER_FIXED: &str = "The type is set when the adapter is added.";
use crate::ids::ObjectRef;
use crate::task::TaskHandle;

/// How an adapter gets its IP address (VCD's `IpAddressAllocationMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IpMode {
    /// From a DHCP server on the network.
    Dhcp,
    /// The platform picks one from the network's static pool.
    Pool,
    /// The address the user gives.
    Manual,
    /// No address from the platform; the guest may still set one itself.
    None,
}

impl IpMode {
    pub const ALL: [IpMode; 4] = [IpMode::Dhcp, IpMode::Pool, IpMode::Manual, IpMode::None];

    pub fn label(self) -> &'static str {
        match self {
            IpMode::Dhcp => "DHCP",
            IpMode::Pool => "Static pool",
            IpMode::Manual => "Static manual",
            IpMode::None => "None",
        }
    }
}

/// One network adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nic {
    /// The provider's id for the adapter: VCD's connection index (`"0"`), Proxmox's `net0`,
    /// vSphere's device key.
    pub id: String,
    /// What people call it: "NIC 0", "net0", "Network adapter 1".
    pub name: String,
    /// The network it is attached to; `None` when it is on no network.
    pub network: Option<String>,
    /// Whether the virtual cable is plugged in.
    pub connected: bool,
    /// `None` where the platform doesn't manage addresses.
    pub ip_mode: Option<IpMode>,
    /// The address the platform assigned or the guest reported.
    pub ip: Option<String>,
    pub mac: Option<String>,
    /// The virtual adapter's model, e.g. "VMXNET3", "virtio".
    pub adapter: Option<String>,
    /// The adapter the guest's default route and the platform's "the VM's IP" use.
    pub primary: bool,
}

impl Nic {
    /// The adapter as a spec, to start an edit from.
    pub fn spec(&self) -> NicSpec {
        NicSpec {
            network: self.network.clone(),
            connected: self.connected,
            ip_mode: self.ip_mode.unwrap_or(IpMode::None),
            ip: if self.ip_mode == Some(IpMode::Manual) {
                self.ip.clone()
            } else {
                None
            },
            adapter: self.adapter.clone(),
            primary: self.primary,
        }
    }
}

/// What may change about a VM's adapters, and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NicRules {
    /// The user may change adapters at all. `false` makes the list read-only.
    pub editable: bool,
    /// Why not, when `editable` is false, in words for a tooltip. `None` with `editable` false
    /// means the platform only shows adapters, so there's nothing to offer or explain.
    pub read_only_reason: Option<String>,
    /// Adapters can be added and removed.
    pub can_add: bool,
    pub max_nics: u32,
    /// The IP modes the platform accepts, in the order to offer them.
    pub ip_modes: Vec<IpMode>,
    /// Adapter models a new adapter (or a changed one) may have; empty when they can't be chosen.
    pub adapters: Vec<String>,
    /// The model of an existing adapter can change at all. Cloud Director sets it only when the
    /// adapter is added.
    pub adapter_change: bool,
    /// The model of an existing adapter can change while the VM runs.
    pub adapter_while_on: bool,
    pub add_while_on: bool,
    pub remove_while_on: bool,
}

impl NicRules {
    /// Rules for adapters the user may not change, and why.
    pub fn read_only(reason: impl Into<String>) -> Self {
        Self {
            read_only_reason: Some(reason.into()),
            ..Self::display_only()
        }
    }

    /// Rules for a platform where baud only shows adapters.
    pub fn display_only() -> Self {
        Self {
            editable: false,
            read_only_reason: None,
            can_add: false,
            max_nics: 0,
            ip_modes: Vec::new(),
            adapters: Vec::new(),
            adapter_change: false,
            adapter_while_on: false,
            add_while_on: false,
            remove_while_on: false,
        }
    }
}

/// A VM's adapters, in index order, and what may change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkConfig {
    pub nics: Vec<Nic>,
    pub rules: NicRules,
}

/// A network an adapter may be attached to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkChoice {
    pub name: String,
    /// What it is, e.g. "Bridged to vCloud_Internet", "Isolated", "Org network".
    pub detail: Option<String>,
    /// Already part of the VM's group (VCD vApp). Picking one that isn't adds it first.
    pub attached: bool,
}

/// One adapter's settings, for a change or a new adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NicSpec {
    /// `None` puts the adapter on no network.
    pub network: Option<String>,
    pub connected: bool,
    pub ip_mode: IpMode,
    /// Only for [`IpMode::Manual`].
    pub ip: Option<String>,
    /// `None` keeps the current model (or takes the platform's default for a new adapter).
    pub adapter: Option<String>,
    /// Make this the primary adapter. `false` never takes the role away; another adapter has
    /// to take it.
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NicChange {
    Update { nic: String, spec: NicSpec },
    Add(NicSpec),
    Remove { nic: String },
}

/// Which part of a change a [`Problem`] is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NicField {
    /// The change as a whole: not allowed here, or the adapter is gone.
    Change,
    Network,
    Ip,
    Adapter,
}

impl NetworkConfig {
    pub fn nic(&self, id: &str) -> Option<&Nic> {
        self.nics.iter().find(|n| n.id == id)
    }

    /// Whether `change` would leave everything as it is.
    pub fn is_noop(&self, change: &NicChange) -> bool {
        match change {
            NicChange::Update { nic, spec } => self.nic(nic).is_some_and(|n| {
                let now = n.spec();
                // An unchanged model may be spelled `None`; a primary can't be "unset".
                now.network == spec.network
                    && now.connected == spec.connected
                    && now.ip_mode == spec.ip_mode
                    && (spec.ip_mode != IpMode::Manual
                        || now.ip.as_deref().map(str::trim) == spec.ip.as_deref().map(str::trim))
                    && spec
                        .adapter
                        .as_ref()
                        .is_none_or(|a| Some(a) == now.adapter.as_ref())
                    && (!spec.primary || now.primary)
            }),
            _ => false,
        }
    }

    /// Everything wrong with `change` for this VM, given whether it is running. Empty means it
    /// may be sent.
    pub fn check(&self, change: &NicChange, powered_on: bool) -> Vec<Problem<NicField>> {
        let mut out = Vec::new();
        let mut problem = |part, message: &str| {
            out.push(Problem {
                part,
                message: message.into(),
            })
        };
        let r = &self.rules;
        if !r.editable {
            let why = r
                .read_only_reason
                .as_deref()
                .unwrap_or("Network adapters can't be changed here.");
            problem(NicField::Change, why);
            return out;
        }
        let spec = match change {
            NicChange::Update { nic, spec } => {
                let Some(n) = self.nic(nic) else {
                    problem(NicField::Change, "This adapter is gone.");
                    return out;
                };
                let new_model = spec
                    .adapter
                    .as_ref()
                    .filter(|a| Some(*a) != n.adapter.as_ref());
                if let Some(a) = new_model {
                    if !r.adapters.contains(a) {
                        problem(NicField::Adapter, "Pick one of the listed adapter types.");
                    } else if !r.adapter_change {
                        problem(NicField::Adapter, ADAPTER_FIXED);
                    } else if powered_on && !r.adapter_while_on {
                        problem(NicField::Adapter, SHUT_DOWN_FIRST);
                    }
                }
                spec
            }
            NicChange::Add(spec) => {
                if !r.can_add {
                    problem(NicField::Change, "Adding adapters isn't supported here.");
                } else if self.nics.len() as u32 >= r.max_nics {
                    problem(NicField::Change, "This VM has as many adapters as it can.");
                } else if powered_on && !r.add_while_on {
                    problem(NicField::Change, SHUT_DOWN_FIRST);
                }
                if let Some(a) = &spec.adapter
                    && !r.adapters.contains(a)
                {
                    problem(NicField::Adapter, "Pick one of the listed adapter types.");
                }
                spec
            }
            NicChange::Remove { nic } => {
                if !r.can_add {
                    problem(NicField::Change, "Removing adapters isn't supported here.");
                } else if self.nic(nic).is_none() {
                    problem(NicField::Change, "This adapter is gone.");
                } else if powered_on && !r.remove_while_on {
                    problem(NicField::Change, SHUT_DOWN_FIRST);
                }
                return out;
            }
        };
        if !r.ip_modes.contains(&spec.ip_mode) {
            problem(NicField::Ip, "Pick one of the listed IP modes.");
        } else if spec.network.is_none() && spec.ip_mode != IpMode::None {
            problem(
                NicField::Ip,
                "Without a network, the adapter can't get an address.",
            );
        } else if spec.ip_mode == IpMode::Manual {
            match spec.ip.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                None => problem(NicField::Ip, "Enter an IP address."),
                Some(ip) if ip.parse::<IpAddr>().is_err() => {
                    problem(NicField::Ip, "That isn't an IP address.")
                }
                Some(_) => {}
            }
        }
        out
    }
}

fn unsupported() -> Error {
    Error::Unsupported {
        what: "changing network adapters",
    }
}

/// Reading and changing a VM's network adapters.
#[async_trait::async_trait]
pub trait Networking: Send + Sync {
    /// The VM's adapters and what may change about them.
    async fn nics(&self, vm: &ObjectRef) -> Result<NetworkConfig>;

    /// The networks an adapter of `vm` may be put on, attached ones first, each sorted by name.
    async fn networks(&self, vm: &ObjectRef) -> Result<Vec<NetworkChoice>> {
        let _ = vm;
        Err(unsupported())
    }

    /// Applies `change`, refusing what [`NetworkConfig::check`] refuses for the VM's current
    /// state before asking the server.
    async fn apply(&self, vm: &ObjectRef, change: &NicChange) -> Result<TaskHandle> {
        let _ = (vm, change);
        Err(unsupported())
    }
}
