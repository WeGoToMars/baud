//! The demo's machines.

use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, SystemTime};

use crate::ids::{ConnectionId, ObjectKind, ObjectRef};
use crate::provider::Principal;
use crate::vm::{Expiry, ExpiryKind, GuestAgentState, PowerState, VmGroup, VmSummary};

/// Six VMs covering the cases the UI must handle: running, off, suspended, a lease about to
/// run out, someone else's VM, and one with no guest agent. ubuntu-26 and win11-build share
/// the vApp desktop-lab and its lease, pfsense-edge is in none, and the rest each have their own.
pub fn demo_vms(conn: ConnectionId, now: SystemTime) -> Vec<VmSummary> {
    let ip = |a, b, c, d| IpAddr::V4(Ipv4Addr::new(a, b, c, d));
    let hours = |h: u64| Duration::from_secs(h * 3600);
    let vm =
        |id: &str, name: &str, vapp: Option<&str>, power, os: &str, cpus, mem_gib: u64| VmSummary {
            r#ref: ObjectRef::new(conn, ObjectKind::Vm, id),
            name: name.into(),
            power,
            is_template: false,
            guest_os: Some(os.into()),
            cpus: Some(cpus),
            memory_mib: Some(mem_gib * 1024),
            storage_bytes: Some(64 << 30),
            ips: Vec::new(),
            agent: GuestAgentState::Running,
            location: ["Lab"].into_iter().chain(vapp).map(String::from).collect(),
            group: vapp.map(|v| VmGroup {
                r#ref: ObjectRef::new(conn, ObjectKind::VmGroup, format!("vapp-{v}")),
                name: v.into(),
            }),
            owner: Some(Principal {
                name: "demo".into(),
                realm: Some("Lab".into()),
            }),
            owned_by_me: Some(true),
            expiry: None,
            fetched_at: now,
        };
    let lease = |h| {
        Some(Expiry {
            at: now + hours(h),
            kind: ExpiryKind::RuntimeLease,
        })
    };
    vec![
        VmSummary {
            ips: vec![ip(10, 0, 4, 21)],
            expiry: lease(13 * 24),
            ..vm(
                "vm-agentbox",
                "agentbox",
                Some("agent-lab"),
                PowerState::On,
                "Ubuntu 24.04",
                4,
                8,
            )
        },
        VmSummary {
            ips: vec![ip(10, 0, 4, 26)],
            expiry: lease(5),
            ..vm(
                "vm-ubuntu-26",
                "ubuntu-26",
                Some("desktop-lab"),
                PowerState::On,
                "Ubuntu 26.04",
                2,
                4,
            )
        },
        VmSummary {
            expiry: lease(14 * 24),
            ..vm(
                "vm-pve-test",
                "pve-test",
                Some("pve-lab"),
                PowerState::Off,
                "Debian 12 (Proxmox VE)",
                4,
                8,
            )
        },
        VmSummary {
            agent: GuestAgentState::NotInstalled,
            expiry: lease(5),
            ..vm(
                "vm-win11",
                "win11-build",
                Some("desktop-lab"),
                PowerState::Suspended,
                "Windows 11",
                4,
                16,
            )
        },
        VmSummary {
            ips: vec![ip(10, 0, 4, 40)],
            owner: Some(Principal {
                name: "instructor".into(),
                realm: Some("Lab".into()),
            }),
            owned_by_me: Some(false),
            ..vm(
                "vm-scoreboard",
                "ctf-scoreboard",
                Some("shared"),
                PowerState::On,
                "Debian 12",
                2,
                4,
            )
        },
        VmSummary {
            agent: GuestAgentState::NotRunning,
            ..vm(
                "vm-pfsense",
                "pfsense-edge",
                None,
                PowerState::Off,
                "FreeBSD 14",
                1,
                2,
            )
        },
    ]
}
