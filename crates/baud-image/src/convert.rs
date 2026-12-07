//! Writing a disk image as a stream-optimized VMDK.
//!
//! It follows VMware's Virtual Disk Format 5.0 ("Stream-Optimized
//! Compressed Sparse Extents"), which vSphere's `HttpNfcLease` and VCD's OVF upload both
//! require and check strictly:
//!
//! ```text
//! header (version 3, flags 0x30001, gdOffset = GD_AT_END) | descriptor | pad to sector 128
//! grain marker (LBA, size) + zlib data, padded to a sector   … in LBA order, zero grains left out
//! GT marker + grain table (after the grains it covers; empty tables left out, as VMware does)
//! GD marker + grain directory | footer marker + footer (header copy with gdOffset) | EOS
//! ```
//!
//! Grains are compressed on several threads, a batch at a time, so memory stays bounded.

use std::fs::File;
use std::hash::BuildHasher;
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::path::Path;

use baud_core::tuning::IO_CHUNK;
use baud_core::{ImageClass, ImageKind, LocalImage, Phase, Progress, Result, VmdkVariant};

use crate::Meter;
use crate::disk::vmdk::{
    COMPRESS_DEFLATE, FLAG_COMPRESSED, FLAG_MARKERS, FLAG_NEWLINE_TEST, GD_AT_END, SparseHeader,
};
use crate::disk::{self, Disk};

/// Writes `image` (any disk kind) to `out` as a stream-optimized VMDK (what OVF packages carry:
/// VCD and vSphere import it, Proxmox's `qemu-img` reads it), reporting
/// [`baud_core::Phase::Converting`] with bytes of the source's allocated data (all of it, for a
/// raw source), and checking `progress` for cancellation. Removes `out` when it fails. Returns
/// what it wrote.
///
/// The image must be uncompressed: [`crate::unpack`] a gzip-compressed one first.
pub fn convert(image: &LocalImage, out: &Path, progress: &Progress) -> Result<LocalImage> {
    if image.kind.class() != ImageClass::Disk {
        return Err(crate::local(format!(
            "{} is an {}, not a disk image, so it can't be converted.",
            image.file_name(),
            image.kind.label()
        )));
    }
    if out == image.path {
        return Err(crate::local(format!(
            "Converting {} would overwrite it; pick another file.",
            image.file_name()
        )));
    }
    let mut disk = disk::open(image)?;
    disk::check_capacity(&image.file_name(), disk.size())?;
    let written = write_stream(&mut disk, out, progress).and_then(|capacity| {
        let file_bytes = std::fs::metadata(out).map_err(|e| crate::io(out, e))?.len();
        Ok(LocalImage {
            path: out.to_owned(),
            kind: ImageKind::Vmdk(VmdkVariant::StreamOptimized),
            compression: None,
            file_bytes,
            virtual_bytes: Some(capacity * 512),
            appliance: None,
            unconvertible: None,
            warnings: Vec::new(),
        })
    });
    if written.is_err() {
        crate::remove_partial(out);
    }
    written
}

/// Whether `image` already is a stream-optimized VMDK, so it can be sent as it is.
pub(crate) fn is_stream_optimized(image: &LocalImage) -> bool {
    image.compression.is_none() && image.kind == ImageKind::Vmdk(VmdkVariant::StreamOptimized)
}

const GRAIN_SECTORS: u64 = 128;
const GRAIN: u64 = GRAIN_SECTORS * 512;
const GTES: u64 = 512;
/// Sectors one grain table takes.
const GT_SECTORS: u64 = GTES * 4 / 512;
const MARKER_GT: u32 = 1;
const MARKER_GD: u32 = 2;
const MARKER_FOOTER: u32 = 3;

/// The grains that hold allocated data, with how many allocated bytes each covers.
fn grains(ranges: &[Range<u64>]) -> impl Iterator<Item = (u64, u64)> + '_ {
    ranges.iter().flat_map(|r| {
        (r.start / GRAIN..=(r.end - 1) / GRAIN).map(move |g| {
            let (s, e) = (g * GRAIN, (g + 1) * GRAIN);
            (g, e.min(r.end) - s.max(r.start))
        })
    })
}

/// Writes sectors in order, tracking the position.
struct Out {
    w: BufWriter<File>,
    sector: u64,
}

