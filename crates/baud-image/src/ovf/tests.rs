//! OVF descriptors from VMware, VirtualBox and OVF 2.0 exports; OVAs built here; the
//! descriptor `single_disk` writes.
#![allow(clippy::single_range_in_vec_init)] // byte ranges of test patterns, not arrays

use std::collections::BTreeMap;

use baud_core::{ApplianceHardware, Compression, Firmware, PropertyKind};

use super::*;
use crate::tar::tests::build;

const VMWARE: &str = include_str!("../../tests/fixtures/vmware.ovf");
const VIRTUALBOX: &str = include_str!("../../tests/fixtures/virtualbox.ovf");
const APPLIANCE: &str = include_str!("../../tests/fixtures/appliance.ovf");

#[test]
fn reads_a_vmware_export() {
    let p = parse(VMWARE).unwrap();
    assert_eq!(
        p.files
            .iter()
            .map(|f| (f.id.as_str(), f.href.as_str(), f.size))
            .collect::<Vec<_>>(),
        [
            ("file1", "web-01-disk1.vmdk", Some(1024)),
            ("file2", "web-01-disk2.vmdk", Some(2048)),
            ("file3", "web-01-file1.nvram", Some(8684)),
        ]
    );
    assert_eq!(
        p.disks,
        [
            PackageDisk {
                file_id: "file1".into(),
                capacity_bytes: 16 << 30
            },
            PackageDisk {
                file_id: "file2".into(),
                capacity_bytes: 512 << 20
            },
        ]
    );
    assert_eq!(p.appliance.name.as_deref(), Some("web-01"));
    assert_eq!(
        p.appliance.vms,
        [ApplianceVm {
            name: "web-01".into(),
            os: Some("ubuntu64Guest".into()),
            firmware: Some(Firmware::Efi),
            hardware: vec![ApplianceHardware {
                cpus: Some(2),
                memory_mib: Some(4096),
                nics: 1,
                disk_bytes: vec![16 << 30, 512 << 20],
            }],
        }]
    );
}

#[test]
fn reads_a_virtualbox_export() {
    let p = parse(VIRTUALBOX).unwrap();
    assert_eq!(p.files[0].size, None);
    assert_eq!(p.disks[0].capacity_bytes, 20 << 30);
    let vm = &p.appliance.vms[0];
    let hw = &vm.hardware[0];
    assert_eq!(
        (vm.name.as_str(), hw.cpus, hw.memory_mib, hw.nics),
        ("debian", Some(1), Some(2048), 1)
    );
    assert_eq!(vm.os.as_deref(), Some("Debian_64"));
    assert_eq!(vm.firmware, Some(Firmware::Efi));
}

#[test]
fn reads_ovf_2_collections_and_units() {
    let xml = r#"<?xml version="1.0"?>
<ns0:Envelope xmlns:ns0="http://schemas.dmtf.org/ovf/envelope/2" xmlns:rasd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData" xmlns:sasd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_StorageAllocationSettingData" xmlns:epasd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_EthernetPortAllocationSettingData">
  <ns0:References><ns0:File ns0:id="f1" ns0:href="a.vmdk" ns0:compression="gzip"/></ns0:References>
  <ns0:DiskSection>
    <ns0:Disk ns0:diskId="d1" ns0:fileRef="f1" ns0:capacity="10" ns0:capacityAllocationUnits="byte * 10^9"/>
    <ns0:Disk ns0:diskId="blank" ns0:capacity="1073741824"/>
  </ns0:DiskSection>
  <ns0:VirtualSystemCollection ns0:id="pair">
    <ns0:Name>A &amp; B</ns0:Name>
    <ns0:VirtualSystem ns0:id="a">
      <ns0:VirtualHardwareSection>
        <ns0:Item><rasd:ResourceType>3</rasd:ResourceType><rasd:VirtualQuantity>4</rasd:VirtualQuantity></ns0:Item>
        <ns0:Item><rasd:AllocationUnits>byte*2^30</rasd:AllocationUnits><rasd:ResourceType>4</rasd:ResourceType><rasd:VirtualQuantity>8</rasd:VirtualQuantity></ns0:Item>
        <ns0:StorageItem><sasd:HostResource>ovf:/disk/d1</sasd:HostResource><sasd:ResourceType>17</sasd:ResourceType></ns0:StorageItem>
        <ns0:EthernetPortItem><epasd:ResourceType>10</epasd:ResourceType></ns0:EthernetPortItem>
        <ns0:EthernetPortItem><epasd:ResourceType>10</epasd:ResourceType></ns0:EthernetPortItem>
      </ns0:VirtualHardwareSection>
    </ns0:VirtualSystem>
    <ns0:VirtualSystem ns0:id="b"><ns0:Name>second</ns0:Name></ns0:VirtualSystem>
  </ns0:VirtualSystemCollection>
</ns0:Envelope>"#;
    let p = parse(xml).unwrap();
    assert_eq!(p.files[0].compression, Some(Compression::Gzip));
    assert_eq!(p.disks[0].capacity_bytes, 10_000_000_000);
    assert_eq!(p.disks[1].file_id, "");
    assert_eq!(p.appliance.name.as_deref(), Some("A & B"));
    let a = &p.appliance.vms[0];
    let hw = &a.hardware[0];
    assert_eq!(
        (a.name.as_str(), hw.cpus, hw.memory_mib, hw.nics),
        ("a", Some(4), Some(8192), 2)
    );
    assert_eq!(hw.disk_bytes, [10_000_000_000], "OVF 2's StorageItem");
    assert_eq!(p.appliance.vms[1].name, "second", "probe refuses a pair");
}

