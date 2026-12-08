//! What a local file is, from its content: a few header reads per format, so it's fast on
//! any size of file.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use baud_core::tuning::IO_CHUNK;
use baud_core::{
    Compression, ImageClass, ImageKind, LocalImage, Phase, Progress, Result, VmdkVariant,
};

use crate::disk::{self, Info};
use crate::util::{Src, be64, le16, le32};

/// How much of the start of a file the checks look at: enough for ISO 9660 and UDF
/// descriptors (from 32 KiB) and every disk header.
const HEAD: usize = 64 << 10;

/// Reads the file's headers (and an OVF's descriptor, an OVA's member list) and says what it
/// is. Fails with a message the user can act on when it's none of the supported kinds, or a
/// kind baud can't use on its own (a differencing disk, an encrypted one).
pub fn probe(path: &Path) -> Result<LocalImage> {
    if std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(crate::local(format!(
            "{} is a folder; pick the image file inside it.",
            path.display()
        )));
    }
    let src = Src::open(path)?;
    let name = src
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if src.len == 0 {
        return Err(crate::local(format!("{name} is empty.")));
    }
    let mut buf = vec![0; HEAD];
    let n = src.read_upto(0, &mut buf)?;
    let head = &buf[..n];
    let mut image = LocalImage {
        path: path.to_owned(),
        kind: ImageKind::Raw,
        compression: None,
        file_bytes: src.len,
        virtual_bytes: None,
        appliance: None,
        unconvertible: None,
        warnings: Vec::new(),
    };

    if head.starts_with(GZIP) {
        let inner = gunzip_head(&src)?;
        // Only one gzip layer is unpacked: anything packed inside it would reach the server as is.
        let what = packed(&inner).or(inner.starts_with(GZIP).then_some("gzip-compressed"));
        if let Some(what) = what {
            return Err(crate::local(format!(
                "{name} holds a file that is {what}; unpack it fully first and pick the image inside."
            )));
        }
        let (kind, size) = sniff(&inner);
        image.compression = Some(Compression::Gzip);
        image.kind = kind;
        image.virtual_bytes = size;
        image.unconvertible = unconvertible(kind, &name);
        image.warnings.push("It's gzip-compressed: baud unpacks it first, which needs free disk space for the whole image.".into());
        return Ok(image);
    }
    if let Some(what) = packed(head) {
        return Err(crate::local(format!(
            "{name} is {what}; unpack it first and pick the image inside. baud unpacks only gzip (.gz) itself."
        )));
    }

    if let Some(size) = iso_size(head) {
        image.kind = ImageKind::Iso;
        image.virtual_bytes = Some(if size == 0 { src.len } else { size });
        return Ok(image);
    }
    if crate::tar::is_header(head) {
        image.kind = ImageKind::Ova;
        return appliance(image);
    }
    if is_ovf(head) {
        image.kind = ImageKind::Ovf;
        return appliance(image);
    }
    let info = if head.starts_with(disk::vmdk::MAGIC) {
        disk::vmdk::sparse_info(&src)?
    } else if head.starts_with(b"COWD") {
        return Err(crate::local(format!(
            "{name} is an old ESX 2 sparse VMDK. Convert it with `vmkfstools -i` or `qemu-img convert -O vmdk` first."
        )));
    } else if head.starts_with(disk::vmdk::DESCRIPTOR_START) {
        disk::vmdk::descriptor_info(&src)?
    } else if head.starts_with(b"QFI") {
        disk::qcow2::info(&src)?
    } else if let Some(kind) = unreadable(head).or(
        if src.len >= 1024 && src.read_vec(src.len - 512, 8)? == VHD_COOKIE {
            Some(ImageKind::Vhd)
        } else {
            None
        },
    ) {
        return Err(crate::local(format!(
            "{name} is a {}, which baud doesn't read. Convert it to qcow2 first: `qemu-img convert -O qcow2 \"{name}\" disk.qcow2`.",
            kind.label()
        )));
    } else {
        raw(&src, head, &name)?
    };
    disk::check_capacity(&name, info.virtual_bytes)?;
    image.kind = info.kind;
    image.virtual_bytes = Some(info.virtual_bytes);
    image.unconvertible = unconvertible(info.kind, &name);
    image.warnings = info.warnings;
    if image.kind == ImageKind::Qcow2 {
        // Walks its tables, refusing a truncated file before any job starts.
        disk::open(&image)?.allocated()?;
    }
    Ok(image)
}

