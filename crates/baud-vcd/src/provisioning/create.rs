//! New VMs: blank, from a disk, from an appliance.

use std::time::SystemTime;

use baud_core::tuning::SERVER_TASK_LIMIT;
use baud_core::{
    Error, Firmware, HardwareChange, ImageClass, IsoImage, LocalImage, Media, NewVm, ObjectKind,
    ObjectRef, Phase, Progress, PropertyValues, Result, VmSource, clean_name,
};
use baud_image::ovf::edit::{resolve_size, set_property_values, vmware_system_type};
use baud_image::{Outgoing, Package, Staging};
use serde_json::{Value, json};

use super::bodies::{BlankVm, NewItem, SourcedVm, compose_xml, instantiate_xml, nics};
use super::{Job, NAME_MAX, Placement, disk_adapter, hardware_version, list};
use crate::facet::text;
use crate::model::TaskJson;
use crate::{VcdProvider, convert, ctx};

const COMPOSE_TYPE: &str = "application/vnd.vmware.vcloud.composeVAppParams+xml";
const INSTANTIATE_TYPE: &str = "application/vnd.vmware.vcloud.instantiateVAppTemplateParams+xml";
/// The disk's name inside a package made for a lone disk image.
const DISK_FILE: &str = "disk1.vmdk";
/// The guest id when none is given.
pub(super) const OTHER_64: &str = "otherGuest64";
const PRODUCT_SECTIONS_TYPE: &str = "application/vnd.vmware.vcloud.productSections+xml";
const XML_ACCEPT: &str = "application/*+xml;version=39.1";

impl VcdProvider {
    /// Makes a VM named `name` from the template's first VM, in a new vApp of that name or in
    /// the vApp `at` joins; returns the VM's href.
    async fn instantiate(
        &self,
        at: &Placement,
        template_href: &str,
        name: &str,
        job: &mut Job<'_>,
    ) -> Result<String> {
        let progress = job.progress;
        progress.check()?;
        progress.report(Phase::Creating, 0, Some(100));
        let template: Value = self.client().get(template_href, "get template").await?;
        let first = list(&template, "/children/vm")
            .first()
            .ok_or_else(|| Error::Invalid {
                message: "The package describes no VM.".into(),
                ctx: ctx("create vm"),
            })?;
        let vm = text(first, "href")
            .ok_or_else(|| Error::Protocol("the template's VM has no href".into()))?;
        let nics = nics(first);
        let item = SourcedVm {
            name,
            vm,
            nics: &nics,
            storage: at.storage.as_deref(),
        };
        if let Some(join) = &at.join {
            return self
                .recompose(at, join, &NewItem::Sourced(item), name, job)
                .await;
        }
        let body = instantiate_xml(template_href, &item, at.network.as_ref());
        let reply: Value = self
            .client()
            .post(&at.link, Some((INSTANTIATE_TYPE, body)), "create vm")
            .await?;
        let vapp = text(&reply, "href")
            .ok_or_else(|| Error::Protocol("the reply names no vApp".into()))?
            .to_owned();
        job.made.vapp = Some(vapp.clone());
        self.wait_reply(&reply, Phase::Creating, progress).await?;
        job.made.whole = true;

        let vapp_json: Value = self.client().get(&vapp, "get vapp").await?;
        // Probe admits single-VM packages only, so the vApp holds just this VM.
        list(&vapp_json, "/children/vm")
            .first()
            .and_then(|v| text(v, "href"))
            .map(str::to_owned)
            .ok_or_else(|| Error::Protocol("the new vApp has no VM".into()))
    }

