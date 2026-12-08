use baud_core::{Hardware, Provider, VmSource, mock::Call};
use rune::{Ime, Key, KeyEvent, Mods};

use crate::testing::{Rt, appliance_ova, demo, iso_file, node, shown_text, states};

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

/// Picks `label` in the Guest OS picker, which starts blank.
fn pick_os(rt: &mut Rt, label: &str) {
    rt.click("newvm-os-trigger");
    let option = (rt.elements().into_iter())
        .find(|e| !e.exiting && e.text.as_deref() == Some(label))
        .unwrap_or_else(|| panic!("{label} among the guest OS types"));
    rt.click(&option.path);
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
    let waits = states(&rt, "newvm-submit").iter().any(|s| s == "disabled");
    assert!(waits, "Create waits for a guest OS to be picked");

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
    pick_os(&mut rt, "VMware ESXi 8.0 or later");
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
    pick_os(&mut rt, "Ubuntu Linux (64-bit)");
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
    pick_os(&mut rt, "Ubuntu Linux (64-bit)");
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

/// Clicks `key` in the New VM dialog, scrolling its body down with the wheel, as the user
/// would, until it's in view.
#[track_caller]
fn click_below(rt: &mut Rt, key: &str) {
    for _ in 0..30 {
        if rt.try_click(key).is_ok() {
            return;
        }
        let (area, _) = rt.presented("new-vm-dialog").expect("the dialog");
        rt.wheel(area[0] + area[2] / 2.0, area[1] + area[3] / 2.0, -120.0);
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
    }
    panic!("couldn't scroll {key} into view");
}

/// Replaces what the field keyed `key` holds with `value`.
fn retype(rt: &mut Rt, key: &str, value: &str) {
    click_below(rt, key);
    let all = Mods {
        cmd: true,
        ..Mods::default()
    };
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: all,
    });
    // Typed key by key: a password field takes no input method.
    for ch in value.chars() {
        rt.key(KeyEvent::from(Key::Text(ch.into())));
    }
}

/// Whether some shown element under `key` reads `text`.
fn shows(rt: &rune::Runtime<crate::State>, key: &str, text: &str) -> bool {
    (rt.elements().iter())
        .any(|e| !e.exiting && e.path.contains(key) && e.text.as_deref() == Some(text))
}

#[test]
fn creates_an_appliance_at_a_picked_size_with_its_properties_set() {
    const PASSWORD: &str = "newvm-prop-root.password";
    let dir = tempfile::tempdir().unwrap();
    let ova = appliance_ova(dir.path());
    let (mut rt, provider) = demo(SIZE);
    rt.wait_for("New VM", |ui| ui.find("new-vm").is_some());
    rt.click("new-vm");
    ready(&mut rt);
    enter(&mut rt, "newvm-name", "appliance-lab");
    rt.click("newvm-source/segment2");
    choose(&mut rt, ova);
    rt.wait_for("the Size picker", |ui| {
        ui.find("newvm-size-trigger").is_some()
    });

    // A size brings its hardware, and the defaults that differ by size.
    rt.click("newvm-size-trigger");
    let large = (rt.elements().into_iter())
        .find(|e| !e.exiting && e.path.contains("newvm-size") && e.text.as_deref() == Some("Large"))
        .expect("the Large size");
    rt.click(&large.path);
    rt.wait_for("the large size's workers", |ui| {
        shows(ui, "newvm-prop-workers", "4")
    });

    // A value its property won't take holds Create back, saying why, and isn't shown.
    retype(&mut rt, PASSWORD, "short");
    rt.wait_for("the password's limit", |ui| {
        shows(ui, "newvm-properties", "at least 8 characters")
    });
    assert!(states(&rt, "newvm-submit").iter().any(|s| s == "disabled"));
    let shown = rt.elements();
    assert!(
        !shown
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|t| t.contains("short")))
    );
    retype(&mut rt, PASSWORD, "dummy-password");

    // A boolean is picked as true or false, as a list of values is.
    for (key, choice) in [
        ("ssh.enabled", "true"),
        ("vami.mode.baud-appliance", "static"),
    ] {
        let key = format!("newvm-prop-{key}");
        click_below(&mut rt, &format!("{key}-trigger"));
        let item = (rt.elements().into_iter())
            .find(|e| !e.exiting && e.path.contains(&key) && e.text.as_deref() == Some(choice))
            .unwrap_or_else(|| panic!("{choice} in {key}"));
        rt.click(&item.path);
    }
    rt.click("newvm-submit");
    created(&mut rt, "appliance-lab");

    // The size and only the values moved off their defaults reach the provider.
    let spec = provider
        .created_specs()
        .pop()
        .expect("the provider got the VM");
    let VmSource::Appliance {
        size, properties, ..
    } = &spec.source
    else {
        panic!("made from the appliance");
    };
    assert_eq!(size.as_deref(), Some("large"));
    assert_eq!((spec.cpus, spec.memory_mib), (Some(2), Some(512)));
    let set: Vec<(&str, &str)> = (properties.0.iter())
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        set,
        [
            ("root.password", "dummy-password"),
            ("ssh.enabled", "true"),
            ("vami.mode.baud-appliance", "static"),
        ]
    );
}
