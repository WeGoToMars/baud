//! A job's scratch folder and the packages it prepares for VCD and vSphere.
#![allow(clippy::single_range_in_vec_init)] // byte ranges of test patterns, not arrays

use std::path::Path;

use baud_core::{Firmware, ImageKind, Progress, VmdkVariant};

use super::*;
use crate::ovf::{STREAM_OPTIMIZED_FORMAT, SingleDisk, single_disk};
use crate::tar::tests::build;
use crate::testutil::{pattern, sparse_vmdk};

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Every job's folder, and each folder unpacking makes in it, is this user's
/// alone (VCD's own was 0755), and it goes with the job.
#[cfg(unix)]
#[tokio::test]
async fn staging_is_private_and_goes_away() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let staging = Staging::new().unwrap();
    let dir = staging.path().to_owned();
    assert_eq!(mode(&dir), 0o700);
    let src = tempfile::tempdir().unwrap();
    let gz = src.path().join("disk.raw.gz");
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    z.write_all(&[0; 1 << 20]).unwrap();
    std::fs::write(&gz, z.finish().unwrap()).unwrap();
    let image = crate::probe(&gz).unwrap();
    let unpacked = staging.unpacked(image, &Progress::ignore()).await.unwrap();
    assert!(unpacked.path.starts_with(&dir));
    assert_eq!(mode(unpacked.path.parent().unwrap()), 0o700);
    drop(staging);
    assert!(!dir.exists());
}

/// Copying a disk out of an OVA reports progress and stops at a cancel, leaving
/// nothing behind.
#[tokio::test]
async fn copying_a_member_out_stops_when_cancelled() {
    let staging = Staging::new().unwrap();
    let src = tempfile::tempdir().unwrap();
    let ova = src.path().join("big.ova");
    std::fs::write(&ova, vec![1u8; 3 << 20]).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let progress = Progress::new(move |s| log.lock().unwrap().push((s.phase, s.done)));
    let out = staging
        .extract(&ova, 512, 2 << 20, &progress)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap().len(), 2 << 20);
    assert_eq!(
        seen.lock().unwrap().last(),
        Some(&(Phase::Preparing, 2 << 20))
    );
    std::fs::remove_file(&out).unwrap();

    progress.cancel();
    let r = staging.extract(&ova, 512, 2 << 20, &progress).await;
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    let r = staging
        .extract(&ova, 512, 8 << 20, &Progress::ignore())
        .await;
    assert!(r.is_err_and(|e| e.to_string().contains("ends early")));
    assert!(
        files_in(staging.path()).is_empty(),
        "{:?}",
        files_in(staging.path())
    );
}

