//! Making new VMs: uploading local images (ISOs, disk images, OVF/OVA appliances) and creating
//! VMs, either blank (optionally booting an ISO) or from an image.
//!
//! What a local file is comes from its content, not its name: `baud_image::probe` turns a path
//! into a [`LocalImage`]. Each platform takes some kinds as they are and the rest after
//! `baud_image` converts them (to a streamOptimized VMDK, which VCD, vSphere and Proxmox all
//! import). The provider does the conversion, upload and import itself, inside one call, and
//! reports each step through [`Progress`].

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::actions::Revision;
use crate::appliance::{Appliance, PropertyValues};
use crate::boot::Firmware;
use crate::error::{Error, Result};
use crate::ids::ObjectRef;
use crate::media::IsoImage;
use crate::task::TaskHandle;

/// What a local image file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageKind {
    /// An ISO 9660 or UDF optical disc.
    Iso,
    /// An OVF descriptor, with the files it names next to it.
    Ovf,
    /// A tar of an OVF descriptor and its files.
    Ova,
    Vmdk(VmdkVariant),
    /// QEMU copy-on-write v2 or v3.
    Qcow2,
    /// Virtual PC / Hyper-V VHD, fixed or dynamic.
    Vhd,
    /// Hyper-V VHDX, fixed or dynamic.
    Vhdx,
    /// VirtualBox VDI, fixed or dynamic.
    Vdi,
    /// A raw disk (`.img`, `.raw`, `.bin`): sector 0 is the guest's sector 0.
    Raw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VmdkVariant {
    /// One compressed file, the form OVF packages carry and VCD and vSphere import.
    StreamOptimized,
    /// One hosted sparse file (Workstation, Fusion).
    Sparse,
    /// A text descriptor naming extent files (flat, split or VMFS).
    Descriptor,
}

/// Kinds of images, as the user picks them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageClass {
    /// Installs from a CD: the VM gets a blank disk and the image in its drive.
    Optical,
    /// Becomes the VM's first disk.
    Disk,
    /// Describes whole VMs, hardware included.
    Appliance,
}

impl ImageKind {
    pub fn class(self) -> ImageClass {
        match self {
            Self::Iso => ImageClass::Optical,
            Self::Ovf | Self::Ova => ImageClass::Appliance,
            Self::Vmdk(_) | Self::Qcow2 | Self::Vhd | Self::Vhdx | Self::Vdi | Self::Raw => {
                ImageClass::Disk
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Iso => "ISO image",
            Self::Ovf => "OVF package",
            Self::Ova => "OVA appliance",
            Self::Vmdk(VmdkVariant::StreamOptimized) => "VMDK (stream-optimized)",
            Self::Vmdk(VmdkVariant::Sparse) => "VMDK (sparse)",
            Self::Vmdk(VmdkVariant::Descriptor) => "VMDK (descriptor)",
            Self::Qcow2 => "QCOW2 disk",
            Self::Vhd => "VHD disk",
            Self::Vhdx => "VHDX disk",
            Self::Vdi => "VDI disk",
            Self::Raw => "Raw disk",
        }
    }
}

/// A wrapper around the image that has to come off before anything can read it. gzip is the
/// only one baud takes: `baud_image::probe` refuses the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Compression {
    Gzip,
}

/// A local file and what it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalImage {
    pub path: PathBuf,
    pub kind: ImageKind,
    /// `Some` when the file is compressed; `kind` is then what's inside.
    pub compression: Option<Compression>,
    /// The file's size on disk.
    pub file_bytes: u64,
    /// Logical disk size seen by the guest (capacity for a disk image, or total default-size disks for an appliance).
    pub virtual_bytes: Option<u64>,
    /// For OVF and OVA: the VMs the package describes.
    pub appliance: Option<Appliance>,
    /// Why baud can't make it (or a disk in its package) the stream-optimized VMDK that
    /// [`NewVmOptions::needs_stream_optimized`] platforms take: it can't read a hosted sparse
    /// VMDK, for one. `None` when it can.
    pub unconvertible: Option<String>,
    /// What the user should know before using it ("a differencing VHD needs its parent").
    pub warnings: Vec<String>,
}

