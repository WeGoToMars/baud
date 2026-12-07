//! Probing files of each kind, refusals, and unpacking.
#![allow(clippy::single_range_in_vec_init)] // byte ranges of test patterns, not arrays

use std::io::Write;
use std::path::{Path, PathBuf};

use baud_core::{ImageKind, Progress};

use super::*;
use crate::testutil::{pattern, qemu, qemu_img, small_layout, sparse_vmdk};

fn write(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, data).unwrap();
    p
}

fn err(path: &Path) -> String {
    probe(path).unwrap_err().to_string()
}

/// An ISO 9660 image of `blocks` 2 KiB blocks, with an MBR as hybrid ISOs have.
fn iso(blocks: u32) -> Vec<u8> {
    let mut b = vec![0u8; blocks as usize * 2048];
    b[510..512].copy_from_slice(&[0x55, 0xaa]);
    let pvd = &mut b[0x8000..0x8800];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[80..84].copy_from_slice(&blocks.to_le_bytes());
    pvd[84..88].copy_from_slice(&blocks.to_be_bytes());
    pvd[128..130].copy_from_slice(&2048u16.to_le_bytes());
    pvd[130..132].copy_from_slice(&2048u16.to_be_bytes());
    let term = &mut b[0x8800..0x9000];
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    b
}

/// Files compressed with xz, zstd, bzip2 or zip, and 7-Zip and RAR archives, are refused when
/// probed, so the New VM dialog explains them before Create. Files made by the tools where
/// they're installed, and each format's first bytes.
#[test]
fn compression_other_than_gzip_is_refused_when_probed() {
    let dir = tempfile::tempdir().unwrap();
    pattern(&dir.path().join("disk.img"), 1 << 20, &[0..100_000]);
    let cases: [(&str, &[u8], &[&str], &str); 6] = [
        (
            "xz-compressed",
            b"\xfd7zXZ\0\0\0",
            &["xz", "-k", "disk.img"],
            "disk.img.xz",
        ),
        (
            "zstd-compressed",
            &[0x28, 0xb5, 0x2f, 0xfd, 0, 0],
            &["zstd", "-q", "disk.img"],
            "disk.img.zst",
        ),
        (
            "bzip2-compressed",
            b"BZh91AY&SY",
            &["bzip2", "-k", "disk.img"],
            "disk.img.bz2",
        ),
        (
            "a zip archive",
            b"PK\x03\x04",
            &["zip", "-q", "disk.zip", "disk.img"],
            "disk.zip",
        ),
        ("a 7-Zip archive", b"7z\xbc\xaf\x27\x1c rest", &[], ""),
        ("a RAR archive", b"Rar!\x1a\x07\x00", &[], ""),
    ];
    for (i, (what, magic, cmd, made)) in cases.into_iter().enumerate() {
        let mut files = vec![write(dir.path(), &format!("magic-{i}"), magic)];
        let ran = cmd.split_first().is_some_and(|(tool, args)| {
            let run = std::process::Command::new(tool)
                .args(args)
                .current_dir(dir.path())
                .status();
            run.is_ok_and(|s| s.success())
        });
        if ran {
            files.push(dir.path().join(made));
        }
        for f in files {
            let e = err(&f);
            assert!(e.contains(what) && e.contains("unpack it first"), "{e}");
            // Inside a gzip, it would reach the server still packed.
            let wrapped = write(dir.path(), "wrapped.gz", &gzip(&std::fs::read(&f).unwrap()));
            let e = err(&wrapped);
            assert!(e.contains(what) && e.contains("unpack it fully"), "{e}");
        }
    }
    let twice = write(dir.path(), "disk.img.gz.gz", &gzip(&gzip(&[0; 4096])));
    assert!(err(&twice).contains("gzip-compressed"));
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    z.write_all(data).unwrap();
    z.finish().unwrap()
}

#[test]
fn sniffs_what_is_inside_gzip() {
    let Some(tool) = qemu_img() else { return };
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("p.raw");
    pattern(&raw, 8 << 20, &small_layout(8 << 20));
    let qcow = dir.path().join("p.qcow2");
    qemu(
        &tool,
        &[
            "convert",
            "-O",
            "qcow2",
            raw.to_str().unwrap(),
            qcow.to_str().unwrap(),
        ],
    );
    let gz = write(
        dir.path(),
        "cloud.qcow2.gz",
        &gzip(&std::fs::read(&qcow).unwrap()),
    );
    let image = probe(&gz).unwrap();
    assert_eq!(
        (image.kind, image.virtual_bytes),
        (ImageKind::Qcow2, Some(8 << 20))
    );
    let unpacked = unpack(&image, &dir.path().join("."), &Progress::ignore());
    // Unpacking next to the source would overwrite nothing: the name drops `.gz`.
    assert_eq!(unpacked.unwrap().path, dir.path().join("./cloud.qcow2"));
    let iso_gz = write(dir.path(), "x.gz", &gzip(&iso(40)));
    let i = probe(&iso_gz).unwrap();
    assert_eq!((i.kind, i.virtual_bytes), (ImageKind::Iso, Some(40 * 2048)));
}

