//! Making new VMs on vSphere (vCenter and standalone ESXi alike).
//!
//! - **Places** are compute resources (clusters, standalone hosts) through their root resource
//!   pool, and child resource pools, read with one `ContainerView`; privileges come from
//!   `HasPrivilegeOnEntities`. Guests and limits come from `EnvironmentBrowser.QueryConfigOption`.
//! - **ISOs** are `PUT` to `https://host/folder/baud-uploads/<name>.<nonce>.part?dcPath=…` with
//!   the session cookie, after `FileManager.MakeDirectory`, then moved to `<name>` with
//!   `FileManager.MoveDatastoreFile_Task`. Their id is `[datastore-moref] path`;
//!   `isos_at` lists every `.iso` on a place's datastores with `SearchDatastoreSubFolders_Task`.
//! - **Blank VMs** are `Folder.CreateVM_Task` with a SCSI controller, a new thin disk, the ISO in
//!   a CD-ROM on the default IDE controller and a VMXNET3 NIC.
//! - **Disk images** become a stream-optimized VMDK (converted locally unless they already are
//!   one) inside a one-disk OVF, and **appliances** are imported with their own descriptor
//!   (disks that aren't stream-optimized converted first); both go through `OvfManager`,
//!   `ImportVApp` and an `HttpNfcLease` (see `import`). The disk is grown afterwards with
//!   `ReconfigVM_Task` when asked.

mod create;
pub(crate) mod guests;
mod import;
mod inventory;
pub(crate) mod spec;
mod transfer;

use std::hash::{BuildHasher, RandomState};
use std::path::Path;
use std::time::Instant;

use baud_core::tuning::{
    SERVER_TASK_LIMIT, VSPHERE_ISO_SEARCHES, VSPHERE_PART_REDELETE_GAP, VSPHERE_PART_REDELETES,
    VSPHERE_PRIV_BATCH,
};
use baud_core::{
    Confirmed, DELETE_NEEDS_OFF, Error, ImageKind, IsoImage, NewVm, NewVmOptions, ObjectKind,
    ObjectRef, Outage, Phase, Progress, Provisioning, Result, TaskHandle, Upload, VmSource,
    clean_name, size_label,
};
use baud_image::{Meter, Outgoing};
use futures::StreamExt as _;
use reqwest::Method;

use self::create::resolve;
use self::guests::ConfigOption;
use self::inventory::{Grants, Inventory};
use self::spec::UPLOAD_DIR;
use self::transfer::{Route, Transfer};
use crate::convert::{self, ctx};
use crate::vim::{self, MoRef, ObjSpec, PropSpec};
use crate::xml::Node;
use crate::{Inner, VsphereProvider};

/// Guest id when the user picks none: "Other (64-bit)".
const DEFAULT_GUEST: &str = "otherGuest64";
/// Limits when the server's config options don't say (vcsim): hardware version 13's.
pub(crate) const FALLBACK_MAX_CPUS: u32 = 128;
pub(crate) const FALLBACK_MAX_MEMORY_MIB: u64 = 6 * 1024 * 1024;
/// VM names longer than this are refused by vCenter.
const MAX_NAME: usize = 80;
/// `searchCaseInsensitive` covers other spellings where the host honors it.
const ISO_PATTERNS: &[&str] = &["*.iso", "*.ISO"];
const GIB: u64 = 1 << 30;

fn invalid(message: impl Into<String>, op: &'static str) -> Error {
    Error::Invalid {
        message: message.into(),
        ctx: ctx(op),
    }
}

async fn file_len(path: &Path) -> Result<u64> {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.len())
        .map_err(|e| Error::local_file(path, e))
}

fn with_cleanup(e: Error, cleanup: Result<()>, what: &str, warnings: &[String]) -> Error {
    let mut notes = String::new();
    if let Err(cleanup) = cleanup {
        notes = format!(
            "; {what} couldn't be removed and needs deleting by hand ({})",
            cleanup.user_message()
        );
    }
    if !warnings.is_empty() && !matches!(e, Error::Canceled) {
        notes.push_str(&format!("; vSphere warned: {}", warnings.join("; ")));
    }
    if notes.is_empty() {
        return e;
    }
    e.with_note(&notes)
}

