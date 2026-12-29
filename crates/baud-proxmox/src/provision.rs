//! Creating VMs and uploading images ([`Provisioning`]).
//!
//! - ISOs go to storages with `iso` content: `POST /nodes/{node}/storage/{storage}/upload`, a
//!   multipart body ([`crate::multipart`]). pveproxy writes it to `/var/tmp/pveupload-*` on the
//!   node it reached, then an `imgcopy` task copies it into the storage. An existing file of the
//!   same name would be overwritten, so that is checked first.
//! - VMs: `POST /nodes/{node}/qemu` with the id from `/cluster/nextid`. Blank VMs and ISO
//!   uploads work on any PVE 8.
//! - Disk images and OVAs need PVE 8.4+ (libpve-storage-perl 8.3.6) and a storage with `import`
//!   content, and are refused otherwise. A sparse or stream-optimized VMDK is uploaded there as
//!   it is, any other disk image after converting it to a stream-optimized VMDK (a raw disk's
//!   holes and a qcow2's free clusters don't go over the network), and the disk is made with
//!   `import-from=<storage>:import/<file>`. An OVA is uploaded as it is and the VM is made from
//!   `import-metadata`. PVE unpacks the OVA's disks on a file storage with `images` content, the
//!   import storage or `import-working-storage`; a node without one is refused before the
//!   upload. A loose OVF can't be uploaded, so it's refused.
//! - Staged files are removed once the VM has its disks. A failed or canceled call destroys the
//!   VM it made, known by the UUID it gave it, and removes what it uploaded. A finished VM that
//!   doesn't start is kept.

mod job;
mod plan;

use std::collections::HashMap;

use baud_core::{
    Confirmed, Error, IsoImage, NewVm, NewVmOptions, ObjectKind, ObjectRef, Phase, Place, Progress,
    Provisioning, Result, Revision, TaskHandle, Upload, VM_CHANGED,
};
use futures::future::join_all;
use reqwest::Method;

use crate::convert::{self, ctx, seg};
use crate::model::{NetIface, NodeEntry, Permissions, StorageEntry, Vnet};
use crate::{Inner, ProxmoxProvider};
use job::Job;
use plan::{NodeFacts, bridge_acl, isos_in, networks, parse_iso, parse_store, place, storage_acl};
pub(crate) use plan::{disk_size, guest_os};

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid {
        message: message.into(),
        ctx: ctx("create VM"),
    }
}

impl Inner {
    /// The user's privileges on one ACL path; `None` when they can't be read.
    async fn privileges(&self, path: &str) -> Option<Vec<String>> {
        let mut q = url::Url::parse("https://x/").expect("static URL");
        q.query_pairs_mut().append_pair("path", path);
        let p: Permissions = self
            .client
            .get(
                &format!("access/permissions?{}", q.query().unwrap_or_default()),
                "get permissions",
            )
            .await
            .ok()?;
        Some(convert::privileges_for(&p, path))
    }

    async fn node_facts(&self, node: NodeEntry, vnets: &[Vnet]) -> NodeFacts {
        let n = seg(&node.node);
        let (storage_path, bridge_path) = (
            format!("nodes/{n}/storage?enabled=1"),
            format!("nodes/{n}/network?type=any_bridge"),
        );
        let (storages, bridges) = futures::join!(
            self.client
                .get::<Vec<StorageEntry>>(&storage_path, "list storages"),
            self.client
                .get::<Vec<NetIface>>(&bridge_path, "list bridges"),
        );
        let (storages, bridges) = (storages.unwrap_or_default(), bridges.unwrap_or_default());
        let mut paths: Vec<String> = storages.iter().map(|s| storage_acl(&s.storage)).collect();
        paths.extend(
            networks(&bridges, vnets)
                .iter()
                .map(|c| bridge_acl(&c.id, vnets)),
        );
        let privs = join_all(paths.into_iter().map(|p| async move {
            let v = self.privileges(&p).await;
            (p, v)
        }))
        .await
        .into_iter()
        .collect();
        NodeFacts {
            node,
            storages,
            bridges,
            privs,
        }
    }
}