#[test]
fn refuses_images_that_need_another_file() {
    let Some(tool) = qemu_img() else { return };
    let dir = tempfile::tempdir().unwrap();
    let d = |n: &str| dir.path().join(n).to_str().unwrap().to_owned();
    qemu(
        &tool,
        &["create", "-q", "-f", "qcow2", &d("base.qcow2"), "16M"],
    );
    qemu(
        &tool,
        &[
            "create",
            "-q",
            "-f",
            "qcow2",
            "-b",
            &d("base.qcow2"),
            "-F",
            "qcow2",
            &d("overlay.qcow2"),
        ],
    );
    let e = err(&dir.path().join("overlay.qcow2"));
    assert!(
        e.contains("backing file") && e.contains("base.qcow2"),
        "{e}"
    );

    qemu(
        &tool,
        &[
            "create",
            "-q",
            "--object",
            "secret,id=s0,data=baud-test",
            "-f",
            "qcow2",
            "-o",
            "encrypt.format=luks,encrypt.key-secret=s0",
            &d("luks.qcow2"),
            "16M",
        ],
    );
    assert!(err(&dir.path().join("luks.qcow2")).contains("encrypted"));

    let zstd = std::process::Command::new(&tool)
        .args([
            "create",
            "-q",
            "-f",
            "qcow2",
            "-o",
            "compression_type=zstd",
            &d("zstd.qcow2"),
            "16M",
        ])
        .status()
        .unwrap();
    if zstd.success() {
        assert!(err(&dir.path().join("zstd.qcow2")).contains("zstd"));
    }

    qemu(
        &tool,
        &["create", "-q", "-f", "vmdk", &d("base.vmdk"), "16M"],
    );
    qemu(
        &tool,
        &[
            "create",
            "-q",
            "-f",
            "vmdk",
            "-b",
            &d("base.vmdk"),
            "-F",
            "vmdk",
            &d("delta.vmdk"),
        ],
    );
    assert!(err(&dir.path().join("delta.vmdk")).contains("snapshot"));

    qemu(
        &tool,
        &[
            "create",
            "-q",
            "-f",
            "vmdk",
            "-o",
            "subformat=twoGbMaxExtentSparse",
            &d("split.vmdk"),
            "16M",
        ],
    );
    assert!(err(&dir.path().join("split.vmdk")).contains("split sparse VMDK"));
    assert!(err(&dir.path().join("split-s001.vmdk")).contains("one piece of a split VMDK"));
    qemu(
        &tool,
        &[
            "create",
            "-q",
            "-f",
            "vmdk",
            "-o",
            "subformat=monolithicFlat",
            &d("flat.vmdk"),
            "16M",
        ],
    );
    std::fs::remove_file(dir.path().join("flat-flat.vmdk")).unwrap();
    assert!(err(&dir.path().join("flat.vmdk")).contains("isn't next to it"));
}

#[test]
fn refuses_vhd_and_damaged_streams() {
    let dir = tempfile::tempdir().unwrap();
    // A dynamic VHD (a differencing one, even): refused by name, whatever its type.
    let mut vhd = vec![0u8; 512 + 1024 + 512];
    let footer = |b: &mut [u8]| {
        b[..8].copy_from_slice(b"conectix");
        b[16..24].copy_from_slice(&512u64.to_be_bytes());
        b[48..56].copy_from_slice(&(1u64 << 20).to_be_bytes());
        b[60..64].copy_from_slice(&4u32.to_be_bytes());
    };
    footer(&mut vhd[..512]);
    let end = vhd.len() - 512;
    footer(&mut vhd[end..]);
    vhd[512..520].copy_from_slice(b"cxsparse");
    for (i, u) in "base.vhd".encode_utf16().enumerate() {
        vhd[512 + 64 + i * 2..512 + 66 + i * 2].copy_from_slice(&u.to_be_bytes());
    }
    let e = err(&write(dir.path(), "child.vhd", &vhd));
    assert!(e.contains("VHD disk, which baud doesn't read"), "{e}");

    // A stream-optimized VMDK cut short loses its footer.
    let raw = dir.path().join("p.raw");
    pattern(&raw, 1 << 20, &[0..600_000]);
    let image = probe(&raw).unwrap();
    let vmdk =
        crate::convert::convert(&image, &dir.path().join("s.vmdk"), &Progress::ignore()).unwrap();
    let mut bytes = std::fs::read(&vmdk.path).unwrap();
    bytes.truncate(bytes.len() - 2048);
    assert!(err(&write(dir.path(), "cut.vmdk", &bytes)).contains("is incomplete"));
}

