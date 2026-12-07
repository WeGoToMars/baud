//! VMware VMDK headers: hosted sparse extents (`KDMV`), stream-optimized ones (the same with
//! compressed grains and the directory at the end), and text descriptors naming extent files.
//! [`probe`](crate::probe) reads them to tell the variants apart; the stream-optimized writer
//! uses [`SparseHeader`]. Reading a disk's contents is [`imago`]'s (see [`super::open`]).

use std::path::Path;

use baud_core::{ImageKind, Result, VmdkVariant};

use super::Info;
use crate::util::{Src, le16, le32, le64};

pub(crate) const MAGIC: &[u8; 4] = b"KDMV";
pub(crate) const DESCRIPTOR_START: &[u8] = b"# Disk DescriptorFile";
pub(crate) const GD_AT_END: u64 = u64::MAX;
pub(crate) const FLAG_NEWLINE_TEST: u32 = 1;
pub(crate) const FLAG_COMPRESSED: u32 = 1 << 16;
pub(crate) const FLAG_MARKERS: u32 = 1 << 17;
pub(crate) const COMPRESS_DEFLATE: u16 = 1;
/// The largest descriptor file baud reads; real ones are under a kilobyte.
const MAX_DESCRIPTOR: u64 = 64 << 10;

/// The 512-byte header of a sparse extent (`SparseExtentHeader` in VMware's spec).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SparseHeader {
    pub version: u32,
    pub flags: u32,
    /// Sectors.
    pub capacity: u64,
    /// Sectors per grain.
    pub grain: u64,
    pub desc_offset: u64,
    pub desc_size: u64,
    pub gtes_per_gt: u32,
    pub rgd_offset: u64,
    pub gd_offset: u64,
    pub overhead: u64,
    pub compress: u16,
}

impl SparseHeader {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < 512 || &b[..4] != MAGIC {
            return None;
        }
        Some(Self {
            version: le32(b, 4),
            flags: le32(b, 8),
            capacity: le64(b, 12),
            grain: le64(b, 20),
            desc_offset: le64(b, 28),
            desc_size: le64(b, 36),
            gtes_per_gt: le32(b, 44),
            rgd_offset: le64(b, 48),
            gd_offset: le64(b, 56),
            overhead: le64(b, 64),
            compress: le16(b, 77),
        })
    }

    pub fn write(&self) -> [u8; 512] {
        let mut b = [0u8; 512];
        b[..4].copy_from_slice(MAGIC);
        b[4..8].copy_from_slice(&self.version.to_le_bytes());
        b[8..12].copy_from_slice(&self.flags.to_le_bytes());
        b[12..20].copy_from_slice(&self.capacity.to_le_bytes());
        b[20..28].copy_from_slice(&self.grain.to_le_bytes());
        b[28..36].copy_from_slice(&self.desc_offset.to_le_bytes());
        b[36..44].copy_from_slice(&self.desc_size.to_le_bytes());
        b[44..48].copy_from_slice(&self.gtes_per_gt.to_le_bytes());
        b[48..56].copy_from_slice(&self.rgd_offset.to_le_bytes());
        b[56..64].copy_from_slice(&self.gd_offset.to_le_bytes());
        b[64..72].copy_from_slice(&self.overhead.to_le_bytes());
        // uncleanShutdown = 0, then the newline-detection characters.
        b[73..77].copy_from_slice(b"\n \r\n");
        b[77..79].copy_from_slice(&self.compress.to_le_bytes());
        b
    }

    pub fn compressed(&self) -> bool {
        self.flags & FLAG_COMPRESSED != 0
    }
}

/// What a descriptor says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Descriptor {
    pub create_type: String,
    pub parent_cid: Option<String>,
    pub extents: Vec<Extent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Extent {
    pub sectors: u64,
    /// Upper case: FLAT, SPARSE, ZERO, VMFS, VMFSSPARSE…
    pub kind: String,
    pub file: Option<String>,
    /// Sectors into the file, for FLAT extents.
    pub offset: u64,
}

