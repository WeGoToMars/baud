//! Virtual hardware models and shared validation rules ([`HardwareConfig::check`]) used by
//! both the UI and platform providers.

use crate::error::Result;
use crate::gib_label;
use crate::ids::ObjectRef;
use crate::provisioning::GuestOs;
use crate::task::TaskHandle;

/// One virtual hard disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualDisk {
    /// The provider's id for the disk (VCD `diskId`, e.g. `"2000"`).
    pub id: String,
    /// What people call it: "Hard disk 1".
    pub name: String,
    /// Where it is attached, e.g. "SCSI 0:1".
    pub slot: Option<String>,
    pub size_mib: u64,
    pub storage_policy: Option<String>,
    /// Whether it can grow at all (VCD says no for some disks, e.g. with snapshots).
    pub can_grow: bool,
    /// Whether it can grow while the VM runs (VMware can't grow IDE disks hot).
    pub grows_while_on: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareLimits {
    pub max_cpus: u32,
    pub max_memory_mib: u64,
    /// Memory sizes are multiples of this (VMware: 4 MiB).
    pub memory_step_mib: u64,
    pub max_disk_mib: u64,
    /// Whether [`Hardware::apply`] accepts a new disk.
    pub can_add_disk: bool,
    /// The video memory sizes, in MiB, [`Hardware::apply`] can set; empty where it can't.
    pub video_memory_mib: &'static [u64],
    /// Guest OS options offered in the UI; empty when changing the OS is unsupported.
    /// [`Hardware::apply`] forwards any platform-recognized ID for server-side validation.
    pub guest_os: Vec<GuestOs>,
}

/// A VM's current virtual hardware.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareConfig {
    pub cpus: u32,
    /// `None` where the platform doesn't say.
    pub cores_per_socket: Option<u32>,
    pub memory_mib: u64,
    pub disks: Vec<VirtualDisk>,
    /// CPUs can be added while the VM runs.
    pub cpu_hot_add: bool,
    /// Memory can be added while the VM runs.
    pub memory_hot_add: bool,
    /// Video memory the VM was given explicitly. `None` where the platform's default applies
    /// and the platform doesn't say how much that is (Cloud Director: 4 MiB for new VMs).
    pub video_memory_mib: Option<u64>,
    /// Platform-specific guest OS ID (e.g. VMware `ubuntu64Guest`, Proxmox `l26`).
    pub guest_os: Option<String>,
    /// Whether hardware virtualization is exposed to the guest, or `None` when unsupported
    /// (e.g. Proxmox VE, where it follows the CPU type).
    pub nested_virtualization: Option<bool>,
    pub limits: HardwareLimits,
}

/// What to change. `None` and empty lists keep the current value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HardwareChange {
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    /// `(disk id, new size)`. Disks only grow.
    pub grow_disks: Vec<(String, u64)>,
    /// A new, empty disk of this size on the VM's default storage policy.
    pub add_disk_mib: Option<u64>,
    /// Video memory, one of [`HardwareLimits::video_memory_mib`]. Needs the VM off.
    pub video_memory_mib: Option<u64>,
    /// Guest OS ID (may be outside [`HardwareLimits::guest_os`]). Requires the VM to be off.
    pub guest_os: Option<String>,
    /// Toggles hardware virtualization for the guest. Requires the VM to be off.
    pub nested_virtualization: Option<bool>,
}

impl HardwareChange {
    pub fn is_empty(&self) -> bool {
        self.cpus.is_none()
            && self.memory_mib.is_none()
            && self.grow_disks.is_empty()
            && self.add_disk_mib.is_none()
            && self.video_memory_mib.is_none()
            && self.guest_os.is_none()
            && self.nested_virtualization.is_none()
    }
}

/// VMware's video memory sizes. 4 MiB is a new VM's default; 128 MiB is the most an SVGA
/// adapter takes without 3D.
pub const VMWARE_VIDEO_MEMORY_MIB: &[u64] = &[4, 8, 16, 32, 64, 128];

/// Common screen sizes, largest first, for [`max_resolution`].
const RESOLUTIONS: &[(u32, u32)] = &[
    (3840, 2400),
    (3840, 2160),
    (2560, 1600),
    (2560, 1440),
    (1920, 1200),
    (1920, 1080),
    (1680, 1050),
    (1600, 900),
    (1440, 900),
    (1366, 768),
    (1280, 800),
    (1024, 768),
    (800, 600),
];