/// Fills an OVF or OVA's appliance from its descriptor.
fn appliance(mut image: LocalImage) -> Result<LocalImage> {
    let package = crate::ovf::read(&image)?;
    for d in &package.disks {
        disk::check_capacity(&image.file_name(), d.capacity_bytes)?;
    }
    // The disks it gets at its default size, where its hardware names them.
    let at_default = (package.appliance.hardware(None))
        .map(|h| h.disk_bytes.iter().sum::<u64>())
        .filter(|b| *b > 0);
    let all = package.disks.iter().map(|d| d.capacity_bytes).sum();
    image.virtual_bytes = Some(at_default.unwrap_or(all));
    image.unconvertible = package.files.iter().find_map(|f| {
        let why = unconvertible(f.disk_kind?, &f.href)?;
        Some(format!("In {}, {why}", image.file_name()))
    });
    match package.appliance.vms.len() {
        1 => {}
        0 => {
            return Err(crate::local(format!(
                "{} describes no VM.",
                image.file_name()
            )));
        }
        n => {
            return Err(crate::local(format!(
                "{} describes {n} VMs; baud makes one VM from a package. Export each VM on its own.",
                image.file_name()
            )));
        }
    }
    image.appliance = Some(package.appliance);
    Ok(image)
}

/// Why a disk of `kind` can't go to VCD or vSphere, which take only stream-optimized VMDKs:
/// baud can't read it to convert it.
fn unconvertible(kind: ImageKind, name: &str) -> Option<String> {
    if kind.class() != ImageClass::Disk || kind == ImageKind::Vmdk(VmdkVariant::StreamOptimized) {
        return None;
    }
    disk::unreadable(kind, name)
}

/// A raw disk: it has a boot sector or partition table, or at least the size of one.
fn raw(src: &Src, head: &[u8], name: &str) -> Result<Info> {
    let mbr = head.len() >= 512 && head[510..512] == [0x55, 0xaa];
    let gpt = head.get(512..520) == Some(b"EFI PART") || head.get(4096..4104) == Some(b"EFI PART");
    let text = !head[..head.len().min(4096)].contains(&0)
        && std::str::from_utf8(&head[..head.len().min(4096)]).is_ok();
    let mut info = Info::new(ImageKind::Raw, src.len);
    if mbr || gpt {
        return Ok(info);
    }
    if src.len.is_multiple_of(512) && !text {
        info.warnings.push("It has no partition table or boot sector, so it may not boot. Check that it's a whole-disk image.".into());
        return Ok(info);
    }
    Err(crate::local(format!(
        "{name} isn't an image baud recognizes. It takes ISO, OVA and OVF, and VMDK, QCOW2 and raw disk images (also gzip-compressed); {}",
        if text {
            "this looks like a text file."
        } else {
            "a raw disk's size is a multiple of 512 bytes, and this one's isn't."
        }
    )))
}

/// The ISO 9660 volume size (0 when it can't tell, as for UDF), if `head` is an optical disc.
fn iso_size(head: &[u8]) -> Option<u64> {
    let descriptor = |i: usize| head.get(0x8000 + i * 2048..0x8000 + (i + 1) * 2048);
    if head.get(0x8001..0x8006) == Some(b"CD001") {
        let size = (0..16)
            .map_while(descriptor)
            .take_while(|d| &d[1..6] == b"CD001")
            .find(|d| d[0] == 1)
            .map(|d| le32(d, 80) as u64 * le16(d, 128) as u64)
            .unwrap_or(0);
        return Some(size);
    }
    let udf = (0..16)
        .map_while(descriptor)
        .any(|d| matches!(&d[1..6], b"NSR02" | b"NSR03"))
        && (0..16).map_while(descriptor).any(|d| &d[1..6] == b"BEA01");
    udf.then_some(0)
}

