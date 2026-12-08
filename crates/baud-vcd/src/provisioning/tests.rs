//! Request bodies against golden files, and reply parsing against replies recorded on VCD 10.6
//! (API 39.1), trimmed, with hosts and names changed (`fixtures/provisioning/`).

use std::path::Path;

use super::bodies::{BlankVm, Nic, SourcedVm, compose_xml, instantiate_xml};

fn golden(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/provisioning")
        .join(name);
    std::fs::read_to_string(path)
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}

#[test]
fn instantiation_puts_the_first_nic_on_the_network_and_the_rest_on_none() {
    let net = (
        "Blue_Team".to_owned(),
        "https://vcd.example/api/network/aaaaaaaa-0000-4000-8000-000000000004".to_owned(),
    );
    let nics = [
        Nic {
            index: 0,
            adapter: Some("VMXNET3".into()),
        },
        Nic {
            index: 1,
            adapter: Some("E1000".into()),
        },
    ];
    let xml = instantiate_xml(
        "https://vcd.example/api/vAppTemplate/vappTemplate-11111111-2222-4333-8444-555555555555",
        &SourcedVm {
            name: "baud-test-disk",
            vm: "https://vcd.example/api/vAppTemplate/vm-66666666-7777-4888-9999-000000000000",
            nics: &nics,
            storage: None,
        },
        Some(&net),
    );
    assert_eq!(xml, golden("instantiate.xml"));
    let item = SourcedVm {
        name: "x",
        vm: "v",
        nics: &[],
        storage: None,
    };
    let none = instantiate_xml("t", &item, None);
    assert!(!none.contains("InstantiationParams"), "{none}");
}

/// ESXi 7.0 dropped the LSI Logic drivers, so its installer finds a disk only on paravirtual
/// SCSI; ESXi 6.0 and older have no paravirtual driver and keep LSI Logic SAS.
#[test]
fn a_new_esxi_vm_gets_a_disk_its_installer_sees() {
    let adapter = |os| {
        let blank = BlankVm {
            name: "esx",
            os,
            cpus: 2,
            memory_mib: 8192,
            disk_mib: 32768,
            hardware: "vmx-21",
            storage: None,
        };
        let xml = compose_xml(&blank, None);
        let disk = xml.split_once("<DiskSettings>").unwrap().1;
        let code = disk.split_once("<AdapterType>").unwrap().1;
        code.split_once('<').unwrap().0.to_owned()
    };
    assert_eq!(adapter("vmkernel8Guest"), "5", "paravirtual SCSI");
    assert_eq!(adapter("vmkernel7Guest"), "5");
    assert_eq!(adapter("vmkernel6Guest"), "4", "LSI Logic SAS");
}