/// `Destroy_Task` on a VM, quietly done when it's already gone.
async fn destroy_if_present(inner: &Inner, vm: &MoRef) -> Result<()> {
    let resp = match inner
        .client
        .call(&vim::simple("Destroy_Task", vm), "clean up")
        .await
    {
        Ok(r) => r,
        Err(Error::NotFound { .. }) => return Ok(()),
        Err(e) => return Err(e),
    };
    match wait_task(inner, &resp, "clean up").await {
        Ok(_) | Err(Error::NotFound { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Waits for the task a reply names, through an outage too: the server is still working on it.
/// Returns its `result`.
pub(crate) async fn wait_task(
    inner: &Inner,
    resp: &Node,
    op: &'static str,
) -> Result<Option<Node>> {
    let task = resp
        .child("returnval")
        .and_then(convert::moref)
        .ok_or_else(|| Error::Protocol(format!("{op}: the reply had no task")))?;
    let spec = vim::filter_spec(
        &[PropSpec {
            kind: "Task",
            paths: &["info"],
        }],
        &[ObjSpec::One(&task)],
    );
    let started = Instant::now();
    let mut outage = Outage::default();
    loop {
        let Some(resp) = outage.ride_out(inner.retrieve(&spec, None, op).await)? else {
            tokio::time::sleep(baud_core::tuning::TASK_POLL).await;
            continue;
        };
        let info = crate::first_prop(&resp, "info")
            .flatten()
            .ok_or(Error::NotFound { ctx: ctx(op) })?;
        match info.text_of("state") {
            Some("success") => return Ok(info.child("result").cloned()),
            Some("error") => {
                let e = info.child("error");
                let fault = e.and_then(|e| e.child("fault"));
                let f = convert::Fault {
                    kind: fault.and_then(Node::xsi_type).unwrap_or("Fault").to_owned(),
                    message: e
                        .and_then(|e| e.text_of("localizedMessage"))
                        .unwrap_or_default()
                        .to_owned(),
                    detail: fault.cloned(),
                };
                return Err(convert::map_fault(&f, ctx(op)));
            }
            _ if started.elapsed() > SERVER_TASK_LIMIT => {
                return Err(Error::Server {
                    status: 504,
                    code: None,
                    message: "the server's task didn't finish".into(),
                    ctx: ctx(op),
                });
            }
            _ => tokio::time::sleep(baud_core::tuning::TASK_POLL).await,
        }
    }
}

impl Inner {
    /// The provisioning view of the inventory, every page of it.
    async fn inventory(&self) -> Result<Inventory> {
        let view = self.create_view(inventory::VIEW_TYPES).await?;
        let spec = vim::filter_spec(inventory::PROPS, &[ObjSpec::View(&view)]);
        let read = async {
            let mut pages = vec![self.retrieve(&spec, None, "read inventory").await?];
            while let Some(token) = pages.last().and_then(|p| convert::retrieve_result(p).1) {
                pages.push(
                    self.client
                        .call(
                            &vim::continue_retrieve(&self.sc.property_collector, &token),
                            "read inventory",
                        )
                        .await?,
                );
            }
            Ok::<_, Error>(pages)
        }
        .await;
        self.destroy(vim::destroy_view(&view)).await;
        Ok(Inventory::from_replies(&read?))
    }

    /// What the user may do where. When the server can't say, everything is offered and the
    /// server refuses what isn't allowed.
    async fn grants(&self, inv: &Inventory) -> Grants {
        let Some(am) = self.sc.authorization_manager.as_ref() else {
            return Grants::Unknown;
        };
        let privs = [
            inventory::PRIV_CREATE,
            inventory::PRIV_POOL,
            inventory::PRIV_SPACE,
            inventory::PRIV_FILES,
            inventory::PRIV_NETWORK,
            inventory::PRIV_BROWSE,
        ];
        let entities = inv.privilege_entities();
        let mut all = std::collections::HashMap::new();
        for chunk in entities.chunks(VSPHERE_PRIV_BATCH) {
            let refs: Vec<&MoRef> = chunk.iter().collect();
            let body = |key: &str| vim::has_privilege_on_entities(am, &refs, key, &privs);
            match self.client.call_as_session(body, "check privileges").await {
                Ok(resp) => match Grants::from_reply(&resp) {
                    Grants::Known(m) => all.extend(m),
                    Grants::Unknown => return Grants::Unknown,
                },
                Err(_) => return Grants::Unknown,
            }
        }
        Grants::Known(all)
    }

    /// Queries `QueryConfigOption` on `eb`, returning defaults if absent or unsupported.
    pub(crate) async fn config_option(&self, eb: Option<&MoRef>) -> ConfigOption {
        let Some(eb) = eb else {
            return ConfigOption::default();
        };
        match self
            .client
            .call(&vim::query_config_option(eb), "read guest types")
            .await
        {
            Ok(resp) => guests::config_option(&resp),
            Err(_) => ConfigOption::default(),
        }
    }

    /// Renews the session (logging in again if it lapsed), so a long upload starts with a
    /// live cookie.
    async fn touch_session(&self) -> Result<()> {
        let sm = &self.sc.session_manager;
        let spec = vim::filter_spec(
            &[PropSpec {
                kind: "SessionManager",
                paths: &["currentSession"],
            }],
            &[ObjSpec::One(sm)],
        );
        self.retrieve(&spec, None, "get session").await.map(drop)
    }

    fn file_manager(&self) -> Result<&MoRef> {
        self.sc.file_manager.as_ref().ok_or(Error::Unsupported {
            what: "datastore files",
        })
    }

    async fn delete_file(&self, ds_path: &str, dc: &MoRef) -> Result<()> {
        let resp = self
            .client
            .call(
                &vim::delete_datastore_file(self.file_manager()?, ds_path, dc),
                "delete file",
            )
            .await?;
        match wait_task(self, &resp, "delete file").await {
            Ok(_) | Err(Error::NotFound { .. }) => Ok(()),
            Err(Error::Server { code: Some(c), .. }) if c == "FileNotFound" => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The datastore and path an ISO id names: `[datastore-60] baud-uploads/x.iso`, or a
    /// plain datastore path `[LocalDS_0] x.iso` when the name is unique.
    fn iso_location<'a>(
        &self,
        inv: &'a Inventory,
        id: &'a str,
    ) -> Result<(&'a inventory::Datastore, &'a str)> {
        let (ds, path) =
            spec::split_ds_path(id).ok_or_else(|| invalid("that isn't a datastore file", "iso"))?;
        let by_name: Vec<_> = inv.datastores.iter().filter(|d| d.name == ds).collect();
        let found = inv.datastore(ds).or(match by_name.as_slice() {
            [one] => Some(*one),
            _ => None,
        });
        Ok((
            found.ok_or_else(|| invalid(format!("no datastore {ds}"), "iso"))?,
            path,
        ))
    }

    /// Every `.iso` file on a datastore, from its root down.
    async fn search_isos<'a>(
        &self,
        ds: &'a inventory::Datastore,
        browser: &MoRef,
    ) -> (&'a inventory::Datastore, Result<Vec<spec::FoundFile>>) {
        let found = async {
            let resp = self
                .client
                .call(
                    &vim::search_datastore(browser, &ds.name, ISO_PATTERNS),
                    "list isos",
                )
                .await?;
            Ok(wait_task(self, &resp, "list isos")
                .await?
                .map(|r| spec::found_isos(&r))
                .unwrap_or_default())
        };
        (ds, found.await)
    }

    async fn power_on(&self, vm: &MoRef) -> Result<()> {
        let resp = self
            .client
            .call(&vim::simple("PowerOnVM_Task", vm), "power on")
            .await?;
        wait_task(self, &resp, "power on").await.map(drop)
    }

    /// Grows the VM's first disk to `gib` when it's smaller.
    async fn grow_disk(&self, vm: &MoRef, gib: u64) -> Result<()> {
        let spec = vim::filter_spec(
            &[PropSpec {
                kind: "VirtualMachine",
                paths: &["config.hardware.device"],
            }],
            &[ObjSpec::One(vm)],
        );
        let resp = self.retrieve(&spec, None, "grow disk").await?;
        let devices = crate::first_prop(&resp, "config.hardware.device")
            .flatten()
            .ok_or(Error::NotFound {
                ctx: ctx("grow disk"),
            })?;
        let Some(change) = spec::grow_first_disk(devices, gib * 1024 * 1024) else {
            return Ok(());
        };
        let resp = self
            .client
            .call(&vim::reconfig_vm(vm, &change), "grow disk")
            .await?;
        wait_task(self, &resp, "grow disk").await.map(drop)
    }
}

#[async_trait::async_trait]
impl Provisioning for VsphereProvider {
    async fn options(&self) -> Result<NewVmOptions> {
        let inner = &self.inner;
        inner.writable("creating VMs")?;
        let inv = inner.inventory().await?;
        let grants = inner.grants(&inv).await;
        let places = inv.places(inner.conn(), &grants);
        let first = places
            .iter()
            .find_map(|p| inv.target(&p.r#ref))
            .map(|t| t.compute);
        let opt = match first {
            Some(c) => inner.config_option(c.env_browser.as_ref()).await,
            None => ConfigOption::default(),
        };
        Ok(NewVmOptions {
            places,
            guest_os: guests::guest_list(&opt),
            max_cpus: opt.max_cpus.unwrap_or(FALLBACK_MAX_CPUS),
            max_memory_mib: opt.max_memory_mib.unwrap_or(FALLBACK_MAX_MEMORY_MIB),
            nested_virtualization: true,
            needs_stream_optimized: true,
            vm_name: None,
            sizes_and_properties_refused: None,
        })
    }

    /// Every `.iso` on the place's image stores the user may also browse (`Datastore.Browse`),
    /// searched from each datastore's root a few at a time. A datastore that can't be
    /// searched is left out; only when none could be is that an error.
    async fn isos_at(&self, place: &ObjectRef) -> Result<Vec<IsoImage>> {
        let inner = &self.inner;
        let inv = inner.inventory().await?;
        let target = inv
            .target(place)
            .ok_or_else(|| invalid("that place is gone; refresh and pick another", "list isos"))?;
        let grants = inner.grants(&inv).await;
        let stores = inv.image_stores(target.compute, &grants);
        let jobs: Vec<_> = stores
            .into_iter()
            .filter(|d| grants.allows(&d.id, inventory::PRIV_BROWSE))
            .filter_map(|d| Some(inner.search_isos(d, d.browser.as_ref()?)))
            .collect();
        let searches: Vec<_> = futures::stream::iter(jobs)
            .buffer_unordered(VSPHERE_ISO_SEARCHES)
            .collect()
            .await;
        let (mut isos, mut failed, mut searched) = (Vec::new(), None, false);
        for (d, found) in searches {
            match found {
                Ok(files) => {
                    searched = true;
                    isos.extend(files.into_iter().map(|f| IsoImage {
                        r#ref: ObjectRef::new(
                            inner.conn(),
                            ObjectKind::Media,
                            spec::iso_id(&d.id, &f.path).as_str(),
                        ),
                        name: f.path.rsplit('/').next().unwrap_or(&f.path).to_owned(),
                        catalog: Some(d.name.clone()),
                        size_bytes: f.size,
                    }));
                }
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        if let (false, Some(e)) = (searched, failed) {
            return Err(e);
        }
        isos.sort_by(|a, b| {
            (a.name.to_lowercase(), &a.catalog, a.r#ref.id.as_str()).cmp(&(
                b.name.to_lowercase(),
                &b.catalog,
                b.r#ref.id.as_str(),
            ))
        });
        Ok(isos)
    }

    /// `PUT` to the datastore's `/folder` URL under `baud-uploads/`, then moved to its name,
    /// refusing to replace a file that's already there. A failed or canceled upload is deleted.
    async fn upload_iso(&self, upload: Upload, progress: Progress) -> Result<IsoImage> {
        let inner = &self.inner;
        let op = "upload iso";
        inner.writable("uploading images")?;
        if upload.image.kind != ImageKind::Iso {
            return Err(invalid(
                format!("{} isn't an ISO image", upload.image.kind.label()),
                op,
            ));
        }
        let name = spec::file_name(&upload.name);
        if name.is_empty() {
            return Err(invalid("the image needs a name", op));
        }
        if upload.store.kind != ObjectKind::Datastore {
            return Err(invalid("ISOs go to a datastore", op));
        }
        progress.report(Phase::Preparing, 0, None);
        let inv = inner.inventory().await?;
        let ds = inv
            .datastore(upload.store.id.as_str())
            .ok_or_else(|| invalid("that datastore is gone; refresh and pick another", op))?;
        let dc = ds
            .dc
            .as_deref()
            .and_then(|d| inv.datacenter(d))
            .ok_or_else(|| Error::Protocol("the datastore has no datacenter".into()))?;
        let image = &upload.image;
        let size = file_len(&image.path).await?;
        if let Some(free) = ds.free.filter(|f| *f < size) {
            let message = format!(
                "{} has {} free; the image needs {}",
                ds.name,
                size_label(free),
                size_label(size)
            );
            return Err(Error::InvalidState {
                message,
                ctx: ctx(op),
            });
        }

        let dir = format!("[{}] {UPLOAD_DIR}", ds.name);
        match inner
            .client
            .call(
                &vim::make_directory(inner.file_manager()?, &dir, &dc.moref),
                op,
            )
            .await
        {
            Ok(_) => {}
            Err(Error::Server { code: Some(c), .. }) if c == "FileAlreadyExists" => {}
            Err(e) => return Err(e),
        }
        let path = format!("{UPLOAD_DIR}/{name}");
        // Sent under a name `isos_at` doesn't list, then moved into place: the server refuses a
        // duplicate, and cleanup never touches a finished file. No leading dot: ESXi's datastore
        // browser never lists such a file, so a leftover one couldn't be found and deleted.
        let nonce = RandomState::new().hash_one(&name);
        let part = format!("{UPLOAD_DIR}/{name}.{nonce:016x}.part");
        let url = spec::datastore_url(&inner.endpoint, &dc.path, &ds.name, &part);
        let part = format!("[{}] {part}", ds.name);
        let target = format!("[{}] {path}", ds.name);
        inner.touch_session().await?;
        let route = Route {
            http: inner.client.http().clone(),
            cookie: inner.client.cookie(),
        };
        let meter = Meter::new(progress.clone(), Phase::Uploading, Some(size));
        let t = Transfer {
            url,
            method: Method::PUT,
            content_type: "application/octet-stream",
            overwrite: false,
            file: &Outgoing {
                name: name.clone(),
                path: image.path.clone(),
                offset: 0,
                len: size,
            },
        };
        let sent = async {
            transfer::send(&route, &t, &meter, op).await?;
            let mv = vim::move_datastore_file(inner.file_manager()?, &part, &target, &dc.moref);
            wait_task(inner, &inner.client.call(&mv, op).await?, op).await
        };
        if let Err(e) = sent.await {
            let e = match e {
                Error::Server { code: Some(c), .. } if c == "FileAlreadyExists" => {
                    Error::InvalidState {
                        message: format!("{} already holds {path}; pick another name", ds.name),
                        ctx: ctx(op),
                    }
                }
                e => e,
            };
            progress.report(Phase::CleaningUp, 0, None);
            let mut cleanup = inner.delete_file(&part, &dc.moref).await;
            // vCenter relays uploads to the host and may keep writing briefly after the client
            // aborts (seen on 9.1), so retry deletion a few times. Deleting a missing file succeeds.
            if inner.platform.vcenter {
                for _ in 0..VSPHERE_PART_REDELETES {
                    tokio::time::sleep(VSPHERE_PART_REDELETE_GAP).await;
                    cleanup = cleanup.and(inner.delete_file(&part, &dc.moref).await);
                }
            }
            let what = format!("the partial upload {part}");
            return Err(with_cleanup(e, cleanup, &what, &[]));
        }
        Ok(IsoImage {
            r#ref: ObjectRef::new(
                inner.conn(),
                ObjectKind::Media,
                spec::iso_id(&ds.id, &path).as_str(),
            ),
            name,
            catalog: Some(ds.name.clone()),
            size_bytes: Some(size),
        })
    }

    async fn create_vm(&self, spec: NewVm, progress: Progress) -> Result<ObjectRef> {
        let inner = &self.inner;
        inner.writable("creating VMs")?;
        let name = clean_name(&spec.name, MAX_NAME);
        spec.validate()?;
        progress.report(Phase::Preparing, 0, None);
        let inv = inner.inventory().await?;
        let r = resolve(&inv, &spec)?;
        let vm = match &spec.source {
            VmSource::Blank { .. } => self.create_blank(&spec, &name, &r, &inv, &progress).await?,
            VmSource::Disk { .. } => self.create_from_disk(&spec, &name, &r, &progress).await?,
            VmSource::Appliance { .. } => {
                self.create_from_appliance(&spec, &name, &r, &progress)
                    .await?
            }
        };
        if progress.is_canceled() {
            progress.report(Phase::CleaningUp, 0, None);
            let cleanup = destroy_if_present(inner, &vm).await;
            return Err(with_cleanup(Error::Canceled, cleanup, &name, &[]));
        }
        if spec.power_on {
            progress.report(Phase::Creating, 1, Some(1));
            // The VM is finished; failing to start it doesn't undo it.
            inner.power_on(&vm).await.map_err(|e| Error::InvalidState {
                message: format!(
                    "{name} was created but didn't power on. {}",
                    e.user_message()
                ),
                ctx: ctx("power on"),
            })?;
        }
        Ok(ObjectRef::new(
            inner.conn(),
            ObjectKind::Vm,
            vm.value.as_str(),
        ))
    }

    /// Only files under `baud-uploads/`, the folder `upload_iso` writes to.
    async fn delete_iso(&self, iso: &IsoImage) -> Result<()> {
        let inner = &self.inner;
        inner.writable("deleting images")?;
        let inv = inner.inventory().await?;
        let (ds, path) = inner.iso_location(&inv, iso.r#ref.id.as_str())?;
        if !path.starts_with(&format!("{UPLOAD_DIR}/")) || path.contains("..") {
            return Err(invalid(
                format!("only images uploaded to {UPLOAD_DIR}/ can be deleted here"),
                "delete iso",
            ));
        }
        let dc = ds
            .dc
            .as_deref()
            .and_then(|d| inv.datacenter(d))
            .ok_or_else(|| Error::Protocol("the datastore has no datacenter".into()))?;
        inner
            .delete_file(&format!("[{}] {path}", ds.name), &dc.moref)
            .await
    }

    /// `Destroy_Task`, which deletes the VM's files with it. Only a powered-off VM or a
    /// template; a suspended one is refused too.
    /// Nothing confirmed to check: a moref never names another VM, and no group goes with it.
    async fn delete_vm(&self, vm: &ObjectRef, _: Option<&Confirmed>) -> Result<TaskHandle> {
        let inner = &self.inner;
        let op = "delete vm";
        inner.writable("deleting VMs")?;
        let m = crate::vm_moref(vm)?;
        let rec = inner
            .vm_record(vm, &["name", "runtime.powerState"], op)
            .await?;
        if rec.power.as_deref() != Some("poweredOff") {
            return Err(Error::InvalidState {
                message: DELETE_NEEDS_OFF.into(),
                ctx: ctx(op),
            });
        }
        let resp = inner
            .client
            .call(&vim::simple("Destroy_Task", &m), op)
            .await?;
        inner.task_handle(&resp, "Delete", Some(vm)).await
    }
}

/// For the live tests.
#[cfg(all(test, feature = "lab"))]
impl VsphereProvider {
    /// The `*.part` files under `baud-uploads/` on the datastore: what an upload that didn't
    /// finish would leave behind.
    pub(crate) async fn partial_uploads(&self, store: &ObjectRef) -> Result<Vec<String>> {
        let inner = &self.inner;
        let inv = inner.inventory().await?;
        let ds = inv.datastore(store.id.as_str());
        let ds = ds.ok_or_else(|| invalid("no such datastore", "lab"))?;
        let browser = ds
            .browser
            .as_ref()
            .ok_or_else(|| invalid("no browser", "lab"))?;
        let search = vim::search_datastore(browser, &ds.name, &["*.part"]);
        let found = wait_task(inner, &inner.client.call(&search, "lab").await?, "lab").await?;
        let mut out = Vec::new();
        for r in found
            .iter()
            .flat_map(|r| r.children("HostDatastoreBrowserSearchResults"))
        {
            if r.text_of("folderPath")
                .is_some_and(|f| f.contains(UPLOAD_DIR))
            {
                out.extend(
                    r.children("file")
                        .filter_map(|f| f.text_of("path"))
                        .map(str::to_owned),
                );
            }
        }
        Ok(out)
    }
}
