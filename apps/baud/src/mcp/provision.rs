//! New machines and uploads: `vm_create` and `iso_upload`. Each starts the engine's job that the
//! New VM and Upload ISO dialogs start (`Engine::create_vm`, `upload_and_create_vm` and
//! `upload_iso`), so the staging, the progress, and the cleanup after a failure or a cancel are
//! the window's. In order:
//! 1. reads where new machines can go on the connection, and refuses what doesn't fit there
//!    before anyone is asked;
//! 2. gets permission once ([`Bridge::permit`]): `create_vm` on where the machine goes, whose vApp's
//!    owner and machines count for `others`, plus `upload_local` when it reads a file on this
//!    computer; `upload_local` on the store for an upload;
//! 3. only then reads the local file. The ask names it by its path: nothing on this computer is
//!    opened, or even looked up, before the owner allows it, so the call can't tell an agent
//!    whether a file exists;
//! 4. starts the job and waits up to `wait_s` with progress, then answers with the activity, and
//!    with the new machine once baud lists it, or that it's still on its way.
//!
//! Canceling the call stops its wait, not the job, as closing the dialog does: `activity_cancel`
//! stops the job as the Activity list's Cancel does.

pub(super) mod appliance;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use baud_core::tuning::{
    CALL_WAIT, LIST_WAIT, NEW_VM_CPUS, NEW_VM_DISK_MOST_GB, NEW_VM_MEMORY_MIB,
    NEW_VM_MEMORY_MIN_MIB, PATH_CHARS, WAIT_FOR_MOST,
};
use baud_core::{
    Choice, ConnectionId, ImageClass, ImageKind, ImageStore, IsoImage, LocalImage, NewVm,
    NewVmOptions, ObjectKind, ObjectRef, Place, Provider, Upload, VmSource, VmdkVariant,
    clean_name, size_label,
};
use baud_engine::{AppState, Engine, Made, TransferState, no_provisioning};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::bridge::{self, Bridge};
use super::machines::{self, Detail};
use super::permit::Need;
use super::policy::Key;
use super::read::{failed, tidy, transfer};
use super::{Handler, ToolError, input, json as reply};
use crate::media::iso_stores;
use crate::new_vm::stores_for;

#[tool_router(router = provision_tools, vis = "pub(super)")]
impl Handler {
    /// Makes a machine.
    #[tool(
        description = "Creates a VM at a place from vm_create_options. `source` is one of: a blank disk, which can boot an ISO from iso_list (`iso`) or one on this computer that baud uploads first (`local_iso_path`); a disk image on this computer (qcow2, VMDK or raw, gzipped too); or an OVA. Give the full path to one file. Returns the new VM's id, or `state: \"running\"` and its activity id.",
        input_schema = input::<CreateParams>(),
        annotations(destructive_hint = false, open_world_hint = false)
    )]
    async fn vm_create(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CreateParams>,
    ) -> Result<String, ToolError> {
        vm_create(&self.bridge(&cx).await?, p).await.map(reply)
    }

    /// Uploads an ISO.
    #[tool(
        description = "Copies an ISO on this computer (its full path; gzipped too) to a store that takes ISOs (vm_create_options lists them), for vm_media or vm_create. Returns the ISO's id, or `state: \"running\"` and its activity id.",
        input_schema = input::<UploadParams>(),
        annotations(destructive_hint = false, open_world_hint = false)
    )]
    async fn iso_upload(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<UploadParams>,
    ) -> Result<String, ToolError> {
        iso_upload(&self.bridge(&cx).await?, p).await.map(reply)
    }
}

