//! Conversion, checked by reading the output back (`qemu-img`, where installed) and by the
//! VMDK's own header.
#![allow(clippy::single_range_in_vec_init)] // byte ranges of test patterns, not arrays

use std::path::Path;

use baud_core::{Error, ImageKind, Phase, Progress, VmdkVariant};

use super::*;
use crate::testutil::{assert_reads, pattern, qemu, qemu_img, small_layout};

/// A raw pattern disk of `size` bytes with a boot signature, so it probes as a disk.
fn raw_disk(dir: &Path, size: u64, data: &[Range<u64>]) -> LocalImage {
    let path = dir.join("src.raw");
    pattern(&path, size, data);
    let image = crate::probe(&path).unwrap();
    assert_eq!(image.kind, ImageKind::Raw);
    image
}

/// Checks a stream-optimized VMDK with `qemu-img check`, and that converting it back to raw
/// gives the pattern.
fn qemu_agrees(dir: &Path, vmdk: &Path, size: u64, data: &[Range<u64>]) {
    let Some(tool) = qemu_img() else { return };
    let v = vmdk.to_str().unwrap();
    qemu(&tool, &["check", v]);
    let info = qemu(&tool, &["info", "--output=json", v]);
    assert!(
        info.contains("\"create-type\": \"streamOptimized\""),
        "{info}"
    );
    assert!(
        info.contains(&format!("\"virtual-size\": {}", size.next_multiple_of(512))),
        "{info}"
    );
    let back = dir.join("back.raw");
    qemu(&tool, &["convert", "-O", "raw", v, back.to_str().unwrap()]);
    let image = crate::probe(&back).unwrap();
    let mut disk = crate::disk::open(&image).unwrap();
    assert_reads(&mut disk, size.next_multiple_of(512), data);
}

#[test]
fn writes_a_stream_optimized_vmdk_others_read() {
    let dir = tempfile::tempdir().unwrap();
    let size = 8 << 20;
    let mut data = small_layout(size);
    data[0] = 0..70_000;
    let image = raw_disk(dir.path(), size, &data);
    let out = dir.path().join("disk1.vmdk");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let progress = Progress::new(move |s| log.lock().unwrap().push(s));
    let vmdk = convert(&image, &out, &progress).unwrap();
    assert_eq!(vmdk.kind, ImageKind::Vmdk(VmdkVariant::StreamOptimized));
    assert_eq!(vmdk.virtual_bytes, Some(size));
    // `convert` doesn't probe what it wrote; a fresh probe must agree with its result.
    assert_eq!(vmdk, crate::probe(&out).unwrap());
    assert!(is_stream_optimized(&vmdk) && !is_stream_optimized(&image));
    assert!(
        vmdk.file_bytes < 1 << 20,
        "holes and compression keep it small: {}",
        vmdk.file_bytes
    );
    let steps = seen.lock().unwrap();
    assert!(
        steps
            .iter()
            .all(|s| s.phase == Phase::Converting && s.total == Some(size))
    );
    assert_eq!(steps.last().unwrap().done, size);
    drop(steps);

    let bytes = std::fs::read(&out).unwrap();
    let h = SparseHeader::parse(&bytes).unwrap();
    assert_eq!(
        (h.version, h.flags, h.gd_offset, h.overhead, h.grain),
        (3, 0x30001, GD_AT_END, 128, 128)
    );
    assert!(String::from_utf8_lossy(&bytes[512..1024]).contains("createType=\"streamOptimized\""));
    assert!(
        bytes[bytes.len() - 512..].iter().all(|&b| b == 0),
        "ends with an end-of-stream marker"
    );
    qemu_agrees(dir.path(), &out, size, &data);
}

#[test]
fn converts_other_formats_and_odd_sizes() {
    let dir = tempfile::tempdir().unwrap();
    // Not a whole number of grains: the last grain is partial.
    let size = 3 * 65536 + 1024;
    let data = vec![0..512, 100_000..size];
    let raw = raw_disk(dir.path(), size, &data);
    let out = dir.path().join("odd.vmdk");
    convert(&raw, &out, &Progress::ignore()).unwrap();
    qemu_agrees(dir.path(), &out, size, &data);

    let Some(tool) = qemu_img() else { return };
    let size = 8 << 20;
    let data = small_layout(size);
    let src = dir.path().join("p.raw");
    pattern(&src, size, &data);
    let qcow = dir.path().join("p.qcow2");
    qemu(
        &tool,
        &[
            "convert",
            "-c",
            "-O",
            "qcow2",
            src.to_str().unwrap(),
            qcow.to_str().unwrap(),
        ],
    );
    let qcow = crate::probe(&qcow).unwrap();
    let vmdk = convert(&qcow, &dir.path().join("q.vmdk"), &Progress::ignore()).unwrap();
    qemu_agrees(dir.path(), &vmdk.path, size, &data);
}

#[test]
fn converts_a_sparse_disk_past_4_gib() {
    let dir = tempfile::tempdir().unwrap();
    let size = 5u64 << 30;
    let data = vec![
        0..4096,
        (4 << 30) + 123..(4 << 30) + 200_000,
        size - 512..size,
    ];
    let path = dir.path().join("big.raw");
    pattern(&path, size, &data);
    // A raw file can't say where its holes are; go through a sparse format.
    let Some(tool) = qemu_img() else { return };
    let qcow = dir.path().join("big.qcow2");
    qemu(
        &tool,
        &[
            "convert",
            "-O",
            "qcow2",
            path.to_str().unwrap(),
            qcow.to_str().unwrap(),
        ],
    );
    let qcow = crate::probe(&qcow).unwrap();
    let out = dir.path().join("big.vmdk");
    let vmdk = convert(&qcow, &out, &Progress::ignore()).unwrap();
    assert_eq!(vmdk.virtual_bytes, Some(size));
    qemu(&tool, &["check", out.to_str().unwrap()]);
    let back = dir.path().join("back.raw");
    qemu(
        &tool,
        &[
            "convert",
            "-O",
            "raw",
            out.to_str().unwrap(),
            back.to_str().unwrap(),
        ],
    );
    let mut disk = crate::disk::open(&crate::probe(&back).unwrap()).unwrap();
    assert_reads(&mut disk, size, &data);
}

#[test]
fn cancelling_removes_the_output() {
    let dir = tempfile::tempdir().unwrap();
    let size = 8 << 20;
    let image = raw_disk(dir.path(), size, &[0..size]);
    let out = dir.path().join("cancelled.out");
    // Cancels itself once a megabyte is done.
    let cell = std::sync::Arc::new(std::sync::OnceLock::<Progress>::new());
    let inner = cell.clone();
    let progress = Progress::new(move |s| {
        if s.done > 1 << 20 {
            inner.get().unwrap().cancel();
        }
    });
    cell.set(progress.clone()).unwrap();
    assert!(matches!(
        convert(&image, &out, &progress),
        Err(Error::Cancelled)
    ));
    assert!(!out.exists(), "it left its output behind");
}

#[test]
fn refuses_non_disks_and_overwriting_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let image = raw_disk(dir.path(), 1 << 20, &[0..512]);
    assert!(convert(&image, &image.path, &Progress::ignore()).is_err());
    let iso = LocalImage {
        kind: ImageKind::Iso,
        ..image
    };
    assert!(
        convert(&iso, &dir.path().join("x"), &Progress::ignore())
            .unwrap_err()
            .to_string()
            .contains("not a disk image")
    );
}
