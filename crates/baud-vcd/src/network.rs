//! A VM's network adapters through its `NetworkConnectionSection` (built for API 39.1).
//!
//! - Read: `GET /api/vApp/vm-<uuid>/networkConnectionSection/`, the `NetworkConnectionSection`:
//!   one `networkConnection` per adapter (`networkConnectionIndex`, `network`, `isConnected`,
//!   `ipAddressAllocationMode` DHCP/POOL/MANUAL/NONE, `ipAddress`, `macAddress`,
//!   `networkAdapterType`) and `primaryNetworkConnectionIndex`. The section carries an `edit`
//!   link only when the user may change it. An adapter on no network names the network `none`.
//! - Write: `PUT …/networkConnectionSection/` with the whole section as read, changed; VCD
//!   answers 202 with a task. Changes, additions and removals are all this one call.
//! - Networks: an adapter joins one of its vApp's networks (the vApp's `networkConfigSection`).
//!   The VDC's `availableNetworks` lists the org networks; picking one the vApp doesn't have
//!   first adds it to the vApp as a bridged network (`PUT …/networkConfigSection/` with the
//!   existing networks plus the new one), waits for that task, then changes the adapter.
//!   Org networks already bridged into the vApp under another name aren't offered again.
//!   The vApp itself (up to 700 KB) is never read, and the VDC (about 90 KB) only to list the
//!   org networks or to add one.
//!
//! - Power (checked live on a throwaway VM): adding an adapter works while the VM runs; removing
//!   one fails as a hot reconfigure ("Unable to perform this action"), and an existing adapter's
//!   type can't change even when the VM is off ("Cannot change network adapter type of existing
//!   virtual machine"), so the type is chosen only when adding.
//!
//! Lab facts (VCD 10.6, a tenant role): org networks can't be opened by this
//! role (403) but the VDC lists them; IP addresses mostly come from DHCP outside VCD, and a
//! guest-reported address can appear even with mode `NONE`.

use baud_core::{
    Error, IpMode, NetworkChoice, NetworkConfig, Networking, Nic, NicChange, NicRules, NicSpec,
    ObjectRef, PowerState, Result, TaskHandle,
};
use serde_json::{Value, json};

use crate::facet::{has_link, parent_vapp, power, section, text, uint};
use crate::model::TaskJson;
use crate::{VcdProvider, ctx};

const SECTION_TYPE: &str = "NetworkConnectionSectionType";
const SECTION_CONTENT_TYPE: &str =
    "application/vnd.vmware.vcloud.networkConnectionSection+json;version=39.1";
const CONFIG_CONTENT_TYPE: &str =
    "application/vnd.vmware.vcloud.networkConfigSection+json;version=39.1";
/// What a task says it did.
pub(crate) const OPERATION: &str = "Edit network";
/// The network VCD names for an adapter that is on none.
const NO_NETWORK: &str = "none";
/// The adapter models offered; VCD knows more (PCNet32, VMXNET2, SR-IOV, …) that modern
/// guests don't want.
const ADAPTERS: [&str; 3] = ["VMXNET3", "E1000E", "E1000"];
/// vSphere's limit per VM.
const MAX_NICS: u32 = 10;

fn index(c: &Value) -> Option<u64> {
    uint(c, "networkConnectionIndex")
}

fn mode(code: &str) -> Option<IpMode> {
    match code {
        "DHCP" => Some(IpMode::Dhcp),
        "POOL" => Some(IpMode::Pool),
        "MANUAL" => Some(IpMode::Manual),
        "NONE" => Some(IpMode::None),
        _ => None,
    }
}

fn mode_code(m: IpMode) -> &'static str {
    match m {
        IpMode::Dhcp => "DHCP",
        IpMode::Pool => "POOL",
        IpMode::Manual => "MANUAL",
        IpMode::None => "NONE",
    }
}

