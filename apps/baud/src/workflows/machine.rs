use baud_core::{
    Boot, Hardware, IpMode, Networking, PowerState, Provider, SHUT_DOWN_FIRST, Snapshots,
};
use futures::executor::block_on;
use rune::{Ime, Key, KeyEvent, Mods};

use super::{select_vm, shows};
use crate::testing::{Rt, demo, modal, states};

const TALL: (f32, f32) = (1240.0, 1800.0);

#[test]
fn edits_a_machines_boot_delay_and_cpus() {
    let (mut rt, provider) = demo(TALL);
    let pve = baud_core::ObjectRef::new(
        provider.info().conn,
        baud_core::ObjectKind::Vm,
        "vm-pve-test",
    );
    provider.panic_on(baud_core::mock::Call::AllowedActions, Some(&pve));
    let vm = select_vm(&mut rt, &*provider, "pve-test");
    rt.wait_for("Retry after the failed permissions read", |ui| {
        ui.find("permissions-retry").is_some()
    });
    rt.click("permissions-retry");
    rt.wait_for("the recovered permissions", |ui| {
        ui.find("permissions-failed").is_none() && ui.find("power/On").is_some()
    });
    rt.wait_for("the boot summary", |ui| ui.find("boot-summary").is_some());
    rt.click("edit-boot");
    rt.wait_for("the boot delay control", |ui| {
        ui.find("boot-delay").is_some()
    });
    for _ in 0..2 {
        rt.click("boot-delay/stepper/increment");
    }
    rt.click("boot-submit");
    rt.wait_for("the boot dialog to close", |ui| {
        ui.find("boot-submit").is_none()
    });
    assert_eq!(
        block_on(Boot::get(&*provider, &vm)).unwrap().delay_ms,
        Some(2000)
    );

    rt.click("edit-hardware");
    rt.wait_for("the CPU control", |ui| ui.find("hw-cpus").is_some());
    rt.click("hw-cpus/stepper/increment");
    let original = block_on(provider.list_vms(false))
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.r#ref == vm)
        .unwrap();
    let mut running = original.clone();
    running.power = PowerState::On;
    provider.set_vm(running.clone());

    let late = provider.hold(baud_core::mock::Call::HardwareApply, Some(&vm));
    rt.click("hw-submit");
    late.wait_entered();
    rt.click("hw-cancel");
    assert!(rt.find("hw-submit").is_none());
    late.open();
    // The headline alone is the toast's title; the reason goes on the line under it.
    rt.wait_for("the late refusal to appear in a notice", |ui| {
        ui.elements()
            .iter()
            .any(|el| !el.exiting && el.text.as_deref() == Some("Edit hardware of pve-test failed"))
    });

    let restore = || {
        let mut stopped = original.clone();
        stopped.fetched_at = std::time::SystemTime::now();
        provider.put_vm(stopped);
    };
    restore();
    rt.wait_for("the stopped VM's controls", |ui| {
        ui.find("power/On").is_some()
    });
    rt.click("edit-hardware");
    rt.wait_for("the reopened CPU control", |ui| {
        ui.find("hw-cpus").is_some()
    });
    rt.click("hw-cpus/stepper/increment");
    provider.set_vm(running);
    rt.click("hw-submit");
    rt.wait_for("the provider's refusal in the editor", |ui| {
        ui.find("hw-failure").is_some()
    });
    assert_eq!(block_on(Hardware::get(&*provider, &vm)).unwrap().cpus, 4);

    restore();
    rt.wait_for("the CPU edit to be available again", |ui| {
        ui.find("hw-submit").is_some() && !states(ui, "hw-submit").iter().any(|s| s == "disabled")
    });
    rt.click("hw-submit");
    rt.wait_for("the hardware dialog to close", |ui| {
        ui.find("hw-submit").is_none()
    });
    assert_eq!(block_on(Hardware::get(&*provider, &vm)).unwrap().cpus, 5);
}

