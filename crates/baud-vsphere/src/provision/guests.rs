//! Guests and limits for new VMs, from `EnvironmentBrowser.QueryConfigOption`.

use baud_core::{Firmware, GuestOs, OsFamily};

use crate::xml::Node;

/// One `GuestOsDescriptor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestDesc {
    pub os: GuestOs,
    /// `ParaVirtualSCSIController`, `VirtualLsiLogicSASController`, …
    pub disk_controller: Option<String>,
    pub firmware: Option<Firmware>,
}

/// What `QueryConfigOption` says about new VMs on a compute resource.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigOption {
    pub guests: Vec<GuestDesc>,
    pub max_cpus: Option<u32>,
    pub max_memory_mib: Option<u64>,
    /// The key of the IDE controller on bus 0 that every new VM gets.
    pub ide_key: Option<i32>,
}

fn family(s: Option<&str>) -> OsFamily {
    match s {
        Some("linuxGuest") => OsFamily::Linux,
        Some("windowsGuest") => OsFamily::Windows,
        _ => OsFamily::Other,
    }
}

/// `QueryConfigOptionResponse` → guests, limits and the default IDE controller. vcsim answers
/// with no guests and zero limits, which come out as empty and `None`.
pub fn config_option(resp: &Node) -> ConfigOption {
    let Some(rv) = resp.child("returnval") else {
        return ConfigOption::default();
    };
    let guests = rv
        .children("guestOSDescriptor")
        .filter(|g| match g.text_of("supportLevel") {
            Some("terminated") => false,
            // ESXi as a guest is "unsupported" (not for production), yet it's how a nested lab
            // is made, and the Host Client offers it.
            Some("unsupported") => g.text_of("id").is_some_and(|id| id.starts_with("vmkernel")),
            _ => true,
        })
        .filter_map(|g| {
            let id = g.text_of("id")?.to_owned();
            Some(GuestDesc {
                os: GuestOs {
                    label: g.text_of("fullName").unwrap_or(&id).to_owned(),
                    family: family(g.text_of("family")),
                    id,
                },
                disk_controller: g.text_of("recommendedDiskController").map(str::to_owned),
                firmware: match g.text_of("recommendedFirmware") {
                    Some("efi") => Some(Firmware::Efi),
                    Some("bios") => Some(Firmware::Bios),
                    _ => None,
                },
            })
        })
        .collect();
    let hw = rv.child("hardwareOptions");
    let max_cpus = hw
        .and_then(|h| {
            h.children("numCPU")
                .filter_map(|n| n.text.trim().parse::<u32>().ok())
                .max()
        })
        .filter(|n| *n > 0);
    let max_memory_mib = hw
        .and_then(|h| h.path(&["memoryMB", "max"]))
        .and_then(|m| m.text.trim().parse::<u64>().ok())
        .filter(|n| *n > 0);
    let ide_key = rv
        .children("defaultDevice")
        .find(|d| {
            d.xsi_type() == Some("VirtualIDEController")
                && d.parse_of::<u32>("busNumber") == Some(0)
        })
        .and_then(|d| d.parse_of("key"));
    ConfigOption {
        guests,
        max_cpus,
        max_memory_mib,
        ide_key,
    }
}

/// Offered first, in this order, when the server lists them.
const PREFERRED: &[&str] = &[
    "ubuntu64Guest",
    "debian12_64Guest",
    "debian11_64Guest",
    "rhel9_64Guest",
    "rockylinux_64Guest",
    "almalinux_64Guest",
    "sles15_64Guest",
    "windows2022srvNext_64Guest",
    "windows2019srvNext_64Guest",
    "windows2019srv_64Guest",
    "windows11_64Guest",
    "windows9_64Guest",
    "other5xLinux64Guest",
    "other4xLinux64Guest",
    "otherLinux64Guest",
    "freebsd14_64Guest",
    "freebsd13_64Guest",
    super::DEFAULT_GUEST,
];

/// When the server lists no guests (vcsim): one id per family, which every supported version
/// knows.
const FALLBACK: &[(&str, &str, OsFamily)] = &[
    ("otherLinux64Guest", "Other Linux (64-bit)", OsFamily::Linux),
    (
        "windows9_64Guest",
        "Microsoft Windows 10 or later (64-bit)",
        OsFamily::Windows,
    ),
    (super::DEFAULT_GUEST, "Other (64-bit)", OsFamily::Other),
];

/// The guests to offer, best known first.
pub fn guest_list(opt: &ConfigOption) -> Vec<GuestOs> {
    if opt.guests.is_empty() {
        return FALLBACK
            .iter()
            .map(|(id, label, family)| GuestOs {
                id: (*id).into(),
                label: (*label).into(),
                family: *family,
            })
            .collect();
    }
    let rank = |id: &str| {
        PREFERRED
            .iter()
            .position(|p| *p == id)
            .unwrap_or(PREFERRED.len())
    };
    let mut v: Vec<GuestOs> = opt.guests.iter().map(|g| g.os.clone()).collect();
    v.sort_by(|a, b| {
        rank(&a.id)
            .cmp(&rank(&b.id))
            .then_with(|| a.label.cmp(&b.label))
    });
    v
}

/// The guest's family: from the server's list, else from the id.
pub fn guest_family(opt: &ConfigOption, id: &str) -> OsFamily {
    if let Some(g) = opt.guests.iter().find(|g| g.os.id == id) {
        return g.os.family;
    }
    let l = id.to_ascii_lowercase();
    if l.starts_with("win") {
        OsFamily::Windows
    } else if [
        "linux", "ubuntu", "debian", "rhel", "centos", "sles", "rocky", "alma", "photon", "coreos",
        "fedora", "amazon", "asianux", "mandr", "turbo", "suse",
    ]
    .iter()
    .any(|k| l.contains(k))
    {
        OsFamily::Linux
    } else {
        OsFamily::Other
    }
}

/// The disk controller for a new VM: the server's recommendation when it's a SCSI controller
/// we know how to add, else PVSCSI for Linux (every current kernel has the driver), LSI Logic
/// SAS for Windows (its installer has that driver, not PVSCSI's) and LSI Logic parallel for the
/// rest (the most widely supported).
pub fn disk_controller(opt: &ConfigOption, guest_id: &str) -> &'static str {
    const SCSI: &[&str] = &[
        "ParaVirtualSCSIController",
        "VirtualLsiLogicSASController",
        "VirtualLsiLogicController",
        "VirtualBusLogicController",
    ];
    let rec = opt
        .guests
        .iter()
        .find(|g| g.os.id == guest_id)
        .and_then(|g| g.disk_controller.as_deref());
    if let Some(s) = rec.and_then(|r| SCSI.iter().find(|s| **s == r)) {
        return s;
    }
    match guest_family(opt, guest_id) {
        OsFamily::Linux => "ParaVirtualSCSIController",
        OsFamily::Windows => "VirtualLsiLogicSASController",
        OsFamily::Other => "VirtualLsiLogicController",
    }
}