#[async_trait::async_trait]
impl Provisioning for ProxmoxProvider {
    /// Online nodes, when the user may allocate VMs. Storages, bridges and upload targets are
    /// filtered by the user's privileges where they can be read.
    async fn options(&self) -> Result<NewVmOptions> {
        let inner = &self.inner;
        let nodes: Vec<NodeEntry> = inner.client.get("nodes", "list nodes").await?;
        let online: Vec<NodeEntry> = nodes
            .into_iter()
            .filter(|n| n.status.as_deref() == Some("online"))
            .collect();
        let may_allocate = inner
            .privileges("/vms")
            .await
            .is_none_or(|p| p.iter().any(|x| x == "VM.Allocate"));
        // Absent without SDN, or not readable: plain bridges still work.
        let vnets: Vec<Vnet> = inner
            .client
            .get("cluster/sdn/vnets", "list VNets")
            .await
            .unwrap_or_default();
        let facts = if may_allocate {
            join_all(online.iter().cloned().map(|n| inner.node_facts(n, &vnets))).await
        } else {
            Vec::new()
        };
        let version = &inner.info.product_version;
        let mut places: Vec<Place> = facts
            .iter()
            .map(|f| place(inner.info.conn, f, &vnets, version))
            .collect();
        places.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(NewVmOptions {
            places,
            guest_os: guest_os(),
            max_cpus: online.iter().filter_map(|n| n.maxcpu).fold(0.0, f64::max) as u32,
            max_memory_mib: online.iter().filter_map(|n| n.maxmem).max().unwrap_or(0) >> 20,
            nested_virtualization: false,
            needs_stream_optimized: false,
            vm_name: Some(plan::vm_name),
            sizes_and_properties_refused: Some(plan::NO_SIZES_OR_PROPERTIES),
        })
    }

    /// Every enabled `iso` storage the node sees, its own and shared ones. Storages the user
    /// may not browse are left out rather than failing the list.
    async fn isos_at(&self, place: &ObjectRef) -> Result<Vec<IsoImage>> {
        if place.kind != ObjectKind::Node {
            return Err(invalid("not a Proxmox node"));
        }
        let job = Job::new(
            &self.inner,
            place.id.as_str().to_owned(),
            Progress::ignore(),
        );
        let storages: Vec<StorageEntry> = job
            .storages()
            .await?
            .into_iter()
            .filter(|s| s.active && s.holds("iso"))
            .collect();
        let lists = join_all(storages.iter().map(|s| job.content(&s.storage, "iso"))).await;
        let mut isos: Vec<IsoImage> = storages
            .iter()
            .zip(lists)
            .filter_map(|(s, l)| {
                l.ok()
                    .map(|items| isos_in(self.inner.info.conn, &job.node, &s.storage, items))
            })
            .flatten()
            .collect();
        isos.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.catalog.cmp(&b.catalog)));
        Ok(isos)
    }

    async fn upload_iso(&self, upload: Upload, progress: Progress) -> Result<IsoImage> {
        let (node, _) = parse_store(&upload.store)?;
        let mut job = Job::new(&self.inner, node, progress);
        match job.upload_iso(upload).await {
            Ok(iso) => Ok(iso),
            Err(e) => Err(job.clean_up(e).await),
        }
    }

    async fn create_vm(&self, spec: NewVm, progress: Progress) -> Result<ObjectRef> {
        if spec.place.kind != ObjectKind::Node {
            return Err(invalid("not a Proxmox node"));
        }
        if spec.nested_virtualization {
            return Err(invalid(crate::hardware::NO_NESTED));
        }
        let mut job = Job::new(&self.inner, spec.place.id.as_str().to_owned(), progress);
        match job.create(spec).await {
            Ok(vm) => Ok(vm),
            Err(e) => Err(job.clean_up(e).await),
        }
    }

    async fn delete_iso(&self, iso: &IsoImage) -> Result<()> {
        let (node, volid) = parse_iso(iso.r#ref.id.as_str())
            .ok_or_else(|| invalid(format!("{} isn't a Proxmox ISO", iso.name)))?;
        Job::new(&self.inner, node.to_owned(), Progress::ignore())
            .delete_volume(volid, Phase::CleaningUp)
            .await
    }

    /// Refuses unless the guest is stopped and idle; PVE refuses a protected guest itself.
    async fn delete_vm(&self, vm: &ObjectRef, was: Option<&Confirmed>) -> Result<TaskHandle> {
        let inner = &self.inner;
        let at = inner.locate(vm).await?;
        let s = inner.status(&at).await?;
        let state = convert::power_state(
            s.status.as_deref(),
            s.qmpstatus.as_deref(),
            s.lock.as_deref(),
        );
        if let Some(why) = convert::delete_refusal(state) {
            return Err(Error::InvalidState {
                message: why.into(),
                ctx: ctx("delete VM"),
            });
        }
        // Last, so nothing else is read between this and the delete.
        if let Some(was) = was.filter(|w| w.revision != Revision::NotNeeded) {
            let config: HashMap<String, serde_json::Value> = inner
                .client
                .get(&format!("{}/config", at.path()), "get guest config")
                .await?;
            let now = convert::revision(Some(&config));
            if now != was.revision || now == Revision::Unreadable {
                return Err(Error::InvalidState {
                    message: VM_CHANGED.into(),
                    ctx: ctx("delete VM"),
                });
            }
        }
        let data = inner
            .client
            .call(
                Method::DELETE,
                &convert::destroy_path(&at.node, at.t, at.vmid),
                &[],
                "delete VM",
            )
            .await?;
        Ok(inner.handle(data, "Delete", inner.target(vm)))
    }
}

