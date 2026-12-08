//! Talking to platforms: the HTTP client, page sizes, the vSphere feed, and read retries.

use std::time::Duration;

// The HTTP client every platform uses.

/// The longest a TCP and TLS connect to a platform's API may take.
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest one API request may take. Uploads set their own limits ([`UPLOAD_TIMEOUT`],
/// [`VCD_PUT_TIMEOUT`]).
///
/// [`UPLOAD_TIMEOUT`]: super::UPLOAD_TIMEOUT
/// [`VCD_PUT_TIMEOUT`]: super::VCD_PUT_TIMEOUT
pub const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an idle connection is kept for the next request. A server may close an idle
/// connection (Proxmox's pveproxy does after 5 s), and a request sent into one it is closing
/// fails, so idle ones are dropped a little sooner.
pub const HTTP_POOL_IDLE: Duration = Duration::from_secs(4);

// Pages.

/// Records per Cloud Director query page. This is the most the server allows.
pub const VCD_PAGE: u32 = 128;
/// Tasks per page of a Proxmox machine's history when the caller gives no size, and the most it
/// may ask for.
pub const PROXMOX_PAGE: u32 = 500;
/// Objects asked for per vSphere `RetrievePropertiesEx` page; the server may send fewer.
pub const VSPHERE_PAGE: u32 = 250;
/// The most tasks a vSphere task collector is asked for: a VM's history, the user's last day.
pub const VSPHERE_TASK_PAGE: u32 = 100;
/// How many of a Cloud Director history page's failed tasks are read again for their whole
/// message.
pub const VCD_FULL_ERRORS: usize = 4;

// The vSphere change feed (its wait on the server is `VSPHERE_FEED_WAIT`).

/// How much longer than the server-side wait the client waits for a feed reply.
pub const VSPHERE_FEED_SLACK: Duration = Duration::from_secs(30);
/// The first pause after a failed vSphere feed wait. It doubles with each further failure, up
/// to [`VSPHERE_FEED_BACKOFF_MAX`].
pub const VSPHERE_FEED_BACKOFF_MIN: Duration = Duration::from_secs(2);
/// The longest pause between failed vSphere feed waits.
pub const VSPHERE_FEED_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// The most object updates one feed reply carries (`maxObjectUpdates`).
pub const VSPHERE_FEED_BATCH: u32 = 1000;

// vSphere batching.

/// Entities per `HasPrivilegeOnEntities` call.
pub const VSPHERE_PRIV_BATCH: usize = 100;
/// Datastores searched for ISOs at once.
pub const VSPHERE_ISO_SEARCHES: usize = 4;

// Retries of reads the inspector shows.

/// The first pause after a failed thumbnail or usage read. It doubles with each further
/// failure, up to [`RETRY_BACKOFF_MAX`].
pub const RETRY_BACKOFF_FIRST: Duration = Duration::from_secs(30);
/// The longest pause between failed thumbnail or usage reads.
pub const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(300);
/// How many times Cloud Director is asked for a thumbnail it answers empty, [`VCD_SCREEN_RETRY`]
/// apart.
///
/// [`VCD_SCREEN_RETRY`]: super::VCD_SCREEN_RETRY
pub const VCD_SCREEN_TRIES: u32 = 3;
