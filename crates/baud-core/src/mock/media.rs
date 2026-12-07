//! The demo provider's CD/DVD drives: one IDE drive per VM, pfsense-edge's still holding its
//! installer, and a few catalogs of ISOs. Inserts, ejects and Tools mounts finish at once.

use crate::actions::{DenyReason, Verdict};
use crate::error::{Error, Result};
use crate::ids::{ConnectionId, ObjectKind, ObjectRef};
use crate::media::{CdDrive, InsertedMedia, IsoImage, Media};
use crate::task::{Change, ChangeHint, TaskHandle};
use crate::vm::{PowerState, VmSummary};

use super::guest::TOOLS_INSTALLER;
use super::{MockProvider, owned_by_other, reconfigure_verdict, refuse};

/// Mounting the Tools installer: your own running VMs only.
pub(super) fn tools_verdict(vm: &VmSummary) -> Verdict {
    if vm.power != PowerState::On {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The VM must be powered on",
        })
    } else if vm.owned_by_me == Some(false) {
        owned_by_other()
    } else {
        Verdict::Allowed
    }
}

/// The demo catalogs' ISO images, by name.
const DEMO_ISOS: [(&str, &str, u64); 8] = [
    ("debian-12.7.0-amd64-netinst.iso", "Linux OSs", 661_651_456),
    (
        "kali-linux-2025.3-installer-amd64.iso",
        "Lab",
        4_294_967_296,
    ),
    ("pfSense-CE-2.7.2-RELEASE-amd64.iso", "Lab", 885_473_280),
    (
        "ubuntu-24.04.1-live-server-amd64.iso",
        "Linux OSs",
        2_773_874_688,
    ),
    ("ubuntu-26.04-desktop-amd64.iso", "Linux OSs", 6_174_015_488),
    ("virtio-win-0.1.262.iso", "Lab", 735_051_776),
    ("Win11_24H2_English_x64.iso", "Windows OSs", 5_819_484_160),
    ("Win_Server_2022.ISO", "Windows OSs", 5_365_624_832),
];

pub(super) fn demo_isos(conn: ConnectionId) -> Vec<IsoImage> {
    DEMO_ISOS
        .iter()
        .map(|&(name, catalog, size)| IsoImage {
            r#ref: ObjectRef::new(conn, ObjectKind::Media, format!("media-{name}")),
            name: name.into(),
            catalog: Some(catalog.into()),
            size_bytes: Some(size),
        })
        .collect()
}

/// Whether `iso` is one of the demo catalogs' own.
pub(super) fn is_demo_iso(iso: &IsoImage) -> bool {
    demo_isos(iso.r#ref.conn)
        .iter()
        .any(|i| i.r#ref == iso.r#ref)
}

/// One IDE drive per VM; pfsense-edge still has its installer in.
fn demo_drives(vm: &ObjectRef) -> Vec<CdDrive> {
    let inserted = (vm.id.as_str() == "vm-pfsense").then(|| {
        let name = "pfSense-CE-2.7.2-RELEASE-amd64.iso";
        InsertedMedia {
            name: name.into(),
            media: Some(ObjectRef::new(
                vm.conn,
                ObjectKind::Media,
                format!("media-{name}"),
            )),
        }
    });
    vec![demo_drive(inserted)]
}

pub(super) fn demo_drive(inserted: Option<InsertedMedia>) -> CdDrive {
    CdDrive {
        id: "3000".into(),
        slot: Some("IDE 1:0".into()),
        inserted,
    }
}

/// Inserts and ejects finish at once.
#[async_trait::async_trait]
impl Media for MockProvider {
    async fn drives(&self, vm: &ObjectRef) -> Result<Vec<CdDrive>> {
        self.find(vm)?;
        let drives = || {
            let mut inner = self.lock();
            inner
                .media
                .entry(vm.clone())
                .or_insert_with(|| demo_drives(vm))
                .clone()
        };
        Ok(self.reply(super::Call::Drives, Some(vm), drives).await)
    }

    async fn isos(&self, vm: &ObjectRef) -> Result<Vec<IsoImage>> {
        self.find(vm)?;
        Ok(self.all_isos(vm.conn))
    }

    async fn insert(&self, vm: &ObjectRef, drive: &str, iso: &IsoImage) -> Result<TaskHandle> {
        let name = iso.name.clone();
        let media = Some(iso.r#ref.clone());
        if !is_demo_iso(iso) && !self.uploaded_isos().iter().any(|i| i.r#ref == iso.r#ref) {
            return Err(Error::NotFound {
                ctx: Self::ctx("insert media"),
            });
        }
        self.change_media(vm, drive, "Insert ISO", Some(InsertedMedia { name, media }))
    }

    async fn eject(&self, vm: &ObjectRef, drive: &str) -> Result<TaskHandle> {
        self.change_media(vm, drive, "Eject ISO", None)
    }
}

impl MockProvider {
    /// Puts the Tools installer in the first drive, as `Guest::install_tools`.
    pub(super) fn mount_tools(&self, vm: &ObjectRef) -> Result<TaskHandle> {
        let summary = self.find(vm)?;
        refuse(tools_verdict(&summary), "install tools")?;
        let mut inner = self.lock();
        let drives = inner
            .media
            .entry(vm.clone())
            .or_insert_with(|| demo_drives(vm));
        let Some(d) = drives.first_mut() else {
            return Err(Error::InvalidState {
                message: "This VM has no CD/DVD drive".into(),
                ctx: Self::ctx("install tools"),
            });
        };
        d.inserted = Some(InsertedMedia {
            name: TOOLS_INSTALLER.into(),
            media: None,
        });
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Summary(Box::new(summary.clone())),
        };
        let info = Self::finish(
            &mut inner,
            vm,
            &summary.name,
            "Install VMware Tools",
            change,
        );
        Ok(TaskHandle { info })
    }

    fn change_media(
        &self,
        vm: &ObjectRef,
        drive: &str,
        operation: &'static str,
        inserted: Option<InsertedMedia>,
    ) -> Result<TaskHandle> {
        let ctx = || Self::ctx("change media");
        let summary = self.find(vm)?;
        refuse(reconfigure_verdict(&summary), "change media")?;
        let mut inner = self.lock();
        let drives = inner
            .media
            .entry(vm.clone())
            .or_insert_with(|| demo_drives(vm));
        let Some(d) = drives.iter_mut().find(|d| d.id == drive) else {
            return Err(Error::NotFound { ctx: ctx() });
        };
        if inserted.is_none() && d.inserted.is_none() {
            return Err(Error::InvalidState {
                message: "The drive is already empty".into(),
                ctx: ctx(),
            });
        }
        d.inserted = inserted;
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Summary(Box::new(summary.clone())),
        };
        let info = Self::finish(&mut inner, vm, &summary.name, operation, change);
        Ok(TaskHandle { info })
    }
}
