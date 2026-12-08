//! New VMs and uploads (API 39.1, VCD 10.6+).
//!
//! - Where: the org VDCs whose JSON offers `action/composeVApp` or
//!   `action/instantiateVAppTemplate`, with their storage policies and `availableNetworks`.
//!   Uploads go to catalogs whose JSON offers an `add` link to `…/action/upload`.
//! - ISOs: `POST catalog/<id>/action/upload` with a `Media` → a catalog item whose entity is
//!   the new media; its `files.file[0]` gets an `upload:default` link, the file goes up in
//!   ranged PUTs (`transfer.rs`), and the media's task ends when VCD has copied it in.
//! - Blank VMs: `POST vdc/<id>/action/composeVApp` with one `CreateItem` (a `VmSpecSection`
//!   with CPUs, memory, one thin disk and a CD drive, plus a VMXNET3 NIC on DHCP), then
//!   `reconfigureVm` for the firmware (the XML `VmSpecSection` has no `Firmware` at 39.1) and
//!   `insertMedia` for the ISO.
//! - VMs from disks and appliances: the package goes up as a vApp template into a catalog
//!   (`UploadVAppTemplateParams`, then the descriptor, then the files VCD lists from it), is
//!   instantiated into a new vApp (`instantiateVAppTemplate`, with the network, storage policy
//!   and VM name), its hardware is set with `reconfigureVm`, and the staging template is
//!   deleted: the user asked for a VM, not a template, and a catalog fills up fast.
//!   A disk is grown in the generated descriptor (`ovf:capacity`), not afterwards: where the
//!   VDC fast-provisions, the new VM is a linked clone whose disk VCD won't resize.
//! - Add VM: a New VM with a group joins that existing vApp instead (`POST vApp/<id>/action/
//!   recomposeVApp` with the same `CreateItem` or `SourcedItem` a new vApp gets, granted by the
//!   vApp's `recompose` link). The vApp keeps its name, lease and networks; the adapter joins
//!   the vApp's network on the chosen org network, which is added to the vApp first when it
//!   has none. New VM lists such vApps per VDC from one query whose records carry their links
//!   (`links=true`): the user's own first, others' with their owner. Others' are offered too
//!   where the server grants `recompose`, as a shared org does.
//! - Every step's task is waited for. A failure or a cancel removes what the call made (media,
//!   template, vApp, or the VM added to a vApp, never that vApp or its other VMs), cancelling
//!   the server's task first when one still runs. An upload VCD is still waiting for can't be
//!   deleted and outlives a cancelled task, so cleanup sends the missing bytes as zeros (up to
//!   `VCD_FILL_LIMIT`) and then deletes it.
//! - Deleting a VM: VCD deletes only what is powered off *and* undeployed, and a VM can be off
//!   but still deployed, so such a VM (or its vApp) is undeployed first; that undeploy is
//!   waited for, the `DELETE` task is returned. A VM that is its vApp's only one takes the vApp
//!   with it: baud shows no vApps of their own, so an empty one would be junk no one sees.

mod bodies;
mod create;
mod delete;
mod join;
mod places;
mod upload;

use baud_core::tuning::{SERVER_TASK_LIMIT, VCD_PAGE};
use baud_core::{
    Error, GuestOs, ImageKind, ImageStore, IsoImage, Media, NewVm, NewVmOptions, ObjectRef,
    OsFamily, Phase, Progress, Provisioning, Result, TaskHandle, Upload, clean_name,
};
use serde_json::Value;

use crate::client::Client;
use crate::facet::text;
use crate::model::TaskJson;
use crate::{VcdProvider, convert, ctx};

pub(crate) use delete::{UNDEPLOY_TYPE, UNDEPLOY_XML, delete_verdict};
use join::{Joined, Joining};
use places::{caps, joinable, place, store_of, upload_catalogs};
use upload::tasks;

/// VCD's limit on vApp, VM, media and catalog item names.
const NAME_MAX: usize = 128;

