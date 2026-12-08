//! How long baud waits on work a platform does: tasks it follows, and the pauses around them.

use std::time::Duration;

/// How long a task's status may keep failing with retryable errors before a watch gives up.
pub const TASK_FAILURE_BUDGET: Duration = Duration::from_secs(120);
/// How long a Cloud Director call may wait for a task it needs done before going on (video
/// memory before the rest of a hardware change, a vApp's new network, the undeploy before a
/// delete), or for one nothing can cancel.
pub const VCD_INNER_TASK_LIMIT: Duration = Duration::from_secs(5 * 60);
/// How long a call waits for one provisioning task (a create, an import, an insert) on the
/// server before it stops waiting and reports a timeout. A clone onto slow storage can take
/// hours, so only a hung task should reach this.
pub const SERVER_TASK_LIMIT: Duration = Duration::from_secs(4 * 3600);
/// How long a Proxmox task gets to end after it was told to stop.
pub const PROXMOX_STOP_WAIT: Duration = Duration::from_secs(60);
/// How long a Cloud Director eject is watched for the locked-door question before the engine
/// takes over.
pub const VCD_EJECT_WATCH: Duration = Duration::from_secs(90);
/// How long after a boot the platform takes to clear "enter setup" (Cloud Director: a few
/// seconds; the flag still reads set right after the power-on task ends).
pub const BOOT_SETUP_SETTLE: Duration = Duration::from_secs(10);
