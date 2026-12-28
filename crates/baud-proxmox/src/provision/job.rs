//! One long call, an upload or a new VM, and what it made on the server, removed again when it
//! fails.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Instant, SystemTime};

use baud_core::tuning::PROXMOX_STOP_WAIT;
use baud_core::{
    Error, Firmware, ImageKind, IsoImage, LocalImage, NewVm, ObjectKind, ObjectRef, Phase,
    Progress, Result, TaskRef, TaskState, Upload, VmSource, VmdkVariant,
};
use baud_image::{FileBody, Meter, Staging};
use futures::StreamExt;
use reqwest::Method;
use serde_json::Value;
use uuid::Uuid;

use super::invalid;
use super::plan::{
    Hardware, NO_SIZES_OR_PROPERTIES, Plan, create_form, disk_bus, disk_opts, disk_size,
    file_based, imports, iso_file_name, iso_ref, merge_package_args, needs_import, needs_room,
    nic_model, parse_iso, parse_store, percent, plan_from_metadata, unpack_store,
    uploads_disk_images, vm_name, volid_storage,
};
use crate::Inner;
use crate::convert::{self, GuestType, guest_path, seg};
use crate::model::{ContentItem, GuestStatus, ImportMetadata, StorageEntry, TaskLogLine};
use crate::multipart::{self, UploadBody};

const GIB: u64 = 1 << 30;

/// The VM a call makes. PVE frees the id when a create fails, and the next VM made gets it, so
/// the id alone doesn't say whose VM it is: the UUID does.
#[derive(Clone)]
struct NewGuest {
    vmid: u32,
    uuid: String,
}

impl NewGuest {
    /// Whether `config`, read under its id, is still its own. `None` when it has no UUID: PVE
    /// writes the config's values, the UUID with them, once the disks are made.
    fn owns(&self, config: &HashMap<String, Value>) -> Option<bool> {
        let smbios = config.get("smbios1")?.as_str()?;
        let uuid = smbios.split(',').find_map(|kv| kv.strip_prefix("uuid="))?;
        Some(uuid.eq_ignore_ascii_case(&self.uuid))
    }
}

fn not_ours(vmid: u32) -> Error {
    invalid(format!(
        "VM {vmid} isn't the one baud made: it was replaced or changed meanwhile"
    ))
}

/// One long call: what it made on the server, so a failure can take it away again.
pub(super) struct Job<'a> {
    inner: &'a Inner,
    pub(super) node: String,
    progress: Progress,
    vm: Option<NewGuest>,
    /// The VM has its disks: a failure from here keeps it, and only a cancel removes it.
    whole: bool,
    /// Volumes uploaded and not removed yet.
    staged: Vec<String>,
}

impl<'a> Job<'a> {
    pub(super) fn new(inner: &'a Inner, node: String, progress: Progress) -> Self {
        Self {
            inner,
            node,
            progress,
            vm: None,
            whole: false,
            staged: Vec::new(),
        }
    }

    fn client(&self) -> &crate::client::Client {
        &self.inner.client
    }

    pub(super) async fn storages(&self) -> Result<Vec<StorageEntry>> {
        self.client()
            .get(
                &format!("nodes/{}/storage?enabled=1", seg(&self.node)),
                "list storages",
            )
            .await
    }

