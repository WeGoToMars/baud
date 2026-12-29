//! Creating the VM: blank, or imported from a disk image or an appliance.

use baud_core::{Error, Firmware, NewVm, Phase, Progress, Result, VmSource};
use baud_image::{Outgoing, Package, Staging};

use super::import::{self, Placement};
use super::inventory::{self, Inventory};
use super::spec::{self, Overrides};
use super::{DEFAULT_GUEST, GIB, guests, invalid, wait_task};
use crate::VsphereProvider;
use crate::convert::{self, ctx};
use crate::vim::{self, MoRef};

/// Where a new VM goes, checked against the inventory.
pub(super) struct Resolved<'a> {
    target: inventory::Target<'a>,
    datastore: &'a inventory::Datastore,
    network: Option<&'a inventory::Network>,
    host: Option<MoRef>,
}

pub(super) fn resolve<'a>(inv: &'a Inventory, spec: &NewVm) -> Result<Resolved<'a>> {
    let op = "create vm";
    let target = inv
        .target(&spec.place)
        .ok_or_else(|| invalid("that place is gone; refresh and pick another", op))?;
    let datastores = inv.usable_datastores(target.compute);
    let datastore = match &spec.storage {
        Some(id) => datastores
            .iter()
            .find(|d| d.id == *id)
            .copied()
            .ok_or_else(|| invalid("that datastore isn't usable there", op))?,
        None => datastores.first().copied().ok_or_else(|| {
            invalid(
                format!("{} has no usable datastore", target.compute.name),
                op,
            )
        })?,
    };
    let network = match &spec.network {
        Some(id) => Some(
            inv.usable_networks(target.compute)
                .into_iter()
                .find(|n| n.moref.value == *id)
                .ok_or_else(|| invalid("that network isn't available there", op))?,
        ),
        None => None,
    };
    let host = inv
        .host_for(
            target.compute,
            &datastore.id,
            network.map(|n| n.moref.value.as_str()),
        )
        .map_err(|message| Error::InvalidState {
            message,
            ctx: ctx(op),
        })?;
    Ok(Resolved {
        target,
        datastore,
        network,
        host,
    })
}

