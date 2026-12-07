//! Reading through imago, against images `qemu-img` makes from a pattern disk with holes.
#![allow(clippy::single_range_in_vec_init)] // byte ranges of test patterns, not arrays

use std::path::Path;

use baud_core::{ImageKind, VmdkVariant};

use crate::testutil::{assert_reads, pattern, qemu, qemu_img, small_layout};

const SIZE: u64 = 8 << 20;

/// Makes `fmt` with `opts` from the pattern disk.
fn make(tool: &Path, dir: &Path, raw: &Path, fmt: &str, opts: &str) -> std::path::PathBuf {
    let out = dir.join(format!("disk-{fmt}-{}.img", opts.replace([',', '='], "_")));
    let mut args = vec!["convert", "-O", fmt];
    match opts {
        "" => {}
        "compress" => args.push("-c"),
        _ => args.extend(["-o", opts]),
    }
    args.extend([raw.to_str().unwrap(), out.to_str().unwrap()]);
    qemu(tool, &args);
    out
}

/// Sparse VMDKs are probed (Proxmox imports them as they are) but not read; VHD, VHDX and VDI
/// are refused by name when probed.
#[test]
fn says_what_it_cannot_read() {
    let Some(tool) = qemu_img() else { return };
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("src.raw");
    pattern(&raw, SIZE, &small_layout(SIZE));
    for (opts, kind, what) in [
        ("subformat=monolithicSparse", VmdkVariant::Sparse, "sparse"),
        (
            "subformat=streamOptimized",
            VmdkVariant::StreamOptimized,
            "stream-optimized",
        ),
    ] {
        let image = crate::probe(&make(&tool, dir.path(), &raw, "vmdk", opts)).unwrap();
        assert_eq!(
            (image.kind, image.virtual_bytes),
            (ImageKind::Vmdk(kind), Some(SIZE))
        );
        let err = super::open(&image).err().unwrap().to_string();
        assert!(
            err.contains(what) && err.contains("qemu-img convert"),
            "{err}"
        );
    }
    let split = crate::probe(&make(
        &tool,
        dir.path(),
        &raw,
        "vmdk",
        "subformat=twoGbMaxExtentSparse",
    ))
    .unwrap_err()
    .to_string();
    assert!(split.contains("split sparse VMDK"), "{split}");
    for (fmt, opts, label) in [
        ("vpc", "subformat=fixed,force_size=on", "VHD"),
        ("vpc", "subformat=dynamic,force_size=on", "VHD"),
        ("vhdx", "", "VHDX"),
        ("vdi", "", "VDI"),
    ] {
        let err = crate::probe(&make(&tool, dir.path(), &raw, fmt, opts))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(label) && err.contains("doesn't read"),
            "{fmt} {opts}: {err}"
        );
    }
}

/// A descriptor may only use extent files in its own folder.
#[test]
fn a_vmdk_descriptor_can_only_open_its_own_local_backing_files() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("vm");
    std::fs::create_dir(&sub).unwrap();
    let data = [0..4096];
    pattern(&dir.path().join("outside-flat.vmdk"), 1 << 20, &data);
    pattern(&sub.join("inside-flat.vmdk"), 1 << 20, &data);
    let descriptor = |extent: &str| {
        format!(
            "# Disk DescriptorFile\nversion=1\nCID=fffffffe\nparentCID=ffffffff\ncreateType=\"monolithicFlat\"\nRW 2048 FLAT \"{extent}\" 0\n"
        )
    };
    std::fs::write(sub.join("ok.vmdk"), descriptor("inside-flat.vmdk")).unwrap();
    let ok = crate::probe(&sub.join("ok.vmdk")).unwrap();
    assert_eq!(ok.kind, ImageKind::Vmdk(VmdkVariant::Descriptor));
    assert_reads(&mut super::open(&ok).unwrap(), 1 << 20, &data);

    std::fs::write(sub.join("escape.vmdk"), descriptor("../outside-flat.vmdk")).unwrap();
    let escape = crate::probe(&sub.join("escape.vmdk")).unwrap();
    let err = super::open(&escape).err().unwrap().to_string();
    assert!(err.contains("isn't next to the descriptor"), "{err}");

    for (body, expected) in [
        (
            "parentCID=0a0b0c0d\ncreateType=\"monolithicSparse\"\nRW 10 SPARSE \"delta.vmdk\"",
            "snapshot",
        ),
        (
            "createType=\"fullDevice\"\nRW 10 FLAT \"/dev/sda\" 0",
            "physical disk",
        ),
        (
            "createType=\"vmfsSparse\"\nRW 10 VMFSSPARSE \"delta.vmdk\"",
            "snapshot",
        ),
    ] {
        let path = sub.join("unsupported.vmdk");
        std::fs::write(&path, format!("# Disk DescriptorFile\nversion=1\n{body}\n")).unwrap();
        let err = crate::probe(&path).unwrap_err().to_string();
        assert!(err.contains(expected), "{body}: {err}");
    }
}
