//! Test fixtures: raw disks with a known pattern and holes, and `qemu-img` (a test-only tool,
//! never used at run time) to turn them into every other format. Tests that need `qemu-img`
//! print a note and pass when it isn't installed, unless `BAUD_REQUIRE_TEST_TOOLS=1`.

use std::io::{Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::disk::Disk;

/// `qemu-img`, if installed.
pub fn qemu_img() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"]
        .iter()
        .map(PathBuf::from)
        .collect();
    dirs.extend(
        std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .unwrap_or_default(),
    );
    let found = dirs
        .into_iter()
        .map(|d| d.join(format!("qemu-img{}", std::env::consts::EXE_SUFFIX)))
        .find(|p| p.is_file());
    if found.is_none() {
        assert_ne!(
            std::env::var("BAUD_REQUIRE_TEST_TOOLS").as_deref(),
            Ok("1"),
            "qemu-img is required for image interoperability checks"
        );
        eprintln!("qemu-img not found; skipping the checks that need it");
    }
    found
}

/// Runs `qemu-img` with `args`, panicking with its output when it fails.
pub fn qemu(tool: &Path, args: &[&str]) -> String {
    let out = Command::new(tool)
        .args(args)
        .output()
        .expect("run qemu-img");
    assert!(
        out.status.success(),
        "qemu-img {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The byte a pattern disk holds at `offset`: never zero, different at every offset.
pub fn byte_at(offset: u64) -> u8 {
    let x = offset.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((x >> 56) as u8) | 1
}

/// A sparse raw file of `size` bytes holding the pattern in `data` and zeros elsewhere.
pub fn pattern(path: &Path, size: u64, data: &[Range<u64>]) {
    let mut f = std::fs::File::create(path).unwrap();
    for r in data {
        f.seek(SeekFrom::Start(r.start)).unwrap();
        let bytes: Vec<u8> = r.clone().map(byte_at).collect();
        f.write_all(&bytes).unwrap();
    }
    f.set_len(size).unwrap();
}

/// The usual small layout: a boot sector, data across cluster and block edges, the last
/// sectors, and holes between.
pub fn small_layout(size: u64) -> Vec<Range<u64>> {
    vec![
        0..70_000,
        (1 << 20) + 512..(1 << 20) + 3512,
        (3 << 20) - 100..(3 << 20) + 140_000,
        size - 4096..size,
    ]
}

/// Checks that `disk` reads like the pattern `data` over `size` bytes: every data range, the
/// holes around them, and reads that straddle the edges. Reads all of a disk up to 64 MiB.
pub fn assert_reads(disk: &mut Disk, size: u64, data: &[Range<u64>]) {
    assert_eq!(disk.size(), size, "size");
    let expect = |r: Range<u64>| -> Vec<u8> {
        r.map(|o| {
            if data.iter().any(|d| d.contains(&o)) {
                byte_at(o)
            } else {
                0
            }
        })
        .collect()
    };
    let mut check = |r: Range<u64>| {
        let mut buf = vec![0xAA; (r.end - r.start) as usize];
        disk.read_at(r.start, &mut buf).unwrap();
        let want = expect(r.clone());
        if let Some(i) = buf.iter().zip(&want).position(|(a, b)| a != b) {
            panic!(
                "byte {} differs: got {:#x}, want {:#x}",
                r.start + i as u64,
                buf[i],
                want[i]
            );
        }
    };
    if size <= 64 << 20 {
        let mut at = 0;
        while at < size {
            let end = (at + 777_777).min(size);
            check(at..end);
            at = end;
        }
    } else {
        for d in data {
            check(d.start.saturating_sub(5000)..(d.end + 5000).min(size));
        }
    }
    let mut past = [0xAAu8; 100];
    disk.read_at(size - 50, &mut past).unwrap();
    assert_eq!(&past[50..], &[0; 50], "past the end reads zeros");
    let allocated = disk.allocated().unwrap();
    for d in data {
        for probe in [d.start, d.end - 1] {
            assert!(
                allocated.iter().any(|a| a.contains(&probe)),
                "allocated ranges {allocated:?} miss byte {probe}"
            );
        }
    }
    assert!(
        allocated.windows(2).all(|w| w[0].end < w[1].start),
        "ranges are ordered and apart: {allocated:?}"
    );
}

/// A monolithic sparse VMDK of `capacity` sectors whose header puts its descriptor at sector
/// `desc_offset` (it's written at sector 1).
pub fn sparse_vmdk(capacity: u64, desc_offset: u64) -> Vec<u8> {
    let header = crate::disk::vmdk::SparseHeader {
        version: 1,
        flags: crate::disk::vmdk::FLAG_NEWLINE_TEST,
        capacity,
        grain: 128,
        desc_offset,
        desc_size: 1,
        gtes_per_gt: 512,
        rgd_offset: 0,
        gd_offset: 2,
        overhead: 8,
        compress: 0,
    };
    let mut b = vec![0u8; 4096];
    b[..512].copy_from_slice(&header.write());
    let d = b"# Disk DescriptorFile\ncreateType=\"monolithicSparse\"\nRW 8 SPARSE \"x.vmdk\"\n";
    b[512..512 + d.len()].copy_from_slice(d);
    b
}
