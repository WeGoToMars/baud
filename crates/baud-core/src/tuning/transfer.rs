//! Uploads, local image reads and writes, and the progress and cleanup around them.

use std::time::Duration;

// Local files and upload bodies.

/// The buffer for reading and writing local images, and how much one upload body frame
/// carries.
pub const IO_CHUNK: usize = 1 << 20;
/// An upload that sends nothing (or gets no answer) for this long has failed.
pub const UPLOAD_STALL: Duration = Duration::from_secs(5 * 60);
/// The longest one whole-file upload request (Proxmox, vSphere) may take: a large disk over a
/// slow link. Stalls are caught sooner ([`UPLOAD_STALL`]).
pub const UPLOAD_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

// Cloud Director uploads, in ranged PUTs.

/// The longest one Cloud Director upload PUT may take.
pub const VCD_PUT_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How much one Cloud Director upload PUT carries.
pub const VCD_PUT_CHUNK: u64 = 32 << 20;
/// How many times one Cloud Director upload PUT is tried, the first try included.
pub const VCD_PUT_TRIES: u32 = 4;
/// The pause before a failed Cloud Director upload PUT is tried again. It doubles before each
/// further try.
pub const VCD_PUT_RETRY: Duration = Duration::from_secs(2);
/// How much one PUT of zeros carries when cleanup finishes off an upload.
pub const VCD_FILL_PART: u64 = 8 << 20;
/// The most cleanup sends as zeros to finish an upload Cloud Director is still waiting for (it
/// can't be deleted before); past this the leftover is reported instead.
pub const VCD_FILL_LIMIT: u64 = 256 << 20;
/// How long Cloud Director may take to list a new entity's upload links.
pub const VCD_LINK_WAIT: Duration = Duration::from_secs(3 * 60);
/// How long cleanup gives a cancelled Cloud Director task to end.
pub const VCD_CANCEL_SETTLE: Duration = Duration::from_secs(20);
/// How long cleanup waits for an upload it finished off to be taken in.
pub const VCD_CANCEL_WAIT: Duration = Duration::from_secs(5 * 60);

// vSphere imports.

/// How long vSphere may take to create an imported VM and its disks before the upload starts.
pub const VSPHERE_LEASE_READY: Duration = Duration::from_secs(30 * 60);
/// Extra delete attempts for a cancelled vCenter upload's partial file, since vCenter may
/// keep writing briefly after the client aborts.
pub const VSPHERE_PART_REDELETES: u32 = 3;
/// Pause between extra delete attempts ([`VSPHERE_PART_REDELETES`]).
pub const VSPHERE_PART_REDELETE_GAP: Duration = Duration::from_secs(2);

// Progress and cleanup.

/// The span of time a transfer rate is averaged over.
pub const RATE_WINDOW: Duration = Duration::from_secs(3);
/// No transfer rate shows until its samples span at least this long.
pub const RATE_MIN_SPAN: Duration = Duration::from_millis(500);
/// How long a job whose session ended gets to clean up on the server before the session logs
/// out. Cloud Director takes about 35 s to cancel and delete a partial upload.
pub const CLEANUP_GRACE: Duration = Duration::from_secs(60);