/// Keyboard focus selects a number field's value, so typing replaces it, and Undo puts it back;
/// a click places the caret. A new disk removed while its field has focus can't change
/// another row.
#[test]
fn types_over_hardware_numbers_and_drops_a_new_disk() {
    let (mut rt, provider) = demo(TALL);
    let vm = select_vm(&mut rt, &*provider, "pve-test");
    rt.wait_for("the hardware summary", |ui| {
        ui.find("edit-hardware").is_some()
    });
    rt.click("edit-hardware");
    rt.wait_for("the CPU control", |ui| ui.find("hw-cpus").is_some());
    fn form(rt: &Rt) -> &crate::hardware::HardwareForm {
        modal!(rt.state, Hardware).expect("the hardware editor")
    }
    let cmd = |c| KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    };
    let focus = |rt: &mut Rt, key: &'static str| {
        rt.update(move |_, tx| tx.focus(key, false));
        rt.frame(0.0);
    };
    let disks = |rt: &Rt| -> Vec<_> { form(rt).disks.iter().map(|d| d.value()).collect() };
    assert_eq!(form(&rt).cpus.value(), Some(4.0));
    let before = disks(&rt);

    focus(&mut rt, "hw-cpus");
    assert_eq!(form(&rt).cpus.edit().selected(), "4");
    rt.key(KeyEvent::from(Key::Text("6".into())));
    rt.frame(0.0);
    assert_eq!(form(&rt).cpus.value(), Some(6.0), "typing replaced the 4");
    rt.key(cmd('z'));
    rt.frame(0.0);
    assert_eq!(form(&rt).cpus.value(), Some(4.0), "Undo put the 4 back");

    rt.click("hw-memory");
    rt.frame(0.0);
    assert!(form(&rt).memory_gb.is_focused());
    assert_eq!(
        form(&rt).memory_gb.edit().selected(),
        "",
        "a click places the caret"
    );

    rt.click("hw-add-disk");
    rt.wait_for("the new disk's field", |ui| {
        ui.find("hw-new-disk").is_some()
    });
    focus(&mut rt, "hw-new-disk");
    rt.key(KeyEvent::from(Key::Text("5".into())));
    rt.frame(0.0);
    let new = |rt: &Rt| form(rt).new_disk.as_ref().and_then(|d| d.value());
    assert_eq!(new(&rt), Some(5.0));

    // Typing just as the new disk goes changes no field, whether the key reaches its old field
    // or Rune has moved focus on by then.
    let others = |rt: &Rt| (form(rt).cpus.value(), form(rt).memory_gb.value());
    let was = others(&rt);
    rt.update(|s, _| modal!(mut s, Hardware).unwrap().new_disk = None);
    rt.key(KeyEvent::from(Key::Text("7".into())));
    rt.frame(0.0);
    assert!(form(&rt).new_disk.is_none());
    assert!(rt.find("hw-new-disk").is_none());
    assert_eq!(disks(&rt), before, "the disks are as they were");
    assert_eq!(others(&rt), was, "and so are the other fields");

    // Added again, the disk starts from the default size, not what was typed.
    rt.click("hw-add-disk");
    rt.wait_for("the new disk's field", |ui| {
        ui.find("hw-new-disk").is_some()
    });
    assert_eq!(new(&rt), Some(baud_core::tuning::NEW_DISK_GIB));

    rt.click("hw-cancel");
    assert!(rt.find("hw-submit").is_none());
    assert_eq!(block_on(Hardware::get(&*provider, &vm)).unwrap().cpus, 4);
}

/// Guest OS and nested virtualization edits require the VM to be powered off.
#[test]
fn changes_the_guest_os_type_and_exposes_hardware_virtualization() {
    let (mut rt, provider) = demo(TALL);
    let vm = select_vm(&mut rt, &*provider, "pfsense-edge");
    rt.wait_for("the hardware summary", |ui| {
        ui.find("edit-hardware").is_some()
    });
    rt.click("edit-hardware");
    rt.wait_for("the hardware virtualization switch", |ui| {
        ui.find("hw-nested").is_some()
    });
    let off = block_on(provider.list_vms(false))
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.r#ref == vm)
        .unwrap();
    let put = |power| {
        let mut row = off.clone();
        row.power = power;
        row.fetched_at = std::time::SystemTime::now();
        provider.put_vm(row);
    };
    put(PowerState::On);
    rt.click("hw-nested");
    rt.wait_for("the shut-down note under the switch", |ui| {
        shows(ui, SHUT_DOWN_FIRST) && states(ui, "hw-submit").iter().any(|s| s == "disabled")
    });

    put(PowerState::Off);
    rt.click("hw-os-trigger");
    let esxi = rt
        .elements()
        .into_iter()
        .find(|e| !e.exiting && e.text.as_deref() == Some("VMware ESXi 8.0 or later"))
        .expect("ESXi among the guest OS types");
    rt.click(&esxi.path);
    rt.wait_for("Apply to be available", |ui| {
        !states(ui, "hw-submit").iter().any(|s| s == "disabled")
    });
    rt.click("hw-submit");
    rt.wait_for("the hardware dialog to close", |ui| {
        ui.find("hw-submit").is_none()
    });
    let now = block_on(Hardware::get(&*provider, &vm)).unwrap();
    assert_eq!(now.guest_os.as_deref(), Some("vmkernel8Guest"));
    assert_eq!(now.nested_virtualization, Some(true));
}