impl Descriptor {
    pub fn parse(text: &str) -> Self {
        let mut d = Self::default();
        for line in text.lines().map(str::trim) {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if let Some(e) = parse_extent(line) {
                d.extents.push(e);
            } else if let Some((k, v)) = line.split_once('=') {
                let v = v.trim().trim_matches('"').to_owned();
                match k.trim() {
                    "createType" => d.create_type = v,
                    "parentCID" if !v.eq_ignore_ascii_case("ffffffff") => d.parent_cid = Some(v),
                    _ => {}
                }
            }
        }
        d
    }

    /// Refuses delta disks and device-backed ones, which can't be read on their own.
    fn check(&self, name: &str) -> Result<()> {
        if self.parent_cid.is_some()
            || self
                .extents
                .iter()
                .any(|e| matches!(e.kind.as_str(), "VMFSSPARSE" | "SESPARSE"))
        {
            return Err(crate::local(format!(
                "{name} is a snapshot (delta) disk that only holds changes to its parent. Consolidate the VM's snapshots, or export the VM, and pick the result."
            )));
        }
        let ct = self.create_type.to_ascii_lowercase();
        if matches!(
            ct.as_str(),
            "fulldevice"
                | "partitioneddevice"
                | "vmfsraw"
                | "vmfsrdm"
                | "vmfsrawdevicemap"
                | "vmfspassthroughrawdevicemap"
        ) || self
            .extents
            .iter()
            .any(|e| matches!(e.kind.as_str(), "VMFSRAW" | "VMFSRDM"))
        {
            return Err(crate::local(format!(
                "{name} points at a physical disk ({}), not at disk image files, so there's nothing to upload.",
                self.create_type
            )));
        }
        if let Some(e) = self
            .extents
            .iter()
            .find(|e| !matches!(e.kind.as_str(), "FLAT" | "VMFS" | "SPARSE" | "ZERO"))
        {
            return Err(crate::local(format!(
                "{name} has a {} extent, which baud can't read.",
                e.kind
            )));
        }
        Ok(())
    }
}