/// The adapters in a `NetworkConnectionSection`, in index order.
pub(crate) fn nics(section: &Value) -> Vec<Nic> {
    let primary = section
        .get("primaryNetworkConnectionIndex")
        .and_then(Value::as_u64);
    let mut out: Vec<(u64, Nic)> = section
        .get("networkConnection")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let i = index(c)?;
            Some((
                i,
                Nic {
                    id: i.to_string(),
                    name: format!("NIC {i}"),
                    network: text(c, "network")
                        .filter(|n| !n.eq_ignore_ascii_case(NO_NETWORK))
                        .map(str::to_owned),
                    connected: c
                        .get("isConnected")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    ip_mode: text(c, "ipAddressAllocationMode").and_then(mode),
                    ip: text(c, "ipAddress").map(str::to_owned),
                    mac: text(c, "macAddress").map(str::to_owned),
                    adapter: text(c, "networkAdapterType").map(str::to_owned),
                    primary: primary == Some(i),
                },
            ))
        })
        .collect();
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, n)| n).collect()
}

/// The rules for a section; `edit` is whether it carries an edit link.
fn rules(edit: bool) -> NicRules {
    if !edit {
        return NicRules::read_only("You don't have permission to change this VM's network");
    }
    NicRules {
        editable: true,
        read_only_reason: None,
        can_add: true,
        max_nics: MAX_NICS,
        ip_modes: IpMode::ALL.to_vec(),
        adapters: ADAPTERS.iter().map(|a| (*a).to_owned()).collect(),
        adapter_change: false,
        adapter_while_on: false,
        add_while_on: true,
        remove_while_on: false,
    }
}

/// The adapters in a `NetworkConnectionSection`.
pub(crate) fn config(section: &Value) -> NetworkConfig {
    NetworkConfig {
        nics: nics(section),
        rules: rules(has_link(section, "edit")),
    }
}

/// One of a vApp's networks: its name, what it is, and the org network it bridges to.
struct VappNetwork {
    name: String,
    detail: Option<String>,
    parent: Option<String>,
}

/// The networks in a vApp's `networkConfigSection`.
fn vapp_networks(section: &Value) -> Vec<VappNetwork> {
    section
        .get("networkConfig")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|n| {
            let name = text(n, "networkName")
                .filter(|n| !n.eq_ignore_ascii_case(NO_NETWORK))?
                .to_owned();
            let conf = n.get("configuration");
            let parent = conf
                .and_then(|c| c.get("parentNetwork"))
                .and_then(|p| text(p, "name"))
                .map(str::to_owned);
            let detail = match (conf.and_then(|c| text(c, "fenceMode")), &parent) {
                (Some("bridged"), Some(p)) => Some(format!("Bridged to {p}")),
                (Some("natRouted"), Some(p)) => Some(format!("Routed to {p}")),
                (Some("isolated"), _) => Some("Isolated".to_owned()),
                (Some(other), _) => Some(other.to_owned()),
                (None, _) => None,
            };
            Some(VappNetwork {
                name,
                detail,
                parent,
            })
        })
        .collect()
}

/// The VDC's org networks: name and href.
fn org_networks(vdc: &Value) -> Vec<(String, String)> {
    vdc.pointer("/availableNetworks/network")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|n| Some((text(n, "name")?.to_owned(), text(n, "href")?.to_owned())))
        .collect()
}

/// The vApp's networks (its `networkConfigSection`), then the VDC's org networks it could add
/// (`vdc` may be missing when the user can't read it).
pub(crate) fn choices(vapp: &Value, vdc: Option<&Value>) -> Vec<NetworkChoice> {
    let mut attached = vapp_networks(vapp);
    attached.sort_by_cached_key(|n| n.name.to_lowercase());
    let taken = |name: &str| {
        attached
            .iter()
            .any(|n| n.name == name || n.parent.as_deref() == Some(name))
    };
    let mut others: Vec<String> = vdc
        .map(org_networks)
        .unwrap_or_default()
        .into_iter()
        .map(|(n, _)| n)
        .filter(|n| !taken(n))
        .collect();
    others.sort_by_cached_key(|n| n.to_lowercase());
    others.dedup();
    let others: Vec<NetworkChoice> = others
        .into_iter()
        .map(|name| NetworkChoice {
            name,
            detail: Some("Org network".into()),
            attached: false,
        })
        .collect();
    attached
        .into_iter()
        .map(|n| NetworkChoice {
            name: n.name,
            detail: n.detail,
            attached: true,
        })
        .chain(others)
        .collect()
}