    /// Sets what `spec` asks of a new VM that its source didn't: CPUs, memory, guest OS and
    /// firmware in one `reconfigureVm`, then hardware virtualization; nothing to do sends nothing.
    async fn adjust(&self, vm_href: &str, spec: &NewVm, progress: &Progress) -> Result<()> {
        progress.check()?;
        let vm: Value = self.client().get(vm_href, "get vm hardware").await?;
        let cfg = crate::hardware::config(&vm)?;
        let change = cfg.trim(&HardwareChange {
            cpus: spec.cpus,
            memory_mib: spec.memory_mib,
            guest_os: spec.guest_os.clone(),
            nested_virtualization: spec.nested_virtualization.then_some(true),
            ..Default::default()
        });
        let mut body = crate::hardware::reconfigure_body(&vm, &cfg, &change)?;
        let section = body
            .pointer_mut("/section/0")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| Error::Protocol("no VmSpecSection".into()))?;
        let mut other = false;
        if let Some(fw) = spec.firmware {
            let want = if fw == Firmware::Efi { "efi" } else { "bios" };
            if section
                .get("firmware")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
                .as_deref()
                != Some(want)
            {
                section.insert("firmware".into(), json!(want));
                other = true;
            }
        }
        let rest = HardwareChange {
            nested_virtualization: None,
            ..change.clone()
        };
        if !rest.is_empty() || other {
            let task: TaskJson = self
                .client()
                .post(
                    &format!("{vm_href}/action/reconfigureVm"),
                    Some((crate::hardware::VM_CONTENT_TYPE, body.to_string())),
                    "create vm",
                )
                .await?;
            self.wait(&task, Phase::Creating, progress).await?;
        }
        if change.nested_virtualization == Some(true) {
            let href = crate::hardware::nested_link(&vm, true)?;
            let task: TaskJson = self.client().post(&href, None, "create vm").await?;
            self.wait(&task, Phase::Creating, progress).await?;
        }
        Ok(())
    }

    /// Gives the new VM the property values the user set, before it first starts: in its
    /// product sections, which Cloud Director passes to the guest as its OVF environment.
    async fn set_properties(
        &self,
        vm_href: &str,
        values: &PropertyValues,
        progress: &Progress,
    ) -> Result<()> {
        if values.0.is_empty() {
            return Ok(());
        }
        progress.check()?;
        let href = format!("{vm_href}/productSections/");
        let (_, xml) = (self.client())
            .get_bytes(&href, XML_ACCEPT, "get vm properties")
            .await?;
        let xml = String::from_utf8(xml)
            .map_err(|_| Error::Protocol("the product sections aren't UTF-8".into()))?;
        let body = set_property_values(&xml, &values.0)?;
        let task: TaskJson = (self.client())
            .put(&href, (PRODUCT_SECTIONS_TYPE, body), "set vm properties")
            .await?;
        self.wait(&task, Phase::Creating, progress).await
    }

    /// Powers the finished VM on. Once sent it isn't canceled; a failure keeps the VM (it
    /// is whole, only stopped) and says so.
    async fn power_on(&self, vm_href: &str, progress: &Progress) -> Result<()> {
        let started = async {
            let task: TaskJson = self
                .client()
                .post(&format!("{vm_href}/power/action/powerOn"), None, "power on")
                .await?;
            self.inner.finish(&task).await
        };
        started.await.map_err(|e| Error::InvalidState {
            message: format!("The VM was created but didn't start. {}", e.user_message()),
            ctx: ctx("power on"),
        })?;
        progress.report(Phase::Creating, 100, Some(100));
        Ok(())
    }

    fn vm_ref(&self, vm_href: &str) -> Result<ObjectRef> {
        let uuid = convert::href_uuid(vm_href, "vm-")
            .ok_or_else(|| Error::Protocol("not a VM href".into()))?;
        Ok(ObjectRef::new(
            self.inner.info.conn,
            ObjectKind::Vm,
            convert::vm_urn(uuid),
        ))
    }

    /// A staging template's name: the VM's, made unique.
    fn staging_name(name: &str) -> String {
        let stamp = baud_core::rfc3339_utc(SystemTime::now()).replace(['-', ':', 'T', 'Z'], "");
        clean_name(&format!("{name}-upload-{stamp}"), NAME_MAX)
    }

    async fn create_blank(
        &self,
        spec: &NewVm,
        name: &str,
        disk_gib: u64,
        iso: Option<&IsoImage>,
        job: &mut Job<'_>,
    ) -> Result<String> {
        let progress = job.progress;
        let (cpus, memory_mib) = (spec.cpus.unwrap(), spec.memory_mib.unwrap());
        let at = self.placement(spec, "composeVApp").await?;
        let os = spec.guest_os.as_deref().unwrap_or(OTHER_64);
        let hwv = hardware_version(self.client(), &at.vdc, &at.hardware);
        let adapter = disk_adapter(&hwv.await?, os);
        let blank = BlankVm {
            name,
            os,
            cpus,
            memory_mib,
            disk_mib: disk_gib * 1024,
            adapter: &adapter,
            hardware: &at.hardware,
            storage: at.storage.as_deref(),
        };
        progress.check()?;
        progress.report(Phase::Creating, 0, Some(100));
        let vm_href = match &at.join {
            Some(join) => {
                self.recompose(&at, join, &NewItem::Blank(blank), name, job)
                    .await?
            }
            None => {
                let body = compose_xml(&blank, at.network.as_ref());
                let reply: Value = self
                    .client()
                    .post(&at.link, Some((COMPOSE_TYPE, body)), "create vm")
                    .await?;
                let vapp = text(&reply, "href")
                    .ok_or_else(|| Error::Protocol("the reply names no vApp".into()))?
                    .to_owned();
                job.made.vapp = Some(vapp.clone());
                self.wait_reply(&reply, Phase::Creating, progress).await?;
                job.made.whole = true;
                let vapp_json: Value = self.client().get(&vapp, "get vapp").await?;
                list(&vapp_json, "/children/vm")
                    .first()
                    .and_then(|v| text(v, "href"))
                    .ok_or_else(|| Error::Protocol("the new vApp has no VM".into()))?
                    .to_owned()
            }
        };
        self.adjust(&vm_href, spec, progress).await?;
        if let Some(iso) = iso {
            progress.check()?;
            let vm = self.vm_ref(&vm_href)?;
            let drive = Media::drives(self, &vm)
                .await?
                .into_iter()
                .next()
                .map(|d| d.id);
            let drive =
                drive.ok_or_else(|| Error::Protocol("the new VM has no CD drive".into()))?;
            let inserted = Media::insert(self, &vm, &drive, iso).await?.info;
            let step = Some((progress, Phase::Creating));
            self.inner.wait(inserted, SERVER_TASK_LIMIT, step).await?;
        }
        Ok(vm_href)
    }

    async fn create_from_disk(
        &self,
        spec: &NewVm,
        name: &str,
        image: &LocalImage,
        grow_to_gib: Option<u64>,
        store: Option<&ObjectRef>,
        job: &mut Job<'_>,
    ) -> Result<String> {
        let progress = job.progress;
        let (cpus, memory_mib) = (spec.cpus.unwrap(), spec.memory_mib.unwrap());
        let at = self.placement(spec, "instantiateVAppTemplate").await?;
        let catalog = self.catalog(store, "create vm").await?;
        let staging = Staging::new()?;
        let disk = staging
            .ensure_stream_optimized(image.clone(), progress)
            .await?;
        let capacity = disk
            .virtual_bytes
            .ok_or_else(|| Error::Local("the disk's size is unknown".into()))?;
        // Grown in the descriptor: the new VM is a linked clone where the VDC fast-provisions,
        // and VCD won't resize a linked clone's disk ("…while the virtual machine has
        // snapshots"), while it does make a disk larger than its VMDK.
        let capacity = capacity.max(grow_to_gib.unwrap_or(0) << 30);
        let descriptor = baud_image::ovf::single_disk(&baud_image::ovf::SingleDisk {
            vm_name: name,
            cpus,
            memory_mib,
            os_type: spec.guest_os.as_deref().unwrap_or(OTHER_64),
            firmware: spec.firmware.unwrap_or(Firmware::Bios),
            disk_href: DISK_FILE,
            disk_file_bytes: disk.file_bytes,
            capacity_bytes: capacity,
            network: at.network.as_ref().map(|(n, _)| n.as_str()),
        });
        let package = Package {
            descriptor,
            files: vec![Outgoing::whole(DISK_FILE, &disk)],
        };
        let template = self
            .upload_template(&catalog, &Self::staging_name(name), &package, &staging, job)
            .await?;
        drop(staging);
        let vm_href = self.instantiate(&at, &template, name, job).await?;
        self.adjust(&vm_href, spec, progress).await?;
        Ok(vm_href)
    }

    async fn create_from_appliance(
        &self,
        spec: &NewVm,
        name: &str,
        job: &mut Job<'_>,
    ) -> Result<String> {
        let VmSource::Appliance {
            image,
            store,
            size,
            properties,
        } = &spec.source
        else {
            unreachable!("called for appliances")
        };
        let progress = job.progress;
        let at = self.placement(spec, "instantiateVAppTemplate").await?;
        let catalog = self.catalog(store.as_ref(), "create vm").await?;
        if image.kind.class() != ImageClass::Appliance {
            return Err(Error::Invalid {
                message: format!("{} isn't an OVF or OVA.", image.kind.label()),
                ctx: ctx("create vm"),
            });
        }
        let staging = Staging::new()?;
        let mut package = staging.vmware_package(image, progress).await?;
        package.descriptor = vmware_system_type(&package.descriptor, &at.hardware)?;
        // Cloud Director deploys only the default size, so the uploaded descriptor is already pruned.
        if let Some(size) = (image.appliance.as_ref()).and_then(|a| a.size(size.as_deref())) {
            let (descriptor, unused) = resolve_size(&package.descriptor, &size.id)?;
            package.descriptor = descriptor;
            package.files.retain(|f| !unused.contains(&f.name));
        }
        let template = self
            .upload_template(&catalog, &Self::staging_name(name), &package, &staging, job)
            .await?;
        drop(staging);
        let vm_href = self.instantiate(&at, &template, name, job).await?;
        self.adjust(&vm_href, spec, progress).await?;
        self.set_properties(&vm_href, properties, progress).await?;
        Ok(vm_href)
    }

    pub(super) async fn create(&self, spec: &NewVm, job: &mut Job<'_>) -> Result<ObjectRef> {
        let progress = job.progress;
        let name = clean_name(&spec.name, NAME_MAX);
        spec.validate()?;
        progress.report(Phase::Preparing, 0, None);
        let vm_href = match &spec.source {
            VmSource::Blank { disk_gib, iso } => {
                self.create_blank(spec, &name, *disk_gib, iso.as_ref(), job)
                    .await?
            }
            VmSource::Disk {
                image,
                grow_to_gib,
                store,
            } => {
                self.create_from_disk(spec, &name, image, *grow_to_gib, store.as_ref(), job)
                    .await?
            }
            VmSource::Appliance { .. } => self.create_from_appliance(spec, &name, job).await?,
        };
        let vm = self.vm_ref(&vm_href)?;
        // From here the VM stays, whatever happens.
        (job.made.vapp, job.made.joined, job.made.whole) = (None, None, false);
        if let Some(template) = job.made.template.take() {
            progress.report(Phase::Creating, 100, Some(100));
            if let Err(e) = self.remove(&template, progress).await {
                progress.note(format!(
                    "Couldn't clean up the template uploaded for {name} ({}). Delete it in its catalog.",
                    e.user_message()
                ));
            }
        }
        if spec.power_on {
            self.power_on(&vm_href, progress).await?;
        }
        Ok(vm)
    }
}
