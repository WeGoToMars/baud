//! One job's local work on its images: a private scratch folder, and the steps that fill it
//! (unpacking gzip, copying a disk out of an OVA, converting to a stream-optimized VMDK), each
//! on a blocking thread, reporting progress and stopping when cancelled.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use baud_core::tuning::IO_CHUNK;
use baud_core::{Error, ImageKind, LocalImage, Phase, Progress, Result, VmdkVariant};
use tempfile::TempDir;

use crate::ovf;

/// Runs blocking image work off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| Error::internal())?
}

/// A file to send: all of it, or `len` bytes from `offset` (an OVA member sent as it is).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    /// Its name in the package (`ovf:href`).
    pub name: String,
    pub path: PathBuf,
    pub offset: u64,
    pub len: u64,
}

impl Outgoing {
    /// All of `image`'s file, as `name`.
    pub fn whole(name: &str, image: &LocalImage) -> Self {
        Self {
            name: name.to_owned(),
            path: image.path.clone(),
            offset: 0,
            len: image.file_bytes,
        }
    }
}

/// An OVF package as it goes up: the descriptor and the files it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub descriptor: String,
    pub files: Vec<Outgoing>,
}

/// A folder only this user can open, for one job's unpacked, copied and converted files;
/// removed with them when dropped.
#[derive(Debug)]
pub struct Staging {
    dir: TempDir,
    made: AtomicU32,
}

impl Drop for Staging {
    fn drop(&mut self) {
        self.dir.disable_cleanup(true);
        crate::warn_cleanup(std::fs::remove_dir_all(self.dir.path()), "scratch folder");
    }
}

impl Staging {
    pub fn new() -> Result<Self> {
        Ok(Self {
            dir: crate::scratch_dir("baud-")?,
            made: AtomicU32::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// A path in the folder no other call gets.
    fn fresh(&self, name: &str) -> PathBuf {
        let n = self.made.fetch_add(1, Ordering::Relaxed);
        self.dir.path().join(format!("{n}-{name}"))
    }

    /// `image` without its gzip wrapper (unpacked into a folder of its own here), or as it is.
    pub async fn unpacked(&self, image: LocalImage, progress: &Progress) -> Result<LocalImage> {
        if image.compression.is_none() {
            return Ok(image);
        }
        let dir = self.fresh("unpacked");
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&dir).map_err(|e| crate::io(&dir, e))?;
        let p = progress.clone();
        blocking(move || crate::unpack(&image, &dir, &p)).await
    }

    /// `image` as a stream-optimized VMDK: itself when it is one, else unpacked and converted
    /// here.
    pub async fn ensure_stream_optimized(
        &self,
        image: LocalImage,
        progress: &Progress,
    ) -> Result<LocalImage> {
        let image = self.unpacked(image, progress).await?;
        if crate::convert::is_stream_optimized(&image) {
            return Ok(image);
        }
        progress.check()?;
        let (out, p) = (self.fresh("disk.vmdk"), progress.clone());
        blocking(move || crate::convert::convert(&image, &out, &p)).await
    }

    /// Copies `len` bytes at `offset` of `src` (an OVA member) here, reporting
    /// [`Phase::Preparing`] and stopping when cancelled. Leaves nothing when it fails.
    async fn extract(
        &self,
        src: &Path,
        offset: u64,
        len: u64,
        progress: &Progress,
    ) -> Result<PathBuf> {
        let (src, out, p) = (src.to_owned(), self.fresh("member"), progress.clone());
        blocking(move || {
            let copied = copy_range(&src, offset, len, &out, &p);
            if copied.is_err() {
                crate::remove_partial(&out);
            }
            copied.map(|()| out)
        })
        .await
    }

    /// An OVF or OVA as VCD and vSphere import it: every disk a stream-optimized VMDK (copied
    /// out of the OVA, unpacked and converted here where it isn't one), and the descriptor
    /// retargeted to match. Other files go as they are.
    pub async fn vmware_package(&self, image: &LocalImage, progress: &Progress) -> Result<Package> {
        // A disk baud can't convert is refused before anything is copied.
        if let Some(why) = &image.unconvertible {
            return Err(crate::local(why.clone()));
        }
        let read = image.clone();
        let package = blocking(move || ovf::read(&read)).await?;
        let mut descriptor = package.descriptor;
        let mut files = Vec::new();
        for f in package.files {
            progress.check()?;
            let Some(kind) = f.disk_kind.filter(|k| {
                f.compression.is_some() || *k != ImageKind::Vmdk(VmdkVariant::StreamOptimized)
            }) else {
                files.push(Outgoing {
                    name: f.href,
                    path: f.path,
                    offset: f.offset,
                    len: f.size,
                });
                continue;
            };
            let path = match f.offset {
                0 => f.path,
                at => self.extract(&f.path, at, f.size, progress).await?,
            };
            let input = LocalImage {
                path,
                kind,
                compression: f.compression,
                file_bytes: f.size,
                virtual_bytes: None,
                appliance: None,
                unconvertible: None,
                warnings: Vec::new(),
            };
            let vmdk = self.ensure_stream_optimized(input, progress).await?;
            descriptor = ovf::edit::retarget_file(&descriptor, &f.id, vmdk.file_bytes)?;
            files.push(Outgoing::whole(&f.href, &vmdk));
        }
        Ok(Package { descriptor, files })
    }
}

/// Copies `len` bytes at `offset` of `src` to `out` in [`IO_CHUNK`]s.
fn copy_range(src: &Path, offset: u64, len: u64, out: &Path, progress: &Progress) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut from = std::fs::File::open(src).map_err(|e| crate::io(src, e))?;
    from.seek(SeekFrom::Start(offset))
        .map_err(|e| crate::io(src, e))?;
    let mut from = from.take(len);
    let mut to = std::fs::File::create_new(out).map_err(|e| crate::io(out, e))?;
    let mut buf = vec![0u8; IO_CHUNK];
    let mut done = 0;
    progress.report(Phase::Preparing, 0, Some(len));
    loop {
        progress.check()?;
        let n = from.read(&mut buf).map_err(|e| crate::io(src, e))?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n]).map_err(|e| crate::io(out, e))?;
        done += n as u64;
        progress.report(Phase::Preparing, done, Some(len));
    }
    if done != len {
        return Err(crate::local(format!("{} ends early", src.display())));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