/// The `networkConfigSection` body that adds the org network `href` (named `name`) to the vApp
/// as a bridged network, keeping the networks it has.
pub(crate) fn join_body(mut section: Value, name: &str, href: &str) -> Result<Value> {
    let obj = section
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("networkConfigSection isn't an object".into()))?;
    let list = obj.entry("networkConfig").or_insert_with(|| json!([]));
    if list.is_null() {
        *list = json!([]);
    }
    let list = list
        .as_array_mut()
        .ok_or_else(|| Error::Protocol("networkConfig isn't a list".into()))?;
    list.push(json!({
        "networkName": name,
        "description": "",
        "isDeployed": false,
        "configuration": {
            "parentNetwork": { "href": href, "name": name },
            "fenceMode": "bridged",
            "retainNetInfoAcrossDeployments": false,
        },
    }));
    Ok(section)
}

/// Writes `spec` into one `networkConnection`. `was` is the adapter's mode before, so a pool
/// address survives edits that don't touch the mode.
fn write_spec(c: &mut serde_json::Map<String, Value>, spec: &NicSpec, was: Option<IpMode>) {
    let network = spec.network.as_deref().unwrap_or(NO_NETWORK);
    c.insert("network".into(), json!(network));
    c.insert(
        "isConnected".into(),
        json!(spec.connected && spec.network.is_some()),
    );
    c.insert(
        "ipAddressAllocationMode".into(),
        json!(mode_code(spec.ip_mode)),
    );
    let ip = match spec.ip_mode {
        IpMode::Manual => spec
            .ip
            .as_deref()
            .map(|ip| json!(ip.trim()))
            .unwrap_or(Value::Null),
        IpMode::Pool if was == Some(IpMode::Pool) => {
            c.get("ipAddress").cloned().unwrap_or(Value::Null)
        }
        _ => Value::Null,
    };
    c.insert("ipAddress".into(), ip);
    if let Some(a) = &spec.adapter {
        c.insert("networkAdapterType".into(), json!(a));
    }
}

/// The section as read, with `change` made. The caller has checked `change`.
pub(crate) fn section_body(mut section: Value, change: &NicChange) -> Result<Value> {
    let bad = |what: &str| Error::Protocol(format!("networkConnectionSection: {what}"));
    let obj = section
        .as_object_mut()
        .ok_or_else(|| bad("not an object"))?;
    let primary_was = obj
        .get("primaryNetworkConnectionIndex")
        .and_then(Value::as_u64);
    let list = obj.entry("networkConnection").or_insert_with(|| json!([]));
    if list.is_null() {
        *list = json!([]);
    }
    let list = list
        .as_array_mut()
        .ok_or_else(|| bad("networkConnection isn't a list"))?;
    let gone = || Error::Invalid {
        message: "This adapter is gone.".into(),
        ctx: ctx("edit network"),
    };
    let parse = |id: &str| id.parse::<u64>().map_err(|_| gone());
    let primary = match change {
        NicChange::Update { nic, spec } => {
            let i = parse(nic)?;
            let c = list
                .iter_mut()
                .find(|c| index(c) == Some(i))
                .and_then(Value::as_object_mut)
                .ok_or_else(gone)?;
            let was = c
                .get("ipAddressAllocationMode")
                .and_then(Value::as_str)
                .and_then(mode);
            write_spec(c, spec, was);
            if spec.primary { Some(Some(i)) } else { None }
        }
        NicChange::Add(spec) => {
            let used: Vec<u64> = list.iter().filter_map(index).collect();
            let i = (0..u64::from(MAX_NICS))
                .find(|i| !used.contains(i))
                .ok_or_else(|| Error::Invalid {
                    message: "This VM has as many adapters as it can.".into(),
                    ctx: ctx("edit network"),
                })?;
            let mut c = serde_json::Map::new();
            c.insert("networkConnectionIndex".into(), json!(i));
            c.insert("needsCustomization".into(), json!(false));
            c.insert("networkAdapterType".into(), json!(ADAPTERS[0]));
            write_spec(&mut c, spec, None);
            list.push(Value::Object(c));
            if spec.primary || primary_was.is_none() {
                Some(Some(i))
            } else {
                None
            }
        }
        NicChange::Remove { nic } => {
            let i = parse(nic)?;
            let before = list.len();
            list.retain(|c| index(c) != Some(i));
            if list.len() == before {
                return Err(gone());
            }
            // The first adapter left takes over the primary role.
            if primary_was == Some(i) {
                Some(list.iter().filter_map(index).min())
            } else {
                None
            }
        }
    };
    if let Some(p) = primary {
        obj.insert(
            "primaryNetworkConnectionIndex".into(),
            p.map_or(Value::Null, |p| json!(p)),
        );
    }
    Ok(section)
}

