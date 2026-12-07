//! QEMU copy-on-write v2 and v3 headers: [`probe`](crate::probe) reads them for the disk's size
//! and to refuse what can't be uploaded on its own, and checks that the L1 and L2 tables are all
//! there. Reading the contents is [`imago`]'s.

use baud_core::{ImageKind, Result};

use super::Info;
use crate::util::{Src, be32, be64};

pub(crate) const MAGIC: &[u8; 4] = b"QFI\xfb";
/// Incompatible feature bits.
const DIRTY: u64 = 1 << 0;
const CORRUPT: u64 = 1 << 1;
const EXTERNAL_DATA: u64 = 1 << 2;
const EXTENDED_L2: u64 = 1 << 4;
const KNOWN: u64 = DIRTY | CORRUPT | EXTERNAL_DATA | (1 << 3) | EXTENDED_L2;

/// Parses and checks the header, refusing what can't be read on its own.
pub(crate) fn info(src: &Src) -> Result<Info> {
    if src.len < 72 {
        return Err(src.truncated());
    }
    let mut h = vec![0; 112];
    src.read_upto(0, &mut h)?;
    let name = src
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if &h[..4] != MAGIC {
        return Err(src.bad("no QCOW2 signature"));
    }
    let version = be32(&h, 4);
    if !(2..=3).contains(&version) {
        return Err(crate::local(format!(
            "{name} is QCOW version {version}, which baud can't read. Convert it with `qemu-img convert -O qcow2 {name} new.qcow2` first."
        )));
    }
    let backing_offset = be64(&h, 8);
    if backing_offset != 0 {
        let len = be32(&h, 16) as usize;
        let backing = src
            .read_vec(backing_offset, len.min(1024))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        return Err(crate::local(format!(
            "{name} only holds changes to its backing file ({backing}). Merge them into one image first with `qemu-img convert -O qcow2 {name} merged.qcow2`."
        )));
    }
    let cluster_bits = be32(&h, 20);
    if !(9..=21).contains(&cluster_bits) {
        return Err(src.bad(format!("cluster size 2^{cluster_bits} is out of range")));
    }
    // A download cut short can lose the L1 table, or an L2 table it points to, which imago would
    // read as zeros. (imago refuses more than 4 Mi L1 entries itself.)
    let (l1, entries) = (be64(&h, 40), u64::from(be32(&h, 36)));
    if l1.saturating_add(entries * 8) > src.len {
        return Err(src.truncated());
    }
    let table = src.read_vec(l1, entries.min(4 << 20) as usize * 8)?;
    let mut l2s =
        (table.as_chunks().0.iter()).map(|e| u64::from_be_bytes(*e) & 0x00ff_ffff_ffff_fe00);
    if l2s.any(|l2| l2 != 0 && l2.saturating_add(1 << cluster_bits) > src.len) {
        return Err(src.truncated());
    }
    if be32(&h, 32) != 0 {
        return Err(crate::local(format!(
            "{name} is encrypted. Decrypt it first with `qemu-img convert` (giving it the secret), then pick the result."
        )));
    }
    if version == 3 {
        let incompatible = be64(&h, 72);
        if incompatible & !KNOWN != 0 {
            return Err(crate::local(format!(
                "{name} uses QCOW2 features baud doesn't know (bits {:#x}).",
                incompatible & !KNOWN
            )));
        }
        if incompatible & (DIRTY | CORRUPT) != 0 {
            return Err(crate::local(format!(
                "{name} wasn't closed cleanly, or QEMU marked it corrupt. Check and repair it first with `qemu-img check -r all {name}`."
            )));
        }
        if incompatible & EXTERNAL_DATA != 0 {
            return Err(crate::local(format!(
                "{name} keeps its data in a separate file. Make a self-contained copy with `qemu-img convert -O qcow2 {name} whole.qcow2`."
            )));
        }
        if incompatible & EXTENDED_L2 != 0 {
            return Err(crate::local(format!(
                "{name} uses QCOW2 subclusters (extended L2), which baud can't read. Convert it with `qemu-img convert -O qcow2 {name} plain.qcow2`."
            )));
        }
        let header_len = be32(&h, 100);
        if header_len > 104 && h.len() > 104 && h[104] != 0 {
            return Err(crate::local(format!(
                "{name} is compressed with zstd, which baud can't read. Recompress it with zlib using `qemu-img convert -O qcow2 -c -o compression_type=zlib {name} out.qcow2` (or without -c)."
            )));
        }
    }
    Ok(Info::new(ImageKind::Qcow2, be64(&h, 24)))
}