/// The largest common screen size `mib` of video memory holds at 32 bits a pixel, the way a
/// VMware guest's display driver decides which modes to offer. 4 MiB: 1280 × 800.
pub fn max_resolution(mib: u64) -> Option<(u32, u32)> {
    let bytes = mib.saturating_mul(1024 * 1024);
    RESOLUTIONS
        .iter()
        .copied()
        .find(|&(w, h)| u64::from(w) * u64::from(h) * 4 <= bytes)
}

/// The smallest of [`VMWARE_VIDEO_MEMORY_MIB`] that holds a `width` × `height` screen at
/// 32 bits a pixel; `None` past the largest.
pub fn video_memory_for(width: u32, height: u32) -> Option<u64> {
    let bytes = u64::from(width) * u64::from(height) * 4;
    VMWARE_VIDEO_MEMORY_MIB
        .iter()
        .copied()
        .find(|&mib| bytes <= mib * 1024 * 1024)
}

/// "16 MB, up to 2560 × 1600".
pub fn video_memory_label(mib: u64) -> String {
    let size = gib_label(mib);
    match max_resolution(mib) {
        Some((w, h)) => format!("{size}, up to {w} × {h}"),
        None => size,
    }
}

/// Which part of the hardware a [`Problem`] is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HardwarePart {
    Cpus,
    Memory,
    /// An existing disk, by id.
    Disk(String),
    NewDisk,
    VideoMemory,
    GuestOs,
    NestedVirtualization,
}

/// Why a change can't be made (yet), in words for the user. `part` is what it's about: a
/// [`HardwarePart`], `BootPart` or `NicField`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem<P> {
    pub part: P,
    pub message: String,
}

/// The message for changes that need the VM off.
pub const SHUT_DOWN_FIRST: &str = "Shut the VM down to change this.";

impl HardwareConfig {
    /// Everything wrong with `change` for this VM, given whether it is running. Empty means
    /// the change may be sent.
    pub fn check(&self, change: &HardwareChange, powered_on: bool) -> Vec<Problem<HardwarePart>> {
        let mut out = Vec::new();
        let mut problem = |part, message| out.push(Problem { part, message });
        let l = &self.limits;
        if let Some(cpus) = change.cpus.filter(|&c| c != self.cpus) {
            if cpus == 0 || cpus > l.max_cpus {
                problem(
                    HardwarePart::Cpus,
                    format!("Pick between 1 and {} CPUs.", l.max_cpus),
                );
            } else if powered_on && !(self.cpu_hot_add && cpus > self.cpus) {
                problem(HardwarePart::Cpus, SHUT_DOWN_FIRST.into());
            } else if powered_on
                && let Some(cps) = self
                    .cores_per_socket
                    .filter(|&c| c > 1 && !cpus.is_multiple_of(c))
            {
                // Hot-added CPUs come as whole sockets.
                problem(
                    HardwarePart::Cpus,
                    format!("While the VM is on, CPUs go up in steps of {cps}."),
                );
            }
        }
        if let Some(mib) = change.memory_mib.filter(|&m| m != self.memory_mib) {
            if mib == 0 || mib > l.max_memory_mib {
                problem(
                    HardwarePart::Memory,
                    format!("Pick at most {}.", gib_label(l.max_memory_mib)),
                );
            } else if l.memory_step_mib > 1 && !mib.is_multiple_of(l.memory_step_mib) {
                problem(
                    HardwarePart::Memory,
                    format!("Memory comes in steps of {} MB.", l.memory_step_mib),
                );
            } else if powered_on && !(self.memory_hot_add && mib > self.memory_mib) {
                problem(HardwarePart::Memory, SHUT_DOWN_FIRST.into());
            }
        }
        for (id, size) in &change.grow_disks {
            let part = HardwarePart::Disk(id.clone());
            match self.disks.iter().find(|d| &d.id == id) {
                None => problem(part, "This disk is gone.".into()),
                Some(d) if *size < d.size_mib => problem(part, "Disks can only grow.".into()),
                Some(d) if *size > d.size_mib && !d.can_grow => {
                    problem(part, "This disk can't grow right now.".into())
                }
                Some(_) if *size > l.max_disk_mib => {
                    problem(part, format!("Pick at most {}.", gib_label(l.max_disk_mib)));
                }
                Some(d) if *size > d.size_mib && powered_on && !d.grows_while_on => {
                    problem(part, SHUT_DOWN_FIRST.into());
                }
                Some(_) => {}
            }
        }
        if let Some(mib) = change
            .video_memory_mib
            .filter(|&m| Some(m) != self.video_memory_mib)
        {
            if l.video_memory_mib.is_empty() {
                problem(
                    HardwarePart::VideoMemory,
                    "Video memory can't be changed here.".into(),
                );
            } else if !l.video_memory_mib.contains(&mib) {
                let sizes: Vec<String> = l.video_memory_mib.iter().map(u64::to_string).collect();
                problem(
                    HardwarePart::VideoMemory,
                    format!("Pick {} MB.", sizes.join(", ")),
                );
            } else if powered_on {
                problem(HardwarePart::VideoMemory, SHUT_DOWN_FIRST.into());
            }
        }
        if let Some(os) =
            (change.guest_os.as_deref()).filter(|&o| Some(o) != self.guest_os.as_deref())
        {
            if l.guest_os.is_empty() {
                problem(
                    HardwarePart::GuestOs,
                    "The guest OS type can't be changed here.".into(),
                );
            } else if os.trim().is_empty() {
                problem(HardwarePart::GuestOs, "Pick a guest OS type.".into());
            } else if powered_on {
                problem(HardwarePart::GuestOs, SHUT_DOWN_FIRST.into());
            }
        }
        if change
            .nested_virtualization
            .is_some_and(|n| Some(n) != self.nested_virtualization)
        {
            if self.nested_virtualization.is_none() {
                problem(
                    HardwarePart::NestedVirtualization,
                    "Hardware virtualization isn't a setting here.".into(),
                );
            } else if powered_on {
                problem(HardwarePart::NestedVirtualization, SHUT_DOWN_FIRST.into());
            }
        }
        if let Some(size) = change.add_disk_mib {
            if !l.can_add_disk {
                problem(
                    HardwarePart::NewDisk,
                    "Adding disks isn't supported here.".into(),
                );
            } else if size == 0 || size > l.max_disk_mib {
                problem(
                    HardwarePart::NewDisk,
                    format!("Pick between 1 MB and {}.", gib_label(l.max_disk_mib)),
                );
            }
        }
        out
    }