/// `…/networkConfigSection/` of the vApp at `vapp`.
fn config_path(vapp: &str) -> String {
    format!("{}/networkConfigSection/", vapp.trim_end_matches('/'))
}

impl VcdProvider {
    /// The VDC of `vm`, when the user may read it.
    async fn vdc_of(&self, vm: &ObjectRef, op: &'static str) -> Result<Option<Value>> {
        Ok(match self.inner.record(vm).await?.vdc {
            Some(href) => self.inner.client.get(&href, op).await.ok(),
            None => None,
        })
    }

    /// Adds the org network `name` to the VM's vApp unless the vApp has a network of that name.
    async fn join_network(&self, vm: &ObjectRef, vm_json: &Value, name: &str) -> Result<()> {
        let op = "edit network";
        let vapp =
            parent_vapp(vm_json).ok_or_else(|| Error::Protocol("the VM names no vApp".into()))?;
        let path = config_path(&vapp);
        let section: Value = self.inner.client.get(&path, "get vapp networks").await?;
        if vapp_networks(&section).iter().any(|n| n.name == name) {
            return Ok(());
        }
        let vdc = self.vdc_of(vm, op).await?;
        let Some((_, href)) = vdc
            .as_ref()
            .map(org_networks)
            .unwrap_or_default()
            .into_iter()
            .find(|(n, _)| n == name)
        else {
            return Err(Error::Invalid {
                message: format!("There's no network named {name} here."),
                ctx: ctx(op),
            });
        };
        self.add_network(&path, section, name, &href).await
    }

    /// Adds the org network `name` at `href` to the vApp networks `section`, read from `path`.
    async fn add_network(&self, path: &str, section: Value, name: &str, href: &str) -> Result<()> {
        let body = join_body(section, name, href)?.to_string();
        let task: TaskJson = self
            .inner
            .client
            .put(path, (CONFIG_CONTENT_TYPE, body), "edit network")
            .await?;
        self.inner.finish(&task).await.map_err(|e| match e {
            Error::TaskFailed { task, message } => {
                let message = format!("Couldn't add {name} to the vApp. {message}");
                Error::TaskFailed { task, message }
            }
            e => e,
        })
    }

    /// The network of the vApp at `vapp` that a new VM's adapter on the org network `name`
    /// (at `href`) joins: the vApp's network of that name or on it, else the org network,
    /// added to the vApp first as [`Networking::apply`] does. The vApp's other networks stay.
    pub(crate) async fn vapp_network(&self, vapp: &str, name: &str, href: &str) -> Result<String> {
        let path = config_path(vapp);
        let section: Value = self.inner.client.get(&path, "get vapp networks").await?;
        let nets = vapp_networks(&section);
        let named = nets.iter().find(|n| n.name == name);
        let on = || nets.iter().find(|n| n.parent.as_deref() == Some(name));
        if let Some(n) = named.or_else(on) {
            return Ok(n.name.clone());
        }
        self.add_network(&path, section, name, href).await?;
        Ok(name.to_owned())
    }
}

