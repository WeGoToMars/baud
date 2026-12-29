//! The demo provider's new VMs and uploads: one place ("Lab") with two ISO stores (the
//! "Uploads" catalog, which takes disk images too, and the "Lab" catalog that holds some of
//! the demo's ISOs), uploads that "send" the file in a few reported steps without reading it,
//! and new VMs that appear at once.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

use crate::actions::Revision;
use crate::error::{Error, Result};
use crate::ids::{ObjectKind, ObjectRef};
use crate::media::{InsertedMedia, IsoImage};
use crate::provisioning::{
    Choice, Confirmed, GuestOs, ImageKind, ImageStore, NewVm, NewVmOptions, OsFamily, Phase, Place,
    Progress, Provisioning, Upload, VmSource,
};
use crate::task::{Change, ChangeHint, TaskHandle};
use crate::vm::{GuestAgentState, PowerState, VmSummary};

use super::{Call, MockProvider, lock, refuse_unowned};

#[derive(Default)]
pub(super) struct Store {
    uploaded: Mutex<Vec<IsoImage>>,
    fail: Mutex<Option<String>>,
    /// The local file of each ISO upload, as the provider was handed it.
    files: Mutex<Vec<PathBuf>>,
    /// Each VM asked for, as the provider was handed it.
    created: Mutex<Vec<NewVm>>,
}

/// The catalog uploads go to first.
pub const DEMO_STORE: &str = "Uploads";

/// The other store that takes ISOs: the demo catalog of that name.
const LAB_STORE: &str = "Lab";

const GUEST_OS: [(&str, &str, OsFamily); 6] = [
    ("ubuntu64Guest", "Ubuntu Linux (64-bit)", OsFamily::Linux),
    ("debian12_64Guest", "Debian 12 (64-bit)", OsFamily::Linux),
    (
        "windows2019srvNext_64Guest",
        "Windows Server 2022",
        OsFamily::Windows,
    ),
    ("windows11_64Guest", "Windows 11", OsFamily::Windows),
    (
        "vmkernel8Guest",
        "VMware ESXi 8.0 or later",
        OsFamily::Other,
    ),
    ("otherGuest64", "Other (64-bit)", OsFamily::Other),
];

/// The demo's guest OS types.
pub(super) fn guest_os() -> Vec<GuestOs> {
    (GUEST_OS.iter())
        .map(|&(id, label, family)| GuestOs {
            id: id.into(),
            label: label.into(),
            family,
        })
        .collect()
}

/// Maps a demo VM's OS label to its guest OS ID by exact name, leading word, or `otherGuest64`.
pub(super) fn guest_id(os: Option<&str>) -> &'static str {
    let word = |s: &str| {
        s.split_whitespace()
            .next()
            .unwrap_or_default()
            .to_lowercase()
    };
    let os = os.unwrap_or_default();
    (GUEST_OS.iter().find(|g| g.1 == os))
        .or_else(|| GUEST_OS.iter().find(|g| word(g.1) == word(os)))
        .map_or("otherGuest64", |g| g.0)
}

