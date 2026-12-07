//! Reading disk images as the guest sees them, through [`imago`].
//!
//! imago reads raw, qcow2 (v2/v3, zlib-compressed clusters) and VMDK descriptors with flat
//! extents. Other formats are recognized ([`probe`](crate::probe) parses their headers to say
//! what a file is and how big its disk is) but not read: VHD, VHDX and VDI are refused when
//! probed, sparse and stream-optimized VMDKs here, when something needs their contents.

use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use baud_core::{ImageClass, ImageKind, LocalImage, Result, VmdkVariant};
use imago::file::File;
use imago::format::gate::ImplicitOpenGate;
use imago::qcow2::Qcow2;
use imago::raw::Raw;
use imago::vmdk::Vmdk;
use imago::{
    DenyImplicitOpenGate, FormatAccess, FormatDriverBuilder, Mapping, Storage, StorageOpenOptions,
};

pub(crate) mod qcow2;
pub(crate) mod vmdk;

/// The largest disk baud takes: VMware's limit. It also bounds what a conversion allocates.
const MAX_CAPACITY: u64 = 62 << 40;

/// Refuses a disk of `bytes` over [`MAX_CAPACITY`]; `name` is the file that describes it.
pub(crate) fn check_capacity(name: &str, bytes: u64) -> Result<()> {
    if bytes > MAX_CAPACITY {
        return Err(crate::local(format!(
            "{name} describes a disk larger than 62 TiB, the most VMware allows; baud can't take it."
        )));
    }
    Ok(())
}

/// Why baud can't read a disk of `kind` (to convert it), or `None` when it can.
pub(crate) fn unreadable(kind: ImageKind, name: &str) -> Option<String> {
    let what = match kind {
        ImageKind::Raw | ImageKind::Qcow2 | ImageKind::Vmdk(VmdkVariant::Descriptor) => {
            return None;
        }
        ImageKind::Vmdk(VmdkVariant::StreamOptimized) => "a stream-optimized VMDK".into(),
        ImageKind::Vmdk(VmdkVariant::Sparse) => "a sparse VMDK".into(),
        other => format!("a {}", other.label()),
    };
    Some(format!(
        "baud can't convert {what} ({name}); it reads only qcow2, raw and flat VMDK disks. Convert it first with `qemu-img convert -O qcow2 \"{name}\" disk.qcow2`."
    ))
}

/// Opens a raw, qcow2 or flat-extent VMDK image. Compressed files (`.gz`) have to be
/// [unpacked](crate::unpack) first.
pub(crate) fn open(image: &LocalImage) -> Result<Disk> {
    if image.compression.is_some() {
        return Err(crate::probe::compressed_error(&image.path));
    }
    let name = image.file_name();
    if image.kind.class() != ImageClass::Disk {
        return Err(crate::local(format!(
            "{name} is an {}, not a disk image.",
            image.kind.label()
        )));
    }
    if let Some(why) = unreadable(image.kind, &name) {
        return Err(crate::local(why));
    }
    let path = image.path.as_path();
    let failed = |e: io::Error| crate::local(format!("Can't read {name}. {e}"));
    // The image itself is opened here; the gates govern only files it refers to.
    let file = || File::open(StorageOpenOptions::new().filename(path)).map_err(failed);
    let access = match image.kind {
        ImageKind::Raw => FormatAccess::new(
            Raw::builder(file()?)
                .open(DenyImplicitOpenGate::default())
                .map_err(failed)?,
        ),
        // Backing and external data files are refused when probing; deny them here too.
        ImageKind::Qcow2 => FormatAccess::new(
            Qcow2::<File>::builder(file()?)
                .open(DenyImplicitOpenGate::default())
                .map_err(failed)?,
        ),
        // A VMDK descriptor: the other kinds were refused above.
        _ => {
            let gate = BesideGate(path.parent().unwrap_or(Path::new(".")).to_path_buf());
            FormatAccess::new(Vmdk::<File>::builder(file()?).open(gate).map_err(failed)?)
        }
    };
    Ok(Disk { access, name })
}

/// A disk image opened for reading guest sectors, through imago.
pub(crate) struct Disk {
    access: FormatAccess<File>,
    name: String,
}

impl Disk {
    fn failed(&self, e: io::Error) -> baud_core::Error {
        crate::local(format!("Can't read {}. {e}", self.name))
    }

    /// The disk's capacity in bytes.
    pub fn size(&self) -> u64 {
        self.access.size()
    }

    /// Byte ranges that may hold data, in order, not overlapping, adjacent pieces merged.
    /// Everything else reads as zeros. Fails when data is mapped past the end of its file.
    pub fn allocated(&mut self) -> Result<Vec<Range<u64>>> {
        let size = self.size();
        let mut out: Vec<Range<u64>> = Vec::new();
        let mut at = 0;
        while at < size {
            let (mapping, len) = self
                .access
                .get_mapping(at, size - at)
                .map_err(|e| self.failed(e))?;
            if len == 0 {
                break;
            }
            if let Mapping::Raw {
                storage, offset, ..
            } = mapping
                && offset.saturating_add(len) > storage.size().map_err(|e| self.failed(e))?
            {
                return Err(crate::local(format!(
                    "{} is shorter than its own tables say: it looks truncated (an incomplete download or copy?).",
                    self.name
                )));
            }
            let hole = matches!(mapping, Mapping::Zero { .. } | Mapping::Eof { .. });
            if !hole {
                match out.last_mut() {
                    Some(last) if last.end == at => last.end = at + len,
                    _ => out.push(at..at + len),
                }
            }
            at += len;
        }
        Ok(out)
    }

    /// Fills `buf` from guest offset `offset`; past the end reads zeros.
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let inside = self.size().saturating_sub(offset).min(buf.len() as u64) as usize;
        let (head, tail) = buf.split_at_mut(inside);
        if !head.is_empty() {
            self.access
                .read(&mut *head, offset)
                .map_err(|e| self.failed(e))?;
        }
        tail.fill(0);
        Ok(())
    }
}

/// Lets a VMDK descriptor open its extent files only from its own folder, and nothing else.
struct BesideGate(PathBuf);

impl ImplicitOpenGate<File> for BesideGate {
    fn open_format<F: FormatDriverBuilder<File>>(
        &mut self,
        builder: F,
    ) -> io::Result<FormatAccess<File>> {
        DenyImplicitOpenGate::default().open_format(builder)
    }

    fn open_storage(&mut self, options: StorageOpenOptions) -> io::Result<File> {
        let path = options.get_filename().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "an extent without a file name",
            )
        })?;
        let folder = std::fs::canonicalize(&self.0)?;
        if std::fs::canonicalize(path)?.parent() != Some(folder.as_path()) {
            let message = format!(
                "{} isn't next to the descriptor; keep all of the disk's files in one folder",
                path.display()
            );
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
        }
        File::open(options)
    }
}

/// What a format module learned from a file's headers.
#[derive(Debug)]
pub(crate) struct Info {
    pub kind: ImageKind,
    pub virtual_bytes: u64,
    pub warnings: Vec<String>,
}

impl Info {
    pub fn new(kind: ImageKind, virtual_bytes: u64) -> Self {
        Self {
            kind,
            virtual_bytes,
            warnings: Vec::new(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