/// In an OVA with two raw disks named alike and a stream-optimized one, the
/// raw ones are copied out and converted under their own names, the other goes from inside
/// the OVA as it is, and the descriptor names each converted disk's new size and format.
#[tokio::test]
async fn packages_go_up_as_stream_optimized_disks_under_their_own_names() {
    let dir = tempfile::tempdir().unwrap();
    let size = 2u64 << 20;
    let raw = dir.path().join("disk.raw");
    pattern(&raw, size, &[0..70_000]);
    let probed = crate::probe(&raw).unwrap();
    let vmdk =
        crate::convert::convert(&probed, &dir.path().join("v.vmdk"), &Progress::ignore()).unwrap();
    let (raw, vmdk) = (
        std::fs::read(&raw).unwrap(),
        std::fs::read(&vmdk.path).unwrap(),
    );
    let file = |id: usize, href: &str, len: usize| {
        format!(r#"<File ovf:href="{href}" ovf:id="file{id}" ovf:size="{len}"/>"#)
    };
    let disk = |id: usize, format: &str| {
        format!(
            r#"<Disk ovf:capacity="{size}" ovf:diskId="vmdisk{id}" ovf:fileRef="file{id}" ovf:format="{format}"/>"#
        )
    };
    let raw_format = "http://baud.test/raw-disk";
    let descriptor = single_disk(&SingleDisk {
        vm_name: "three",
        cpus: 1,
        memory_mib: 256,
        os_type: "otherLinux64Guest",
        firmware: Firmware::Bios,
        disk_href: "disk.vmdk",
        disk_file_bytes: vmdk.len() as u64,
        capacity_bytes: size,
        network: None,
    })
    .replace(
        "  </References>",
        &format!(
            "    {}\n    {}\n  </References>",
            file(2, "disk.img", raw.len()),
            file(3, "disk.raw", raw.len())
        ),
    )
    .replace(
        "  </DiskSection>",
        &format!(
            "    {}\n    {}\n  </DiskSection>",
            disk(2, raw_format),
            disk(3, raw_format)
        ),
    );
    let ova = dir.path().join("three.ova");
    let tar = build(&[
        ("three.ovf", descriptor.as_bytes()),
        ("disk.vmdk", &vmdk),
        ("disk.img", &raw),
        ("disk.raw", &raw),
    ]);
    std::fs::write(&ova, tar).unwrap();

    let staging = Staging::new().unwrap();
    let image = crate::probe(&ova).unwrap();
    let out = staging
        .vmware_package(&image, &Progress::ignore())
        .await
        .unwrap();
    let names: Vec<&str> = out.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["disk.vmdk", "disk.img", "disk.raw"]);
    let as_is = &out.files[0];
    assert_eq!((&as_is.path, as_is.len), (&ova, vmdk.len() as u64));
    assert!(as_is.offset > 0);
    for f in &out.files[1..] {
        assert!(f.path.starts_with(staging.path()) && f.offset == 0, "{f:?}");
        let converted = crate::probe(&f.path).unwrap();
        assert_eq!(
            (
                converted.kind,
                converted.virtual_bytes,
                converted.file_bytes
            ),
            (
                ImageKind::Vmdk(VmdkVariant::StreamOptimized),
                Some(size),
                f.len
            )
        );
        let id = if f.name == "disk.img" { 2 } else { 3 };
        assert!(
            out.descriptor.contains(&file(id, &f.name, f.len as usize)),
            "{}",
            out.descriptor
        );
    }
    assert!(!out.descriptor.contains(raw_format), "{}", out.descriptor);
    assert_eq!(out.descriptor.matches(STREAM_OPTIMIZED_FORMAT).count(), 3);
}

/// A sparse VMDK in an OVA is refused before anything is copied, even listed after a disk
/// that needs converting: baud can't convert it.
#[tokio::test]
async fn a_sparse_member_is_refused_before_any_copy() {
    let dir = tempfile::tempdir().unwrap();
    let sparse = sparse_vmdk(8, 1);
    let raw = vec![1u8; 1 << 20];
    let file2 = format!(
        r#"<File ovf:href="disk.vmdk" ovf:id="file2" ovf:size="{}"/>"#,
        sparse.len()
    );
    let disk2 = r#"<Disk ovf:capacity="4096" ovf:diskId="vmdisk2" ovf:fileRef="file2" ovf:format="sparse.vmdk"/>"#;
    let descriptor = single_disk(&SingleDisk {
        vm_name: "sparse",
        cpus: 1,
        memory_mib: 256,
        os_type: "otherLinux64Guest",
        firmware: Firmware::Bios,
        disk_href: "a.raw",
        disk_file_bytes: raw.len() as u64,
        capacity_bytes: raw.len() as u64,
        network: None,
    })
    .replace(STREAM_OPTIMIZED_FORMAT, "raw")
    .replace("</References>", &format!("{file2}</References>"))
    .replace("</DiskSection>", &format!("{disk2}</DiskSection>"));
    let ova = dir.path().join("sparse.ova");
    let members = [
        ("s.ovf", descriptor.as_bytes()),
        ("a.raw", &raw),
        ("disk.vmdk", &sparse),
    ];
    std::fs::write(&ova, build(&members)).unwrap();
    let staging = Staging::new().unwrap();
    let image = crate::probe(&ova).unwrap();
    let e = staging
        .vmware_package(&image, &Progress::ignore())
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("sparse VMDK (disk.vmdk)"), "{e}");
    assert!(files_in(staging.path()).is_empty());
}