    /// `change` without the parts that wouldn't change anything.
    pub fn trim(&self, change: &HardwareChange) -> HardwareChange {
        HardwareChange {
            cpus: change.cpus.filter(|&c| c != self.cpus),
            memory_mib: change.memory_mib.filter(|&m| m != self.memory_mib),
            grow_disks: change
                .grow_disks
                .iter()
                .filter(|(id, size)| {
                    self.disks
                        .iter()
                        .find(|d| &d.id == id)
                        .is_none_or(|d| d.size_mib != *size)
                })
                .cloned()
                .collect(),
            add_disk_mib: change.add_disk_mib,
            video_memory_mib: change
                .video_memory_mib
                .filter(|&m| Some(m) != self.video_memory_mib),
            guest_os: (change.guest_os.clone()).filter(|o| Some(o) != self.guest_os.as_ref()),
            nested_virtualization: change
                .nested_virtualization
                .filter(|&n| Some(n) != self.nested_virtualization),
        }
    }

    /// One line per change, e.g. "CPUs 2 to 4", for a summary before applying.
    pub fn describe(&self, change: &HardwareChange) -> Vec<String> {
        let change = self.trim(change);
        let mut out = Vec::new();
        if let Some(c) = change.cpus {
            out.push(format!("CPUs {} to {c}", self.cpus));
        }
        if let Some(m) = change.memory_mib {
            out.push(format!(
                "Memory {} to {}",
                gib_label(self.memory_mib),
                gib_label(m)
            ));
        }
        for (id, size) in &change.grow_disks {
            if let Some(d) = self.disks.iter().find(|d| &d.id == id) {
                out.push(format!(
                    "{} {} to {}",
                    d.name,
                    gib_label(d.size_mib),
                    gib_label(*size)
                ));
            }
        }
        if let Some(size) = change.add_disk_mib {
            out.push(format!("New {} disk", gib_label(size)));
        }
        if let Some(mib) = change.video_memory_mib {
            // Unknown when the platform leaves it at its default.
            let from =
                (self.video_memory_mib).map_or_else(String::new, |m| format!(" {}", gib_label(m)));
            out.push(format!("Video memory{from} to {}", video_memory_label(mib)));
        }
        if let Some(os) = &change.guest_os {
            let label = |id: &str| {
                let known = self.limits.guest_os.iter().find(|g| g.id == id);
                known.map_or(id, |g| g.label.as_str()).to_owned()
            };
            out.push(match &self.guest_os {
                Some(was) => format!("Guest OS {} to {}", label(was), label(os)),
                None => format!("Guest OS to {}", label(os)),
            });
        }
        match change.nested_virtualization {
            Some(true) => out.push("Hardware virtualization exposed to the guest".into()),
            Some(false) => out.push("Hardware virtualization hidden from the guest".into()),
            None => {}
        }
        out
    }
}

