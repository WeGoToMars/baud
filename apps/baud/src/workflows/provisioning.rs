use baud_core::{Hardware, Provider, mock::Call};
use rune::{Ime, Key, KeyEvent, Mods};

use crate::testing::{Rt, demo, iso_file, node, shown_text, states};

const SIZE: (f32, f32) = (1240.0, 920.0);

fn enter(rt: &mut Rt, key: &str, value: &str) {
    rt.click(key);
    rt.ime(Ime::Commit(value.into()));
}

fn choose(rt: &mut Rt, path: std::path::PathBuf) {
    rt.click("newvm-choose");
    assert!(rt.file_dialog().is_some(), "Choose opens a file dialog");
    rt.resolve_file_dialog(Some(path)).unwrap();
}

fn ready(rt: &mut Rt) {
    rt.wait_for("the New VM options", |ui| ui.find("newvm-source").is_some());
}

fn created(rt: &mut Rt, name: &str) {
    rt.wait_for(name, |ui| {
        ui.elements()
            .iter()
            .any(|e| !e.exiting && e.path.contains("table") && e.text.as_deref() == Some(name))
    });
}

fn drive_shows(rt: &mut Rt, provider: &dyn Provider, name: &str, iso: &str) {
    created(rt, name);
    let vm = futures::executor::block_on(provider.list_vms(false))
        .unwrap()
        .into_iter()
        .find(|vm| vm.name == name)
        .expect("the provider created the VM");
    rt.click(&crate::row_key(&vm.r#ref));
    rt.wait_for("the ISO in the new VM's drive", |ui| {
        shown_text(ui, "media-iso").as_deref() == Some(iso)
    });
}

#[test]
fn creates_a_blank_vm_in_an_existing_vapp_after_its_options_load() {
    let (mut rt, provider) = demo(SIZE);
    rt.wait_for("New VM", |ui| ui.find("new-vm").is_some());
    let options = provider.hold(Call::NewVmOptions, None);
    rt.click("new-vm");
    options.wait_entered();
    enter(&mut rt, "newvm-name", "blank-lab");
    assert!(states(&rt, "newvm-submit").iter().any(|s| s == "disabled"));
    options.open();
    ready(&mut rt);

    rt.click("newvm-vapp-trigger");
    let entries = rt.elements();
    let choice = |name| {
        entries
            .iter()
            .find(|el| {
                !el.exiting && el.path.contains("newvm-vapp") && el.text.as_deref() == Some(name)
            })
            .unwrap_or_else(|| panic!("{name} in the vApp picker"))
    };
    let own = choice("desktop-lab · 2 VMs");
    let other = choice("shared · Owned by instructor · 1 VM");
    assert!(own.rect[1] < other.rect[1], "your vApps are offered first");
    rt.click(&own.path);
    rt.click("newvm-os-trigger");
    let esxi = rt
        .elements()
        .into_iter()
        .find(|e| !e.exiting && e.text.as_deref() == Some("VMware ESXi 8.0 or later"))
        .expect("ESXi among the guest OS types");
    rt.click(&esxi.path);
    rt.click("newvm-nested");

    rt.click("newvm-memory/value/input");
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.ime(Ime::Commit("1.1".into()));
    rt.click("newvm-submit");
    created(&mut rt, "blank-lab");
    let vms = futures::executor::block_on(provider.list_vms(false)).unwrap();
    let made = vms.iter().find(|vm| vm.name == "blank-lab").unwrap();
    assert_eq!(made.memory_mib, Some(1128));
    assert_eq!(
        made.group.as_ref().map(|group| group.name.as_str()),
        Some("desktop-lab")
    );
    assert_eq!(node(&rt, &crate::row_key(&made.r#ref))["level"], 2);
    let hardware = futures::executor::block_on(Hardware::get(&*provider, &made.r#ref)).unwrap();
    assert_eq!(hardware.guest_os.as_deref(), Some("vmkernel8Guest"));
    assert_eq!(hardware.nested_virtualization, Some(true));
}

#[test]
fn creates_a_vm_using_the_selected_catalog_iso() {
    const ISO: &str = "kali-linux-2025.3-installer-amd64.iso";
    let (mut rt, provider) = demo(SIZE);
    rt.wait_for("New VM", |ui| ui.find("new-vm").is_some());
    rt.click("new-vm");
    ready(&mut rt);
    enter(&mut rt, "newvm-name", "catalog-lab");
    rt.click("newvm-source/segment1");
    rt.wait_for("the ISO picker", |ui| {
        ui.find("newvm-iso-trigger").is_some()
    });
    assert!(states(&rt, "newvm-submit").iter().any(|s| s == "disabled"));

    rt.click("newvm-iso-trigger");
    let option = rt
        .elements()
        .into_iter()
        .find(|e| !e.exiting && e.text.as_deref() == Some(ISO))
        .expect("the named catalog ISO");
    rt.click(&option.path);
    rt.set_viewport((900.0, 520.0), 1.0);
    rt.settle_all();
    rt.frame(0.0);
    rt.click("newvm-submit");
    rt.set_viewport(SIZE, 1.0);
    drive_shows(&mut rt, &*provider, "catalog-lab", ISO);
}

#[test]
fn recovers_from_an_unreadable_file_and_creates_a_vm_with_the_uploaded_iso() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("not-an-image.txt");
    std::fs::write(&bad, b"hello").unwrap();
    let iso = iso_file(dir.path(), "install-lab.iso");

    let (mut rt, provider) = demo(SIZE);
    rt.wait_for("New VM", |ui| ui.find("new-vm").is_some());
    rt.click("new-vm");
    ready(&mut rt);
    enter(&mut rt, "newvm-name", "local-lab");
    rt.click("newvm-source/segment2");

    choose(&mut rt, bad);
    rt.wait_for("the file rejection", |ui| {
        ui.find("newvm-probe-failed").is_some()
    });
    assert!(states(&rt, "newvm-submit").iter().any(|s| s == "disabled"));

    choose(&mut rt, iso);
    rt.wait_for("the ISO description", |ui| ui.find("newvm-image").is_some());
    rt.click("newvm-submit");
    drive_shows(&mut rt, &*provider, "local-lab", "install-lab.iso");
}
