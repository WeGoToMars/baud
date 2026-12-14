//! The part of the inventory new VMs need, read in one `RetrievePropertiesEx` over a
//! `ContainerView`: datacenters (and their inventory paths, which datastore file URLs name),
//! compute resources with their root resource pools, child pools, hosts, datastores and
//! networks. Pure, so the shapes are tested against a reply captured from vcsim.

use std::collections::HashMap;

use baud_core::{Choice, ConnectionId, ImageStore, ObjectKind, ObjectRef, Place, size_label};

use crate::convert;
use crate::vim::{MoRef, PropSpec};
use crate::xml::Node;

/// What the view holds. Subtypes come along: clusters are `ComputeResource`s, distributed port
/// groups `Network`s, vApps `ResourcePool`s.
pub const VIEW_TYPES: &[&str] = &[
    "Datacenter",
    "Folder",
    "ComputeResource",
    "HostSystem",
    "ResourcePool",
    "Datastore",
    "Network",
    "DistributedVirtualSwitch",
];

pub const PROPS: &[PropSpec<'static>] = &[
    PropSpec {
        kind: "Datacenter",
        paths: &["name", "parent", "vmFolder"],
    },
    PropSpec {
        kind: "Folder",
        paths: &["name", "parent"],
    },
    PropSpec {
        kind: "ComputeResource",
        paths: &[
            "name",
            "parent",
            "resourcePool",
            "datastore",
            "network",
            "environmentBrowser",
            "host",
        ],
    },
    PropSpec {
        kind: "HostSystem",
        paths: &[
            "name",
            "parent",
            "runtime.connectionState",
            "runtime.inMaintenanceMode",
            "datastore",
            "network",
        ],
    },
    PropSpec {
        kind: "ResourcePool",
        paths: &["name", "parent", "owner"],
    },
    PropSpec {
        kind: "Datastore",
        paths: &[
            "name",
            "parent",
            "summary.freeSpace",
            "summary.capacity",
            "summary.accessible",
            "summary.maintenanceMode",
            "browser",
        ],
    },
    PropSpec {
        kind: "Network",
        paths: &["name", "parent"],
    },
    PropSpec {
        kind: "DistributedVirtualPortgroup",
        paths: &["config.key", "config.distributedVirtualSwitch", "tag"],
    },
    PropSpec {
        kind: "DistributedVirtualSwitch",
        paths: &["name", "uuid", "config.uplinkPortgroup"],
    },
];

/// The `Tag` key vCenter puts on a distributed switch's uplink port group.
const UPLINK_TAG: &str = "SYSTEM/DVS.UPLINKPG";

