//! How often baud polls, refreshes and keeps its connections alive, and how long an answer
//! stays fresh before it's read again.

use std::time::Duration;

// Change feeds and tasks.

/// How often a polled change feed (Cloud Director, Proxmox) asks its server what changed.
pub const FEED_POLL: Duration = Duration::from_secs(10);
/// How long one vSphere `WaitForUpdatesEx` may wait on the server for a change: an idle vSphere
/// feed asks this often.
pub const VSPHERE_FEED_WAIT: Duration = Duration::from_secs(30);
/// The shortest gap between two vSphere waits, should the server answer early with nothing.
pub const VSPHERE_FEED_MIN_GAP: Duration = Duration::from_secs(1);
/// How often a task being followed to its end (a power change, a clone, an import) is asked
/// how it's going.
pub const TASK_POLL: Duration = Duration::from_secs(1);

// Sessions and connections.

/// How old a Proxmox ticket (valid for two hours) gets before it's renewed.
pub const PROXMOX_TICKET_RENEW: Duration = Duration::from_secs(60 * 60);
/// How long a console's server may stay silent before it's pinged (an idle QEMU sends nothing,
/// but answers pings).
pub const CONSOLE_PING_AFTER: Duration = Duration::from_secs(5);
/// How often the agent server sends a keep-alive on each open event stream.
pub const MCP_SSE_KEEP_ALIVE: Duration = Duration::from_secs(15);
/// How long an agent may keep `server/discover`'s answer: it changes only with baud itself.
pub const MCP_DISCOVERY_TTL: Duration = Duration::from_secs(24 * 3600);

// Uploads and new machines.

/// How often a running upload's or new machine's progress is published, at most.
pub const TRANSFER_PUBLISH_EVERY: Duration = Duration::from_millis(250);
/// How often an upload looks for cancellation and stalls.
pub const UPLOAD_WATCH: Duration = Duration::from_millis(250);
/// How often a vSphere import tells the server how far it got, which keeps its lease alive.
pub const IMPORT_LEASE_PROGRESS: Duration = Duration::from_secs(5);

// What the inspector shows: how often it's read, and how long it stays fresh.

/// How often a running machine's current usage is read, and a stopped one's looked at again.
/// Also the step of a usage graph made of these reads; on a coarser one, a read replaces the
/// last point (`usage::append`).
pub const USAGE_POLL: Duration = Duration::from_secs(20);
/// How often a one-hour usage graph on screen is read again from the platform's history. This
/// is about one step of the graph.
pub const USAGE_HOUR_REREAD: Duration = Duration::from_secs(300);
/// How often a one-day usage graph on screen is read again from the platform's history. This
/// is about one step of the graph.
pub const USAGE_DAY_REREAD: Duration = Duration::from_secs(1800);
/// How long a machine's permissions are trusted before they're read again: verdicts also use
/// what no summary shows (privileges, vSphere's disabled methods, snapshot counts).
pub const PERMISSIONS_FRESH: Duration = Duration::from_secs(60);
/// How long a snapshot list stays fresh before an open section reads it again.
pub const SNAPSHOTS_FRESH: Duration = Duration::from_secs(60);
/// How long a group's details stay fresh while its machines look the same.
pub const GROUP_FRESH: Duration = Duration::from_secs(60);
/// How old a guest's status gets before an open Details section reads it again.
pub const GUEST_STATUS_STALE: Duration = Duration::from_secs(60);
/// How old a machine's facts and notes get before an open About section reads them again.
pub const ABOUT_STALE: Duration = Duration::from_secs(60);
/// How old a machine's task history gets before an open History section reads it again.
pub const HISTORY_STALE: Duration = Duration::from_secs(120);
/// How old a machine's adapters get before an open Network section reads them again.
pub const NETWORK_STALE: Duration = Duration::from_secs(120);
/// How often a shown thumbnail of the guest's screen refreshes.
pub const THUMBNAIL_REFRESH: Duration = Duration::from_secs(12);
/// How soon a thumbnail is asked for again while there's no picture yet.
pub const THUMBNAIL_FIRST_RETRY: Duration = Duration::from_secs(3);
/// The shortest time between two thumbnail fetches of one machine, however often the UI asks.
pub const THUMBNAIL_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// How long Cloud Director gets between asks for a thumbnail it answers empty.
pub const VCD_SCREEN_RETRY: Duration = Duration::from_millis(2500);

// What counts on screen.

/// How often relative times ("5 min ago", a lease's end) count on while one shows.
pub const MINUTE_TICK: Duration = Duration::from_secs(60);
/// How often a console's status bar numbers change.
pub const CONSOLE_READOUT_EVERY: Duration = Duration::from_secs(1);
/// How often a recording's file size is looked at again while the screen holds still: ffmpeg
/// writes a frame a little after it gets it.
pub const RECORDING_SIZE_EVERY: Duration = Duration::from_secs(1);