impl LocalImage {
    /// The file name, for naming the upload.
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// Where new VMs and uploads can go, as the user is allowed to.
#[derive(Clone, Debug, Default)]
pub struct NewVmOptions {
    /// VCD VDCs, Proxmox nodes, vSphere clusters, hosts or resource pools.
    pub places: Vec<Place>,
    /// Operating system types for a new VM, in the order the platform gives them.
    pub guest_os: Vec<GuestOs>,
    pub max_cpus: u32,
    pub max_memory_mib: u64,
    /// Whether [`NewVm::nested_virtualization`] is supported (false on Proxmox VE, where it
    /// depends on the CPU type).
    pub nested_virtualization: bool,
    /// Every disk goes up as a stream-optimized VMDK (VCD, vSphere): baud converts the others,
    /// and an image it can't convert ([`LocalImage::unconvertible`]) can't be used here.
    pub needs_stream_optimized: bool,
    /// What the platform makes of a new VM's name, where it doesn't keep it as typed (Proxmox
    /// takes DNS names): the name `create_vm` will use, or why it can't use one.
    pub vm_name: Option<fn(&str) -> Result<String>>,
    /// Reason the platform cannot deploy an appliance with a size or properties (e.g. Proxmox VE).
    /// Shown in the dialog instead of those controls, and used to reject calls that set them.
    pub sizes_and_properties_refused: Option<&'static str>,
}

/// One place a VM can be created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub r#ref: ObjectRef,
    pub name: String,
    /// "Proxmox node, 12 GB free", "Datacenter / Cluster".
    pub detail: Option<String>,
    /// Where the VM's disks can go: storage policies, Proxmox storages with `images`, datastores.
    pub storages: Vec<Choice>,
    /// Networks the VM's NIC can join. Empty means the VM gets no NIC.
    pub networks: Vec<Choice>,
    /// Where uploads from here can go: VCD catalogs the user may add to, Proxmox `iso` or
    /// `import` storages, datastores.
    pub stores: Vec<ImageStore>,
    /// Groups here a new VM can join instead of getting one of its own ([`NewVm::group`]): the
    /// Cloud Director vApps the user may add VMs to. Each id is the group's `ObjectRef` id.
    /// The user's own come first. Each detail says how many VMs it has ("2 VMs"), after its
    /// owner for someone else's ("Owned by dana · 1 VM").
    pub groups: Vec<Choice>,
}

/// A storage, network or similar picked by id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub id: String,
    pub name: String,
    pub detail: Option<String>,
    pub free_bytes: Option<u64>,
}

/// A place uploaded images are kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageStore {
    pub r#ref: ObjectRef,
    pub name: String,
    /// It takes ISOs, which then show in [`crate::Media::isos`].
    pub isos: bool,
    /// It can stage disk images and appliances on their way into a new VM.
    pub disks: bool,
    pub free_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestOs {
    /// The platform's id: VMware `ubuntu64Guest`, Proxmox `l26`.
    pub id: String,
    pub label: String,
    pub family: OsFamily,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OsFamily {
    Linux,
    Windows,
    Other,
}

/// A VM to create.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewVm {
    pub name: String,
    /// One of [`NewVmOptions::places`].
    pub place: ObjectRef,
    /// A [`Place::storages`] id; `None` is the place's default.
    pub storage: Option<String>,
    /// A [`Place::networks`] id; `None` leaves the VM without a NIC.
    pub network: Option<String>,
    /// `None` takes an appliance's own; required otherwise.
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    /// Guest OS ID (from [`NewVmOptions::guest_os`] or any ID the platform accepts); defaults to the
    /// appliance's OS or the platform's generic 64-bit type.
    pub guest_os: Option<String>,
    /// `None` takes the appliance's, or the platform's default.
    pub firmware: Option<Firmware>,
    /// Expose hardware virtualization when [`NewVmOptions::nested_virtualization`] is true.
    pub nested_virtualization: bool,
    pub source: VmSource,
    pub power_on: bool,
    /// A [`Place::groups`] id: the VM joins that group. `None` makes it a group of its own
    /// where the platform groups every VM (a Cloud Director vApp). Only a platform whose places
    /// list groups gets one.
    pub group: Option<String>,
}