    /// Waits for a task. When `cancellable` and the call is canceled, stops the task and
    /// fails with [`Error::Canceled`]. `Importing` reports the log's `(n%)` as it goes.
    pub(super) async fn wait(&self, upid: &str, phase: Phase, cancellable: bool) -> Result<()> {
        let u = convert::parse_upid(upid)
            .ok_or_else(|| Error::Protocol(format!("not a task id: {upid}")))?;
        let base = format!("nodes/{}/tasks/{}", seg(u.node), seg(upid));
        let mut next_line = 0u64;
        let mut stopped_at: Option<Instant> = None;
        self.progress
            .report(phase, 0, (phase == Phase::Importing).then_some(100));
        let inner = self.inner;
        let mut polls =
            baud_core::poll_until_done(|| inner.task_status(upid), baud_core::tuning::TASK_POLL);
        while let Some(info) = polls.next().await {
            let info = info?;
            if info.state.is_terminal() {
                if stopped_at.is_some() {
                    return Err(Error::Canceled);
                }
                return match info.state {
                    TaskState::Succeeded => Ok(()),
                    TaskState::Canceled => Err(Error::Canceled),
                    _ => Err(Error::TaskFailed {
                        task: TaskRef {
                            conn: self.inner.info.conn,
                            id: upid.into(),
                        },
                        message: info
                            .error
                            .map(|e| e.message)
                            .unwrap_or_else(|| "Proxmox VE gave no reason".into()),
                    }),
                };
            }
            if stopped_at.is_some_and(|at| at.elapsed() > PROXMOX_STOP_WAIT) {
                return Err(Error::Canceled);
            }
            if phase == Phase::Importing {
                let path = format!("{base}/log?start={next_line}&limit=500");
                if let Ok(lines) = self
                    .client()
                    .get::<Vec<TaskLogLine>>(&path, "get task log")
                    .await
                {
                    next_line = lines.last().map_or(next_line, |l| l.n.max(next_line));
                    if let Some(p) = lines.iter().rev().find_map(|l| percent(&l.t)) {
                        self.progress.report(Phase::Importing, p, Some(100));
                    }
                }
            }
            if cancellable && stopped_at.is_none() && self.progress.is_canceled() {
                let stopped = self
                    .client()
                    .call(Method::DELETE, &base, &[], "stop task")
                    .await;
                baud_net::warn_cleanup(stopped, "stop Proxmox task");
                stopped_at = Some(Instant::now());
            }
        }
        Err(Error::Protocol("the task poll ended early".into()))
    }

    /// Waits for a mutation's reply: a UPID, or `null` when it finished at once.
    async fn wait_reply(&self, data: &Value, phase: Phase, cancellable: bool) -> Result<()> {
        match data.as_str() {
            Some(upid) => self.wait(upid, phase, cancellable).await,
            None => Ok(()),
        }
    }

    pub(super) async fn content(&self, storage: &str, content: &str) -> Result<Vec<ContentItem>> {
        let path = format!(
            "nodes/{}/storage/{}/content?content={content}",
            seg(&self.node),
            seg(storage)
        );
        self.client().get(&path, "list storage content").await
    }

    /// Uploads `file` as `name` into `storage`'s `content` (`iso` or `import`) and waits for
    /// the copy. Refuses to overwrite a file that's there. Returns the volid.
    async fn upload(
        &mut self,
        storage: &str,
        content: &str,
        file: &Path,
        name: &str,
    ) -> Result<String> {
        let volid = format!("{storage}:{content}/{name}");
        if self
            .content(storage, content)
            .await?
            .iter()
            .any(|c| c.volid == volid)
        {
            return Err(invalid(format!(
                "Storage '{storage}' already has a file named {name}. Rename the file, or remove the one there first."
            )));
        }
        let len = tokio::fs::metadata(file)
            .await
            .map_err(|e| Error::local_file(file, e))?
            .len();
        let meter = Meter::new(self.progress.clone(), Phase::Uploading, Some(len));
        let boundary = multipart::boundary();
        let (head, tail) = multipart::frame(&boundary, &[("content", content)], name);
        let body = UploadBody::new(head, FileBody::whole(file, meter.clone()).await?, tail);
        let total = body.len();
        let path = format!("nodes/{}/storage/{}/upload", seg(&self.node), seg(storage));
        let content_type = multipart::content_type(&boundary);
        let send = self.client().post_body(
            &path,
            &content_type,
            total,
            reqwest::Body::wrap(body),
            "upload",
        );
        let data = baud_image::guarded(send, &meter).await?;
        let upid = data
            .as_str()
            .ok_or_else(|| Error::Protocol("the upload reply had no task".into()))?;
        // From here the file may exist: a failure removes it.
        self.staged.push(volid.clone());
        self.wait(upid, Phase::Importing, true).await?;
        // `iso` content lists file sizes; `import` lists a disk image's virtual size.
        match self
            .content(storage, content)
            .await?
            .iter()
            .find(|c| c.volid == volid)
        {
            Some(c) if content != "iso" || c.size.is_none_or(|s| s == len) => Ok(volid),
            Some(c) => Err(invalid(format!(
                "{name} arrived with {} bytes instead of {len}",
                c.size.unwrap_or(0)
            ))),
            None => Err(invalid(format!(
                "{name} isn't on '{storage}' after the upload finished"
            ))),
        }
    }

