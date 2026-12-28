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
//!   template, vApp, or the VM added to a vApp, never that vApp or its other VMs), canceling
//!   the server's task first when one still runs. An upload VCD is still waiting for can't be
//!   deleted and outlives a canceled task, so cleanup sends the missing bytes as zeros (up to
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
    Confirmed, Error, GuestOs, ImageKind, ImageStore, IsoImage, Media, NewVm, NewVmOptions,
    ObjectRef, OsFamily, Phase, Progress, Provisioning, Result, TaskHandle, Upload, clean_name,
};
use serde_json::Value;

use crate::client::Client;
use crate::facet::{text, uint};
use crate::model::TaskJson;
use crate::{VcdProvider, convert, ctx};

pub(crate) use delete::{UNDEPLOY_TYPE, UNDEPLOY_XML, delete_verdict};
use join::{Joined, Joining};
use places::{caps, default_hardware, joinable, place, store_of, upload_catalogs};
use upload::tasks;

/// VCD's limit on vApp, VM, media and catalog item names.
const NAME_MAX: usize = 128;

/// Hardware version capabilities and guest OS list for `vdc` (e.g. `vmx-21`). Tenants can
/// read this per-VDC endpoint even when `/api/supportedSystemsInfo` returns 405.
pub(crate) async fn hardware_version(client: &Client, vdc: &str, version: &str) -> Result<Value> {
    let href = format!("{}/hwv/{version}", vdc.trim_end_matches('/'));
    client.get(&href, "get hardware version").await
}

/// Every guest OS type in a hardware version's reply, with its family.
fn os_types(hwv: &Value) -> impl Iterator<Item = (&Value, OsFamily)> {
    list(hwv, "/supportedOperatingSystems/operatingSystemFamilyInfo")
        .iter()
        .flat_map(|f| {
            let family = match text(f, "name") {
                Some("Linux") => OsFamily::Linux,
                Some(n) if n.contains("Windows") => OsFamily::Windows,
                _ => OsFamily::Other,
            };
            list(f, "/operatingSystem")
                .iter()
                .map(move |os| (os, family))
        })
}

/// Guest OS types marked `supportedForCreate`, in the order returned by the site.
pub(crate) fn guest_os(hwv: &Value) -> Vec<GuestOs> {
    os_types(hwv)
        .filter(|(os, _)| os.get("supportedForCreate").and_then(Value::as_bool) == Some(true))
        .filter_map(|(os, family)| {
            Some(GuestOs {
                id: text(os, "internalName")?.to_owned(),
                label: text(os, "name")?.to_owned(),
                family,
            })
        })
        .collect()
}

/// Default disk controller `adapterType` for `os` from the site's hardware version metadata,
/// falling back to paravirtual SCSI (`"5"`).
fn disk_adapter(hwv: &Value, os: &str) -> String {
    os_types(hwv)
        .find(|(g, _)| text(g, "internalName") == Some(os))
        .and_then(|(g, _)| uint(g.get("defaultHardDiskAdapterType")?, "value"))
        .map_or_else(|| "5".into(), |code| code.to_string())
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
    /// The new VM has its disks: a failure from here keeps it, and only a cancel removes it.
    whole: bool,
}

/// One long call: where it reports, and what it has made.
struct Job<'a> {
    progress: &'a Progress,
    made: Made,
}

/// Target placement in a VDC resolved from [`NewVm`].
struct Placement {
    vdc: String,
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
        let (profiles, stores) = (list(&profiles, "/record"), stores.as_slice());
        let vdcs = futures::future::join_all(hrefs.iter().map(|&h| async move {
            let (vdc, groups) =
                futures::join!(client.get::<Value>(h, "get vdc"), joinable(client, h, me));
            let vdc = vdc.ok()?;
            let mut p = place(&vdc, profiles, stores, conn)?;
            // A site that refuses the vApp query still takes new vApps.
            p.groups = groups.unwrap_or_default();
            let policy = async {
                let href = vdc.pointer("/defaultComputePolicy/href")?.as_str()?;
                client.get::<Value>(href, "get compute policy").await.ok()
            };
            // The guest OS types of the hardware version new VMs get here.
            let guests = async {
                let version = default_hardware(&vdc)
                    .ok_or_else(|| Error::Protocol("the VDC lists no hardware versions".into()))?;
                Ok::<_, Error>(guest_os(&hardware_version(client, h, &version).await?))
            };
            let (policy, guests) = futures::join!(policy, guests);
            Some((p, caps(&vdc, policy.as_ref()), guests))
        }))
        .await;
        let limits = crate::hardware::LIMITS;
        let (mut max_cpus, mut max_memory_mib) = (0, 0);
        let (mut places, mut types) = (Vec::new(), Vec::<GuestOs>::new());
        for (p, (c, m), guests) in vdcs.into_iter().flatten() {
            // Fail if the guest OS list is unreadable; otherwise the picker would vanish and all VMs
            // would default to "Other (64-bit)".
            for g in guests? {
                if !types.iter().any(|t| t.id == g.id) {
                    types.push(g);
                }
            }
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
            guest_os: types,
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
            Err(mut e) => {
                let made = &mut job.made;
                if made.whole && progress.is_canceled() {
                    // The step a cancel stopped may say that it failed instead.
                    e = Error::Canceled;
                } else if made.whole {
                    (made.vapp, made.joined) = (None, None);
                    e = Error::InvalidState {
                        message: format!(
                            "The VM was created, but not everything you chose was set. {}",
                            e.user_message()
                        ),
                        ctx: ctx("create vm"),
                    };
                }
                Err(self.clean_up(job.made, e, &progress).await)
            }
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
    async fn delete_vm(&self, vm: &ObjectRef, was: Option<&Confirmed>) -> Result<TaskHandle> {
        self.delete(vm, was).await
    }
}

/// For the live tests.
#[cfg(all(test, feature = "lab"))]
impl VcdProvider {
    /// Removes a throwaway media, template or vApp the way a failed call does: its running
    /// tasks canceled first.
    pub(crate) async fn remove_leftover(&self, href: &str) -> Result<()> {
        self.remove(href, &Progress::ignore()).await
    }
}

#[cfg(test)]
mod tests;