/// `vm_create`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateParams {
    /// Connection id or name.
    pub connection: String,
    /// The new VM's name. vm_create_options has the platform's naming rules.
    pub name: String,
    /// Where it goes: a place's id or name from vm_create_options; the first place unless given.
    pub place: Option<String>,
    /// The place's storage for its disks, by id or name; the place's default unless given.
    pub storage: Option<String>,
    /// The place's network for its adapter, by id or name; the place's first unless given.
    pub network: Option<String>,
    /// Number of CPUs: 2 unless given, or the appliance's own.
    #[schemars(range(min = 1))]
    pub cpus: Option<u32>,
    /// Memory in MiB, rounded to 4: 4096 unless given, or the appliance's own.
    #[schemars(range(min = NEW_VM_MEMORY_MIN_MIB))]
    pub memory_mib: Option<u64>,
    /// Guest OS type ID from vm_create_options, or any ID the platform accepts. Defaults to the
    /// appliance's OS or the platform's generic 64-bit type.
    pub guest_os: Option<String>,
    /// Unless given, an appliance's own or the platform's default.
    pub firmware: Option<Firmware>,
    /// Expose hardware virtualization to the guest (where vm_create_options allows); false by default.
    pub nested_virtualization: Option<bool>,
    pub source: Source,
    /// A vApp at the place for it to join, by id or name from vm_create_options; unless given,
    /// Cloud Director makes it a vApp of its own.
    pub group: Option<String>,
    /// Powers it on once made: false unless given.
    pub power_on: Option<bool>,
    /// Seconds to wait: 45 unless given; 0 returns at once. Keep it under your tool time limit.
    #[schemars(range(max = WAIT_FOR_MOST.as_secs()))]
    pub wait_s: Option<u64>,
}

/// What the new VM is made from.
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    /// An empty disk of `disk_gib`, booting an ISO from iso_list (`iso`, its id or name) or an
    /// ISO on this computer that baud uploads to the place's first ISO store
    /// (`local_iso_path`), or neither.
    Blank {
        #[schemars(range(min = 1, max = NEW_VM_DISK_MOST_GB))]
        disk_gib: u64,
        iso: Option<String>,
        local_iso_path: Option<String>,
    },
    /// A disk image on this computer as its first disk, grown to `grow_to_gib` when that's
    /// larger. `store` is where the platform stages it, by id or name: the place's first store
    /// that takes disks unless given.
    Disk {
        path: String,
        #[schemars(range(min = 1, max = NEW_VM_DISK_MOST_GB))]
        grow_to_gib: Option<u64>,
        store: Option<String>,
    },
    /// Local single-VM OVA path, optional deployment `size`, and `properties` map (keyed by ID).
    /// Explicit CPU/memory settings override the appliance defaults.
    Appliance {
        path: String,
        size: Option<String>,
        properties: Option<BTreeMap<String, String>>,
    },
}

/// How the new VM starts.
#[derive(Deserialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Firmware {
    Bios,
    Efi,
}

impl From<Firmware> for baud_core::Firmware {
    fn from(f: Firmware) -> Self {
        match f {
            Firmware::Bios => Self::Bios,
            Firmware::Efi => Self::Efi,
        }
    }
}

/// `iso_upload`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UploadParams {
    /// Connection id or name.
    pub connection: String,
    /// The ISO on this computer: its full path.
    pub path: String,
    /// Where it goes: the id or name of a store that takes ISOs, from vm_create_options.
    pub store: String,
    /// Its name in the store: the file's name unless given.
    pub name: Option<String>,
    /// Seconds to wait: 45 unless given; 0 returns at once. Keep it under your tool time limit.
    #[schemars(range(max = WAIT_FOR_MOST.as_secs()))]
    pub wait_s: Option<u64>,
}