/// Looks up the display name for a demo guest OS ID, failing if unknown.
pub(super) fn guest_label(id: &str, op: &'static str) -> Result<&'static str> {
    match GUEST_OS.iter().find(|g| g.0 == id) {
        Some(g) => Ok(g.1),
        None => Err(Error::Invalid {
            message: format!("The guest OS type \"{id}\" isn't supported."),
            ctx: MockProvider::ctx(op),
        }),
    }
}

impl MockProvider {
    /// Makes uploads and creates fail with `message` (`Some`) or work again (`None`).
    pub fn fail_provisioning(&self, message: Option<&str>) {
        *lock(&self.provisioning.fail) = message.map(str::to_owned);
    }

    /// The local file of each ISO upload so far, as the provider was handed it.
    pub fn uploaded_files(&self) -> Vec<PathBuf> {
        lock(&self.provisioning.files).clone()
    }

    /// Each VM asked for so far, as the provider was handed it.
    pub fn created_specs(&self) -> Vec<NewVm> {
        lock(&self.provisioning.created).clone()
    }

    /// The ISOs uploaded so far.
    pub(super) fn uploaded_isos(&self) -> Vec<IsoImage> {
        lock(&self.provisioning.uploaded).clone()
    }

    fn failing(&self, op: &'static str) -> Result<()> {
        match lock(&self.provisioning.fail).clone() {
            Some(message) => Err(Error::Server {
                status: 500,
                code: None,
                message,
                ctx: Self::ctx(op),
            }),
            None => Ok(()),
        }
    }

    fn place(&self) -> ObjectRef {
        ObjectRef::new(self.info.conn, ObjectKind::Vdc, "vdc-lab")
    }

    fn stores(&self) -> [ImageStore; 2] {
        let store = |id: &str, name: &str, disks| ImageStore {
            r#ref: ObjectRef::new(self.info.conn, ObjectKind::Catalog, id),
            name: name.into(),
            isos: true,
            disks,
            free_bytes: None,
        };
        [
            store("catalog-uploads", DEMO_STORE, true),
            store("catalog-lab", LAB_STORE, false),
        ]
    }

    /// Every ISO listed: the demo's and the uploaded ones, by name.
    pub(super) fn all_isos(&self, conn: crate::ids::ConnectionId) -> Vec<IsoImage> {
        let mut isos = super::media::demo_isos(conn);
        isos.extend(self.uploaded_isos());
        isos.sort_by_cached_key(|i| i.name.to_lowercase());
        isos
    }

    /// Reports sending `total` bytes in four steps, stopping at a held [`Call`] after the first.
    async fn send(&self, call: Call, total: u64, progress: &Progress) -> Result<()> {
        for step in 1..=4u64 {
            progress.check()?;
            progress.report(Phase::Uploading, total * step / 4, Some(total));
            if step == 1 {
                self.reply(call, None, || ()).await;
            }
        }
        progress.check()
    }
}

#[async_trait::async_trait]
impl Provisioning for MockProvider {
    async fn options(&self) -> Result<NewVmOptions> {
        let choice = |id: &str, name: &str, free: Option<u64>| Choice {
            id: id.into(),
            name: name.into(),
            detail: None,
            free_bytes: free,
        };
        self.reply(Call::NewVmOptions, None, || ()).await;
        Ok(NewVmOptions {
            places: vec![Place {
                r#ref: self.place(),
                name: "Lab".into(),
                detail: Some("Demo VDC".into()),
                storages: vec![
                    choice("ssd", "SSD", Some(512 << 30)),
                    choice("bulk", "Bulk", Some(4 << 40)),
                ],
                networks: vec![
                    choice("lab-net", "Lab network", None),
                    choice("isolated", "Isolated", None),
                ],
                stores: self.stores().into(),
                groups: self.group_choices(),
            }],
            guest_os: guest_os(),
            max_cpus: 32,
            max_memory_mib: 256 << 10,
            nested_virtualization: true,
            needs_stream_optimized: false,
            vm_name: None,
            sizes_and_properties_refused: None,
        })
    }

    async fn isos_at(&self, place: &ObjectRef) -> Result<Vec<IsoImage>> {
        if place != &self.place() {
            return Err(Error::NotFound {
                ctx: Self::ctx("list ISOs"),
            });
        }
        Ok(self.all_isos(place.conn))
    }

    async fn upload_iso(&self, upload: Upload, progress: Progress) -> Result<IsoImage> {
        let ctx = || Self::ctx("upload ISO");
        progress.report(Phase::Preparing, 0, None);
        if upload.image.kind != ImageKind::Iso {
            return Err(Error::Invalid {
                message: format!("{} isn't an ISO image", upload.name),
                ctx: ctx(),
            });
        }
        let stores = self.stores();
        let Some(store) = stores.iter().find(|s| s.r#ref == upload.store) else {
            return Err(Error::NotFound { ctx: ctx() });
        };
        let held = self.all_isos(self.info.conn);
        let named = |i: &IsoImage| i.name == upload.name && i.catalog.as_ref() == Some(&store.name);
        if held.iter().any(named) {
            return Err(Error::Invalid {
                message: format!("{} already has an image named {}", store.name, upload.name),
                ctx: ctx(),
            });
        }
        lock(&self.provisioning.files).push(upload.image.path.clone());
        if let Err(e) = self
            .send(Call::Upload, upload.image.file_bytes, &progress)
            .await
        {
            progress.report(Phase::CleaningUp, 0, None);
            return Err(e);
        }
        self.failing("upload ISO")?;
        let iso = IsoImage {
            r#ref: ObjectRef::new(
                self.info.conn,
                ObjectKind::Media,
                format!("media-{}/{}", upload.store.id, upload.name),
            ),
            name: upload.name,
            catalog: Some(store.name.clone()),
            size_bytes: Some(upload.image.file_bytes),
        };
        lock(&self.provisioning.uploaded).push(iso.clone());
        Ok(iso)
    }

    async fn create_vm(&self, spec: NewVm, progress: Progress) -> Result<ObjectRef> {
        let ctx = || Self::ctx("create VM");
        let invalid = |message: String| Error::Invalid {
            message,
            ctx: ctx(),
        };
        lock(&self.provisioning.created).push(spec.clone());
        spec.validate()?;
        if let Some(id) = &spec.guest_os {
            guest_label(id, "create VM")?;
        }
        let name = spec.name.clone();
        if spec.place != self.place() {
            return Err(Error::NotFound { ctx: ctx() });
        }
        if self.lock().vms.iter().any(|v| v.name == name) {
            return Err(invalid(format!("There already is a VM named {name}")));
        }
        let appliance = match &spec.source {
            VmSource::Appliance { image, size, .. } => image
                .appliance
                .as_ref()
                .and_then(|a| Some((a.vms.first()?.clone(), a.hardware(size.as_deref())?.clone()))),
            _ => None,
        };
        let (disk_bytes, upload) = match &spec.source {
            VmSource::Blank { disk_gib, iso } => {
                if let Some(iso) = iso
                    && !self.uploaded_isos().contains(iso)
                    && !super::media::is_demo_iso(iso)
                {
                    return Err(invalid(format!("{} is no longer in its catalog", iso.name)));
                }
                (disk_gib << 30, None)
            }
            VmSource::Disk {
                image, grow_to_gib, ..
            } => {
                let size = image
                    .virtual_bytes
                    .unwrap_or(image.file_bytes)
                    .max(grow_to_gib.unwrap_or(0) << 30);
                (size, Some(image.file_bytes))
            }
            VmSource::Appliance { image, .. } => (
                image.virtual_bytes.unwrap_or(image.file_bytes),
                Some(image.file_bytes),
            ),
        };
        let cpus = spec
            .cpus
            .or(appliance.as_ref().and_then(|(_, hw)| hw.cpus))
            .unwrap_or(1);
        let memory_mib = spec
            .memory_mib
            .or(appliance.as_ref().and_then(|(_, hw)| hw.memory_mib))
            .unwrap_or(1024);
        if let Some(bytes) = upload {
            self.send(Call::CreateVm, bytes, &progress)
                .await
                .inspect_err(|_| progress.report(Phase::CleaningUp, 0, None))?;
            progress.report(Phase::Importing, 100, Some(100));
        } else {
            self.reply(Call::CreateVm, None, || ()).await;
            progress.check()?;
        }
        progress.report(Phase::Creating, 0, None);
        self.failing("create VM")?;
        progress.note(format!("The demo lab keeps no disk for {name}"));
        let os = spec
            .guest_os
            .as_deref()
            .or(appliance.as_ref().and_then(|(vm, _)| vm.os.as_deref()));
        let os = os.map(|id| {
            GUEST_OS
                .iter()
                .find(|g| g.0 == id)
                .map_or(id, |g| g.1)
                .to_owned()
        });
        let (group, expiry) = self.joining(spec.group.as_deref())?;
        let mut inner = self.lock();
        let id = format!("vm-new-{}", inner.next_task);
        let vm = ObjectRef::new(self.info.conn, ObjectKind::Vm, id);
        let summary = VmSummary {
            r#ref: vm.clone(),
            name: name.clone(),
            power: if spec.power_on {
                PowerState::On
            } else {
                PowerState::Off
            },
            is_template: false,
            guest_os: os,
            cpus: Some(cpus),
            memory_mib: Some(memory_mib),
            storage_bytes: Some(disk_bytes),
            ips: Vec::new(),
            agent: GuestAgentState::NotInstalled,
            location: vec!["Lab".into(), name.clone()],
            group,
            owner: Some(self.info.principal.clone()),
            owned_by_me: Some(true),
            expiry,
            fetched_at: SystemTime::now(),
        };
        if let VmSource::Blank { iso: Some(iso), .. } = spec.source {
            let inserted = InsertedMedia {
                name: iso.name,
                media: Some(iso.r#ref),
            };
            inner
                .media
                .insert(vm.clone(), vec![super::media::demo_drive(Some(inserted))]);
        }
        let mut hardware = super::hardware::demo_hardware(&summary);
        hardware.nested_virtualization = Some(spec.nested_virtualization);
        inner.hardware.insert(vm.clone(), hardware);
        inner.vms.push(summary.clone());
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Summary(Box::new(summary)),
        };
        let task = Self::finish(&mut inner, &vm, &name, "Create VM", change);
        // Nothing watches a creation (it returns no task), so its end is announced at once.
        if !task.state.is_terminal() {
            let done = inner
                .tasks
                .last()
                .cloned()
                .expect("finish records the task");
            inner.emit(Change::Task(done));
        }
        Ok(vm)
    }

    async fn delete_iso(&self, iso: &IsoImage) -> Result<()> {
        let mut uploaded = lock(&self.provisioning.uploaded);
        let before = uploaded.len();
        uploaded.retain(|i| i.r#ref != iso.r#ref);
        if uploaded.len() == before {
            return Err(Error::NotFound {
                ctx: Self::ctx("delete ISO"),
            });
        }
        Ok(())
    }

    async fn delete_vm(&self, vm: &ObjectRef, was: Option<&Confirmed>) -> Result<TaskHandle> {
        self.reply(Call::DeleteVm, Some(vm), || ()).await;
        self.failing("delete VM")?;
        let refused = |message: &str| Error::InvalidState {
            message: message.into(),
            ctx: Self::ctx("delete VM"),
        };
        if was.is_some_and(|w| w.revision != Revision::NotNeeded && w.revision != self.revision(vm))
        {
            return Err(refused(crate::provisioning::VM_CHANGED));
        }
        // The guard goes before the hold below.
        let info = {
            let mut inner = self.lock();
            let Some(at) = inner.vms.iter().position(|v| &v.r#ref == vm) else {
                return Err(Error::NotFound {
                    ctx: Self::ctx("delete VM"),
                });
            };
            let row = &inner.vms[at];
            refuse_unowned(row, "delete VM")?;
            if row.power != PowerState::Off {
                return Err(Error::InvalidState {
                    message: crate::provisioning::DELETE_NEEDS_OFF.into(),
                    ctx: Self::ctx("delete VM"),
                });
            }
            if let (Some(was), Some(g)) = (was, &row.group) {
                let alone = inner
                    .vms
                    .iter()
                    .filter(|v| v.group.as_ref() == Some(g))
                    .count()
                    == 1;
                if alone && was.group.as_ref() != Some(&g.r#ref) {
                    return Err(refused(crate::provisioning::VAPP_GOES_TOO));
                }
            }
            let name = inner.vms.remove(at).name;
            self.forget_identity(vm);
            Self::finish(
                &mut inner,
                vm,
                &name,
                "Delete VM",
                Change::Removed(vm.clone()),
            )
        };
        self.reply(Call::DeleteVmDone, Some(vm), || ()).await;
        Ok(TaskHandle { info })
    }
}
