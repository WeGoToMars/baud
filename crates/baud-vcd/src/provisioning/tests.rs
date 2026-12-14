//! Request bodies against golden files, and reply parsing against replies recorded on VCD 10.6
//! (API 39.1), trimmed, with hosts and names changed (`fixtures/provisioning/`).

use std::path::Path;

use super::bodies::{Nic, SourcedVm, instantiate_xml};
use super::disk_adapter;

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

/// A new disk gets the controller the site gives its type (LSI Logic, "3", for ESXi 6.0, whose
/// installer has no paravirtual driver); a type the site doesn't list gets paravirtual SCSI.
#[test]
fn a_new_disk_gets_the_sites_controller_for_its_type() {
    let hwv: serde_json::Value = serde_json::from_str(&golden("hwv-vmx-21.json")).unwrap();
    assert_eq!(disk_adapter(&hwv, "vmkernel6Guest"), "3");
    assert_eq!(disk_adapter(&hwv, "madeUpGuest64"), "5");
}