#[async_trait::async_trait]
impl Networking for VcdProvider {
    async fn nics(&self, vm: &ObjectRef) -> Result<NetworkConfig> {
        let path = format!("{}/networkConnectionSection/", self.inner.vm_path(vm)?);
        Ok(config(
            &self.inner.client.get(&path, "get vm network").await?,
        ))
    }

    async fn networks(&self, vm: &ObjectRef) -> Result<Vec<NetworkChoice>> {
        let op = "get vapp networks";
        let vapp = self.inner.vapp_path_for(vm).await?;
        let section: Value = self.inner.client.get(&config_path(&vapp), op).await?;
        Ok(choices(&section, self.vdc_of(vm, op).await?.as_ref()))
    }

    /// Reads the VM again, so the rules are checked against its state now, not when the
    /// dialog opened.
    async fn apply(&self, vm: &ObjectRef, change: &NicChange) -> Result<TaskHandle> {
        let op = "edit network";
        let json = self.inner.vm_entity(vm, "get vm network").await?;
        let cfg = config(
            section(&json, SECTION_TYPE)
                .ok_or_else(|| Error::Protocol("the VM has no NetworkConnectionSection".into()))?,
        );
        let power = power(&json);
        if matches!(power, PowerState::Suspended | PowerState::Transitioning) {
            return Err(Error::InvalidState {
                message: "Resume or power off the VM first".into(),
                ctx: ctx(op),
            });
        }
        if !cfg.rules.editable {
            return Err(Error::Forbidden {
                detail: cfg.rules.read_only_reason.clone(),
                ctx: ctx(op),
            });
        }
        if let Some(p) = cfg
            .check(change, power == PowerState::On)
            .into_iter()
            .next()
        {
            return Err(Error::InvalidState {
                message: p.message,
                ctx: ctx(op),
            });
        }
        if cfg.is_noop(change) {
            return Err(Error::Invalid {
                message: "Nothing to change.".into(),
                ctx: ctx(op),
            });
        }
        if let NicChange::Update { spec, .. } | NicChange::Add(spec) = change
            && let Some(name) = &spec.network
        {
            self.join_network(vm, &json, name).await?;
        }
        let path = format!("{}/networkConnectionSection/", self.inner.vm_path(vm)?);
        let section: Value = self.inner.client.get(&path, "get vm network").await?;
        let body = section_body(section, change)?.to_string();
        let task: TaskJson = self
            .inner
            .client
            .put(&path, (SECTION_CONTENT_TYPE, body), op)
            .await?;
        Ok(self.inner.handle(&task, vm, text(&json, "name"), OPERATION))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `NetworkConnectionSection` as `GET …/networkConnectionSection/` returns it (API 39.1,
    /// captured from the lab, hrefs and MACs scrubbed), with a second adapter on no network.
    fn section() -> Value {
        json!({
            "_type": "NetworkConnectionSectionType",
            "info": {"value": "Specifies the available VM network connections", "msgid": "", "otherAttributes": {}},
            "required": false,
            "otherAttributes": {},
            "primaryNetworkConnectionIndex": 0,
            "networkConnection": [
                {"otherAttributes": {}, "networkConnectionIndex": 1, "ipAddress": null, "ipType": null, "secondaryIpAddress": null,
                 "secondaryIpType": null, "externalIpAddress": null, "isConnected": false, "ipAddressAllocationMode": "NONE",
                 "secondaryIpAddressAllocationMode": "NONE", "networkAdapterType": "E1000E", "network": "none",
                 "needsCustomization": false, "macAddress": "00:50:56:00:00:02", "vCloudExtension": []},
                {"otherAttributes": {}, "networkConnectionIndex": 0, "ipAddress": "192.0.2.10", "ipType": "IPV_4",
                 "secondaryIpAddress": null, "secondaryIpType": null, "externalIpAddress": null, "isConnected": true,
                 "ipAddressAllocationMode": "NONE", "secondaryIpAddressAllocationMode": "NONE", "networkAdapterType": "VMXNET3",
                 "network": "VM Network", "needsCustomization": false, "macAddress": "00:50:56:00:00:01", "vCloudExtension": []}
            ],
            "link": [
                {"otherAttributes": {}, "href": "https://vcd.example/api/vApp/vm-1/networkConnectionSection/", "id": null,
                 "type": "application/vnd.vmware.vcloud.networkConnectionSection+json", "name": null, "rel": "edit", "model": null,
                 "vCloudExtension": []}
            ],
            "any": [],
            "href": "https://vcd.example/api/vApp/vm-1/networkConnectionSection/",
            "type": "application/vnd.vmware.vcloud.networkConnectionSection+xml"
        })
    }

    #[test]
    fn an_update_changes_only_that_adapter() {
        let spec = NicSpec {
            network: Some("isolated-lab".into()),
            connected: true,
            ip_mode: IpMode::Manual,
            ip: Some(" 10.0.0.5 ".into()),
            adapter: None,
            primary: true,
        };
        let body = section_body(
            section(),
            &NicChange::Update {
                nic: "1".into(),
                spec,
            },
        )
        .unwrap();
        let c = body["networkConnection"].as_array().unwrap();
        let one = c.iter().find(|c| c["networkConnectionIndex"] == 1).unwrap();
        assert_eq!(
            (one["network"].as_str(), one["isConnected"].as_bool()),
            (Some("isolated-lab"), Some(true))
        );
        assert_eq!(
            (
                one["ipAddressAllocationMode"].as_str(),
                one["ipAddress"].as_str()
            ),
            (Some("MANUAL"), Some("10.0.0.5"))
        );
        assert_eq!(one["networkAdapterType"], "E1000E", "the model stays");
        assert_eq!(body["primaryNetworkConnectionIndex"], 1);
        let zero = c.iter().find(|c| c["networkConnectionIndex"] == 0).unwrap();
        assert_eq!(
            zero,
            &section()["networkConnection"][1],
            "the other adapter goes back as read"
        );
        assert_eq!(body["_type"], SECTION_TYPE);

        // Off the network: unplugged, no address.
        let off = NicSpec {
            network: None,
            connected: true,
            ip_mode: IpMode::None,
            ip: None,
            adapter: Some("E1000".into()),
            primary: false,
        };
        let body = section_body(
            section(),
            &NicChange::Update {
                nic: "0".into(),
                spec: off,
            },
        )
        .unwrap();
        let zero = body["networkConnection"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["networkConnectionIndex"] == 0)
            .unwrap()
            .clone();
        assert_eq!(
            (zero["network"].as_str(), zero["isConnected"].as_bool()),
            (Some("none"), Some(false))
        );
        assert!(zero["ipAddress"].is_null());
        assert_eq!(zero["networkAdapterType"], "E1000");
        assert_eq!(
            body["primaryNetworkConnectionIndex"], 0,
            "a primary isn't given up by an edit"
        );
    }

    #[test]
    fn joining_keeps_the_vapps_networks() {
        let section = json!({"_type": "NetworkConfigSectionType", "networkConfig": [{"networkName": "VM Network"}], "link": []});
        let body = join_body(
            section,
            "Shared",
            "https://vcd.example/api/network/Shared",
        )
        .unwrap();
        let list = body["networkConfig"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1]["networkName"], "Shared");
        assert_eq!(list[1]["configuration"]["fenceMode"], "bridged");
        assert_eq!(
            list[1]["configuration"]["parentNetwork"]["href"],
            "https://vcd.example/api/network/Shared"
        );
        let empty = join_body(json!({"networkConfig": null}), "Shared", "h").unwrap();
        assert_eq!(empty["networkConfig"].as_array().unwrap().len(), 1);
    }
}