/// Makes the VM once the owner's settings allow it: from the server's own media, or from a file
/// on this computer read only after that.
pub async fn vm_create(b: &Bridge, p: CreateParams) -> Result<Value, ToolError> {
    let conn = bridge::connection(&b.app(), &p.connection)?;
    let name = clean_name(&p.name, 80);
    if name.is_empty() {
        return Err(bad("name", "give the new VM a name"));
    }
    let path = match &p.source {
        Source::Blank {
            iso: Some(_),
            local_iso_path: Some(_),
            ..
        } => {
            return Err(bad(
                "source.blank",
                "pass iso for an ISO the server has, or local_iso_path for one on this computer, \
                 not both",
            ));
        }
        Source::Blank { local_iso_path, .. } => local_iso_path.as_deref(),
        Source::Disk { path, .. } | Source::Appliance { path, .. } => Some(path.as_str()),
    };
    let reads_local = path.map(local).transpose()?.is_some();
    let o = options(b, conn).await?;
    if let Source::Appliance {
        size, properties, ..
    } = &p.source
    {
        appliance::refused(&o, size.as_deref(), properties.as_ref())?;
    }
    let place = match &p.place {
        Some(given) => pick(&o.places, given, "place", place_named)?,
        None => (o.places.first()).ok_or_else(|| ToolError(nowhere(b, conn, "make VMs")))?,
    };
    // The name the platform gives it, which the dialog shows as "Will be created as …".
    let made_as = match o.vm_name.map(|rule| rule(&name)) {
        Some(Err(e)) => return Err(bad("name", &e.to_string())),
        Some(Ok(n)) => n,
        None => name.clone(),
    };
    let storage = (p.storage.as_ref())
        .map(|s| pick(&place.storages, s, "storage", choice_named))
        .transpose()?;
    let network = match &p.network {
        Some(n) => Some(pick(&place.networks, n, "network", choice_named)?),
        None => place.networks.first(),
    };
    let group = (p.group.as_ref())
        .map(|g| pick(&place.groups, g, "group", choice_named))
        .transpose()?;
    let nested = p.nested_virtualization.unwrap_or(false);
    if nested && !o.nested_virtualization {
        let why = "this platform has no hardware virtualization setting";
        return Err(bad("nested_virtualization", why));
    }
    let cpus = o.max_cpus.max(1);
    if let Some(c) = p.cpus.filter(|c| !(1..=cpus).contains(c)) {
        return Err(bad("cpus", &format!("{c} isn't 1 to {cpus}")));
    }
    let memory = o.max_memory_mib.max(1024);
    let least = NEW_VM_MEMORY_MIN_MIB;
    if let Some(m) = p.memory_mib.filter(|m| !(least..=memory).contains(m)) {
        return Err(bad("memory_mib", &format!("{m} isn't {least} to {memory}")));
    }
    // The dialog's Disk field's bounds: past them a platform's size sums overflow.
    let disk = match &p.source {
        Source::Blank { disk_gib, .. } => Some(("source.blank.disk_gib", *disk_gib)),
        Source::Disk {
            grow_to_gib: Some(g),
            ..
        } => Some(("source.disk.grow_to_gib", *g)),
        _ => None,
    };
    let most = NEW_VM_DISK_MOST_GB;
    if let Some((field, gib)) = disk.filter(|(_, g)| !(1..=most).contains(g)) {
        return Err(bad(field, &format!("{gib} isn't 1 to {most}")));
    }
    let iso = match &p.source {
        Source::Blank { iso: Some(iso), .. } => Some(catalog_iso(b, conn, place, iso).await?),
        _ => None,
    };
    // What a local file must be, and where it goes, as the dialog picks it: an ISO to the
    // place's first ISO store, a disk or an appliance to be staged in a store that takes them.
    let class = match &p.source {
        Source::Blank { local_iso_path, .. } => {
            local_iso_path.as_ref().map(|_| ImageClass::Optical)
        }
        Source::Disk { .. } => Some(ImageClass::Disk),
        Source::Appliance { .. } => Some(ImageClass::Appliance),
    };
    let store = match class {
        Some(class) => {
            let stores = stores_for(place, class);
            let picked = match &p.source {
                Source::Disk { store: Some(s), .. } => {
                    pick(&stores, s, "source.disk.store", |s| store_named(s))?
                }
                _ => stores.first().ok_or_else(|| {
                    let what = match class {
                        ImageClass::Optical => "ISOs",
                        _ => "disk images (Proxmox VE also needs 8.4+ and an import storage)",
                    };
                    let why = format!("there's nowhere at {} you may upload {what}", place.name);
                    bad("source", &why)
                })?,
            };
            Some(*picked)
        }
        None => None,
    };
    // What the card says it does.
    let blank = |gib: u64| format!("a blank {} disk", size_label(gib << 30));
    let store_name = store.map_or("", |s| s.name.as_str());
    let from = match &p.source {
        Source::Blank {
            disk_gib,
            local_iso_path: Some(path),
            ..
        } => format!(
            "{}, booting {path} from this computer, uploaded to {store_name} first",
            blank(*disk_gib)
        ),
        Source::Blank { disk_gib, .. } => match &iso {
            Some(i) => format!("{}, booting {}", blank(*disk_gib), i.name),
            None => blank(*disk_gib),
        },
        Source::Disk { path, .. } => format!("{path} on this computer, staged in {store_name}"),
        Source::Appliance {
            path,
            size,
            properties,
        } => format!(
            "{path} on this computer, staged in {store_name}{}",
            appliance::card(size.as_deref(), properties.as_ref())
        ),
    };
    let vapps = b.app().platform(conn).is_some_and(|pl| pl.groups);
    let (to, into) = match group {
        Some(g) => (
            ObjectRef::new(conn, ObjectKind::VmGroup, g.id.as_str()),
            format!(", in the vApp “{}”", g.name),
        ),
        None if vapps => (place.r#ref.clone(), ", in a new vApp".into()),
        None => (place.r#ref.clone(), String::new()),
    };
    let need = Need {
        local: reads_local,
        also: Some(format!(
            "Makes “{made_as}” at {}{into}, from {from}.",
            place.name
        )),
        ..Need::vm(Key::CreateVm, to)
    };
    b.permit(need).await?;
    // Leave first: only now is a file on this computer read.
    let staged = store.map(|s| s.r#ref.clone());
    let mut upload = None;
    let appliance = matches!(p.source, Source::Appliance { .. });
    let source = match p.source {
        Source::Blank {
            disk_gib,
            local_iso_path,
            ..
        } => {
            if let (Some(path), Some(store)) = (local_iso_path, store) {
                let image = read(b, &path, &o, ImageClass::Optical).await?;
                upload = Some(Upload {
                    name: image.file_name(),
                    store: store.r#ref.clone(),
                    image,
                });
            }
            VmSource::Blank { disk_gib, iso }
        }
        Source::Disk {
            path, grow_to_gib, ..
        } => VmSource::Disk {
            image: read(b, &path, &o, ImageClass::Disk).await?,
            grow_to_gib,
            store: staged,
        },
        Source::Appliance {
            path,
            size,
            properties,
        } => {
            let image = read(b, &path, &o, ImageClass::Appliance).await?;
            let (size, properties) =
                appliance::checked(image.appliance.as_ref(), size, properties)?;
            VmSource::Appliance {
                image,
                store: staged,
                size,
                properties,
            }
        }
    };
    // The dialog's defaults, but an appliance's own hardware unless the call sets it.
    let (cpus, memory_mib) = match appliance {
        true => (p.cpus, p.memory_mib),
        false => (
            p.cpus.or(Some(NEW_VM_CPUS)),
            p.memory_mib.or(Some(NEW_VM_MEMORY_MIB)),
        ),
    };
    let spec = NewVm {
        name,
        place: place.r#ref.clone(),
        storage: storage.map(|s| s.id.clone()),
        network: network.map(|n| n.id.clone()),
        cpus,
        // VMware's 4 MB steps, as the dialog makes them.
        memory_mib: memory_mib.map(|m| m.div_ceil(4) * 4),
        guest_os: p.guest_os,
        firmware: p.firmware.map(Into::into),
        nested_virtualization: nested,
        source,
        power_on: p.power_on.unwrap_or(false),
        group: group.map(|g| g.id.clone()),
    };
    let from_file = match &upload {
        Some(u) => format!(", from {} ({})", u.name, size_label(u.image.file_bytes)),
        None => String::new(),
    };
    let doing = format!("Creating {made_as}");
    // The ISOs there before the job: one of the same name isn't the one it uploads, which the
    // store refuses.
    let kept = match (&upload, store) {
        (Some(u), Some(s)) => Some((u.name.clone(), s, isos(b, conn, place).await.ok())),
        _ => None,
    };
    let job = run(b, &doing, p.wait_s, move |e| match upload {
        Some(iso) => e.upload_and_create_vm(conn, iso, spec),
        None => e.create_vm(conn, spec),
    })
    .await;
    let (id, mut out) = match job {
        Ok(done) => done,
        Err(ToolError(why)) => {
            // An ISO that went up before the VM step failed or was canceled stays for another
            // try.
            let again = match kept {
                Some((iso, store, Some(before))) => {
                    left(b, conn, place, &iso, store, &before).await
                }
                _ => String::new(),
            };
            return Err(ToolError(format!("{why}{again}")));
        }
    };
    let made = b.app().transfer(id).and_then(|t| match &t.state {
        TransferState::Done(Made::Vm(vm)) => Some(vm.clone()),
        _ => None,
    });
    let Some(vm) = made else { return Ok(out) };
    // The job's end comes before baud lists the VM.
    let listed = |app: &AppState| app.row(&vm).is_some();
    let say = |_: &AppState| format!("{made_as}: waiting for baud's list");
    b.wait(LIST_WAIT, listed, say).await?;
    let app = b.app();
    let ids = bridge::short_ids(&app);
    let row = app.row(&vm);
    out["vm_listed"] = row.is_some().into();
    out["now"] = json!(row.map(|r| machines::machine(&app, &ids, r, Detail::Concise)));
    out["note"] = match row {
        Some(_) => format!("{made_as} was made{from_file}."),
        None => {
            format!(
                "{made_as} was made{from_file}; baud doesn't list it yet, so call vm_list later."
            )
        }
    }
    .into();
    Ok(tidy(out))
}

/// A place's id and name, to pick it by.
fn place_named(p: &Place) -> (&str, &str) {
    (p.r#ref.id.as_str(), p.name.as_str())
}

/// A storage's, network's or group's id and name, to pick it by.
fn choice_named(c: &Choice) -> (&str, &str) {
    (c.id.as_str(), c.name.as_str())
}

/// A store's id and name, to pick it by.
fn store_named(s: &ImageStore) -> (&str, &str) {
    (s.r#ref.id.as_str(), s.name.as_str())
}

/// Copies the ISO once the owner's settings allow it, reading it only then.
pub async fn iso_upload(b: &Bridge, p: UploadParams) -> Result<Value, ToolError> {
    let conn = bridge::connection(&b.app(), &p.connection)?;
    let path = local(&p.path)?;
    let file = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let name = clean_name(p.name.as_deref().or(file.as_deref()).unwrap_or(""), 80);
    if name.is_empty() {
        return Err(bad("name", "give the ISO a name for the store"));
    }
    let o = options(b, conn).await?;
    // The stores the Upload ISO dialog offers.
    let stores = iso_stores(&o);
    if stores.is_empty() {
        return Err(ToolError(nowhere(b, conn, "upload ISOs")));
    }
    let store = pick(&stores, &p.store, "store", store_named)?;
    let need = Need {
        also: Some(format!(
            "Uploads {} from this computer to {} as “{name}”.",
            path.display(),
            store.name
        )),
        ..Need::vm(Key::UploadLocal, store.r#ref.clone())
    };
    b.permit(need).await?;
    // Leave first: only now is the file read.
    let image = read(b, &p.path, &o, ImageClass::Optical).await?;
    let size = size_label(image.file_bytes);
    let upload = Upload {
        image,
        store: store.r#ref.clone(),
        name: name.clone(),
    };
    let doing = format!("Uploading {name}");
    let (id, mut out) = run(b, &doing, p.wait_s, move |e| e.upload_iso(conn, upload)).await?;
    if let Some(TransferState::Done(Made::Iso(iso))) = b.app().transfer(id).map(|t| &t.state) {
        out["iso"] = json!({"id": iso.r#ref.id.as_str(), "name": iso.name, "store": iso.catalog});
        out["note"] = format!("{name} ({size}) is in {}.", store.name).into();
    }
    Ok(tidy(out))
}

/// "{field}: {why}.", for a parameter that doesn't fit.
fn bad(field: &str, why: &str) -> ToolError {
    ToolError(format!("{field}: {why}."))
}

/// A local path as an agent may pass it: a full path, on one line, short enough for the ask to
/// show whole, and without direction marks, which would show it in another order than the one
/// read. Nothing on this computer is looked at.
fn local(text: &str) -> Result<PathBuf, ToolError> {
    let path = Path::new(text);
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}')
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if text.chars().any(hidden) || text.chars().count() > PATH_CHARS {
        return Err(bad(
            "path",
            &format!(
                "pass a full path on one line, without direction marks, of at most \
                 {PATH_CHARS} characters"
            ),
        ));
    }
    if !path.is_absolute() {
        return Err(bad(
            "path",
            &format!("\"{text}\" isn't a full path; pass the file's full path"),
        ));
    }
    Ok(path.to_owned())
}

/// Where new VMs and uploads can go on `conn`, as the New VM dialog reads it.
pub(super) async fn options(b: &Bridge, conn: ConnectionId) -> Result<NewVmOptions, ToolError> {
    let read = |pr: Arc<dyn Provider>| async move {
        pr.provisioning()
            .ok_or_else(no_provisioning)?
            .options()
            .await
    };
    let o = b.fetch(conn, CALL_WAIT, read).await;
    o.map_err(|e| failed("read where new machines can go", e))
}

/// "There's nowhere on Demo lab you may make VMs."
fn nowhere(b: &Bridge, conn: ConnectionId, what: &str) -> String {
    let app = b.app();
    let name = app.connection(conn).map_or("the connection", |c| &c.name);
    format!("There's nowhere on {name} you may {what}.")
}

/// The one of `list` that `given` names, by id or else by name; or an error under `field` that
/// lists them.
fn pick<'a, T>(
    list: &'a [T],
    given: &str,
    field: &str,
    named: impl Fn(&T) -> (&str, &str),
) -> Result<&'a T, ToolError> {
    let found = (list.iter().find(|t| named(t).0 == given))
        .or_else(|| list.iter().find(|t| named(t).1 == given));
    found.ok_or_else(|| {
        let all: Vec<String> = (list.iter().map(&named))
            .map(|(id, name)| format!("{id} ({name})"))
            .collect();
        match all.is_empty() {
            true => bad(
                field,
                &format!("there's none here to pick, so leave {field} out"),
            ),
            false => bad(
                field,
                &format!(
                    "nothing here is \"{given}\"; pass one of these: {}",
                    all.join(", ")
                ),
            ),
        }
    })
}

/// The ISO `given` names among those at `place`, by id or else by exact name, as the New VM
/// dialog lists them.
async fn catalog_iso(
    b: &Bridge,
    conn: ConnectionId,
    place: &Place,
    given: &str,
) -> Result<IsoImage, ToolError> {
    let isos = isos(b, conn, place).await?;
    let found = (isos.iter().find(|i| i.r#ref.id.as_str() == given))
        .or_else(|| isos.iter().find(|i| i.name == given));
    found.cloned().ok_or_else(|| {
        bad(
            "source.blank.iso",
            &format!(
                "{} has no ISO \"{given}\"; iso_list with connection lists them",
                place.name
            ),
        )
    })
}

/// What the local file at `path` is, read by the engine as the dialogs read it, refused unless
/// it's of `class` and the platform can take it. Only once the owner allowed it.
async fn read(
    b: &Bridge,
    path: &str,
    o: &NewVmOptions,
    class: ImageClass,
) -> Result<LocalImage, ToolError> {
    let (tx, rx) = oneshot::channel();
    let at = PathBuf::from(path);
    b.on_ui(move |s, _| {
        if let Some(e) = &s.engine {
            e.probe_image(at, move |r| _ = tx.send(r));
        }
    })
    .await?;
    let say = || "Reading the file".to_owned();
    let image = match b.wait_on(rx, CALL_WAIT, say).await? {
        Some(Ok(read)) => read.map_err(ToolError)?,
        Some(Err(_)) => return Err(bridge::canceled()),
        None => {
            return Err(ToolError(
                "Reading the file took too long; call again.".into(),
            ));
        }
    };
    let (file, kind) = (image.file_name(), image.kind.label());
    // A package or descriptor names other files beside it, which the owner wasn't asked about.
    let names = match image.kind {
        ImageKind::Ovf => Some("an OVF package"),
        ImageKind::Vmdk(VmdkVariant::Descriptor) => Some("a VMDK descriptor"),
        _ => None,
    };
    if let Some(what) = names {
        return Err(ToolError(format!(
            "{file} is {what}, which names other files beside it; pass one file that holds it \
             all, such as an OVA."
        )));
    }
    if image.kind.class() != class {
        let want = match class {
            ImageClass::Optical => "an ISO image",
            ImageClass::Disk => "a disk image",
            ImageClass::Appliance => "an OVA appliance",
        };
        return Err(ToolError(format!(
            "{file} ({kind}) isn't {want}; pass it as the source that takes it."
        )));
    }
    match image.unconvertible.as_deref() {
        Some(why) if o.needs_stream_optimized => Err(ToolError(why.to_owned())),
        _ => Ok(image),
    }
}

/// Starts the engine's job through `start` on the UI thread, as the dialog's button does, and
/// waits up to `wait_s` for it to end, with its progress in the window's words. The answer is
/// the job as activity_list shows it, and while it still runs, how to follow it; a job that
/// failed or was canceled is an error that says so.
async fn run(
    b: &Bridge,
    doing: &str,
    wait_s: Option<u64>,
    start: impl FnOnce(&Engine) -> u64 + Send + 'static,
) -> Result<(u64, Value), ToolError> {
    let session = b.session;
    let id = (b.on_ui(move |s, _| {
        let id = s.engine.as_ref().map(start)?;
        let app = &s.app;
        let ended = |id| app.transfer(id).is_some_and(|t| !t.is_running());
        s.mcp.started.retain(|&id, _| !ended(id));
        s.mcp.started.insert(id, session);
        Some(id)
    }))
    .await?;
    let id = id.ok_or_else(bridge::canceled)?;
    let ended = |app: &AppState| app.transfer(id).is_none_or(|t| !t.is_running());
    let say = |app: &AppState| match app.transfer(id) {
        Some(t) => format!("{doing}: {}", crate::format::transfer(t)),
        None => doing.to_owned(),
    };
    let wait = machines::timeout(wait_s);
    b.wait(wait, ended, say).await?;
    let app = b.app();
    let Some(t) = app.transfer(id) else {
        // Dismissed in the Activity list once it ended.
        return Ok((
            id,
            json!({"id": format!("transfer/{id}"), "state": "ended"}),
        ));
    };
    let mut out = transfer(&app, &bridge::short_ids(&app), t, false);
    match &t.state {
        TransferState::Running | TransferState::Canceling => {
            out["note"] = format!("{doing}: {}.", crate::format::transfer(t)).into();
            out["hint"] = format!(
                "Call activity_list with id \"transfer/{id}\" to follow it, or activity_cancel to \
                 stop it and remove what it made."
            )
            .into();
        }
        TransferState::Done(_) => {}
        TransferState::Failed(why) => {
            return Err(ToolError(format!(
                "{doing} failed: {}.",
                why.trim_end_matches('.')
            )));
        }
        TransferState::Canceled => {
            return Err(ToolError(format!("{doing} was canceled.")));
        }
    }
    Ok((id, out))
}

/// The ISOs at `place`, as the New VM dialog lists them.
async fn isos(b: &Bridge, conn: ConnectionId, place: &Place) -> Result<Vec<IsoImage>, ToolError> {
    let at = place.r#ref.clone();
    let read = |pr: Arc<dyn Provider>| async move {
        pr.provisioning()
            .ok_or_else(no_provisioning)?
            .isos_at(&at)
            .await
    };
    let isos = b.fetch(conn, CALL_WAIT, read).await;
    isos.map_err(|e| failed("list the ISOs", e))
}

/// " Uploads has install.iso (id …): …", when `store` holds an ISO called `name` now that it
/// didn't hold `before`: the one a new VM's job uploaded before its VM step failed or was
/// canceled, which stays for another try.
async fn left(
    b: &Bridge,
    conn: ConnectionId,
    place: &Place,
    name: &str,
    store: &ImageStore,
    before: &[IsoImage],
) -> String {
    let isos = isos(b, conn, place).await.unwrap_or_default();
    let there = |i: &&IsoImage| {
        i.name == name
            && i.catalog.as_deref() == Some(&store.name)
            && !before.iter().any(|o| o.r#ref == i.r#ref)
    };
    match isos.iter().find(there) {
        Some(iso) => format!(
            " {} has {name} (id {}): pass it as source.blank.iso to try again without uploading \
             it.",
            store.name, iso.r#ref.id
        ),
        None => String::new(),
    }
}
