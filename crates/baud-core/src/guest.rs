//! What the guest itself reports: whether its tools or agent (VMware Tools, the QEMU guest
//! agent) run and which version, the hostname and OS it names, and a small picture of its
//! screen. VCD and vSphere report Tools through the platform; Proxmox asks the agent.

use std::sync::Arc;
use std::time::SystemTime;

use crate::error::Result;
use crate::ids::ObjectRef;
use crate::task::TaskHandle;

/// Which piece of guest software the platform talks to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GuestToolsKind {
    VmwareTools,
    QemuAgent,
}

impl GuestToolsKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::VmwareTools => "VMware Tools",
            Self::QemuAgent => "QEMU guest agent",
        }
    }
}

/// Whether the guest's tools answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolsState {
    Running,
    /// Installed (or, for the QEMU agent, enabled) but not answering: the guest is off, still
    /// booting, or the service is stopped.
    NotRunning,
    /// Installed, but the platform doesn't say whether they run (VCD).
    Installed,
    NotInstalled,
    Unknown,
}

impl ToolsState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::NotRunning => "Not running",
            Self::Installed => "Installed",
            Self::NotInstalled => "Not installed",
            Self::Unknown => "Unknown",
        }
    }
}

/// How the installed version compares with what the host ships (vSphere's
/// `toolsVersionStatus2`, which VCD passes on as `vmToolsStatus`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolsVersionStatus {
    Current,
    /// Works, but a newer version is available.
    UpgradeAvailable,
    /// Too old (or too new) to be supported.
    Unsupported,
    /// Installed and updated by the guest itself, e.g. open-vm-tools from the distribution.
    Unmanaged,
    /// On the host's block list.
    Blocked,
}

impl ToolsVersionStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Current => "Up to date",
            Self::UpgradeAvailable => "Upgrade available",
            Self::Unsupported => "Unsupported version",
            Self::Unmanaged => "Managed by the guest",
            Self::Blocked => "Blocked version",
        }
    }

    /// Worth flagging next to the version.
    pub fn is_outdated(self) -> bool {
        matches!(
            self,
            Self::UpgradeAvailable | Self::Unsupported | Self::Blocked
        )
    }

    /// vSphere's `VirtualMachineToolsVersionStatus` names (`guestToolsCurrent`, …), which VCD
    /// reuses for `vmToolsStatus`. `guestToolsNotInstalled` and unknown names are `None`.
    pub fn from_vim(name: &str) -> Option<Self> {
        Some(match name {
            "guestToolsCurrent" | "guestToolsSupportedNew" => Self::Current,
            "guestToolsNeedUpgrade" | "guestToolsSupportedOld" => Self::UpgradeAvailable,
            "guestToolsTooOld" | "guestToolsTooNew" => Self::Unsupported,
            "guestToolsUnmanaged" => Self::Unmanaged,
            "guestToolsBlacklisted" => Self::Blocked,
            _ => return None,
        })
    }
}

/// What the guest's tools or agent report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestStatus {
    pub kind: GuestToolsKind,
    pub state: ToolsState,
    /// "12.3.0", or the agent's own version string.
    pub version: Option<String>,
    pub version_status: Option<ToolsVersionStatus>,
    /// The hostname the guest reports.
    pub hostname: Option<String>,
    /// The OS the guest reports, e.g. "Debian GNU/Linux 12 (bookworm)".
    pub os: Option<String>,
}

impl GuestStatus {
    pub fn new(kind: GuestToolsKind, state: ToolsState) -> Self {
        Self {
            kind,
            state,
            version: None,
            version_status: None,
            hostname: None,
            os: None,
        }
    }
}

/// A small picture of the guest's screen, decoded where it was fetched so the UI only draws it.
#[derive(Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    /// Straight-alpha RGBA, 4 bytes a pixel, rows top first. Shared: the engine copies its
    /// state on every change, and the UI draws from it as it is.
    pub bytes: Arc<[u8]>,
    pub taken_at: SystemTime,
}

impl std::fmt::Debug for Thumbnail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Thumbnail({}x{} RGBA)", self.width, self.height)
    }
}

impl Thumbnail {
    /// `None` when the length doesn't match the size.
    pub fn rgba(width: u32, height: u32, bytes: Vec<u8>) -> Option<Self> {
        (width > 0 && height > 0 && bytes.len() as u64 == u64::from(width) * u64::from(height) * 4)
            .then(|| Self {
                width,
                height,
                bytes: bytes.into(),
                taken_at: SystemTime::now(),
            })
    }
}

/// VMware Tools' numeric version (`major << 10 | minor << 5 | patch`, as vSphere's
/// `guest.toolsVersion` and VCD's `RuntimeInfoSection` give it) as "12.3.0". Other text is
/// returned as is; "0" and empty mean not installed (`None`).
pub fn vmware_tools_version(raw: &str) -> Option<String> {
    let raw = raw.trim();
    match raw.parse::<u32>() {
        Ok(0) => None,
        Ok(n) => Some(format!("{}.{}.{}", n >> 10, (n >> 5) & 0x1f, n & 0x1f)),
        Err(_) if raw.is_empty() => None,
        Err(_) => Some(raw.to_owned()),
    }
}

/// The guest's own view of itself.
#[async_trait::async_trait]
pub trait Guest: Send + Sync {
    fn kind(&self) -> GuestToolsKind;

    /// Whether [`Guest::thumbnail`] works on this connection.
    fn has_thumbnails(&self) -> bool {
        false
    }

    async fn status(&self, vm: &ObjectRef) -> Result<GuestStatus>;

    /// A picture of the running VM's screen. `Ok(None)` when the platform has no fresh one
    /// right now (VCD sometimes answers with an empty body); keep showing the last one.
    async fn thumbnail(&self, vm: &ObjectRef) -> Result<Option<Thumbnail>> {
        let _ = vm;
        Err(crate::Error::Unsupported {
            what: "screen thumbnails",
        })
    }

    /// Mounts the platform's tools installer in the VM's first CD/DVD drive, replacing what's
    /// in it. The user runs the installer inside the guest, so the guest OS must be running.
    async fn install_tools(&self, vm: &ObjectRef) -> Result<TaskHandle> {
        let _ = vm;
        Err(crate::Error::Unsupported {
            what: "installing guest tools",
        })
    }
}