/// A qcow2 cut short (an interrupted download) is refused when probed, instead of
/// converting into a disk with zeros where the data was.
#[test]
fn a_truncated_qcow2_is_refused() {
    let Some(tool) = qemu_img() else { return };
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("disk.raw");
    pattern(&raw, 8 << 20, &[0..8 << 20]);
    let q = dir.path().join("cut.qcow2");
    qemu(
        &tool,
        &[
            "convert",
            "-O",
            "qcow2",
            raw.to_str().unwrap(),
            q.to_str().unwrap(),
        ],
    );
    probe(&q).unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(&q).unwrap();
    f.set_len(2 << 20).unwrap();
    let e = err(&q);
    assert!(e.contains("truncated"), "{e}");

    // A resized image keeps its new L1 table at the end, so a cut there loses only the table.
    let r = dir.path().join("resized.qcow2");
    let (raw, r) = (raw.to_str().unwrap(), r.to_str().unwrap());
    qemu(&tool, &["convert", "-O", "qcow2", raw, r]);
    qemu(&tool, &["resize", "-q", "-f", "qcow2", r, "200G"]);
    let b = std::fs::read(r).unwrap();
    let l1 = u64::from_be_bytes(b[40..48].try_into().unwrap());
    std::fs::OpenOptions::new()
        .write(true)
        .open(r)
        .unwrap()
        .set_len(l1)
        .unwrap();
    let e = err(r.as_ref());
    assert!(e.contains("truncated"), "{e}");

    // Cut where the last L2 table starts: imago reads the lost table as zeros, so the data it
    // maps would look like holes (data mapped past the end is caught by `allocated`).
    let c = dir.path().join("cut-l2.qcow2");
    qemu(&tool, &["convert", "-O", "qcow2", raw, c.to_str().unwrap()]);
    let b = std::fs::read(&c).unwrap();
    let l1 = u64::from_be_bytes(b[40..48].try_into().unwrap()) as usize;
    let entries = u32::from_be_bytes(b[36..40].try_into().unwrap()) as usize;
    let l2 = (0..entries)
        .map(|i| u64::from_be_bytes(b[l1 + i * 8..l1 + i * 8 + 8].try_into().unwrap()))
        .map(|e| e & 0x00ff_ffff_ffff_fe00)
        .max()
        .unwrap();
    assert!(l2 > 0, "an allocated L2 table");
    let f = std::fs::OpenOptions::new().write(true).open(&c).unwrap();
    f.set_len(l2).unwrap();
    let e = err(&c);
    assert!(e.contains("truncated"), "{e}");
}

/// QEMU sets these bits on an image left open or found damaged; imago refuses them, so the probe
/// says how to repair the file.
#[test]
fn a_dirty_or_corrupt_qcow2_is_refused() {
    let Some(tool) = qemu_img() else { return };
    let dir = tempfile::tempdir().unwrap();
    for bit in [1, 2] {
        let q = dir.path().join("d.qcow2");
        let qs = q.to_str().unwrap();
        qemu(&tool, &["create", "-q", "-f", "qcow2", qs, "10M"]);
        let mut b = std::fs::read(&q).unwrap();
        b[79] |= bit;
        std::fs::write(&q, &b).unwrap();
        let e = err(&q);
        assert!(e.contains("qemu-img check -r all"), "{e}");
    }
}

/// Disks over 62 TiB, VMware's limit, are refused. Converting one sizes the grain
/// directory by the capacity: 256 GiB for a 2 EiB qcow2.
#[test]
fn disks_over_62_tib_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let e = err(&write(dir.path(), "big.vmdk", &sparse_vmdk(63 << 31, 1)));
    assert!(e.contains("62 TiB"), "{e}");
    let most = probe(&write(dir.path(), "most.vmdk", &sparse_vmdk(62 << 31, 1))).unwrap();
    assert_eq!(most.virtual_bytes, Some(62 << 40));
    let Some(tool) = qemu_img() else { return };
    let q = dir.path().join("huge.qcow2");
    let qs = q.to_str().unwrap();
    qemu(
        &tool,
        &[
            "create",
            "-q",
            "-f",
            "qcow2",
            "-o",
            "cluster_size=2M",
            qs,
            "2E",
        ],
    );
    let e = err(&q);
    assert!(e.contains("62 TiB"), "{e}");
}