/// Common VMware guest ids. The role a lab user has can't read the site's own list
/// (`/api/supportedSystemsInfo` answers 405), so this is fixed; all are valid from vmx-19 on,
/// but ESXi 8 from vmx-20. Other ids the site knows work too: it checks them.
const GUEST_OS: &[(&str, &str, OsFamily)] = &[
    ("ubuntu64Guest", "Ubuntu Linux (64-bit)", OsFamily::Linux),
    (
        "debian12_64Guest",
        "Debian GNU/Linux 12 (64-bit)",
        OsFamily::Linux,
    ),
    (
        "debian11_64Guest",
        "Debian GNU/Linux 11 (64-bit)",
        OsFamily::Linux,
    ),
    (
        "rhel9_64Guest",
        "Red Hat Enterprise Linux 9 (64-bit)",
        OsFamily::Linux,
    ),
    (
        "rhel8_64Guest",
        "Red Hat Enterprise Linux 8 (64-bit)",
        OsFamily::Linux,
    ),
    (
        "rockylinux_64Guest",
        "Rocky Linux (64-bit)",
        OsFamily::Linux,
    ),
    ("almalinux_64Guest", "AlmaLinux (64-bit)", OsFamily::Linux),
    (
        "sles15_64Guest",
        "SUSE Linux Enterprise 15 (64-bit)",
        OsFamily::Linux,
    ),
    ("fedora64Guest", "Fedora Linux (64-bit)", OsFamily::Linux),
    (
        "vmwarePhoton64Guest",
        "VMware Photon OS (64-bit)",
        OsFamily::Linux,
    ),
    (
        "other5xLinux64Guest",
        "Other 5.x or later Linux (64-bit)",
        OsFamily::Linux,
    ),
    (
        "other4xLinux64Guest",
        "Other 4.x Linux (64-bit)",
        OsFamily::Linux,
    ),
    ("otherLinux64Guest", "Other Linux (64-bit)", OsFamily::Linux),
    (
        "windows11_64Guest",
        "Microsoft Windows 11 (64-bit)",
        OsFamily::Windows,
    ),
    (
        "windows9_64Guest",
        "Microsoft Windows 10 (64-bit)",
        OsFamily::Windows,
    ),
    (
        "windows2019srvNext_64Guest",
        "Microsoft Windows Server 2022 (64-bit)",
        OsFamily::Windows,
    ),
    (
        "windows2019srv_64Guest",
        "Microsoft Windows Server 2019 (64-bit)",
        OsFamily::Windows,
    ),
    (
        "windows9Server64Guest",
        "Microsoft Windows Server 2016 (64-bit)",
        OsFamily::Windows,
    ),
    ("freebsd14_64Guest", "FreeBSD 14 (64-bit)", OsFamily::Other),
    ("freebsd13_64Guest", "FreeBSD 13 (64-bit)", OsFamily::Other),
    (
        "vmkernel8Guest",
        "VMware ESXi 8.0 or later",
        OsFamily::Other,
    ),
    ("vmkernel7Guest", "VMware ESXi 7.x", OsFamily::Other),
    ("otherGuest64", "Other (64-bit)", OsFamily::Other),
];

pub(crate) fn guest_os() -> Vec<GuestOs> {
    GUEST_OS
        .iter()
        .map(|&(id, label, family)| GuestOs {
            id: id.into(),
            label: label.into(),
            family,
        })
        .collect()
}

fn family(os: &str) -> OsFamily {
    match GUEST_OS.iter().find(|g| g.0 == os) {
        Some(g) => g.2,
        None if os.starts_with("win") => OsFamily::Windows,
        None if os.contains("Linux") || os.contains("linux") => OsFamily::Linux,
        None => OsFamily::Other,
    }
}

/// The new disk's controller: paravirtual SCSI for Linux and ESXi 6.5 or later (ESXi 7.0
/// dropped the LSI Logic drivers, so its installer would find no disk); LSI Logic SAS where the
/// installer may have no paravirtual driver (Windows, BSDs, older ESXi, anything else).
fn disk_adapter(os: &str) -> &'static str {
    let new_esxi = os.starts_with("vmkernel")
        && !matches!(os, "vmkernelGuest" | "vmkernel5Guest" | "vmkernel6Guest");
    if family(os) == OsFamily::Linux || new_esxi {
        "5"
    } else {
        "4"
    }
}

pub(crate) fn list<'a>(v: &'a Value, pointer: &str) -> &'a [Value] {
    v.pointer(pointer)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// The href of the entity's link to `…/action/<action>` (JSON links have no method; each comes
/// twice, as `+xml` and `+json`).
pub(crate) fn action_link(entity: &Value, action: &str) -> Option<String> {
    let suffix = format!("/action/{action}");
    list(entity, "/link")
        .iter()
        .filter_map(|l| text(l, "href"))
        .find(|h| h.ends_with(&suffix))
        .map(str::to_owned)
}