/// Privileges `options` checks, per kind of entity.
pub const PRIV_CREATE: &str = "VirtualMachine.Inventory.Create";
pub const PRIV_POOL: &str = "Resource.AssignVMToPool";
pub const PRIV_SPACE: &str = "Datastore.AllocateSpace";
pub const PRIV_FILES: &str = "Datastore.FileManagement";
pub const PRIV_NETWORK: &str = "Network.Assign";
pub const PRIV_BROWSE: &str = "Datastore.Browse";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datacenter {
    pub moref: MoRef,
    pub name: String,
    /// The inventory path datastore URLs want as `dcPath`: folders below the root, then the name.
    pub path: String,
    pub vm_folder: MoRef,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compute {
    /// `ClusterComputeResource` or (a standalone host's) `ComputeResource`.
    pub moref: MoRef,
    pub name: String,
    pub dc: String,
    pub root_pool: String,
    pub datastores: Vec<String>,
    pub networks: Vec<String>,
    pub env_browser: Option<MoRef>,
    pub hosts: Vec<String>,
}

impl Compute {
    pub fn is_cluster(&self) -> bool {
        self.moref.kind == "ClusterComputeResource"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub owner: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    pub id: String,
    pub name: String,
    /// Connected and not in maintenance mode.
    pub usable: bool,
    pub datastores: Vec<String>,
    pub networks: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datastore {
    pub id: String,
    pub name: String,
    pub free: Option<u64>,
    pub capacity: Option<u64>,
    /// Accessible and not in maintenance mode.
    pub usable: bool,
    pub dc: Option<String>,
    /// Its `HostDatastoreBrowser`, for listing files.
    pub browser: Option<MoRef>,
}

impl Datastore {
    pub fn moref(&self) -> MoRef {
        MoRef::new("Datastore", &self.id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Network {
    pub moref: MoRef,
    pub name: String,
    /// A distributed port group: its switch's UUID and its key.
    pub dvs: Option<(String, String)>,
    /// A distributed switch's uplink port group, which VMs can't join.
    pub uplink: bool,
}

/// How a new NIC joins its network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NicBacking {
    Standard {
        name: String,
        network: MoRef,
    },
    Distributed {
        switch_uuid: String,
        portgroup_key: String,
    },
}

impl Network {
    /// `None` for networks a NIC can't be backed by here (an NSX opaque network, a port group
    /// whose switch we can't see).
    pub fn backing(&self) -> Option<NicBacking> {
        match (&self.dvs, self.moref.kind.as_str()) {
            (Some((uuid, key)), _) => Some(NicBacking::Distributed {
                switch_uuid: uuid.clone(),
                portgroup_key: key.clone(),
            }),
            (None, "Network") => Some(NicBacking::Standard {
                name: self.name.clone(),
                network: self.moref.clone(),
            }),
            _ => None,
        }
    }
}

/// One object's properties, owned.
struct Raw {
    moref: MoRef,
    props: HashMap<String, Node>,
}

impl Raw {
    fn text(&self, path: &str) -> Option<String> {
        self.props
            .get(path)
            .map(|n| n.text.trim().to_owned())
            .filter(|t| !t.is_empty())
    }

    fn moref(&self, path: &str) -> Option<MoRef> {
        self.props.get(path).and_then(convert::moref)
    }

    /// The values of an `ArrayOfManagedObjectReference`.
    fn morefs(&self, path: &str) -> Vec<MoRef> {
        self.props
            .get(path)
            .map(|v| v.children.iter().filter_map(convert::moref).collect())
            .unwrap_or_default()
    }

    fn ids(&self, path: &str) -> Vec<String> {
        self.morefs(path).into_iter().map(|m| m.value).collect()
    }

    fn flag(&self, path: &str) -> Option<bool> {
        self.props
            .get(path)
            .and_then(|n| crate::xml::parse_bool(&n.text))
    }

    fn num(&self, path: &str) -> Option<u64> {
        self.text(path)?.parse().ok()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inventory {
    pub datacenters: Vec<Datacenter>,
    pub computes: Vec<Compute>,
    pub pools: Vec<Pool>,
    pub hosts: Vec<Host>,
    pub datastores: Vec<Datastore>,
    pub networks: Vec<Network>,
}

/// Where a new VM goes, resolved from a [`Place`]'s ref.
pub struct Target<'a> {
    pub pool: MoRef,
    pub compute: &'a Compute,
    pub dc: &'a Datacenter,
}

impl Inventory {
    /// From one or more pages of `RetrievePropertiesEx` replies.
    pub fn from_replies(replies: &[Node]) -> Self {
        let mut raw: HashMap<String, Raw> = HashMap::new();
        for resp in replies {
            for o in convert::retrieve_result(resp).0 {
                let props = o
                    .props
                    .iter()
                    .filter_map(|(k, v)| Some(((*k).to_owned(), (*v)?.clone())))
                    .collect();
                raw.insert(
                    o.obj.value.clone(),
                    Raw {
                        moref: o.obj,
                        props,
                    },
                );
            }
        }
        let parent = |id: &str| raw.get(id).and_then(|r| r.moref("parent")).map(|m| m.value);
        let dc_of = |id: &str| {
            let mut cur = parent(id);
            for _ in 0..64 {
                let c = cur?;
                if raw.get(&c).is_some_and(|r| r.moref.kind == "Datacenter") {
                    return Some(c);
                }
                cur = parent(&c);
            }
            None
        };

        let mut inv = Inventory::default();
        for r in raw.values() {
            let id = r.moref.value.clone();
            let name = r.text("name").unwrap_or_else(|| id.clone());
            match r.moref.kind.as_str() {
                "Datacenter" => {
                    let Some(vm_folder) = r.moref("vmFolder") else {
                        continue;
                    };
                    // Folders between the root folder (which has no parent) and the datacenter.
                    let mut path = vec![name.clone()];
                    let mut cur = parent(&id);
                    while let Some(c) = cur {
                        let p = parent(&c);
                        if p.is_none() {
                            break;
                        }
                        path.push(raw.get(&c).and_then(|f| f.text("name")).unwrap_or_default());
                        cur = p;
                    }
                    path.reverse();
                    inv.datacenters.push(Datacenter {
                        moref: r.moref.clone(),
                        name,
                        path: path.join("/"),
                        vm_folder,
                    });
                }
                "ComputeResource" | "ClusterComputeResource" => {
                    let (Some(dc), Some(root)) = (dc_of(&id), r.moref("resourcePool")) else {
                        continue;
                    };
                    inv.computes.push(Compute {
                        moref: r.moref.clone(),
                        name,
                        dc,
                        root_pool: root.value,
                        datastores: r.ids("datastore"),
                        networks: r.ids("network"),
                        env_browser: r.moref("environmentBrowser"),
                        hosts: r.ids("host"),
                    });
                }
                "HostSystem" => inv.hosts.push(Host {
                    id,
                    name,
                    usable: r.text("runtime.connectionState").as_deref() == Some("connected")
                        && r.flag("runtime.inMaintenanceMode") != Some(true),
                    datastores: r.ids("datastore"),
                    networks: r.ids("network"),
                }),
                // A vApp is a pool too, but VMs go into it through its own calls.
                "ResourcePool" => {
                    let Some(owner) = r.moref("owner") else {
                        continue;
                    };
                    inv.pools.push(Pool {
                        parent: parent(&id),
                        id,
                        name,
                        owner: owner.value,
                    });
                }
                "Datastore" => inv.datastores.push(Datastore {
                    dc: dc_of(&id),
                    free: r.num("summary.freeSpace"),
                    capacity: r.num("summary.capacity"),
                    usable: r.flag("summary.accessible") != Some(false)
                        && r.text("summary.maintenanceMode")
                            .is_none_or(|m| m == "normal"),
                    browser: r.moref("browser"),
                    id,
                    name,
                }),
                "Network" | "DistributedVirtualPortgroup" | "OpaqueNetwork" => {
                    let dvs = r
                        .moref("config.distributedVirtualSwitch")
                        .and_then(|s| raw.get(&s.value));
                    // The switch lists its uplink groups; older vCenters also tag them.
                    let tagged = r.props.get("tag").is_some_and(|t| {
                        t.children
                            .iter()
                            .any(|t| t.text_of("key") == Some(UPLINK_TAG))
                    });
                    let uplink = tagged
                        || dvs.is_some_and(|s| s.ids("config.uplinkPortgroup").contains(&id));
                    let dvs = match (dvs.and_then(|s| s.text("uuid")), r.text("config.key")) {
                        (Some(uuid), Some(key)) => Some((uuid, key)),
                        _ => None,
                    };
                    inv.networks.push(Network {
                        moref: r.moref.clone(),
                        name,
                        dvs,
                        uplink,
                    });
                }
                _ => {}
            }
        }
        inv.datacenters.sort_by(|a, b| a.path.cmp(&b.path));
        inv.computes.sort_by(|a, b| a.name.cmp(&b.name));
        inv.pools.sort_by(|a, b| a.name.cmp(&b.name));
        inv
    }

    pub fn datacenter(&self, id: &str) -> Option<&Datacenter> {
        self.datacenters.iter().find(|d| d.moref.value == id)
    }

    pub fn datastore(&self, id: &str) -> Option<&Datastore> {
        self.datastores.iter().find(|d| d.id == id)
    }

    pub fn network(&self, id: &str) -> Option<&Network> {
        self.networks.iter().find(|n| n.moref.value == id)
    }

    fn pool(&self, id: &str) -> Option<&Pool> {
        self.pools.iter().find(|p| p.id == id)
    }

    /// A place's pool, compute resource and datacenter.
    pub fn target(&self, place: &ObjectRef) -> Option<Target<'_>> {
        let id = place.id.as_str();
        let (pool, compute) = match place.kind {
            ObjectKind::Cluster => {
                let c = self.computes.iter().find(|c| c.moref.value == id)?;
                (c.root_pool.clone(), c)
            }
            ObjectKind::ResourcePool => {
                let p = self.pool(id)?;
                (
                    p.id.clone(),
                    self.computes.iter().find(|c| c.moref.value == p.owner)?,
                )
            }
            _ => return None,
        };
        let dc = self.datacenter(&compute.dc)?;
        Some(Target {
            pool: MoRef::new("ResourcePool", &pool),
            compute,
            dc,
        })
    }

    /// The datastores a compute resource sees that can take new files, most free space first.
    pub fn usable_datastores(&self, c: &Compute) -> Vec<&Datastore> {
        let mut v: Vec<&Datastore> = c
            .datastores
            .iter()
            .filter_map(|id| self.datastore(id))
            .filter(|d| d.usable)
            .collect();
        v.sort_by(|a, b| b.free.cmp(&a.free).then_with(|| a.name.cmp(&b.name)));
        v
    }

    /// The datastores ISOs and disk images may be uploaded to (or, with `Datastore.Browse`
    /// too, listed from) for a compute resource, most free first.
    pub fn image_stores(&self, c: &Compute, grants: &Grants) -> Vec<&Datastore> {
        self.usable_datastores(c)
            .into_iter()
            .filter(|d| grants.allows(&d.id, PRIV_FILES))
            .collect()
    }

    /// The networks a compute resource offers that a NIC can join, by name.
    pub fn usable_networks(&self, c: &Compute) -> Vec<&Network> {
        let mut v: Vec<&Network> = c
            .networks
            .iter()
            .filter_map(|id| self.network(id))
            .filter(|n| !n.uplink && n.backing().is_some())
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// In a cluster, a connected host that sees the datastore and the network: without DRS the
    /// server can't pick one itself. `None` lets the server choose (a standalone host).
    pub fn host_for(
        &self,
        c: &Compute,
        datastore: &str,
        network: Option<&str>,
    ) -> Result<Option<MoRef>, String> {
        if !c.is_cluster() {
            return Ok(None);
        }
        c.hosts
            .iter()
            .filter_map(|id| self.hosts.iter().find(|h| &h.id == id))
            .find(|h| {
                h.usable
                    && h.datastores.iter().any(|d| d == datastore)
                    && network.is_none_or(|n| h.networks.iter().any(|x| x == n))
            })
            .map(|h| Some(MoRef::new("HostSystem", &h.id)))
            .ok_or_else(|| {
                format!(
                    "no connected host in {} can reach both that datastore and that network",
                    c.name
                )
            })
    }

    /// Every entity `options` checks privileges on.
    pub fn privilege_entities(&self) -> Vec<MoRef> {
        let mut v: Vec<MoRef> = self
            .datacenters
            .iter()
            .map(|d| d.vm_folder.clone())
            .collect();
        v.extend(
            self.computes
                .iter()
                .map(|c| MoRef::new("ResourcePool", &c.root_pool)),
        );
        v.extend(self.pools.iter().map(|p| MoRef::new("ResourcePool", &p.id)));
        v.extend(self.datastores.iter().map(Datastore::moref));
        v.extend(self.networks.iter().map(|n| n.moref.clone()));
        v.sort_by(|a, b| a.value.cmp(&b.value));
        v.dedup();
        v
    }

    /// The places the user may create VMs in: each compute resource's root pool, then its
    /// child pools, each with the datastores, networks and upload stores it may use.
    pub fn places(&self, conn: ConnectionId, grants: &Grants) -> Vec<Place> {
        let mut out = Vec::new();
        for dc in &self.datacenters {
            if !grants.allows(&dc.vm_folder.value, PRIV_CREATE) {
                continue;
            }
            for c in self.computes.iter().filter(|c| c.dc == dc.moref.value) {
                let datastores = self.usable_datastores(c);
                let storages: Vec<Choice> = datastores
                    .iter()
                    .filter(|d| grants.allows(&d.id, PRIV_SPACE))
                    .map(|d| datastore_choice(d))
                    .collect();
                if storages.is_empty() {
                    continue;
                }
                let networks: Vec<Choice> = self
                    .usable_networks(c)
                    .into_iter()
                    .filter(|n| grants.allows(&n.moref.value, PRIV_NETWORK))
                    .map(|n| Choice {
                        id: n.moref.value.clone(),
                        name: n.name.clone(),
                        detail: Some(
                            if n.dvs.is_some() {
                                "Distributed port group"
                            } else {
                                "Standard network"
                            }
                            .into(),
                        ),
                        free_bytes: None,
                    })
                    .collect();
                let stores: Vec<ImageStore> = self
                    .image_stores(c, grants)
                    .into_iter()
                    .map(|d| ImageStore {
                        r#ref: ObjectRef::new(conn, ObjectKind::Datastore, d.id.as_str()),
                        name: d.name.clone(),
                        isos: true,
                        disks: true,
                        free_bytes: d.free,
                    })
                    .collect();
                let place = |r#ref: ObjectRef, name: String, detail: String| Place {
                    r#ref,
                    name,
                    detail: Some(detail),
                    storages: storages.clone(),
                    networks: networks.clone(),
                    stores: stores.clone(),
                    groups: Vec::new(),
                };
                if grants.allows(&c.root_pool, PRIV_POOL) {
                    let kind = if c.is_cluster() { "cluster" } else { "host" };
                    out.push(place(
                        ObjectRef::new(conn, ObjectKind::Cluster, c.moref.value.as_str()),
                        c.name.clone(),
                        format!("{} · {kind}", dc.name),
                    ));
                }
                for p in self
                    .pools
                    .iter()
                    .filter(|p| p.owner == c.moref.value && p.id != c.root_pool)
                {
                    if grants.allows(&p.id, PRIV_POOL) {
                        let detail = format!("{} / {}", dc.name, self.pool_path(p, c));
                        out.push(place(
                            ObjectRef::new(conn, ObjectKind::ResourcePool, p.id.as_str()),
                            p.name.clone(),
                            detail,
                        ));
                    }
                }
            }
        }
        out
    }

    /// `Cluster / Parent pool` for a child pool.
    fn pool_path(&self, p: &Pool, c: &Compute) -> String {
        let mut names = vec![c.name.clone()];
        let mut chain = Vec::new();
        let mut cur = p.parent.as_deref();
        while let Some(id) = cur.filter(|id| *id != c.root_pool) {
            let Some(pp) = self.pool(id) else { break };
            chain.push(pp.name.clone());
            cur = pp.parent.as_deref();
            if chain.len() > 32 {
                break;
            }
        }
        chain.reverse();
        names.extend(chain);
        names.join(" / ")
    }
}

pub fn datastore_choice(d: &Datastore) -> Choice {
    let detail = match (d.free, d.capacity) {
        (Some(f), Some(c)) => Some(format!("{} free of {}", size_label(f), size_label(c))),
        (Some(f), None) => Some(format!("{} free", size_label(f))),
        _ => None,
    };
    Choice {
        id: d.id.clone(),
        name: d.name.clone(),
        detail,
        free_bytes: d.free,
    }
}

/// Granted privileges per entity, from `HasPrivilegeOnEntities`. `Unknown` (the server
/// couldn't say) allows everything: the server still refuses what isn't allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grants {
    Unknown,
    Known(HashMap<String, Vec<String>>),
}

impl Grants {
    pub fn from_reply(resp: &Node) -> Self {
        let mut map = HashMap::new();
        for rv in resp.children("returnval") {
            let Some(entity) = rv.child("entity").and_then(convert::moref) else {
                continue;
            };
            let granted = rv
                .children("privAvailability")
                .filter(|p| p.bool_of("isGranted") == Some(true))
                .filter_map(|p| p.text_of("privId").map(str::to_owned))
                .collect();
            map.insert(entity.value, granted);
        }
        Self::Known(map)
    }

    pub fn allows(&self, entity: &str, privilege: &str) -> bool {
        match self {
            Self::Unknown => true,
            Self::Known(m) => m
                .get(entity)
                .is_some_and(|p| p.iter().any(|x| x == privilege)),
        }
    }
}

#[cfg(test)]
mod tests {
    use baud_core::{Firmware, OsFamily};

    use super::*;
    use crate::provision::guests::{config_option, disk_controller, guest_family, guest_list};
    use crate::xml::response;

    fn inventory() -> Inventory {
        Inventory::from_replies(&[response(include_str!("../../fixtures/vc_inventory.xml"))])
    }

    #[test]
    fn privileges_filter_places_and_choices() {
        let inv = inventory();
        let grants = Grants::from_reply(&response(include_str!(
            "../../fixtures/vc_privileges_multi.xml"
        )));
        assert!(grants.allows("resgroup-27", PRIV_POOL));
        assert!(
            !grants.allows("group-2", PRIV_CREATE),
            "not asked about, so not granted"
        );
        let mut known = match grants {
            Grants::Known(m) => m,
            Grants::Unknown => unreachable!(),
        };
        known.insert("group-2".into(), vec![PRIV_CREATE.into()]);
        known
            .get_mut("network-6")
            .unwrap()
            .retain(|p| p != PRIV_NETWORK);
        known
            .get_mut("datastore-60")
            .unwrap()
            .push(PRIV_FILES.into());
        let grants = Grants::Known(known);
        let places = inv.places(ConnectionId::new(), &grants);
        // The standalone host's pool wasn't granted; the cluster's root and child were.
        assert_eq!(
            places.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["DC0_C0", "DC0_C0_RP1"]
        );
        assert!(
            places[0].networks.is_empty(),
            "the port group wasn't asked about, the standard network was denied"
        );
        let c = inv.target(&places[0].r#ref).unwrap().compute;
        let ids = |g: &Grants| {
            inv.image_stores(c, g)
                .iter()
                .map(|d| d.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&grants),
            places[0]
                .stores
                .iter()
                .map(|s| s.r#ref.id.as_str().to_owned())
                .collect::<Vec<_>>()
        );
        assert_eq!(ids(&grants), ["datastore-60"]);
        assert!(ids(&Grants::Known(Default::default())).is_empty());
        assert!(
            inv.privilege_entities()
                .contains(&MoRef::new("Folder", "group-2"))
        );
    }

    /// Shaped after the vim25 schema: real hosts list a `guestOSDescriptor` per guest (vcsim
    /// lists none).
    #[test]
    fn real_config_options_list_guests_and_limits() {
        let xml = r#"<?xml version="1.0"?><soapenv:Envelope xmlns:soapenv="http://schemas.xmlsoap.org/soap/envelope/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><soapenv:Body><QueryConfigOptionResponse xmlns="urn:vim25"><returnval>
<version>vmx-19</version>
<guestOSDescriptor><id>windows9_64Guest</id><family>windowsGuest</family><fullName>Microsoft Windows 10 (64-bit)</fullName><supportedMaxCPUs>128</supportedMaxCPUs><recommendedDiskController>VirtualLsiLogicSASController</recommendedDiskController><recommendedFirmware>efi</recommendedFirmware><supportLevel>supported</supportLevel></guestOSDescriptor>
<guestOSDescriptor><id>ubuntu64Guest</id><family>linuxGuest</family><fullName>Ubuntu Linux (64-bit)</fullName><recommendedDiskController>VirtualLsiLogicController</recommendedDiskController><recommendedFirmware>bios</recommendedFirmware><supportLevel>supported</supportLevel></guestOSDescriptor>
<guestOSDescriptor><id>dosGuest</id><family>otherGuestFamily</family><fullName>MS-DOS</fullName><supportLevel>terminated</supportLevel></guestOSDescriptor>
<guestOSDescriptor><id>vmkernel8Guest</id><family>otherGuestFamily</family><fullName>VMware ESXi 8.0 or later</fullName><recommendedDiskController>ParaVirtualSCSIController</recommendedDiskController><supportLevel>unsupported</supportLevel></guestOSDescriptor>
<guestOSDescriptor><id>darwin23_64Guest</id><family>darwinGuestFamily</family><fullName>Apple macOS 14 (64-bit)</fullName><recommendedDiskController>VirtualAHCIController</recommendedDiskController><supportLevel>supported</supportLevel></guestOSDescriptor>
<guestOSDescriptor><id>netware6Guest</id><family>netwareGuest</family><fullName>Novell NetWare 6.x</fullName><supportLevel>unsupported</supportLevel></guestOSDescriptor>
<hardwareOptions><hwVersion>19</hwVersion><numCPU>1</numCPU><numCPU>2</numCPU><numCPU>768</numCPU><memoryMB><min>4</min><max>25165824</max><defaultValue>1024</defaultValue></memoryMB></hardwareOptions>
<defaultDevice xsi:type="VirtualIDEController"><key>201</key><busNumber>1</busNumber></defaultDevice>
<defaultDevice xsi:type="VirtualIDEController"><key>200</key><busNumber>0</busNumber></defaultDevice>
</returnval></QueryConfigOptionResponse></soapenv:Body></soapenv:Envelope>"#;
        let opt = config_option(&response(xml));
        assert_eq!(
            (opt.max_cpus, opt.max_memory_mib, opt.ide_key),
            (Some(768), Some(25_165_824), Some(200))
        );
        let ids: Vec<String> = guest_list(&opt).into_iter().map(|g| g.id).collect();
        assert_eq!(
            ids,
            [
                "ubuntu64Guest",
                "windows9_64Guest",
                "darwin23_64Guest",
                "vmkernel8Guest"
            ],
            "preferred first, terminated and unsupported dropped, but for ESXi"
        );
        assert_eq!(opt.guests[0].firmware, Some(Firmware::Efi));
        // The server's SCSI pick wins; a SATA recommendation falls back to the family's.
        assert_eq!(
            disk_controller(&opt, "ubuntu64Guest"),
            "VirtualLsiLogicController"
        );
        assert_eq!(
            disk_controller(&opt, "darwin23_64Guest"),
            "VirtualLsiLogicController"
        );
        // ESXi 8.0.3 recommends paravirtual SCSI for ESXi 6.5 and later, the only SCSI
        // controller ESXi 7.0's installer sees, though it marks them "unsupported".
        assert_eq!(
            disk_controller(&opt, "vmkernel8Guest"),
            "ParaVirtualSCSIController"
        );
        assert_eq!(guest_family(&opt, "windows9_64Guest"), OsFamily::Windows);
    }
}