impl NewVm {
    /// Checks the parts all providers share. An appliance may supply its own hardware.
    pub fn validate(&self) -> Result<()> {
        let invalid = |message: String| {
            Err(Error::Invalid {
                message,
                ctx: crate::ErrorCtx::new("create vm"),
            })
        };
        if self
            .name
            .chars()
            .all(|c| c.is_control() || c.is_whitespace())
        {
            return invalid("Give the VM a name.".into());
        }
        if let VmSource::Appliance {
            image,
            size,
            properties,
            ..
        } = &self.source
        {
            let none = Appliance::default();
            let appliance = image.appliance.as_ref().unwrap_or(&none);
            let problems = appliance.problems(size.as_deref(), properties);
            return match problems.is_empty() {
                true => Ok(()),
                false => invalid(problems.join(" ")),
            };
        }
        if self.cpus.unwrap_or(0) == 0 {
            return invalid("Choose how many CPUs the VM gets.".into());
        }
        if self.memory_mib.unwrap_or(0) == 0 {
            return invalid("Choose how much memory the VM gets.".into());
        }
        match &self.source {
            VmSource::Blank { disk_gib: 0, .. } => {
                invalid("A new VM needs a disk of at least 1 GB.".into())
            }
            VmSource::Disk { image, .. } if image.kind.class() != ImageClass::Disk => {
                invalid(format!("{} isn't a disk image.", image.file_name()))
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmSource {
    /// An empty disk, with `iso` in the CD drive to install from.
    Blank {
        disk_gib: u64,
        iso: Option<IsoImage>,
    },
    /// A local disk image (any [`ImageClass::Disk`] kind) becomes the VM's first disk, grown to
    /// `grow_to_gib` when that's larger. `store` is where the platform stages it, where it
    /// needs one (a VCD catalog, a Proxmox `import` storage).
    Disk {
        image: LocalImage,
        grow_to_gib: Option<u64>,
        store: Option<ObjectRef>,
    },
    /// An OVF or OVA describing one VM: its hardware comes from the descriptor at `size` (an
    /// [`crate::ApplianceSize::id`]; `None` is its default), except what [`NewVm`] sets.
    /// `properties` are the values the user set; the others keep their defaults.
    Appliance {
        image: LocalImage,
        store: Option<ObjectRef>,
        size: Option<String>,
        properties: PropertyValues,
    },
}

/// A local ISO to copy into an [`ImageStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upload {
    pub image: LocalImage,
    pub store: ObjectRef,
    /// The name it gets there, e.g. "debian-12.iso".
    pub name: String,
}

/// The step a long upload or create is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// Reading the file and checking it, or unpacking it.
    Preparing,
    /// Turning it into a kind the platform takes; `done`/`total` are bytes written/expected.
    Converting,
    /// Sending it; `done`/`total` are bytes.
    Uploading,
    /// The server works on it (importing a template, a disk); `done`/`total` are percent.
    Importing,
    /// Creating the VM itself.
    Creating,
    /// Removing what a failed or canceled attempt left on the server.
    CleaningUp,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing",
            Self::Converting => "Converting",
            Self::Uploading => "Uploading",
            Self::Importing => "Importing",
            Self::Creating => "Creating",
            Self::CleaningUp => "Cleaning up",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub phase: Phase,
    pub done: u64,
    pub total: Option<u64>,
}

/// Progress reports and cancellation for one long call. Clones share both.
#[derive(Clone)]
pub struct Progress(Arc<ProgressInner>);

struct ProgressInner {
    canceled: AtomicBool,
    report: Box<dyn Fn(Step) + Send + Sync>,
    notes: std::sync::Mutex<Vec<String>>,
}

impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Progress")
            .field("canceled", &self.is_canceled())
            .finish_non_exhaustive()
    }
}

impl Progress {
    /// `report` is called often (every chunk); keep it cheap and don't block in it.
    pub fn new(report: impl Fn(Step) + Send + Sync + 'static) -> Self {
        Self(Arc::new(ProgressInner {
            canceled: AtomicBool::new(false),
            report: Box::new(report),
            notes: std::sync::Mutex::default(),
        }))
    }

    /// Reports nowhere; for tests and tools.
    pub fn ignore() -> Self {
        Self::new(|_| {})
    }

    pub fn report(&self, phase: Phase, done: u64, total: Option<u64>) {
        (self.0.report)(Step { phase, done, total });
    }

    /// Asks the call to stop. It stops at its next check, removes what it made on the server,
    /// and fails with [`Error::Canceled`].
    pub fn cancel(&self) {
        self.0.canceled.store(true, Ordering::Release);
    }