fn parse_extent(line: &str) -> Option<Extent> {
    let (access, rest) = line.split_once(char::is_whitespace)?;
    if !matches!(access, "RW" | "RDONLY" | "NOACCESS") {
        return None;
    }
    let mut it = rest.trim_start().splitn(2, char::is_whitespace);
    let sectors = it.next()?.parse().ok()?;
    let rest = it.next()?.trim_start();
    let (kind, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let rest = rest.trim();
    let (file, offset) = match rest.strip_prefix('"') {
        Some(r) => {
            let (f, tail) = r.split_once('"')?;
            (
                Some(f.to_owned()),
                tail.split_whitespace()
                    .next()
                    .and_then(|o| o.parse().ok())
                    .unwrap_or(0),
            )
        }
        None => (None, 0),
    };
    Some(Extent {
        sectors,
        kind: kind.to_ascii_uppercase(),
        file,
        offset,
    })
}

/// Sectors in bytes, refusing counts too large for that.
fn bytes(src: &Src, sectors: u64) -> Result<u64> {
    sectors
        .checked_mul(512)
        .ok_or_else(|| src.bad("a size or offset in it is out of range"))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The descriptor embedded in a sparse extent, if it has one.
fn embedded_descriptor(src: &Src, h: &SparseHeader) -> Result<Option<Descriptor>> {
    if h.desc_offset == 0 || h.desc_size == 0 {
        return Ok(None);
    }
    let raw = src.read_vec(
        bytes(src, h.desc_offset)?,
        h.desc_size.saturating_mul(512).min(MAX_DESCRIPTOR) as usize,
    )?;
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    Ok(Some(Descriptor::parse(&String::from_utf8_lossy(
        &raw[..end],
    ))))
}

/// Reads and checks a sparse extent's header, using the footer's copy when the grain
/// directory is at the end (stream-optimized files).
fn sparse_header(src: &Src) -> Result<SparseHeader> {
    let mut h =
        SparseHeader::parse(&src.read_vec(0, 512)?).ok_or_else(|| src.bad("no VMDK signature"))?;
    if h.grain == 0
        || !h.grain.is_power_of_two()
        || h.grain > 2048
        || h.gtes_per_gt == 0
        || h.gtes_per_gt > 65536
    {
        return Err(src.bad("its grain size or grain table size is out of range"));
    }
    if h.compressed() && h.compress != COMPRESS_DEFLATE {
        return Err(crate::local(format!(
            "{} uses a VMDK compression baud doesn't know ({}).",
            file_name(&src.path),
            h.compress
        )));
    }
    if h.gd_offset == GD_AT_END {
        let footer = if src.len >= 1536 {
            SparseHeader::parse(&src.read_vec(src.len - 1024, 512)?)
        } else {
            None
        };
        match footer {
            Some(f) if f.gd_offset != GD_AT_END => h.gd_offset = f.gd_offset,
            _ => {
                return Err(crate::local(format!(
                    "{} is incomplete. Export or download it again.",
                    file_name(&src.path)
                )));
            }
        }
    }
    Ok(h)
}

/// A file starting with `KDMV`: monolithic sparse or stream-optimized.
pub(crate) fn sparse_info(src: &Src) -> Result<Info> {
    let name = file_name(&src.path);
    let h = sparse_header(src)?;
    // qemu leaves an empty descriptor area in split extents.
    let Some(desc) = embedded_descriptor(src, &h)?.filter(|d| !d.extents.is_empty()) else {
        return Err(crate::local(format!(
            "{name} is one piece of a split VMDK. Pick the small descriptor file next to it (the .vmdk without “-s001” or “-flat” in its name)."
        )));
    };
    desc.check(&name)?;
    let stream = h.compressed() || desc.create_type.eq_ignore_ascii_case("streamOptimized");
    let variant = if stream {
        VmdkVariant::StreamOptimized
    } else {
        VmdkVariant::Sparse
    };
    Ok(Info::new(ImageKind::Vmdk(variant), bytes(src, h.capacity)?))
}

fn read_descriptor(src: &Src) -> Result<Descriptor> {
    if src.len > MAX_DESCRIPTOR {
        return Err(src.bad("its descriptor is too large"));
    }
    let raw = src.read_vec(0, src.len as usize)?;
    Ok(Descriptor::parse(&String::from_utf8_lossy(&raw)))
}

/// A text descriptor naming extent files: checks each one is next to it and big enough, and
/// that it's an extent imago reads (flat or zero).
pub(crate) fn descriptor_info(src: &Src) -> Result<Info> {
    let name = file_name(&src.path);
    let desc = read_descriptor(src)?;
    desc.check(&name)?;
    if desc.extents.is_empty() {
        return Err(src.bad("its descriptor names no extents"));
    }
    let dir = src.path.parent().unwrap_or(Path::new("."));
    let mut total = 0u64;
    for e in &desc.extents {
        let size = bytes(src, e.sectors)?;
        total = total.saturating_add(size); // the capacity cap refuses a saturated total
        match (e.kind.as_str(), &e.file) {
            ("ZERO", _) => continue,
            ("VMFS", Some(f)) => {
                return Err(crate::local(format!(
                    "{name} is an ESXi datastore disk. Pick its data file, {f}, instead: that's a raw disk image."
                )));
            }
            ("SPARSE", _) => {
                return Err(crate::local(format!(
                    "{name} is a split sparse VMDK ({}), which baud can't read. Convert it first: `qemu-img convert -O qcow2 \"{name}\" disk.qcow2`.",
                    desc.create_type
                )));
            }
            (_, None) => return Err(src.bad(format!("a {} extent names no file", e.kind))),
            (_, Some(f)) => {
                let meta = std::fs::metadata(dir.join(f)).map_err(|_| {
                    crate::local(format!("{name} needs {f}, which isn't next to it. Keep all of the disk's files in one folder."))
                })?;
                let end = bytes(src, e.offset)?.saturating_add(size);
                if meta.len() < end {
                    return Err(crate::local(format!(
                        "{f} is shorter than {name} says ({} bytes, expected {end}); it looks truncated.",
                        meta.len()
                    )));
                }
            }
        }
    }
    Ok(Info::new(ImageKind::Vmdk(VmdkVariant::Descriptor), total))
}