impl HardwareLimits {
    /// `mib` rounded to the nearest size the platform accepts.
    pub fn round_memory(&self, mib: u64) -> u64 {
        let step = self.memory_step_mib.max(1);
        ((mib + step / 2) / step * step).max(step)
    }
}

/// The cores per socket to use with `cpus` CPUs: the largest divisor of `cpus` that is no more
/// than `current`, so a VM keeps its socket layout where it can.
pub fn fit_cores_per_socket(cpus: u32, current: u32) -> u32 {
    let cpus = cpus.max(1);
    (1..=current.clamp(1, cpus))
        .rev()
        .find(|&c| cpus.is_multiple_of(c))
        .unwrap_or(1)
}

/// Reading and changing a VM's virtual hardware.
#[async_trait::async_trait]
pub trait Hardware: Send + Sync {
    async fn get(&self, vm: &ObjectRef) -> Result<HardwareConfig>;
    /// Applies `change`, refusing what [`HardwareConfig::check`] refuses for the VM's current
    /// state before asking the server.
    async fn apply(&self, vm: &ObjectRef, change: &HardwareChange) -> Result<TaskHandle>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> HardwareConfig {
        HardwareConfig {
            cpus: 4,
            cores_per_socket: Some(2),
            memory_mib: 8192,
            disks: vec![
                VirtualDisk {
                    id: "2000".into(),
                    name: "Hard disk 1".into(),
                    slot: Some("SCSI 0:0".into()),
                    size_mib: 65536,
                    storage_policy: Some("Gold".into()),
                    can_grow: true,
                    grows_while_on: true,
                },
                VirtualDisk {
                    id: "3000".into(),
                    name: "Hard disk 2".into(),
                    slot: Some("IDE 0:0".into()),
                    size_mib: 1024,
                    storage_policy: None,
                    can_grow: true,
                    grows_while_on: false,
                },
            ],
            cpu_hot_add: true,
            memory_hot_add: false,
            video_memory_mib: None,
            guest_os: Some("otherGuest64".into()),
            nested_virtualization: Some(false),
            limits: HardwareLimits {
                max_cpus: 64,
                max_memory_mib: 1 << 20,
                memory_step_mib: 4,
                max_disk_mib: 1 << 30,
                can_add_disk: true,
                video_memory_mib: VMWARE_VIDEO_MEMORY_MIB,
                guest_os: vec![GuestOs {
                    id: "vmkernel8Guest".into(),
                    label: "VMware ESXi 8.0 or later".into(),
                    family: crate::OsFamily::Other,
                }],
            },
        }
    }

    /// Each problem's part, and whether it asks for the VM to be shut down.
    fn parts(p: &[Problem<HardwarePart>]) -> Vec<(HardwarePart, bool)> {
        p.iter()
            .map(|p| (p.part.clone(), p.message == SHUT_DOWN_FIRST))
            .collect()
    }

    #[test]
    fn running_vms_take_only_hot_add_and_hot_grow() {
        let c = config();
        // CPU hot-add is on: going up by whole sockets works, down doesn't.
        assert!(
            c.check(
                &HardwareChange {
                    cpus: Some(6),
                    ..Default::default()
                },
                true
            )
            .is_empty()
        );
        let odd = c.check(
            &HardwareChange {
                cpus: Some(5),
                ..Default::default()
            },
            true,
        );
        assert_eq!(parts(&odd), [(HardwarePart::Cpus, false)]);
        assert!(odd[0].message.contains("in steps of"));
        let down = c.check(
            &HardwareChange {
                cpus: Some(2),
                ..Default::default()
            },
            true,
        );
        assert_eq!(down[0].message, SHUT_DOWN_FIRST);
        // Memory hot-add is off.
        let mem = c.check(
            &HardwareChange {
                memory_mib: Some(16384),
                ..Default::default()
            },
            true,
        );
        assert_eq!(parts(&mem), [(HardwarePart::Memory, true)]);
        // SCSI grows hot, IDE doesn't.
        let grow = HardwareChange {
            grow_disks: vec![("2000".into(), 70000), ("3000".into(), 2048)],
            ..Default::default()
        };
        assert_eq!(
            parts(&c.check(&grow, true)),
            [(HardwarePart::Disk("3000".into()), true)]
        );
        // Unchanged values are never a problem.
        assert!(
            c.check(
                &HardwareChange {
                    cpus: Some(4),
                    memory_mib: Some(8192),
                    ..Default::default()
                },
                true
            )
            .is_empty()
        );
    }