    pub fn is_canceled(&self) -> bool {
        self.0.canceled.load(Ordering::Acquire)
    }

    /// Something the user should know about a call that succeeded, e.g. a file it couldn't
    /// remove. Shown when the call ends.
    pub fn note(&self, text: String) {
        self.0
            .notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(text);
    }

    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut self.0.notes.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// `Err(Error::Canceled)` once canceled.
    pub fn check(&self) -> Result<()> {
        if self.is_canceled() {
            Err(Error::Canceled)
        } else {
            Ok(())
        }
    }
}

/// Creating VMs and uploading images.
///
/// Every call here is long and owns its cleanup: when it fails or is canceled, it removes what
/// it put on the server (a half-uploaded ISO, a staging template, a VM it couldn't finish) and
/// says so in the error if that failed too. Calls check [`Progress::check`] between chunks.
/// Images arrive unpacked: the engine unpacks a gzip-compressed one first.
#[async_trait::async_trait]
pub trait Provisioning: Send + Sync {
    /// Where the user may create VMs and upload images.
    async fn options(&self) -> Result<NewVmOptions>;

    /// The ISO images a new VM at `place` (one of [`NewVmOptions::places`]) can boot, sorted
    /// by name, as [`crate::Media::isos`] lists them for an existing VM.
    async fn isos_at(&self, place: &ObjectRef) -> Result<Vec<IsoImage>> {
        let _ = place;
        Err(Error::Unsupported {
            what: "listing ISOs for a new VM",
        })
    }

    /// Copies a local ISO into a store. The result is ready for [`crate::Media::insert`] and
    /// [`VmSource::Blank`].
    async fn upload_iso(&self, upload: Upload, progress: Progress) -> Result<IsoImage>;

    /// Creates the VM, converting and uploading its image first where it has one, and powers
    /// it on when asked. Returns the new VM.
    async fn create_vm(&self, spec: NewVm, progress: Progress) -> Result<ObjectRef>;

    /// Removes an ISO this user uploaded.
    async fn delete_iso(&self, iso: &IsoImage) -> Result<()>;

    /// Deletes the VM and its disks, for good. The VM must be off: providers say
    /// [`DELETE_NEEDS_OFF`] as [`crate::Action::Delete`]'s `WrongState` hint otherwise, and
    /// refuse here too. Where the platform keeps VMs in a container that would be left empty
    /// (a VCD vApp holding only this VM), the container goes as well. The task ends once the
    /// VM is gone; the change feed or the next read then drops it.
    ///
    /// With `was`, what the user confirmed is checked again on the last reads before the
    /// delete goes out, and it's refused ([`VM_CHANGED`], [`VAPP_GOES_TOO`]) once that differs.
    /// No platform takes the condition with the delete itself, so a moment stays between them.
    async fn delete_vm(&self, vm: &ObjectRef, was: Option<&Confirmed>) -> Result<TaskHandle> {
        let _ = (vm, was);
        Err(Error::Unsupported {
            what: "deleting VMs",
        })
    }
}

/// What a delete was confirmed for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Confirmed {
    /// The VM's [`crate::ActionSet::revision`]; `NotNeeded` checks nothing.
    pub revision: Revision,
    /// The group that may go with the VM, its last; `None` when only the VM may.
    pub group: Option<ObjectRef>,
}

/// A change that can't be undone, on a VM that isn't as it was when the user confirmed it.
pub const VM_CHANGED: &str =
    "This VM changed or was replaced since you confirmed. Check it and try again.";

/// A delete of one VM that would now take its vApp.
pub const VAPP_GOES_TOO: &str = "This is now the last VM in its vApp, so deleting it deletes the vApp too. Check it and try again.";

/// [`crate::Action::Delete`]'s `WrongState` hint for a VM that isn't off.
pub const DELETE_NEEDS_OFF: &str = "Power off the machine before deleting it";

/// `name` with what a VM or catalog name can't hold dropped, trimmed to `max` characters.
pub fn clean_name(name: &str, max: usize) -> String {
    let kept: String = name.chars().filter(|c| !c.is_control()).collect();
    kept.trim()
        .chars()
        .take(max)
        .collect::<String>()
        .trim_end()
        .to_owned()
}