    /// The `import` storage a disk image or OVA is staged in: the one picked, or the one with
    /// the most room. Refused below PVE 8.4 or without one.
    fn import_store<'s>(
        &self,
        store: Option<&ObjectRef>,
        storages: &'s [StorageEntry],
    ) -> Result<&'s StorageEntry> {
        let version = &self.inner.info.product_version;
        let found = match store {
            Some(r) => {
                let (_, name) = parse_store(r)?;
                storages.iter().find(|s| s.storage == name && imports(s))
            }
            None => storages
                .iter()
                .filter(|s| imports(s))
                .max_by_key(|s| s.avail.unwrap_or(0)),
        };
        found
            .filter(|_| uploads_disk_images(version))
            .ok_or_else(|| needs_import(version, &self.node))
    }

    /// Uploads a disk image into `import` storage for a new VM as a VMDK: as it is when it's
    /// one PVE reads, else converted to a stream-optimized one. Returns the volid.
    async fn stage_disk(
        &mut self,
        image: &LocalImage,
        import: &StorageEntry,
        stem: &str,
    ) -> Result<String> {
        // Holds a converted disk until it's uploaded.
        let staging;
        let image = match image.kind {
            ImageKind::Vmdk(VmdkVariant::Sparse | VmdkVariant::StreamOptimized) => image.clone(),
            _ => {
                staging = Staging::new()?;
                let vmdk = staging.ensure_stream_optimized(image.clone(), &self.progress);
                vmdk.await?
            }
        };
        needs_room("disk", &import.storage, import.avail, image.file_bytes)?;
        let name = format!("{stem}.vmdk");
        self.upload(&import.storage, "import", &image.path, &name)
            .await
    }

    /// An ISO for the new VM's drive, checked to be reachable from this node.
    fn cdrom(&self, iso: &IsoImage, storages: &[StorageEntry]) -> Result<String> {
        let not_ours = || invalid(format!("{} isn't a Proxmox ISO", iso.name));
        let (node, volid) = parse_iso(iso.r#ref.id.as_str()).ok_or_else(not_ours)?;
        let storage = volid_storage(volid).ok_or_else(not_ours)?;
        if node != self.node && !storages.iter().any(|s| s.storage == storage && s.shared) {
            return Err(invalid(format!(
                "{} is on {node}'s own storage '{storage}'. Pick an ISO on {} or on shared storage.",
                iso.name, self.node
            )));
        }
        Ok(volid.to_owned())
    }

    pub(super) async fn upload_iso(&mut self, upload: Upload) -> Result<IsoImage> {
        self.progress.report(Phase::Preparing, 0, None);
        let (_, storage) = parse_store(&upload.store)?;
        let image = &upload.image;
        if image.kind != ImageKind::Iso {
            return Err(invalid(format!(
                "{} is a {}, not an ISO image",
                upload.image.file_name(),
                image.kind.label()
            )));
        }
        let entry = self
            .storages()
            .await?
            .into_iter()
            .find(|s| s.storage == storage);
        needs_room(
            "ISO",
            &storage,
            entry.and_then(|s| s.avail),
            image.file_bytes,
        )?;
        let name = iso_file_name(&upload.name);
        let volid = self.upload(&storage, "iso", &image.path, &name).await?;
        self.staged.clear();
        Ok(IsoImage {
            r#ref: iso_ref(self.inner.info.conn, &self.node, &volid),
            name,
            catalog: Some(storage),
            size_bytes: Some(image.file_bytes),
        })
    }

    pub(super) async fn create(&mut self, spec: NewVm) -> Result<ObjectRef> {
        self.progress.report(Phase::Preparing, 0, None);
        let name = vm_name(&spec.name)?;
        spec.validate()?;
        let storages = self.storages().await?;
        let storage = match &spec.storage {
            Some(s) => s.clone(),
            None => storages
                .iter()
                .filter(|s| s.active && s.holds("images"))
                .max_by_key(|s| s.avail.unwrap_or(0))
                .map(|s| s.storage.clone())
                .ok_or_else(|| invalid(format!("No storage on {} can hold VM disks", self.node)))?,
        };
        // qcow2 on file storages, as PVE's GUI picks; BTRFS keeps its native raw.
        let file = storages
            .iter()
            .any(|s| s.storage == storage && file_based(s) && s.kind != "btrfs");
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let stem = format!("{name}-import-{stamp}");
        let plan = match spec.source {
            VmSource::Blank { disk_gib, iso } => {
                let key = format!("{}0", disk_bus(spec.guest_os.as_deref().unwrap_or("other")));
                let disk = format!("{storage}:{disk_gib}{}", disk_opts(&key, file));
                Plan {
                    disks: vec![(key, disk)],
                    cdrom: iso.map(|i| self.cdrom(&i, &storages)).transpose()?,
                    ..Plan::default()
                }
            }
            VmSource::Disk {
                image,
                grow_to_gib,
                store,
            } => {
                let import = self.import_store(store.as_ref(), &storages)?;
                let key = format!("{}0", disk_bus(spec.guest_os.as_deref().unwrap_or("other")));
                let volid = self.stage_disk(&image, import, &stem).await?;
                let disk = format!("{storage}:0,import-from={volid}{}", disk_opts(&key, file));
                Plan {
                    grow: grow_to_gib.map(|g| (key.clone(), g * GIB)),
                    disks: vec![(key, disk)],
                    importing: true,
                    ..Plan::default()
                }
            }
            VmSource::Appliance {
                image,
                store,
                size,
                properties,
            } => {
                if size.is_some() || !properties.0.is_empty() {
                    return Err(invalid(NO_SIZES_OR_PROPERTIES));
                }
                // Below 8.4 or without an import storage, say that before asking for a repack.
                let import = self.import_store(store.as_ref(), &storages)?;
                if image.kind != ImageKind::Ova {
                    // Without COPYFILE_DISABLE, macOS's tar puts `._` metadata files first.
                    return Err(invalid(format!(
                        "Proxmox VE imports appliances as OVA files. Pack {name} and the files it names into one, the OVF first: `COPYFILE_DISABLE=1 tar -cf vm.ova {name} <its disks>`, and pick that.",
                        name = image.file_name()
                    )));
                }
                // PVE unpacks members as stored, so a gzip one fails after the upload
                // ("invalid VMDK image descriptor", live on 8.4.21).
                let read = image.clone();
                let package = tokio::task::spawn_blocking(move || baud_image::ovf::read(&read))
                    .await
                    .map_err(|_| Error::internal())??;
                if package.files.iter().any(|f| f.compression.is_some()) {
                    return Err(invalid(format!(
                        "Proxmox VE can't import an OVA with compressed disks. Export {} again without compression.",
                        image.file_name()
                    )));
                }
                needs_room("OVA", &import.storage, import.avail, image.file_bytes)?;
                let working_storage = unpack_store(import, &storages, &self.node)?;
                Plan {
                    working_storage,
                    ..self
                        .appliance_import(&image, &import.storage, &storage, file, &stem)
                        .await?
                }
            }
        };

        let cpus = spec
            .cpus
            .or(plan.cpus)
            .ok_or_else(|| invalid("Choose how many CPUs the VM gets"))?;
        let memory_mib = spec
            .memory_mib
            .or(plan.memory_mib)
            .ok_or_else(|| invalid("Choose how much memory the VM gets"))?;
        let ostype = spec
            .guest_os
            .clone()
            .or(plan.ostype.clone())
            .unwrap_or_else(|| "other".into());
        let hw = Hardware {
            cpus,
            memory_mib,
            ostype: &ostype,
            firmware: spec.firmware.or(plan.firmware).unwrap_or(Firmware::Bios),
            storage: &storage,
            network: spec.network.as_deref(),
            nic_model: plan.nic_model.as_deref().unwrap_or(nic_model(&ostype)),
        };

        self.progress.check()?;
        self.progress.report(Phase::Creating, 0, None);
        let n = seg(&self.node);
        let uuid = Uuid::new_v4().to_string();
        let mut attempt = 0;
        let (vmid, reply) = loop {
            let id: Value = self
                .client()
                .get("cluster/nextid", "get next VM id")
                .await?;
            let vmid: u32 = id
                .as_str()
                .and_then(|s| s.parse().ok())
                .or(id.as_u64().and_then(|v| u32::try_from(v).ok()))
                .ok_or_else(|| Error::Protocol("no free VM id".into()))?;
            let mut form = create_form(vmid, &name, &hw, &plan.disks, plan.cdrom.as_deref());
            form.push(("smbios1".into(), format!("uuid={uuid}")));
            merge_package_args(&mut form, &plan.package_args);
            if let Some(s) = &plan.working_storage {
                form.push(("import-working-storage".into(), s.clone()));
            }
            let form: Vec<(&str, String)> =
                form.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            match self
                .client()
                .call(Method::POST, &format!("nodes/{n}/qemu"), &form, "create VM")
                .await
            {
                Ok(reply) => break (vmid, reply),
                // Someone took the id between `nextid` and here.
                Err(e) if attempt < 2 && e.to_string().contains("already exists") => attempt += 1,
                Err(e) => return Err(e),
            }
        };
        let made = NewGuest { vmid, uuid };
        self.vm = Some(made.clone());
        let phase = if plan.importing {
            Phase::Importing
        } else {
            Phase::Creating
        };
        self.wait_reply(&reply, phase, true).await?;
        self.whole = true;
        // Only an appliance's plan says its firmware, and PVE warns of this itself
        // (`efi-state-lost`). Said now, not when the plan is read: a create that fails has no VM.
        if plan.firmware == Some(Firmware::Efi) {
            self.progress
                .note("If it doesn't boot, pick its boot loader in the firmware menu".into());
        }

        let path = guest_path(&self.node, GuestType::Qemu, vmid);
        for volid in std::mem::take(&mut self.staged) {
            // Removing needs `Datastore.Allocate`, which PVE's `PVEDatastoreUser` lacks.
            if let Err(e) = self.delete_volume(&volid, Phase::Creating).await {
                self.progress.note(format!(
                    "Couldn't clean up {volid} ({}). Delete it in Proxmox VE.",
                    e.user_message()
                ));
            }
        }

        if let Some((key, bytes)) = &plan.grow {
            self.grow(&path, &made, key, *bytes)
                .await
                .map_err(|e| Error::InvalidState {
                    message: format!(
                        "The VM was created, but its disk couldn't be grown. {}",
                        e.user_message()
                    ),
                    ctx: convert::ctx("grow disk"),
                })?;
        }
        self.progress.check()?;
        // The VM is finished: from here it stays, and starting it isn't canceled.
        (self.vm, self.whole) = (None, false);
        let started = if spec.power_on {
            self.power_on(&path, &made).await
        } else {
            Ok(())
        };
        if self.inner.resources().await.is_err() {
            tracing::warn!("Proxmox resource refresh failed");
        }
        started.map_err(|e| Error::InvalidState {
            message: format!(
                "{name} was created but didn't power on. {}",
                e.user_message()
            ),
            ctx: convert::ctx("power on"),
        })?;
        Ok(ObjectRef::new(
            self.inner.info.conn,
            ObjectKind::Vm,
            convert::guest_id(GuestType::Qemu, vmid),
        ))
    }

    /// Grows the new VM's disk `key` to `bytes` when it's smaller.
    async fn grow(&self, path: &str, vm: &NewGuest, key: &str, bytes: u64) -> Result<()> {
        let config: HashMap<String, Value> = self
            .client()
            .get(&format!("{path}/config"), "get VM config")
            .await?;
        if vm.owns(&config) != Some(true) {
            return Err(not_ours(vm.vmid));
        }
        let now = config
            .get(key)
            .and_then(Value::as_str)
            .and_then(disk_size)
            .unwrap_or(0);
        if bytes <= now {
            return Ok(());
        }
        let form = [
            ("disk", key.to_owned()),
            ("size", format!("{}G", bytes.div_ceil(GIB))),
        ];
        let reply = self
            .client()
            .call(Method::PUT, &format!("{path}/resize"), &form, "grow disk")
            .await?;
        self.wait_reply(&reply, Phase::Creating, true).await
    }

    async fn power_on(&self, path: &str, vm: &NewGuest) -> Result<()> {
        let config = self
            .client()
            .get(&format!("{path}/config"), "get VM config")
            .await?;
        if vm.owns(&config) != Some(true) {
            return Err(not_ours(vm.vmid));
        }
        let reply = self
            .client()
            .call(
                Method::POST,
                &format!("{path}/status/start"),
                &[],
                "power on",
            )
            .await?;
        self.wait_reply(&reply, Phase::Creating, false).await
    }

    /// Uploads the OVA to `import` storage and lets PVE read it.
    async fn appliance_import(
        &mut self,
        image: &LocalImage,
        import: &str,
        storage: &str,
        file: bool,
        stem: &str,
    ) -> Result<Plan> {
        let name = format!("{stem}.ova");
        self.upload(import, "import", &image.path, &name).await?;
        // The name on the storage, not the volid: PVE puts `{storage}:` in front itself
        // (`API2/Storage/Status.pm`), and `local:local:import/…` doesn't parse.
        let path = format!(
            "nodes/{}/storage/{}/import-metadata?volume=import%2F{}",
            seg(&self.node),
            seg(import),
            seg(&name)
        );
        let meta: ImportMetadata = self.client().get(&path, "read the appliance").await?;
        Ok(plan_from_metadata(&meta, storage, file))
    }

    /// Stops (if running) and deletes the VM this call made, with its disks. A VM with another
    /// UUID is someone else's and is left alone. If the UUID can't be read, the VM is left alone
    /// too, and this returns an error, because it may be this call's.
    async fn destroy(&self, vm: &NewGuest) -> Result<()> {
        let vmid = vm.vmid;
        let path = guest_path(&self.node, GuestType::Qemu, vmid);
        let ours = async || match self
            .client()
            .get::<HashMap<String, Value>>(&format!("{path}/config"), "get VM config")
            .await
        {
            Ok(config) => vm
                .owns(&config)
                .ok_or_else(|| invalid("Proxmox VE is still making it")),
            Err(Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(e),
        };
        if !ours().await? {
            return Ok(());
        }
        match self
            .client()
            .get::<GuestStatus>(&format!("{path}/status/current"), "get VM status")
            .await
        {
            Err(Error::NotFound { .. }) => return Ok(()),
            Ok(s) if s.status.as_deref() == Some("running") => {
                let reply = self
                    .client()
                    .call(
                        Method::POST,
                        &format!("{path}/status/stop"),
                        &[],
                        "power off",
                    )
                    .await?;
                self.wait_reply(&reply, Phase::CleaningUp, false).await?;
            }
            _ => {}
        }
        // The stop takes a while, and the id may have gone to another VM since.
        if !ours().await? {
            return Ok(());
        }
        match self
            .client()
            .call(
                Method::DELETE,
                &convert::destroy_path(&self.node, GuestType::Qemu, vmid),
                &[],
                "delete VM",
            )
            .await
        {
            Ok(reply) => self.wait_reply(&reply, Phase::CleaningUp, false).await,
            Err(Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub(super) async fn delete_volume(&self, volid: &str, phase: Phase) -> Result<()> {
        let storage = volid_storage(volid)
            .ok_or_else(|| invalid(format!("not a Proxmox volume: {volid}")))?;
        let path = format!(
            "nodes/{}/storage/{}/content/{}",
            seg(&self.node),
            seg(storage),
            seg(volid)
        );
        match self
            .client()
            .call(Method::DELETE, &path, &[], "delete file")
            .await
        {
            Ok(reply) => self.wait_reply(&reply, phase, false).await,
            Err(Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Removes what this call made and returns `e`, noting anything that's left. A whole VM is
    /// removed only when the call was canceled.
    pub(super) async fn clean_up(&mut self, e: Error) -> Error {
        let canceled = self.progress.is_canceled();
        if self.whole && !canceled {
            self.vm = None;
        }
        // The step a cancel stopped may say that it failed instead.
        let e = if self.whole && canceled {
            Error::Canceled
        } else {
            e
        };
        if self.vm.is_none() && self.staged.is_empty() {
            return e;
        }
        self.progress.report(Phase::CleaningUp, 0, None);
        let mut left = Vec::new();
        let mut e = e;
        if let Some(vm) = self.vm.take()
            && let Err(err) = self.destroy(&vm).await
        {
            e = e.with_note(&format!(
                ". VM {} may be left from this ({}). Check that it's yours before you delete it in Proxmox VE.",
                vm.vmid,
                err.user_message()
            ));
        }
        for volid in std::mem::take(&mut self.staged) {
            if let Err(err) = self.delete_volume(&volid, Phase::CleaningUp).await {
                left.push(format!("{volid} ({})", err.user_message()));
            }
        }
        if left.is_empty() {
            e
        } else {
            e.with_note(&format!(
                ". Couldn't clean up {}. Delete them in Proxmox VE.",
                left.join(", ")
            ))
        }
    }
}