#[test]
fn rejects_an_invalid_address_then_updates_the_selected_adapter() {
    let (mut rt, provider) = demo(TALL);
    let vm = select_vm(&mut rt, &*provider, "pfsense-edge");
    rt.wait_for("the network adapters", |ui| ui.find("nic-edit/2").is_some());
    let adapters = || block_on(Networking::nics(&*provider, &vm)).unwrap().nics;
    let original = adapters();

    rt.click("nic-edit/2");
    rt.wait_for("the network picker", |ui| {
        ui.find("nic-network-trigger").is_some()
    });
    rt.click("nic-network-trigger");
    rt.click("nic-network-option-Lessons");
    rt.click("nic-mode/segment2");
    rt.click("nic-ip");
    rt.ime(Ime::Commit("10.1.1.300".into()));
    rt.frame(0.0);
    assert!(states(&rt, "nic-submit").iter().any(|s| s == "disabled"));
    assert_eq!(adapters(), original);

    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.ime(Ime::Commit("fe80::1".into()));
    rt.click("nic-submit");
    rt.wait_for("the manual address to save", |ui| {
        ui.find("nic-submit").is_none()
    });
    let manual = adapters().into_iter().find(|nic| nic.id == "2").unwrap();
    assert_eq!(
        (manual.ip_mode, manual.ip.as_deref()),
        (Some(IpMode::Manual), Some("fe80::1"))
    );
    rt.click("nic-edit/2");
    rt.wait_for("the adapter to reopen", |ui| {
        ui.find("nic-mode/segment0").is_some()
    });
    rt.click("nic-mode/segment0");
    rt.click("nic-submit");
    rt.wait_for("the NIC editor to close", |ui| {
        ui.find("nic-submit").is_none()
    });
    let changed = adapters();
    assert_eq!(&changed[..2], &original[..2]);
    let edited = changed.iter().find(|n| n.id == "2").unwrap();
    assert_eq!(
        (edited.network.as_deref(), edited.ip_mode, edited.connected),
        (Some("Lessons"), Some(IpMode::Dhcp), true)
    );

    rt.click("nic-edit/1");
    rt.click("nic-remove");
    rt.wait_for("the remove confirmation", |ui| {
        ui.find("nic-remove-ok").is_some()
    });
    assert_eq!(adapters(), changed);
    rt.click("nic-remove-ok");
    rt.wait_for("the removed adapter to disappear", |ui| {
        ui.find("nic-edit/1").is_none()
    });
    assert!(adapters().iter().all(|n| n.id != "1"));

    rt.click("nic-add");
    rt.wait_for("the add-adapter network picker", |ui| {
        ui.find("nic-network-trigger").is_some()
    });
    rt.click("nic-network-trigger");
    rt.click("nic-network-option-lab-isolated");
    rt.click("nic-submit");
    rt.wait_for("the add-adapter dialog to close", |ui| {
        ui.find("nic-submit").is_none()
    });
    let added = adapters();
    assert_eq!(added.len(), original.len());
    let new = added
        .iter()
        .find(|n| !original.iter().any(|old| old.id == n.id))
        .expect("a newly added adapter");
    assert_eq!(new.network.as_deref(), Some("lab-isolated"));
}

#[test]
fn takes_reverts_and_deletes_a_named_snapshot() {
    let (mut rt, provider) = demo(TALL);
    let vm = select_vm(&mut rt, &*provider, "agentbox");
    let snapshots = || block_on(Snapshots::list(&*provider, &vm)).unwrap();
    let before = snapshots();
    let old = before
        .iter()
        .find(|s| s.includes_memory == Some(false))
        .unwrap();
    rt.wait_for("snapshot actions", |ui| ui.find("snapshot-take").is_some());
    rt.click("snapshot-take");
    rt.click("snapshot-name");
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.ime(Ime::Commit("Before patch".into()));
    rt.click("snapshot-submit");
    rt.wait_for("the named snapshot", |ui| {
        ui.elements()
            .iter()
            .any(|e| e.text.as_deref() == Some("Before patch"))
    });
    let made = snapshots()
        .into_iter()
        .find(|s| s.name == "Before patch")
        .unwrap();
    assert!(made.is_current);

    menu(&mut rt, old);
    rt.click("snapshot-revert");
    let power = || {
        block_on(provider.list_vms(false))
            .unwrap()
            .into_iter()
            .find(|r| r.r#ref == vm)
            .unwrap()
            .power
    };
    assert_eq!(power(), PowerState::On, "reverting waits for confirmation");
    rt.click("snapshot-confirm-ok");
    rt.wait_for("the guest to be powered off", |_| {
        power() == PowerState::Off
    });
    assert!(
        snapshots()
            .iter()
            .any(|s| s.r#ref == old.r#ref && s.is_current)
    );

    menu(&mut rt, &made);
    rt.click("snapshot-delete");
    assert!(snapshots().iter().any(|s| s.r#ref == made.r#ref));
    rt.click("snapshot-confirm-ok");
    rt.wait_for("the snapshot to disappear", |ui| {
        ui.find(&format!("snapshot/{}", made.r#ref.id)).is_none()
    });
    assert_eq!(snapshots().len(), before.len());
    assert!(snapshots().iter().all(|s| s.r#ref != made.r#ref));
}

fn menu(rt: &mut Rt, snapshot: &baud_core::Snapshot) {
    let row = format!("snapshot/{}", snapshot.r#ref.id);
    let (x, y) = rt.find(&row).expect("the snapshot row");
    rt.pointer_move(x, y);
    rt.frame(0.0);
    let label = format!("Actions for {}", snapshot.name);
    let trigger = rt
        .elements()
        .into_iter()
        .find(|e| e.role == "button" && e.label.as_deref() == Some(&label))
        .expect("the snapshot actions button");
    rt.click(&trigger.path);
}