impl Out {
    fn write(&mut self, data: &[u8], out: &Path) -> Result<()> {
        self.w.write_all(data).map_err(|e| crate::io(out, e))?;
        let pad = data.len().next_multiple_of(512) - data.len();
        self.w
            .write_all(&[0; 512][..pad])
            .map_err(|e| crate::io(out, e))?;
        self.sector += data.len().div_ceil(512) as u64;
        Ok(())
    }

    /// A metadata marker: `sectors` of `kind` follow it.
    fn marker(&mut self, sectors: u64, kind: u32, out: &Path) -> Result<()> {
        let mut m = [0u8; 512];
        m[..8].copy_from_slice(&sectors.to_le_bytes());
        m[12..16].copy_from_slice(&kind.to_le_bytes());
        self.write(&m, out)
    }
}

/// Returns the capacity written, in sectors.
fn write_stream(disk: &mut Disk, out: &Path, progress: &Progress) -> Result<u64> {
    let size = disk.size();
    if size == 0 {
        return Err(crate::local(
            "The disk is empty (0 bytes), so there's nothing to convert.",
        ));
    }
    let capacity = size.div_ceil(512);
    let gt_count = capacity.div_ceil(GRAIN_SECTORS).div_ceil(GTES);
    let name = out
        .file_name()
        .map(|n| n.to_string_lossy().replace('"', "_"))
        .unwrap_or_default();
    let descriptor = descriptor(&name, capacity);
    let desc_sectors = descriptor.len().div_ceil(512) as u64;
    let mut header = SparseHeader {
        version: 3,
        flags: FLAG_NEWLINE_TEST | FLAG_COMPRESSED | FLAG_MARKERS,
        capacity,
        grain: GRAIN_SECTORS,
        desc_offset: 1,
        desc_size: desc_sectors,
        gtes_per_gt: GTES as u32,
        rgd_offset: 0,
        gd_offset: GD_AT_END,
        overhead: (1 + desc_sectors).next_multiple_of(GRAIN_SECTORS),
        compress: COMPRESS_DEFLATE,
    };

    let ranges = disk.allocated()?;
    let total = ranges.iter().map(|r| r.end - r.start).sum();
    let meter = Meter::new(progress.clone(), Phase::Converting, Some(total));
    let file = File::create(out).map_err(|e| crate::io(out, e))?;
    let mut w = Out {
        w: BufWriter::with_capacity(IO_CHUNK, file),
        sector: 0,
    };
    w.write(&header.write(), out)?;
    w.write(descriptor.as_bytes(), out)?;
    let pad = (header.overhead - w.sector) as usize * 512;
    w.write(&vec![0; pad], out)?;

    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 8);
    let batch_len = 32 * threads;
    let mut gd = vec![0u32; gt_count as usize];
    let mut gt: Option<(u64, Vec<u32>)> = None;
    let mut todo = grains(&ranges).peekable();
    loop {
        progress.check()?;
        // The next batch of grains, joining ones two ranges share.
        let mut batch: Vec<(u64, u64)> = Vec::with_capacity(batch_len);
        while let Some(&(g, bytes)) = todo.peek() {
            let full = batch.len() == batch_len;
            match batch.last_mut() {
                Some(last) if last.0 == g => last.1 += bytes,
                _ if full => break,
                _ => batch.push((g, bytes)),
            }
            todo.next();
        }
        if batch.is_empty() {
            break;
        }
        let mut data = Vec::with_capacity(batch.len());
        for &(g, _) in &batch {
            let mut buf = vec![0u8; GRAIN as usize];
            disk.read_at(g * GRAIN, &mut buf)?;
            data.push(buf.iter().any(|&b| b != 0).then_some(buf));
        }
        let compressed = compress_all(data, threads)
            .map_err(|e| crate::local(format!("Compressing the disk failed. {e}")))?;
        for (&(g, bytes), z) in batch.iter().zip(compressed) {
            if let Some(z) = z {
                let index = g / GTES;
                if gt.as_ref().is_some_and(|(i, _)| *i != index) {
                    flush_gt(&mut w, gt.take().expect("checked"), &mut gd, out)?;
                }
                let table = &mut gt.get_or_insert_with(|| (index, vec![0; GTES as usize])).1;
                table[(g % GTES) as usize] = u32::try_from(w.sector).map_err(|_| crate::local("The converted disk would be larger than a VMDK can hold (2 TB of compressed data)."))?;
                let mut grain = Vec::with_capacity(12 + z.len());
                grain.extend_from_slice(&(g * GRAIN_SECTORS).to_le_bytes());
                grain.extend_from_slice(&(z.len() as u32).to_le_bytes());
                grain.extend_from_slice(&z);
                w.write(&grain, out)?;
            }
            meter.add(bytes);
            progress.check()?;
        }
    }
    if let Some(t) = gt.take() {
        flush_gt(&mut w, t, &mut gd, out)?;
    }
    let gd_sectors = (gt_count * 4).div_ceil(512);
    w.marker(gd_sectors, MARKER_GD, out)?;
    header.gd_offset = w.sector;
    let raw: Vec<u8> = gd.iter().flat_map(|e| e.to_le_bytes()).collect();
    w.write(&raw, out)?;
    w.marker(1, MARKER_FOOTER, out)?;
    w.write(&header.write(), out)?;
    w.write(&[0; 512], out)?;
    let file =
        w.w.into_inner()
            .map_err(|e| crate::io(out, e.into_error()))?;
    file.sync_all().map_err(|e| crate::io(out, e))?;
    Ok(capacity)
}