/// The href of a vApp's `recompose` link, in its JSON or its query record read with
/// `links=true`: the user may add VMs to it. The vApp controls' Add VM verdict reads it too.
pub(crate) fn recompose_link(vapp: &Value) -> Option<&str> {
    list(vapp, "/link")
        .iter()
        .find(|l| text(l, "rel") == Some("recompose"))
        .and_then(|l| text(l, "href"))
}

fn uuid_of(urn: &str, kind: &str) -> Option<String> {
    let uuid = urn.strip_prefix(&format!("urn:vcloud:{kind}:"))?;
    (uuid.len() == 36 && uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        .then(|| uuid.to_owned())
}

/// An entity's `id`, or its URN built from its href's last segment.
fn urn(v: &Value, kind: &str, prefix: &str) -> Option<String> {
    text(v, "id")
        .filter(|i| i.starts_with("urn:"))
        .map(str::to_owned)
        .or_else(|| {
            Some(format!(
                "urn:vcloud:{kind}:{}",
                convert::href_uuid(text(v, "href")?, prefix)?
            ))
        })
}

/// What a call has made on the server so far: removed again if it fails.
#[derive(Default)]
struct Made {
    media: Option<String>,
    template: Option<String>,
    vapp: Option<String>,
    /// A VM being added to an existing vApp.
    joined: Option<Joined>,
}

/// One long call: where it reports, and what it has made.
struct Job<'a> {
    progress: &'a Progress,
    made: Made,
}

/// Where in a VDC a new VM goes, resolved from [`NewVm`]: the VDC's link for the action that
/// makes its vApp, or the joined vApp's recompose link; the storage policy and org network
/// hrefs, and the hardware version to build with.
struct Placement {
    link: String,
    storage: Option<String>,
    network: Option<(String, String)>,
    hardware: String,
    join: Option<Joining>,
}

impl VcdProvider {
    fn client(&self) -> &Client {
        &self.inner.client
    }

    /// `task`, waited for, reporting its percentage to `progress` as `phase`.
    async fn wait(&self, task: &TaskJson, phase: Phase, progress: &Progress) -> Result<()> {
        let task = self.inner.reading(task);
        self.inner
            .wait(task, SERVER_TASK_LIMIT, Some((progress, phase)))
            .await
    }

