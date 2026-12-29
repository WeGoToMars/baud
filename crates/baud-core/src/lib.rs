//! Platform-neutral model of virtual machines and the [`Provider`] trait that each
//! virtualization backend (VMware Cloud Director, Proxmox VE, vSphere, …) implements.
//!
//! The UI and engine only ever talk to `Arc<dyn Provider>`. Optional features are *facets*
//! (`Provider::snapshots()` and friends) that return `None` when a platform lacks them, and
//! per-object permission is an [`ActionSet`] of [`Verdict`]s, so the UI never branches on which
//! platform it is talking to.

mod actions;
mod appliance;
mod boot;
#[cfg(feature = "mock")]
pub mod conformance;
mod console;
mod error;
mod format;
mod groups;
mod guest;
mod hardware;
mod ids;
#[cfg(feature = "lab")]
pub mod lab;
mod media;
mod metrics;
#[cfg(feature = "mock")]
pub mod mock;
mod network;
mod page;
mod provider;
mod provisioning;
mod task;
mod time;
pub mod tuning;
mod vm;
pub mod vmrc;

pub use actions::{Action, ActionSet, DenyReason, Revision, Verdict};
pub use appliance::{
    Appliance, ApplianceHardware, ApplianceProperty, ApplianceSize, ApplianceVm, PropertyKind,
    PropertyValues, property_id,
};
pub use boot::{
    Boot, BootChange, BootConfig, BootDevice, BootPart, BootRules, Firmware, delay_label,
};
pub use console::{ConsoleEndpoint, Trust};
pub use error::{AuthError, Error, ErrorCtx, Result};
pub use format::{gib_label, size_label, span_label};
pub use groups::{
    GROUP_CHANGED, GroupChange, GroupDetail, Groups, LeaseLimits, OrgUser, SNAPSHOT_REPLACED,
    same_machines,
};
pub use guest::{
    Guest, GuestStatus, GuestToolsKind, Thumbnail, ToolsState, ToolsVersionStatus,
    vmware_tools_version,
};
pub use hardware::{
    Hardware, HardwareChange, HardwareConfig, HardwareLimits, HardwarePart, Problem,
    SHUT_DOWN_FIRST, VMWARE_VIDEO_MEMORY_MIB, VirtualDisk, fit_cores_per_socket, max_resolution,
    video_memory_for, video_memory_label,
};
pub use ids::{ConnectionId, NativeId, ObjectKind, ObjectRef};
pub use media::{CdDrive, DOOR_LOCKED, InsertedMedia, IsoImage, Media, search_isos};
pub use metrics::{Metric, MetricKind, Metrics, Sample, Series, UsageRange, bin, metric};
pub use network::{
    ADAPTER_FIXED, IpMode, NetworkChoice, NetworkConfig, Networking, Nic, NicChange, NicField,
    NicRules, NicSpec,
};
pub use page::{Cursor, Page, PageRequest};
pub use provider::{
    Consoles, LeaseInfo, LeaseRenewal, Leases, PlatformKind, Principal, Provider, ProviderInfo,
    Snapshot, SnapshotFeatures, SnapshotSpec, Snapshots,
};
pub use provisioning::{
    Choice, Compression, Confirmed, DELETE_NEEDS_OFF, GuestOs, ImageClass, ImageKind, ImageStore,
    LocalImage, NewVm, NewVmOptions, OsFamily, Phase, Place, Progress, Provisioning, Step, Upload,
    VAPP_GOES_TOO, VM_CHANGED, VmSource, VmdkVariant, clean_name,
};
pub use task::{
    Change, ChangeHint, Outage, RemoteError, SHOWN, TaskHandle, TaskInfo, TaskRef, TaskState,
    Tasks, poll_until_done, polling_feed, spell_out,
};
pub use time::{parse_rfc3339, rfc3339_utc};
pub use vm::{
    Expiry, ExpiryKind, GuestAgentState, PowerOp, PowerState, VmDetail, VmGroup, VmSummary,
};

/// Reads a file-backed secret, dropping only trailing line endings.
pub fn read_secret_file(path: &std::path::Path) -> std::io::Result<secrecy::SecretString> {
    let mut text = std::fs::read_to_string(path)?;
    let keep = text.trim_end_matches(['\n', '\r']).len();
    text.truncate(keep);
    Ok(secrecy::SecretString::from(text))
}