/// Whether the text starts with an XML `Envelope` element (any prefix).
fn is_ovf(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if !text.starts_with('<') {
        return false;
    }
    let mut reader = quick_xml::Reader::from_str(text);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e) | quick_xml::events::Event::Empty(e)) => {
                return e.local_name().as_ref() == b"Envelope";
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => return false,
            Ok(_) => {}
        }
    }
}

const GZIP: &[u8] = &[0x1f, 0x8b, 0x08];

/// What a compressed file or archive baud doesn't unpack is, by its first bytes.
fn packed(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\xfd7zXZ\0") {
        Some("xz-compressed")
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Some("zstd-compressed")
    } else if head.len() >= 4 && head.starts_with(b"BZh") && (b'1'..=b'9').contains(&head[3]) {
        Some("bzip2-compressed")
    } else if head.starts_with(b"PK\x03\x04") {
        Some("a zip archive")
    } else if head.starts_with(b"7z\xbc\xaf\x27\x1c") {
        Some("a 7-Zip archive")
    } else if head.starts_with(b"Rar!\x1a\x07") {
        Some("a RAR archive")
    } else {
        None
    }
}

/// The first decompressed bytes of a gzip file.
fn gunzip_head(src: &Src) -> Result<Vec<u8>> {
    let file = File::open(&src.path).map_err(|e| crate::io(&src.path, e))?;
    let mut out = Vec::with_capacity(HEAD);
    flate2::read::MultiGzDecoder::new(std::io::BufReader::new(file))
        .take(HEAD as u64)
        .read_to_end(&mut out)
        .map_err(|e| src.bad(format!("its gzip data can't be read ({e})")))?;
    Ok(out)
}

/// What the first bytes of an image say it is, without the rest of the file: for compressed
/// files, where only the start is cheap to read. A fixed VHD (footer at the end) shows as raw.
pub(crate) fn sniff(head: &[u8]) -> (ImageKind, Option<u64>) {
    if let Some(size) = iso_size(head) {
        return (ImageKind::Iso, (size > 0).then_some(size));
    }
    if crate::tar::is_header(head) {
        return (ImageKind::Ova, None);
    }
    if is_ovf(head) {
        return (ImageKind::Ovf, None);
    }
    if let Some(h) = disk::vmdk::SparseHeader::parse(head) {
        let v = if h.compressed() {
            VmdkVariant::StreamOptimized
        } else {
            VmdkVariant::Sparse
        };
        return (ImageKind::Vmdk(v), h.capacity.checked_mul(512));
    }
    if head.starts_with(disk::qcow2::MAGIC) && head.len() >= 32 {
        return (ImageKind::Qcow2, Some(be64(head, 24)));
    }
    if let Some(kind) = unreadable(head) {
        return (kind, None);
    }
    (ImageKind::Raw, None)
}

const VHD_COOKIE: &[u8; 8] = b"conectix";

/// Formats recognized only to refuse them by name: VHDX, VDI, and a dynamic VHD (its footer
/// copy at the start; a fixed VHD has it only at the end).
fn unreadable(head: &[u8]) -> Option<ImageKind> {
    if head.starts_with(b"vhdxfile") {
        Some(ImageKind::Vhdx)
    } else if head.len() >= 0x48 && le32(head, 0x40) == 0xbeda_107f {
        Some(ImageKind::Vdi)
    } else if head.starts_with(VHD_COOKIE) {
        Some(ImageKind::Vhd)
    } else {
        None
    }
}