/// Writes a grain table (its marker first) and points the directory at it.
fn flush_gt(
    w: &mut Out,
    (index, table): (u64, Vec<u32>),
    gd: &mut [u32],
    out: &Path,
) -> Result<()> {
    w.marker(GT_SECTORS, MARKER_GT, out)?;
    gd[index as usize] = u32::try_from(w.sector)
        .map_err(|_| crate::local("The converted disk would be larger than a VMDK can hold."))?;
    let raw: Vec<u8> = table.iter().flat_map(|e| e.to_le_bytes()).collect();
    w.write(&raw, out)
}

/// Compresses each grain (zlib, as VMDK grains are), `None` staying `None`, on `threads`
/// threads; results come back in order.
fn compress_all(
    grains: Vec<Option<Vec<u8>>>,
    threads: usize,
) -> std::io::Result<Vec<Option<Vec<u8>>>> {
    let per = grains.len().div_ceil(threads).max(1);
    std::thread::scope(|s| {
        let handles: Vec<_> = grains
            .chunks(per)
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|g| g.as_deref().map(zlib).transpose())
                        .collect::<std::io::Result<Vec<_>>>()
                })
            })
            .collect();
        let mut out = Vec::with_capacity(grains.len());
        for h in handles {
            out.extend(
                h.join()
                    .map_err(|_| std::io::Error::other("a compression thread panicked"))??,
            );
        }
        Ok(out)
    })
}

fn zlib(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut z = flate2::write::ZlibEncoder::new(
        Vec::with_capacity(data.len() / 2),
        flate2::Compression::default(),
    );
    z.write_all(data)?;
    z.finish()
}

/// The embedded descriptor: VMware's stream-optimized layout, an LSI Logic adapter (what the
/// OVF's SCSI controller is) and BIOS geometry.
fn descriptor(name: &str, capacity: u64) -> String {
    // Each `RandomState` is keyed afresh: unique ids, nothing secret.
    let id = || std::collections::hash_map::RandomState::new().hash_one(());
    let (a, b) = (id(), id());
    let cid = a as u32 & 0x7fff_ffff;
    let long = format!("{a:016x}{b:016x}");
    let cylinders = (capacity / (255 * 63)).clamp(1, 65535);
    format!(
        "# Disk DescriptorFile\nversion=1\nencoding=\"UTF-8\"\nCID={cid:08x}\nparentCID=ffffffff\ncreateType=\"streamOptimized\"\n\n\
         # Extent description\nRW {capacity} SPARSE \"{name}\"\n\n\
         # The Disk Data Base\n#DDB\n\n\
         ddb.adapterType = \"lsilogic\"\nddb.geometry.cylinders = \"{cylinders}\"\nddb.geometry.heads = \"255\"\nddb.geometry.sectors = \"63\"\n\
         ddb.longContentID = \"{long}\"\nddb.virtualHWVersion = \"4\"\n"
    )
}

#[cfg(test)]
mod tests;
