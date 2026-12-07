//! Local VM images for baud.
//!
//! - [`probe`] says what a file is ([`baud_core::LocalImage`]) from its content.
//! - [`convert`] writes a disk as a stream-optimized VMDK (what VCD, vSphere and Proxmox all
//!   import), reading the source through imago.
//! - [`ovf`] reads OVF descriptors and OVA archives, edits descriptors and writes one for a
//!   lone disk; [`xml`] is the tree it (and vSphere's SOAP client) reads them into.
//! - [`Staging`] is one job's scratch folder and the work on its images: unpacking, copying a
//!   disk out of an OVA, converting.
//! - [`body::FileBody`] streams a file (or a byte range of one, such as a member of an OVA) as
//!   an HTTP request body with progress and cancellation, for `reqwest::Body::wrap`, and
//!   [`guarded`] drives the upload, stopping it at a cancel or a stall.
//!
//! The readers and writers are blocking (`std::fs`); [`Staging`] runs them on
//! `spawn_blocking`.

pub mod body;
pub mod convert;
mod disk;
pub mod ovf;
mod probe;
mod staging;
mod tar;
#[cfg(test)]
mod testutil;
mod util;
pub mod xml;

pub use body::{FileBody, Meter, guarded};
pub use probe::{probe, unpack};
pub use staging::{Outgoing, Package, Staging};

/// A new folder only this user can open, for unpacked and converted images. Dropping it removes
/// it and what it holds.
pub fn scratch_dir(prefix: &str) -> baud_core::Result<tempfile::TempDir> {
    let mut b = tempfile::Builder::new();
    b.prefix(prefix);
    #[cfg(unix)]
    b.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    b.tempdir()
        .map_err(|e| local(format!("Can't make a scratch folder. {e}")))
}

fn remove_partial(path: &std::path::Path) {
    warn_cleanup(std::fs::remove_file(path), "partial image");
}

fn warn_cleanup(result: std::io::Result<()>, object: &'static str) {
    if let Err(e) = result
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(object, kind = ?e.kind(), "could not remove image artifact");
    }
}

/// An error about a local file: it can't be read, or isn't what it claims.
pub(crate) fn local(message: impl Into<String>) -> baud_core::Error {
    baud_core::Error::Local(message.into())
}

/// An [`std::io::Error`] about `path`, as a [`baud_core::Error`].
pub(crate) fn io(path: &std::path::Path, e: std::io::Error) -> baud_core::Error {
    baud_core::Error::local_file(path, e)
}