/// The error for reading a gzip-compressed file as if it weren't.
pub(crate) fn compressed_error(path: &Path) -> baud_core::Error {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::local(format!("{name} is gzip-compressed; unpack it first."))
}

/// Counts the compressed bytes the decoder has read, for progress.
struct Counting<R> {
    inner: R,
    read: u64,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}

/// Unpacks a gzip-compressed image into `dir` (as its name without `.gz`; never over an
/// existing file) and probes the result, reporting [`Phase::Preparing`] with compressed bytes
/// read of the file's size. Runs of zeros become holes, so raw images stay sparse. Removes the
/// output when it fails or is cancelled. An uncompressed image comes back as it is.
pub fn unpack(image: &LocalImage, dir: &Path, progress: &Progress) -> Result<LocalImage> {
    if image.compression.is_none() {
        return Ok(image.clone());
    }
    let file = File::open(&image.path).map_err(|e| crate::io(&image.path, e))?;
    let total = file
        .metadata()
        .map_err(|e| crate::io(&image.path, e))?
        .len();
    let mut gz = flate2::read::MultiGzDecoder::new(Counting {
        inner: std::io::BufReader::with_capacity(IO_CHUNK, file),
        read: 0,
    });
    let mut chunk = vec![0u8; IO_CHUNK];
    let bad = |e: std::io::Error| {
        crate::local(format!(
            "{}: its gzip data can't be read ({e}).",
            image.file_name()
        ))
    };
    let mut n = fill(&mut gz, &mut chunk).map_err(bad)?;
    let out = dir.join(unpacked_name(image, gz.header().and_then(|h| h.filename())));
    if out == image.path {
        return Err(crate::local(format!(
            "Unpacking {} would overwrite it; pick another folder.",
            image.file_name()
        )));
    }
    let mut created = false;
    let result = (|| -> Result<()> {
        let mut f = File::create_new(&out).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => crate::local(format!(
                "{} already exists; remove it or unpack somewhere else.",
                out.display()
            )),
            _ => crate::io(&out, e),
        })?;
        created = true;
        let mut pos = 0u64;
        while n > 0 {
            progress.check()?;
            if chunk[..n].iter().all(|&b| b == 0) {
                f.seek(SeekFrom::Current(n as i64))
                    .map_err(|e| crate::io(&out, e))?;
            } else {
                f.write_all(&chunk[..n]).map_err(|e| crate::io(&out, e))?;
            }
            pos += n as u64;
            progress.report(Phase::Preparing, gz.get_ref().read, Some(total));
            n = fill(&mut gz, &mut chunk).map_err(bad)?;
        }
        f.set_len(pos).map_err(|e| crate::io(&out, e))?;
        f.sync_all().map_err(|e| crate::io(&out, e))?;
        Ok(())
    })()
    .and_then(|()| probe(&out));
    if result.is_err() && created {
        crate::remove_partial(&out);
    }
    result
}

/// Reads until `buf` is full or the input ends.
fn fill(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// `disk.img.gz` → `disk.img`; else the name gzip recorded; else the name plus `.img`.
fn unpacked_name(image: &LocalImage, recorded: Option<&[u8]>) -> PathBuf {
    let name = image.file_name();
    let lower = name.to_ascii_lowercase();
    if let Some(stem) = [".gz", ".gzip"]
        .iter()
        .find_map(|s| lower.strip_suffix(s))
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(&name[..stem.len()]);
    }
    if lower.ends_with(".tgz") {
        return PathBuf::from(format!("{}.tar", &name[..name.len() - 4]));
    }
    let recorded = recorded
        .map(|r| String::from_utf8_lossy(r).into_owned())
        .unwrap_or_default();
    match Path::new(&recorded).file_name() {
        Some(n) if !n.is_empty() => PathBuf::from(n),
        _ => PathBuf::from(format!("{name}.img")),
    }
}

#[cfg(test)]
mod tests;