impl VsphereProvider {
    pub(super) async fn create_blank(
        &self,
        spec: &NewVm,
        name: &str,
        r: &Resolved<'_>,
        inv: &Inventory,
        progress: &Progress,
    ) -> Result<MoRef> {
        let inner = &self.inner;
        let op = "create vm";
        let VmSource::Blank { disk_gib, iso } = &spec.source else {
            unreachable!("called for blank VMs")
        };
        let (cpus, memory_mib) = (spec.cpus.unwrap(), spec.memory_mib.unwrap());
        let guest = spec.guest_os.as_deref().unwrap_or(DEFAULT_GUEST);
        let opt = inner
            .config_option(r.target.compute.env_browser.as_ref())
            .await;
        let recommended = opt
            .guests
            .iter()
            .find(|g| g.os.id == guest)
            .and_then(|g| g.firmware);
        let iso_path = match iso {
            Some(i) => {
                let (ds, path) = inner.iso_location(inv, i.r#ref.id.as_str())?;
                Some(format!("[{}] {path}", ds.name))
            }
            None => None,
        };
        let backing = r.network.and_then(|n| n.backing());
        let config = spec::blank_config(&spec::Blank {
            name,
            guest_id: guest,
            cpus,
            memory_mib,
            firmware: spec.firmware.or(recommended).unwrap_or(Firmware::Bios),
            datastore_name: &r.datastore.name,
            disk_kib: disk_gib * 1024 * 1024,
            controller: guests::disk_controller(&opt, guest),
            ide_key: opt.ide_key.unwrap_or(200),
            iso: iso_path.as_deref(),
            nic: backing.as_ref(),
            nested: spec.nested_virtualization,
        });
        progress.check()?;
        progress.report(Phase::Creating, 0, None);
        let body = vim::create_vm(
            &r.target.dc.vm_folder,
            &config,
            &r.target.pool,
            r.host.as_ref(),
        );
        let resp = inner.client.call(&body, op).await?;
        let result = wait_task(inner, &resp, op).await?;
        result
            .as_ref()
            .and_then(convert::moref)
            .ok_or_else(|| Error::Protocol("the new VM wasn't named".into()))
    }

    /// A disk image as the first disk of a one-disk OVF, imported.
    pub(super) async fn create_from_disk(
        &self,
        spec: &NewVm,
        name: &str,
        r: &Resolved<'_>,
        progress: &Progress,
    ) -> Result<MoRef> {
        let VmSource::Disk {
            image, grow_to_gib, ..
        } = &spec.source
        else {
            unreachable!("called for disk images")
        };
        let (cpus, memory_mib) = (spec.cpus.unwrap(), spec.memory_mib.unwrap());
        progress.report(Phase::Preparing, 0, None);
        let staging = Staging::new()?;
        let vmdk = staging
            .ensure_stream_optimized(image.clone(), progress)
            .await?;
        let capacity = vmdk
            .virtual_bytes
            .or(image.virtual_bytes)
            .ok_or_else(|| Error::Local("couldn't tell how big the disk is".into()))?;
        let file = Outgoing::whole("disk1.vmdk", &vmdk);
        let descriptor = baud_image::ovf::single_disk(&baud_image::ovf::SingleDisk {
            vm_name: name,
            cpus,
            memory_mib,
            os_type: spec.guest_os.as_deref().unwrap_or(DEFAULT_GUEST),
            firmware: spec.firmware.unwrap_or(Firmware::Bios),
            disk_href: &file.name,
            disk_file_bytes: file.len,
            capacity_bytes: capacity,
            network: r.network.map(|n| n.name.as_str()),
        });
        let pkg = Package {
            descriptor,
            files: vec![file],
        };
        let overrides = Overrides {
            drop_nics: r.network.is_none(),
            nested: spec.nested_virtualization,
            ..Default::default()
        };
        let vm = import::run(&self.inner, name, &pkg, &placement(r), &overrides, progress).await?;
        if let Some(gib) = grow_to_gib.filter(|g| g.saturating_mul(GIB) > capacity) {
            progress.report(Phase::Creating, 0, None);
            let grown = self.inner.grow_disk(&vm, gib).await;
            // After a cancel, `create_vm` removes the VM, whether its disk grew or not.
            if let Err(e) = grown
                && !progress.is_canceled()
            {
                return Err(Error::InvalidState {
                    message: format!(
                        "The VM was created, but its disk couldn't be grown. {}",
                        e.user_message()
                    ),
                    ctx: ctx("grow disk"),
                });
            }
        }
        Ok(vm)
    }

    /// An OVF or OVA, with disks that aren't stream-optimized converted first.
    pub(super) async fn create_from_appliance(
        &self,
        spec: &NewVm,
        name: &str,
        r: &Resolved<'_>,
        progress: &Progress,
    ) -> Result<MoRef> {
        let VmSource::Appliance {
            image,
            size,
            properties,
            ..
        } = &spec.source
        else {
            unreachable!("called for appliances")
        };
        if image.kind.class() != baud_core::ImageClass::Appliance {
            return Err(invalid(
                format!("{} isn't an OVF or OVA", image.kind.label()),
                "create vm",
            ));
        }
        progress.report(Phase::Preparing, 0, None);
        let staging = Staging::new()?;
        let pkg = staging.vmware_package(image, progress).await?;
        let set: Vec<(&str, &str)> = (properties.0.iter())
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        // vCenter gives the guest its OVF environment at power-on; a standalone host doesn't,
        // so it goes in as `ovftool --X:injectOvfEnv` puts it.
        let about = &self.inner.sc.about;
        let env = match image.appliance.as_ref() {
            Some(a) if !about.is_vcenter() && !a.properties.is_empty() => {
                let values = a.values_at(size.as_deref(), properties);
                Some(baud_image::ovf::environment(
                    ("VMware ESXi", &about.version),
                    &values,
                ))
            }
            _ => None,
        };
        let overrides = Overrides {
            cpus: spec.cpus,
            memory_mib: spec.memory_mib,
            guest_id: spec.guest_os.as_deref(),
            firmware: spec.firmware,
            drop_nics: r.network.is_none(),
            nested: spec.nested_virtualization,
            size: size.as_deref(),
            properties: &set,
            ovf_env: env.as_deref(),
        };
        import::run(&self.inner, name, &pkg, &placement(r), &overrides, progress).await
    }
}

fn placement(r: &Resolved<'_>) -> Placement {
    Placement {
        pool: r.target.pool.clone(),
        folder: r.target.dc.vm_folder.clone(),
        host: r.host.clone(),
        datastore: r.datastore.moref(),
        network: r.network.map(|n| n.moref.clone()),
    }
}