    #[test]
    fn limits_and_granularity() {
        let c = config();
        assert_eq!(
            parts(&c.check(
                &HardwareChange {
                    cpus: Some(0),
                    ..Default::default()
                },
                false
            )),
            [(HardwarePart::Cpus, false)]
        );
        assert_eq!(
            parts(&c.check(
                &HardwareChange {
                    cpus: Some(65),
                    ..Default::default()
                },
                false
            )),
            [(HardwarePart::Cpus, false)]
        );
        assert_eq!(
            parts(&c.check(
                &HardwareChange {
                    memory_mib: Some(1001),
                    ..Default::default()
                },
                false
            )),
            [(HardwarePart::Memory, false)]
        );
        assert_eq!(c.limits.round_memory(1001), 1000);
        assert_eq!(c.limits.round_memory(1), 4);
        let mut no_add = config();
        no_add.limits.can_add_disk = false;
        let p = no_add.check(
            &HardwareChange {
                add_disk_mib: Some(1024),
                ..Default::default()
            },
            false,
        );
        assert_eq!(parts(&p), [(HardwarePart::NewDisk, false)]);
    }

    #[test]
    fn video_memory_needs_the_vm_off_and_a_listed_size() {
        let c = config();
        let video = |m: u64| HardwareChange {
            video_memory_mib: Some(m),
            ..Default::default()
        };
        assert!(c.check(&video(16), false).is_empty());
        assert_eq!(
            parts(&c.check(&video(16), true)),
            [(HardwarePart::VideoMemory, true)]
        );
        assert_eq!(
            parts(&c.check(&video(12), false)),
            [(HardwarePart::VideoMemory, false)]
        );
        let fixed = HardwareConfig {
            limits: HardwareLimits {
                video_memory_mib: &[],
                ..c.limits.clone()
            },
            ..c.clone()
        };
        assert_eq!(
            fixed.check(&video(16), false)[0].message,
            "Video memory can't be changed here."
        );
        // Asking for what it has is no change.
        let set = HardwareConfig {
            video_memory_mib: Some(16),
            ..c.clone()
        };
        assert!(set.trim(&video(16)).is_empty());
        assert_eq!(
            c.describe(&video(16)),
            ["Video memory to 16 MB, up to 2560 × 1600"]
        );
        assert_eq!(
            set.describe(&video(32)),
            ["Video memory 16 MB to 32 MB, up to 3840 × 2160"]
        );
    }

    /// Any id goes (the platform checks it), but only with the VM off; a platform without the
    /// setting refuses hardware virtualization whatever the state.
    #[test]
    fn guest_os_and_hardware_virtualization_need_the_vm_off() {
        let c = config();
        let esxi = HardwareChange {
            guest_os: Some("vmkernel8Guest".into()),
            nested_virtualization: Some(true),
            ..Default::default()
        };
        assert!(c.check(&esxi, false).is_empty());
        let unlisted = HardwareChange {
            guest_os: Some("vmkernel65Guest".into()),
            ..Default::default()
        };
        assert!(c.check(&unlisted, false).is_empty());
        assert_eq!(
            parts(&c.check(&esxi, true)),
            [
                (HardwarePart::GuestOs, true),
                (HardwarePart::NestedVirtualization, true)
            ]
        );
        assert_eq!(
            c.describe(&esxi),
            [
                "Guest OS otherGuest64 to VMware ESXi 8.0 or later",
                "Hardware virtualization exposed to the guest"
            ]
        );
        let proxmox = HardwareConfig {
            nested_virtualization: None,
            ..c.clone()
        };
        let on = HardwareChange {
            nested_virtualization: Some(true),
            ..Default::default()
        };
        assert_eq!(
            parts(&proxmox.check(&on, false)),
            [(HardwarePart::NestedVirtualization, false)]
        );
        // Asking for what it has is no change, even while it runs.
        let same = HardwareChange {
            guest_os: Some("otherGuest64".into()),
            nested_virtualization: Some(false),
            ..Default::default()
        };
        assert!(c.check(&same, true).is_empty());
        assert!(c.trim(&same).is_empty());
    }

    #[test]
    fn video_memory_for_a_screen_is_the_smallest_size_that_holds_it() {
        assert_eq!(
            video_memory_for(1280, 800),
            Some(4),
            "what Cloud Director's 4 MB default holds"
        );
        assert_eq!(video_memory_for(1517, 893), Some(8));
        assert_eq!(video_memory_for(3024, 1890), Some(32));
        assert_eq!(video_memory_for(8192, 8192), None);
    }
}
