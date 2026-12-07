use std::any::Any;
use std::time::{Duration, SystemTime};

use futures::stream::BoxStream;

use crate::actions::ActionSet;
use crate::boot::Boot;
use crate::console::ConsoleEndpoint;
use crate::error::Result;
use crate::groups::Groups;
use crate::guest::Guest;
use crate::hardware::Hardware;
use crate::ids::{ConnectionId, ObjectRef};
use crate::media::Media;
use crate::metrics::Metrics;
use crate::network::Networking;
use crate::provisioning::Provisioning;
use crate::task::{Change, TaskHandle, Tasks};
use crate::vm::{PowerOp, VmDetail, VmSummary};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PlatformKind {
    Vcd,
    Vsphere,
    Proxmox,
}

impl PlatformKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Vcd => "Cloud Director",
            Self::Vsphere => "vSphere",
            Self::Proxmox => "Proxmox VE",
        }
    }
}

/// A user or group as the platform names it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Principal {
    pub name: String,
    /// VCD org, Proxmox realm, vSphere domain.
    pub realm: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ProviderInfo {
    /// The connection this provider serves; every `ObjectRef` it returns carries it.
    pub conn: ConnectionId,
    pub kind: PlatformKind,
    /// Shown in the connection list, e.g. "Acme @ vcloud.example.edu".
    pub display_name: String,
    pub product_version: String,
    pub principal: Principal,
    /// It records who owns each VM, so `list_vms(true)` can leave out other people's.
    pub owners: bool,
}

/// One logged-in connection to a virtualization platform.
#[async_trait::async_trait]
pub trait Provider: Send + Sync + 'static {
    fn info(&self) -> &ProviderInfo;

    // Every platform supports these.
    /// Every VM the user can see, without templates; with `mine`, only the user's own where the
    /// platform knows owners. See [`VmSummary::listed`].
    async fn list_vms(&self, mine: bool) -> Result<Vec<VmSummary>>;
    async fn get_vm(&self, vm: &ObjectRef) -> Result<VmDetail>;
    async fn allowed_actions(&self, obj: &ObjectRef) -> Result<ActionSet>;
    async fn power(&self, vm: &ObjectRef, op: PowerOp) -> Result<TaskHandle>;
    /// Replaces the VM's notes ([`VmDetail::notes`]: Cloud Director's description, vSphere's
    /// annotation, Proxmox's description) with `notes`; empty clears them.
    async fn set_notes(&self, vm: &ObjectRef, notes: &str) -> Result<TaskHandle>;
    fn tasks(&self) -> &dyn Tasks;
    /// The change feed. Each call returns a fresh subscription. When signing in again fails
    /// (a refused password stays refused), it sends `Change::SessionLost` once and ends; after
    /// `logout` it ends without one.
    fn changes(&self) -> BoxStream<'static, Change>;
    /// Ends the server session (VCD piles up sessions otherwise). Nothing signs in again after.
    async fn logout(&self) -> Result<()>;

    // Optional facets: `None` means this platform, version or server doesn't offer it.
    fn snapshots(&self) -> Option<&dyn Snapshots> {
        None
    }
    fn consoles(&self) -> Option<&dyn Consoles> {
        None
    }
    fn leases(&self) -> Option<&dyn Leases> {
        None
    }
    fn hardware(&self) -> Option<&dyn Hardware> {
        None
    }
    fn media(&self) -> Option<&dyn Media> {
        None
    }
    /// Boot options: firmware, Secure Boot, boot delay, entering setup, boot order.
    fn boot(&self) -> Option<&dyn Boot> {
        None
    }
    /// The VM's network adapters.
    fn network(&self) -> Option<&dyn Networking> {
        None
    }

    /// Creating VMs, blank or from an uploaded image, and uploading ISOs.
    fn provisioning(&self) -> Option<&dyn Provisioning> {
        None
    }

    /// CPU, memory, disk and network usage.
    fn metrics(&self) -> Option<&dyn Metrics> {
        None
    }
    /// What the guest's tools or agent report, and screen thumbnails.
    fn guest(&self) -> Option<&dyn Guest> {
        None
    }
    /// Groups of machines run as one (Cloud Director vApps): their details and controls.
    fn groups(&self) -> Option<&dyn Groups> {
        None
    }

    /// Downcast to the concrete provider for platform-only screens.
    fn as_any(&self) -> &dyn Any;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotFeatures {
    pub tree: bool,
    pub memory: bool,
    pub quiesce: bool,
    /// Revert to any snapshot, not just the current one.
    pub revert_any: bool,
    /// Names are identifiers: 2 to 40 letters, digits, `-` and `_`, starting with a letter.
    pub identifier_names: bool,
}

impl SnapshotFeatures {
    /// A tree with memory and quiescing, any snapshot can be reverted to, any name.
    pub const FULL: Self = Self {
        tree: true,
        memory: true,
        quiesce: true,
        revert_any: true,
        identifier_names: false,
    };
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub r#ref: ObjectRef,
    pub name: String,
    pub description: Option<String>,
    pub parent: Option<ObjectRef>,
    pub created_at: Option<SystemTime>,
    pub includes_memory: Option<bool>,
    pub is_current: bool,
    pub size_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotSpec {
    pub name: String,
    pub description: Option<String>,
    pub memory: bool,
    pub quiesce: bool,
}

#[async_trait::async_trait]
pub trait Snapshots: Send + Sync {
    fn features(&self) -> SnapshotFeatures;
    async fn list(&self, vm: &ObjectRef) -> Result<Vec<Snapshot>>;
    async fn create(&self, vm: &ObjectRef, spec: SnapshotSpec) -> Result<TaskHandle>;
    async fn revert(&self, snapshot: &ObjectRef) -> Result<TaskHandle>;
    async fn delete(&self, snapshot: &ObjectRef, children: bool) -> Result<TaskHandle>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseInfo {
    pub runtime_expires_at: Option<SystemTime>,
    pub storage_expires_at: Option<SystemTime>,
    /// Lease lengths a renewal resets to.
    pub runtime_lease: Option<Duration>,
    pub storage_lease: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseRenewal {
    /// `None` keeps the current setting.
    pub runtime_lease: Option<Duration>,
    pub storage_lease: Option<Duration>,
}

/// Expiring objects (VCD leases).
#[async_trait::async_trait]
pub trait Leases: Send + Sync {
    async fn get(&self, obj: &ObjectRef) -> Result<LeaseInfo>;
    async fn renew(&self, obj: &ObjectRef, renewal: LeaseRenewal) -> Result<TaskHandle>;
}

#[async_trait::async_trait]
pub trait Consoles: Send + Sync {
    /// The VM's screen, drawn inside the app.
    async fn open(&self, vm: &ObjectRef) -> Result<ConsoleEndpoint>;
}
