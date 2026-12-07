//! The app around the platforms: quitting, its log, the Activity and History lists, and what a
//! new machine starts with.

use std::time::Duration;

use super::{CLEANUP_GRACE, RECORDING_QUIT_WAIT};

// Quitting.

/// How long quitting waits for cleanup and sign-out before Rune ends the process anyway. It is
/// the sum of each step's own limit, so a hung server or keychain can't make quitting take
/// longer. Recordings finish their files first. The engine's shutdown then lets sign-ins
/// finish, gives cancelled uploads and new VMs [`CLEANUP_GRACE`] to remove what they made, logs
/// out, and stops its runtime.
pub const QUIT_CLEANUP: Duration = RECORDING_QUIT_WAIT
    .saturating_add(LOGIN_GRACE)
    .saturating_add(CLEANUP_GRACE)
    .saturating_add(LOGOUT_TIMEOUT)
    .saturating_add(RUNTIME_GRACE)
    .saturating_add(Duration::from_secs(1));
/// How long the engine's shutdown waits for each logout.
pub const LOGOUT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the engine's shutdown lets sign-ins on their way finish, so a session they
/// authenticated is logged out rather than dropped.
pub const LOGIN_GRACE: Duration = Duration::from_secs(5);
/// How long the engine's shutdown waits for its runtime's threads (a keychain prompt may hold
/// one).
pub const RUNTIME_GRACE: Duration = Duration::from_secs(1);
/// The engine runtime's worker threads.
pub const ENGINE_THREADS: usize = 2;

// The log and the lists.

/// `baud.log` moves to `baud.log.1` once it would grow past this.
pub const LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// A lease that ends within this time gets a notice and the urgent colour.
pub const LEASE_NOTICE: Duration = Duration::from_secs(24 * 3600);
/// How far back finished tasks are listed in Activity.
pub const ACTIVITY_SPAN: Duration = Duration::from_secs(24 * 3600);
/// Tasks kept in the Activity list.
pub const ACTIVITY_TASKS: usize = 50;
/// Tasks per page of a VM's history.
pub const HISTORY_PAGE: u32 = 20;

// New machines and disks: the New VM dialog's defaults and bounds, which agents get too (also
// in the tool docs).

/// A new VM's CPUs, unless set.
pub const NEW_VM_CPUS: u32 = 2;
/// A new VM's memory in MiB, unless set.
pub const NEW_VM_MEMORY_MIB: u64 = 4096;
/// The least memory a new VM may get, in MiB.
pub const NEW_VM_MEMORY_MIN_MIB: u64 = 256;
/// A new blank VM's disk in the dialog, in GB.
pub const NEW_VM_DISK_GB: u64 = 32;
/// The largest disk a new VM may get, in GB. It is also the top of the Disk field.
pub const NEW_VM_DISK_MOST_GB: u64 = 64 * 1024;
/// The size a disk added in Hardware starts at, in GiB.
pub const NEW_DISK_GIB: f64 = 16.0;