#[cfg(test)]
mod tests {
    use baud_core::{ConnectionId, Firmware};
    use serde_json::Value;

    use super::plan::{
        Hardware, create_form, imports, iso_file_name, nic_model, plan_from_metadata,
        uploads_disk_images, vm_name,
    };
    use super::*;
    use crate::model::ImportMetadata;

    fn data<T: serde::de::DeserializeOwned>(json: &str) -> T {
        let mut v: Value = serde_json::from_str(json).unwrap();
        serde_json::from_value(v["data"].take()).unwrap()
    }

    fn lab_facts(privs: &[(&str, &[&str])]) -> NodeFacts {
        let mut nodes: Vec<NodeEntry> = data(include_str!("../fixtures/nodes.json"));
        NodeFacts {
            node: nodes.remove(0),
            storages: data(include_str!("../fixtures/node_storage.json")),
            bridges: data(include_str!("../fixtures/node_network_bridges.json")),
            privs: privs
                .iter()
                .map(|(p, v)| {
                    (
                        p.to_string(),
                        Some(v.iter().map(|s| s.to_string()).collect()),
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn privileges_filter_storages_stores_and_bridges() {
        let conn = ConnectionId::new();
        let f = lab_facts(&[
            ("/storage/local-lvm", &["Datastore.Audit"]),
            ("/storage/local", &["Datastore.AllocateSpace"]),
            ("/sdn/zones/localnetwork/vmbr0", &["SDN.Audit"]),
        ]);
        let p = place(conn, &f, &[], "8.2.2");
        assert!(p.storages.is_empty() && p.stores.is_empty() && p.networks.is_empty());
        let f = lab_facts(&[
            ("/storage/local", &["Datastore.AllocateTemplate"]),
            ("/sdn/zones/localnetwork/vmbr0", &["SDN.Use"]),
        ]);
        let p = place(conn, &f, &[], "8.2.2");
        assert_eq!(
            (p.storages.len(), p.stores.len(), p.networks.len()),
            (1, 1, 1),
            "unread paths count as allowed"
        );
    }

    /// Only `import` storages on PVE 8.4+ stage disk images and OVAs, so the New VM
    /// dialog offers no `iso` storage for them.
    #[test]
    fn import_storages_stage_disks_from_8_4_and_vnets() {
        let conn = ConnectionId::new();
        let mut f = lab_facts(&[]);
        f.storages.push(serde_json::from_value(serde_json::json!({"storage": "imp", "type": "nfs", "content": "import,images", "active": 1, "shared": 1, "avail": 5u64 << 30})).unwrap());
        f.storages.push(serde_json::from_value(serde_json::json!({"storage": "esx", "type": "esxi", "content": "import", "active": 1})).unwrap());
        let vnets: Vec<Vnet> = serde_json::from_value(
            serde_json::json!([{"vnet": "lab", "zone": "z1", "alias": "Lab net"}]),
        )
        .unwrap();
        let p = place(conn, &f, &vnets, "8.4.1");
        assert_eq!(
            p.stores
                .iter()
                .map(|s| (s.name.as_str(), s.isos, s.disks))
                .collect::<Vec<_>>(),
            [("imp", false, true), ("local", true, false)]
        );
        let old = place(conn, &f, &vnets, "8.3.4");
        assert_eq!(
            old.stores
                .iter()
                .map(|s| (s.name.as_str(), s.disks))
                .collect::<Vec<_>>(),
            [("local", false)]
        );
        assert_eq!(
            p.storages
                .iter()
                .map(|s| s.detail.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["NFS, shared · 5 GB free", "LVM-thin · 19.87 GB free"]
        );
        assert_eq!(
            p.networks
                .iter()
                .map(|n| (n.id.as_str(), n.detail.as_deref().unwrap()))
                .collect::<Vec<_>>(),
            [
                ("lab", "Lab net (SDN VNet in zone z1)"),
                ("vmbr0", "Linux bridge on ens192")
            ]
        );
        assert_eq!(bridge_acl("lab", &vnets), "/sdn/zones/z1/lab");
        assert!(f.storages.iter().any(imports));
        assert!(
            !uploads_disk_images("8.3.5")
                && uploads_disk_images("8.4.0")
                && uploads_disk_images("10.0")
        );
    }

    #[test]
    fn names() {
        assert_eq!(vm_name("  My web_server 01 ").unwrap(), "My-web-server-01");
        assert_eq!(
            vm_name("baud-test-1764-blank").unwrap(),
            "baud-test-1764-blank"
        );
        assert_eq!(vm_name("db.example..com-").unwrap(), "db.example.com");
        assert_eq!(vm_name("ünïcode✓ vm").unwrap(), "ncode-vm");
        assert!(vm_name(" ✓ ").is_err());
        assert_eq!(
            iso_file_name("Debian 12 (netinst).ISO"),
            "Debian_12__netinst_.ISO"
        );
        assert_eq!(iso_file_name("C:\\isos\\tools.img"), "tools.img");
        assert_eq!(iso_file_name("installer"), "installer.iso");
    }

    fn hw<'a>(ostype: &'a str, firmware: Firmware, network: Option<&'a str>) -> Hardware<'a> {
        Hardware {
            cpus: 2,
            memory_mib: 2048,
            ostype,
            firmware,
            storage: "local-lvm",
            network,
            nic_model: nic_model(ostype),
        }
    }

    fn get<'f>(form: &'f [(String, String)], k: &str) -> Option<&'f str> {
        form.iter().find(|(fk, _)| fk == k).map(|(_, v)| v.as_str())
    }

    /// The package's boot disk boots first, though a data disk comes before it by bus name.
    #[test]
    fn the_package_boot_order_decides_the_disk_order() {
        let meta: ImportMetadata = data(
            r#"{"data":{"create-args":{"boot":"order=scsi0;sata0"},"disks":{
                "ide0":{"volid":"local:import/a.ova/data.vmdk"},
                "sata0":{"volid":"local:import/a.ova/two.vmdk"},
                "scsi0":{"volid":"local:import/a.ova/boot.vmdk"}}}}"#,
        );
        let p = plan_from_metadata(&meta, "local-lvm", false);
        let keys: Vec<&str> = p.disks.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["scsi0", "sata0", "ide0"]);
        let f = create_form(107, "a", &hw("l26", Firmware::Bios, None), &p.disks, None);
        assert_eq!(get(&f, "boot"), Some("order=scsi0;sata0;ide0"));
    }
}