#[test]
fn single_disk_writes_what_vmware_expects() {
    let base = SingleDisk {
        vm_name: "win",
        cpus: 4,
        memory_mib: 8192,
        os_type: "windows2019srv_64Guest",
        firmware: Firmware::Bios,
        disk_href: "disk1.vmdk",
        disk_file_bytes: 1234,
        capacity_bytes: 40 << 30,
        network: None,
    };
    let x = single_disk(&base);
    assert!(x.contains(r#"ovf:capacity="40" ovf:capacityAllocationUnits="byte * 2^30""#));
    assert!(x.contains(&format!(r#"ovf:format="{STREAM_OPTIMIZED_FORMAT}""#)));
    assert!(x.contains("<rasd:ResourceSubType>lsilogicsas</rasd:ResourceSubType>"));
    assert!(x.contains("<vssd:VirtualSystemType>vmx-13</vssd:VirtualSystemType>"));
    assert!(x.contains(r#"vmw:value="bios""#));
    assert!(!x.contains("NetworkSection") && !x.contains("<rasd:ResourceType>10<"));
    let p = parse(&x).unwrap();
    assert_eq!(p.files[0].size, Some(1234));
    assert_eq!(p.appliance.vms[0].hardware[0].memory_mib, Some(8192));

    let linux = single_disk(&SingleDisk {
        os_type: "ubuntu64Guest",
        network: Some("net"),
        capacity_bytes: 1_000_000_000,
        ..base
    });
    assert!(linux.contains("<rasd:ResourceSubType>lsilogic</rasd:ResourceSubType>"));
    assert!(linux.contains("<rasd:ResourceSubType>VmxNet3</rasd:ResourceSubType>"));
    assert!(linux.contains(r#"ovf:capacity="1000000000" ovf:capacityAllocationUnits="byte""#));
    assert!(linux.contains(r#"<Network ovf:name="net">"#));
}

#[test]
fn refuses_broken_packages() {
    let dir = tempfile::tempdir().unwrap();
    let no_ovf = dir.path().join("x.ova");
    std::fs::write(&no_ovf, build(&[("disk.img", &[1; 600])])).unwrap();
    assert!(
        crate::probe(&no_ovf)
            .unwrap_err()
            .to_string()
            .contains("without an OVF descriptor")
    );
    let missing = dir.path().join("y.ova");
    std::fs::write(&missing, build(&[("y.ovf", VMWARE.as_bytes())])).unwrap();
    assert!(
        crate::probe(&missing)
            .unwrap_err()
            .to_string()
            .contains("doesn't contain web-01-disk1.vmdk")
    );
    let chunked = VIRTUALBOX.replace(
        r#"ovf:href="debian-disk001.vmdk""#,
        r#"ovf:href="debian-disk001.vmdk" ovf:chunkSize="1000""#,
    );
    let ovf = dir.path().join("c.ovf");
    std::fs::write(&ovf, chunked).unwrap();
    std::fs::write(dir.path().join("debian-disk001.vmdk"), b"x").unwrap();
    assert!(
        crate::probe(&ovf)
            .unwrap_err()
            .to_string()
            .contains("chunks")
    );
}

/// An href names a file in the OVF's folder on every platform. On Windows `\x` and
/// `C:x` aren't absolute, yet joining them leaves the folder.
#[test]
fn hrefs_stay_in_the_ovfs_folder() {
    let dir = tempfile::tempdir().unwrap();
    let ovf = dir.path().join("e.ovf");
    for href in [
        "../etc/passwd",
        r"a\..\..\x.vmdk",
        "/etc/passwd",
        r"\Windows\win.ini",
        r"C:Windows\win.ini",
        "C:/x.vmdk",
        "http://host/x.vmdk",
    ] {
        std::fs::write(&ovf, VIRTUALBOX.replace("debian-disk001.vmdk", href)).unwrap();
        let e = crate::probe(&ovf).unwrap_err().to_string();
        assert!(e.contains("OVF's folder"), "{href}: {e}");
    }
    // A leading `./` stays in the folder, as it does inside an OVA.
    std::fs::write(dir.path().join("debian-disk001.vmdk"), b"x").unwrap();
    std::fs::write(
        &ovf,
        VIRTUALBOX.replace("debian-disk001.vmdk", "./debian-disk001.vmdk"),
    )
    .unwrap();
    crate::probe(&ovf).unwrap();
}

/// Nesting is limited to 64 levels, so building, walking or dropping the tree
/// can't overflow the stack. 100,000 levels used to abort the app on the 2 MiB stack of the
/// blocking threads where the engine probes.
#[test]
fn a_deeply_nested_descriptor_is_refused_not_a_crash() {
    let nest = |depth: usize| format!("{}{}", "<a>".repeat(depth), "</a>".repeat(depth));
    assert!(crate::xml::parse(&nest(64), OVF_DEPTH).is_ok());
    assert!(crate::xml::parse(&nest(65), OVF_DEPTH).is_err_and(|e| e.contains("nested")));
    let dir = tempfile::tempdir().unwrap();
    let ovf = dir.path().join("deep.ovf");
    let doc = format!(
        "<?xml version=\"1.0\"?><Envelope xmlns=\"http://schemas.dmtf.org/ovf/envelope/1\">{}</Envelope>",
        nest(100_000)
    );
    std::fs::write(&ovf, doc).unwrap();
    let result = std::thread::Builder::new()
        .stack_size(2 << 20) // tokio's default for blocking threads
        .spawn(move || crate::probe(&ovf).map(|_| ()).map_err(|e| e.to_string()))
        .unwrap()
        .join()
        .unwrap();
    assert!(
        result.as_ref().is_err_and(|e| e.contains("nested")),
        "{result:?}"
    );
}

/// A package disk over 62 TiB is refused, like a disk image's.
#[test]
fn package_disks_over_62_tib_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("debian-disk001.vmdk"), b"x").unwrap();
    let ovf = dir.path().join("big.ovf");
    let big = VIRTUALBOX.replace("21474836480", &(63u64 << 40).to_string());
    std::fs::write(&ovf, big).unwrap();
    let e = crate::probe(&ovf).unwrap_err().to_string();
    assert!(e.contains("62 TiB"), "{e}");
}

/// A package with several VMs is refused when probed (only the first would
/// be made), as an OVF and as an OVA. One VM inside a collection, as VCD exports a vApp, is
/// fine.
#[test]
fn packages_with_several_vms_are_refused() {
    let doc = |systems: &str| {
        format!(
            r#"<Envelope xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1"><VirtualSystemCollection ovf:id="pair">{systems}</VirtualSystemCollection></Envelope>"#
        )
    };
    let two = doc(r#"<VirtualSystem ovf:id="a"/><VirtualSystem ovf:id="b"/>"#);
    let dir = tempfile::tempdir().unwrap();
    let ovf = dir.path().join("pair.ovf");
    std::fs::write(&ovf, &two).unwrap();
    let ova = dir.path().join("pair.ova");
    std::fs::write(&ova, build(&[("pair.ovf", two.as_bytes())])).unwrap();
    for path in [&ovf, &ova] {
        let e = crate::probe(path).unwrap_err().to_string();
        assert!(e.contains("describes 2 VMs"), "{e}");
    }
    std::fs::write(&ovf, doc(r#"<VirtualSystem ovf:id="a"/>"#)).unwrap();
    let one = crate::probe(&ovf).unwrap();
    assert_eq!(one.appliance.unwrap().name.as_deref(), Some("pair"));
}

/// Sizes come with each one's hardware (items limited by `ovf:configuration`, a disk only the
/// large one has); properties with their full ids, categories, limits, choices and defaults.
#[test]
fn reads_sizes_with_their_hardware_and_properties() {
    let a = parse(APPLIANCE).unwrap().appliance;
    let sizes: Vec<(&str, &str, bool)> = (a.sizes.iter())
        .map(|s| (s.id.as_str(), s.label.as_str(), s.default))
        .collect();
    assert_eq!(
        sizes,
        [
            ("tiny", "Tiny", false),
            ("small", "Small", true),
            ("large", "Large", false)
        ]
    );
    let hw = |cpus, mem, disks: &[u64]| ApplianceHardware {
        cpus: Some(cpus),
        memory_mib: Some(mem),
        nics: 1,
        disk_bytes: disks.to_vec(),
    };
    assert_eq!(
        a.vms[0].hardware,
        [
            hw(1, 128, &[32 << 20]),
            hw(2, 256, &[32 << 20]),
            hw(2, 512, &[32 << 20, 64 << 20])
        ]
    );
    assert_eq!(a.hardware(None), Some(&hw(2, 256, &[32 << 20])));

    let ids: Vec<&str> = a.properties.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "vami.hostname.baud-appliance",
            "vami.mode.baud-appliance",
            "root.password",
            "ssh.enabled",
            "workers",
            "build"
        ]
    );
    let p = |id: &str| a.properties.iter().find(|p| p.id == id).unwrap();
    let host = p("vami.hostname.baud-appliance");
    assert_eq!(
        (host.label.as_str(), host.category.as_deref(), host.kind),
        (
            "Host name",
            Some("Networking"),
            PropertyKind::Text {
                min_len: Some(1),
                max_len: Some(63)
            }
        )
    );
    assert_eq!(p("vami.mode.baud-appliance").choices, ["dhcp", "static"]);
    let password = p("root.password");
    assert!(password.password && password.configurable);
    assert_eq!(password.category.as_deref(), Some("Access"));
    assert_eq!(p("ssh.enabled").kind, PropertyKind::Boolean);
    let workers = p("workers");
    assert_eq!(workers.kind, PropertyKind::Integer { min: 1, max: 64 });
    assert_eq!(workers.category.as_deref(), Some("Tuning"));
    assert_eq!(
        (workers.default_at(None), workers.default_at(Some("large"))),
        ("2", "4")
    );
    assert!(!p("build").configurable);
    assert_eq!(a.settable().count(), 5);
}

/// For a platform that takes only an OVF's default, a size is resolved in the descriptor: what
/// other sizes have goes (a disk only they use too), and property values become that size's.
#[test]
fn resolves_a_size_in_the_descriptor() {
    let (tiny, unused) = edit::resolve_size(APPLIANCE, "tiny").unwrap();
    assert!(unused.is_empty(), "the data disk has no file");
    for gone in [
        "DeploymentOptionSection",
        "configuration=",
        "<Value",
        "diskId=\"data\"",
    ] {
        assert!(!tiny.contains(gone), "{gone} is left");
    }
    let p = parse(&tiny).unwrap();
    assert!(p.appliance.sizes.is_empty());
    let hw = &p.appliance.vms[0].hardware[0];
    assert_eq!((hw.cpus, hw.memory_mib), (Some(1), Some(128)));
    assert_eq!(hw.disk_bytes, [32 << 20]);
    assert_eq!(p.disks.len(), 1);
    assert_eq!(p.files.len(), 1, "the system disk's file stays");

    let large = parse(&edit::resolve_size(APPLIANCE, "large").unwrap().0).unwrap();
    let hw = &large.appliance.vms[0].hardware[0];
    assert_eq!((hw.cpus, hw.memory_mib), (Some(2), Some(512)));
    assert_eq!(hw.disk_bytes, [32 << 20, 64 << 20]);
    let workers = large
        .appliance
        .properties
        .iter()
        .find(|p| p.id == "workers")
        .unwrap();
    assert_eq!(workers.default, "4");

    // A disk with a file of its own that only another size uses: the file goes too.
    let filed = APPLIANCE
        .replace(
            r#"ovf:diskId="data""#,
            r#"ovf:diskId="data" ovf:fileRef="file2""#,
        )
        .replace(
            "<References>",
            r#"<References><File ovf:href="data.vmdk" ovf:id="file2"/>"#,
        );
    let (tiny, unused) = edit::resolve_size(&filed, "tiny").unwrap();
    assert_eq!(unused, ["data.vmdk"]);
    assert_eq!(parse(&tiny).unwrap().files.len(), 1);
    assert!(edit::resolve_size(&filed, "large").unwrap().1.is_empty());
}

/// A Cloud Director `ProductSectionList` (shaped after API 39.1's): the values go in each
/// property's `Value`, replacing the one there, and nothing else changes.
#[test]
fn sets_property_values_in_a_product_section_list() {
    let list = r#"<?xml version="1.0" encoding="UTF-8"?>
<ProductSectionList xmlns="http://www.vmware.com/vcloud/v1.5" xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1">
    <ovf:ProductSection ovf:class="vami" ovf:instance="baud-appliance" ovf:required="false">
        <ovf:Info>Network settings</ovf:Info>
        <ovf:Property ovf:key="hostname" ovf:type="string" ovf:userConfigurable="true" ovf:value="appliance">
            <ovf:Label>Host name</ovf:Label>
            <ovf:Value ovf:value="appliance"/>
        </ovf:Property>
        <ovf:Property ovf:key="mode" ovf:type="string" ovf:userConfigurable="true" ovf:value="dhcp"/>
    </ovf:ProductSection>
    <ovf:ProductSection ovf:required="false">
        <ovf:Info>Appliance settings</ovf:Info>
        <ovf:Property ovf:key="root.password" ovf:password="true" ovf:type="string" ovf:userConfigurable="true" ovf:value=""/>
        <ovf:Property ovf:key="hostname" ovf:type="string" ovf:value="other"/>
    </ovf:ProductSection>
</ProductSectionList>"#;
    let values: BTreeMap<String, String> = [
        ("vami.hostname.baud-appliance", "web-01"),
        ("root.password", "s3cret&<\""),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let out = edit::set_property_values(list, &values).unwrap();
    let want = list
        .replace(
            r#"<ovf:Value ovf:value="appliance"/>
        </ovf:Property>"#,
            r#"
        <ovf:Value ovf:value="web-01"/></ovf:Property>"#,
        )
        .replace(
            r#"ovf:userConfigurable="true" ovf:value=""/>"#,
            r#"ovf:userConfigurable="true" ovf:value=""><ovf:Value ovf:value="s3cret&amp;&lt;&quot;"/></ovf:Property>"#,
        );
    assert_eq!(out, want);
}

/// The OVF environment a guest reads: every property under its full key, escaped.
#[test]
fn writes_the_ovf_environment() {
    let doc = environment(
        ("VMware ESXi", "8.0.3"),
        &[("vami.ip0.vm", "10.0.0.2"), ("note", "a&b\"<")],
    );
    let root = crate::xml::parse(&doc, OVF_DEPTH).unwrap();
    let env = root.child("Environment").unwrap();
    assert_eq!(
        env.path(&["PlatformSection", "Kind"]).unwrap().text,
        "VMware ESXi"
    );
    let props: Vec<(&str, &str)> = (env.child("PropertySection").unwrap().children.iter())
        .map(|p| (p.attr("key").unwrap(), p.attr("value").unwrap()))
        .collect();
    assert_eq!(props, [("vami.ip0.vm", "10.0.0.2"), ("note", "a&b\"<")]);
}
