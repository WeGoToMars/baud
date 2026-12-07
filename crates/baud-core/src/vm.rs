use std::net::IpAddr;
use std::time::SystemTime;

use crate::ids::ObjectRef;
use crate::provider::Principal;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PowerState {
    On,
    Off,
    Suspended,
    /// Proxmox `qmpstatus = paused`.
    Paused,
    /// A VCD vApp whose VMs are in mixed states.
    Partial,
    /// Busy or locked: VCD `busy`, Proxmox `lock`, a running power task.
    Transitioning,
    /// VCD `FAILED_CREATION`.
    Failed,
    Unknown,
}

impl PowerState {
    pub fn label(self) -> &'static str {
        match self {
            Self::On => "On",
            Self::Off => "Off",
            Self::Suspended => "Suspended",
            Self::Paused => "Paused",
            Self::Partial => "Partly on",
            Self::Transitioning => "Busy",
            Self::Failed => "Failed",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PowerOp {
    On,
    /// Hard power off.
    Off,
    /// Guest shutdown through VMware Tools, the QEMU agent or ACPI.
    Shutdown,
    /// Guest reboot.
    Reboot,
    /// Hard reset.
    Reset,
    Suspend,
    Resume,
}

impl PowerOp {
    pub const ALL: [PowerOp; 7] = [
        Self::On,
        Self::Shutdown,
        Self::Reboot,
        Self::Off,
        Self::Reset,
        Self::Suspend,
        Self::Resume,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::On => "Power on",
            Self::Off => "Power off",
            Self::Shutdown => "Shut down",
            Self::Reboot => "Reboot",
            Self::Reset => "Reset",
            Self::Suspend => "Suspend",
            Self::Resume => "Resume",
        }
    }

    /// Hard operations that can lose unsaved work in the guest.
    pub fn is_destructive(self) -> bool {
        matches!(self, Self::Off | Self::Reset)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GuestAgentState {
    Running,
    NotRunning,
    NotInstalled,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExpiryKind {
    /// VCD runtime lease: the vApp is powered off (undeployed) when it runs out.
    RuntimeLease,
    /// VCD storage lease: the vApp is deleted or marked expired when it runs out.
    StorageLease,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Expiry {
    pub at: SystemTime,
    pub kind: ExpiryKind,
}

/// The group a VM belongs to: a Cloud Director vApp, a Proxmox pool or a vSphere vApp.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VmGroup {
    pub r#ref: ObjectRef,
    /// What the platform calls it, for the table's group row.
    pub name: String,
}

/// One row of the VM list. Everything optional is "unknown", never "none".
#[derive(Clone, PartialEq, Debug)]
pub struct VmSummary {
    pub r#ref: ObjectRef,
    pub name: String,
    pub power: PowerState,
    pub is_template: bool,
    pub guest_os: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub storage_bytes: Option<u64>,
    /// May be empty: that means unknown, not "has no address".
    pub ips: Vec<IpAddr>,
    pub agent: GuestAgentState,
    /// Human breadcrumb for list views, e.g. `["Acme_Default", "agentbox"]` or `["pve1"]`.
    pub location: Vec<String>,
    /// vApp, Proxmox pool or vSphere vApp.
    pub group: Option<VmGroup>,
    pub owner: Option<Principal>,
    /// Lets the UI hide or guard objects the user can reach but doesn't own (shared VCD labs).
    pub owned_by_me: Option<bool>,
    pub expiry: Option<Expiry>,
    /// When the request that read it started, so summaries order by the state they show.
    pub fetched_at: SystemTime,
}

impl VmSummary {
    /// Whether `list_vms(mine)` includes this VM.
    pub fn listed(&self, mine: bool) -> bool {
        !self.is_template && !(mine && self.owned_by_me == Some(false))
    }

    /// Keeps what an earlier summary of the VM knew and this one leaves unknown: the OS, and,
    /// while the power state is the same (they change with it), the agent state and addresses
    /// when this summary didn't read the agent. A list can't read them cheaply everywhere
    /// (Proxmox), so it never wipes what a read of the one VM found.
    pub fn fill_from(&mut self, earlier: &VmSummary) {
        self.guest_os = self.guest_os.take().or_else(|| earlier.guest_os.clone());
        if self.power == earlier.power && self.agent == GuestAgentState::Unknown {
            self.agent = earlier.agent;
            if self.ips.is_empty() {
                self.ips.clone_from(&earlier.ips);
            }
        }
    }
}

/// The detail view: the summary plus extras a provider wants shown.
#[derive(Clone, PartialEq, Debug)]
pub struct VmDetail {
    pub summary: VmSummary,
    pub snapshots_count: Option<u32>,
    pub created_at: Option<SystemTime>,
    /// What people wrote about the VM (baud shows it as Markdown); `None` when there's nothing.
    /// [`crate::Provider::set_notes`] changes it.
    pub notes: Option<String>,
    /// Provider-specific key/value facts ("Hardware version: vmx-21"). Rendered as a table,
    /// never parsed by the UI.
    pub facts: Vec<(String, String)>,
}