    /// The first task in a reply that carries `tasks.task[]` (a new vApp), waited for.
    async fn wait_reply(&self, reply: &Value, phase: Phase, progress: &Progress) -> Result<()> {
        match tasks(reply).first() {
            Some(t) => self.wait(t, phase, progress).await,
            None => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl Provisioning for VcdProvider {
    /// Catalog media are the org's, not a VDC's: the same list a VM's drive offers.
    async fn isos_at(&self, place: &ObjectRef) -> Result<Vec<IsoImage>> {
        Media::isos(self, place).await
    }

    async fn options(&self) -> Result<NewVmOptions> {
        let conn = self.inner.info.conn;
        let (client, me) = (self.client(), self.inner.info.principal.name.as_str());
        let q: Value = client
            .get(
                &format!("api/query?type=orgVdc&format=records&pageSize={VCD_PAGE}"),
                "get vdc query",
            )
            .await?;
        let hrefs: Vec<&str> = list(&q, "/record")
            .iter()
            .filter_map(|r| text(r, "href"))
            .filter(|h| self.inner.vdc_href.as_deref().is_none_or(|v| v == *h))
            .collect();
        let profiles: Value = client
            .get(
                &format!("api/query?type=orgVdcStorageProfile&format=records&pageSize={VCD_PAGE}"),
                "get storage query",
            )
            .await
            .unwrap_or_default();
        let catalogs = upload_catalogs(client, self.inner.info.principal.realm.as_deref()).await?;
        let stores: Vec<ImageStore> = catalogs.iter().filter_map(|c| store_of(c, conn)).collect();
        let vdcs = futures::future::join_all(hrefs.iter().map(|h| async move {
            let (vdc, groups) =
                futures::join!(client.get::<Value>(h, "get vdc"), joinable(client, h, me));
            let vdc = vdc.ok()?;
            let policy = match vdc
                .pointer("/defaultComputePolicy/href")
                .and_then(Value::as_str)
            {
                Some(p) => client.get::<Value>(p, "get compute policy").await.ok(),
                None => None,
            };
            // A site that refuses the vApp query still takes new vApps.
            Some((vdc, policy, groups.unwrap_or_default()))
        }))
        .await;
        let limits = crate::hardware::LIMITS;
        let (mut max_cpus, mut max_memory_mib) = (0, 0);
        let mut places = Vec::new();
        for (vdc, policy, groups) in vdcs.into_iter().flatten() {
            let Some(mut p) = place(&vdc, list(&profiles, "/record"), &stores, conn) else {
                continue;
            };
            p.groups = groups;
            let (c, m) = caps(&vdc, policy.as_ref());
            max_cpus = max_cpus.max(c);
            max_memory_mib = max_memory_mib.max(m);
            places.push(p);
        }
        places.sort_by_cached_key(|p| p.name.to_lowercase());
        if places.is_empty() {
            (max_cpus, max_memory_mib) = (limits.max_cpus, limits.max_memory_mib);
        }
        Ok(NewVmOptions {
            places,
            guest_os: guest_os(),
            max_cpus,
            max_memory_mib,
            nested_virtualization: true,
            needs_stream_optimized: true,
            vm_name: None,
            sizes_and_properties_refused: None,
        })
    }

    async fn upload_iso(&self, upload: Upload, progress: Progress) -> Result<IsoImage> {
        let op = "upload ISO";
        progress.report(Phase::Preparing, 0, None);
        if upload.image.kind != ImageKind::Iso {
            return Err(Error::Invalid {
                message: format!("{} isn't an ISO image.", upload.image.kind.label()),
                ctx: ctx(op),
            });
        }
        let name = clean_name(&upload.name, NAME_MAX);
        if name.is_empty() {
            return Err(Error::Invalid {
                message: "Give the ISO a name.".into(),
                ctx: ctx(op),
            });
        }
        let catalog = self.catalog(Some(&upload.store), op).await?;
        let mut job = Job {
            progress: &progress,
            made: Made::default(),
        };
        match self
            .send_iso(&catalog, &name, &upload.image, &mut job)
            .await
        {
            Ok(iso) => Ok(iso),
            Err(e) => Err(self.clean_up(job.made, e, &progress).await),
        }
    }

    async fn create_vm(&self, spec: NewVm, progress: Progress) -> Result<ObjectRef> {
        let mut job = Job {
            progress: &progress,
            made: Made::default(),
        };
        match self.create(&spec, &mut job).await {
            Ok(vm) => Ok(vm),
            Err(e) => Err(self.clean_up(job.made, e, &progress).await),
        }
    }

    /// Only the user's own media, and only when VCD offers its `remove` link.
    async fn delete_iso(&self, iso: &IsoImage) -> Result<()> {
        let op = "delete ISO";
        let uuid = uuid_of(iso.r#ref.id.as_str(), "media").ok_or_else(|| Error::Invalid {
            message: "Not a Cloud Director ISO.".into(),
            ctx: ctx(op),
        })?;
        let href = format!("api/media/{uuid}");
        let media: Value = self.client().get(&href, "get media").await?;
        let owner = media
            .pointer("/owner/user/href")
            .and_then(Value::as_str)
            .and_then(|h| convert::href_uuid(h, ""));
        if owner.is_none() || owner != self.inner.me.as_deref() {
            return Err(Error::Forbidden {
                detail: Some("only ISOs you uploaded can be deleted here".into()),
                ctx: ctx(op),
            });
        }
        if !list(&media, "/link")
            .iter()
            .any(|l| text(l, "rel") == Some("remove"))
        {
            return Err(Error::Forbidden {
                detail: Some("Cloud Director doesn't let you delete this ISO".into()),
                ctx: ctx(op),
            });
        }
        let task: TaskJson = self.client().delete(&href, op).await?;
        self.inner.finish(&task).await
    }

    /// Off only; deletes the vApp instead when the VM is its only one.
    async fn delete_vm(&self, vm: &ObjectRef) -> Result<TaskHandle> {
        self.delete(vm).await
    }
}

/// For the live tests.
#[cfg(all(test, feature = "lab"))]
impl VcdProvider {
    /// Removes a throwaway media, template or vApp the way a failed call does: its running
    /// tasks cancelled first.
    pub(crate) async fn remove_leftover(&self, href: &str) -> Result<()> {
        self.remove(href, &Progress::ignore()).await
    }
}

#[cfg(test)]
mod tests;
