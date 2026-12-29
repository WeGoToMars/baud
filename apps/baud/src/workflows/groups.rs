use std::sync::Arc;
use std::time::Duration;

use baud_core::mock::{Call, MockProvider};
use baud_core::{Groups, Leases, ObjectKind, ObjectRef, PowerState, Provider};
use futures::executor::block_on;
use rune::{Ime, Key, KeyEvent, Mods};

use super::shows;
use crate::row_key;
use crate::testing::{Rt, demo, node, shown_text, states};

fn desktop_lab() -> (Rt, Arc<MockProvider>, ObjectRef) {
    let (mut rt, provider) = demo((1240.0, 1400.0));
    let group = ObjectRef::new(
        provider.info().conn,
        ObjectKind::VmGroup,
        "vapp-desktop-lab",
    );
    let row = row_key(&group);
    rt.wait_for("the desktop-lab row", |ui| ui.find(&row).is_some());
    rt.click(&row);
    rt.wait_for("the vApp actions", |ui| {
        ui.find("vapp-more-trigger").is_some()
    });
    (rt, provider, group)
}

fn menu(rt: &mut Rt, item: &str) {
    rt.click("vapp-more-trigger");
    rt.click(item);
}

fn disabled(rt: &rune::Runtime<crate::State>, key: &str) -> bool {
    states(rt, key).iter().any(|state| state == "disabled")
}

fn busy(rt: &rune::Runtime<crate::State>, row: &str) -> bool {
    fn progress(element: &rune::rune_json::Value) -> bool {
        element["role"] == "progress-indicator"
            || element["children"]
                .as_array()
                .is_some_and(|children| children.iter().any(progress))
    }
    progress(&node(rt, row))
}

#[test]
fn powers_down_vapp_members_before_deleting_the_group() {
    let (mut rt, provider, group) = desktop_lab();
    let names = ["ubuntu-26", "win11-build"];
    let inventory = || block_on(provider.list_vms(false)).unwrap();
    let members = names.map(|name| {
        inventory()
            .into_iter()
            .find(|vm| vm.name == name)
            .unwrap()
            .r#ref
    });
    let rows = members.each_ref().map(row_key);
    let power = || {
        members
            .each_ref()
            .map(|id| inventory().iter().find(|vm| &vm.r#ref == id).unwrap().power)
    };

    rt.click("vapp-more-trigger");
    assert!(disabled(&rt, "vapp-delete"));
    assert_eq!(
        node(&rt, "vapp-delete")["description"],
        "Power off the vApp first"
    );
    rt.click("vapp-delete");
    assert!(rt.find("confirm-dialog").is_none());
    rt.key(KeyEvent::from(Key::Escape));

    let power_off = provider.hold(Call::GroupApply, Some(&group));
    menu(&mut rt, "vapp/Off");
    let dialog = node(&rt, "confirm-dialog").to_string();
    assert!(dialog.contains("Owned by you"), "{dialog}");
    rt.click("confirm-ok");
    power_off.wait_entered();
    rt.wait_for("progress on both members", |ui| {
        rows.iter().all(|row| busy(ui, row))
    });
    // The server has applied Power off, and is still holding its reply.
    assert_eq!(power(), [PowerState::Off, PowerState::Suspended]);
    power_off.open();
    rt.wait_for("the power change to settle", |ui| {
        power() == [PowerState::Off, PowerState::Suspended] && rows.iter().all(|row| !busy(ui, row))
    });
    rt.click("vapp-more-trigger");
    assert!(disabled(&rt, "vapp-delete"));
    assert_eq!(
        node(&rt, "vapp-delete")["description"],
        "Discard the suspended state first"
    );
    rt.key(KeyEvent::from(Key::Escape));

    let discard = provider.hold(Call::GroupApply, Some(&group));
    menu(&mut rt, "vapp-discard");
    rt.click("confirm-ok");
    discard.wait_entered();
    rt.click("group-machine/ubuntu-26");
    rt.wait_for("the member's power control", |ui| {
        ui.find("power/On").is_some()
    });
    assert!(disabled(&rt, "power/On"));
    discard.open();
    rt.wait_for("the member to become available", |ui| {
        power() == [PowerState::Off; 2]
            && ui.find("power/On").is_some()
            && !disabled(ui, "power/On")
    });

    let group_row = row_key(&group);
    rt.click(&group_row);
    menu(&mut rt, "vapp-delete");
    assert!(
        node(&rt, "confirm-dialog")["description"]
            .as_str()
            .unwrap()
            .contains("ubuntu-26 and win11-build")
    );
    assert_eq!(provider.calls(Call::GroupApply), 2);
    provider.quiet_removals();
    rt.click("confirm-ok");
    rt.wait_for("both members and the group to disappear", |ui| {
        ui.find(&group_row).is_none() && rows.iter().all(|row| ui.find(row).is_none())
    });
    assert!(inventory().iter().all(|vm| !members.contains(&vm.r#ref)));
}

fn type_over(rt: &mut Rt, key: &str, value: &str) {
    rt.click(key);
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    if value.is_empty() {
        rt.key(KeyEvent::from(Key::Backspace));
    } else {
        rt.ime(Ime::Commit(value.into()));
    }
    rt.frame(0.0);
}

#[test]
fn renews_a_vapp_from_a_member_then_changes_its_lease_length() {
    let (mut rt, provider, group) = desktop_lab();
    let members = block_on(Groups::get(&*provider, &group)).unwrap().machines;
    let lease = |vm| block_on(Leases::get(&*provider, vm)).unwrap();
    let day = Duration::from_secs(86_400);
    let before = lease(&members[0]).runtime_expires_at.unwrap();
    rt.click("group-machine/ubuntu-26");
    rt.wait_for("the current lease and Renew", |ui| {
        shown_text(ui, "lease-runtime").is_some() && ui.find("renew-lease").is_some()
    });
    assert_eq!(shown_text(&rt, "lease-storage").as_deref(), Some("Never"));
    let shown = shown_text(&rt, "lease-runtime").unwrap();
    rt.click("renew-lease");
    rt.wait_for("the renewed date", |ui| {
        shown_text(ui, "lease-runtime").is_some_and(|date| date != shown)
    });
    let renewed = lease(&members[0]).runtime_expires_at.unwrap();
    assert!(renewed > before + 13 * day);
    assert_eq!(lease(&members[1]).runtime_expires_at, Some(renewed));

    rt.click("vapp-name");
    menu(&mut rt, "vapp-leases");
    rt.wait_for("the organization's lease limit", |ui| {
        shows(ui, "At most 14 days")
    });
    // The field's spin button, under its keyed group, carries the state.
    let invalid = |rt: &Rt| {
        node(rt, "vapp-lease-runtime")
            .to_string()
            .contains(r#""invalid""#)
    };
    assert!(!invalid(&rt));
    for value in ["20", ""] {
        type_over(&mut rt, "vapp-lease-runtime", value);
        // The limit turns red in place: nothing else repeats it.
        assert!(invalid(&rt) && shows(&rt, "At most 14 days"));
        assert!(!shows(&rt, "The runtime lease can be at most 14 d."));
        assert!(disabled(&rt, "vapp-leases-submit"));
    }
    type_over(&mut rt, "vapp-lease-runtime", "7");
    rt.click("vapp-leases-submit");
    rt.wait_for("the lease form to close", |ui| {
        ui.find("vapp-leases-submit").is_none()
    });
    let shortened = lease(&members[0]);
    assert_eq!(shortened.runtime_lease, Some(7 * day));
    assert!(shortened.runtime_expires_at < Some(renewed));
    assert_eq!(lease(&members[1]), shortened);
}

#[test]
fn renames_a_vapp_and_hands_it_to_another_owner() {
    let (mut rt, provider, group) = desktop_lab();
    let row = row_key(&group);
    menu(&mut rt, "vapp-rename");
    type_over(&mut rt, "vapp-rename-name", "");
    assert!(disabled(&rt, "vapp-rename-submit"));
    type_over(&mut rt, "vapp-rename-name", "web-lab");
    type_over(&mut rt, "vapp-rename-description", &"x".repeat(257));
    assert!(disabled(&rt, "vapp-rename-submit"));
    type_over(&mut rt, "vapp-rename-description", "Course desktops");
    rt.key(KeyEvent::from(Key::Enter));
    rt.ime(Ime::Commit("Keep current".into()));
    rt.click("vapp-rename-submit");
    rt.wait_for("the renamed vApp and its multiline notes", |ui| {
        shown_text(ui, "group-name").as_deref() == Some("web-lab")
            && ui.elements().iter().any(|el| {
                !el.exiting
                    && el.path.contains("vapp-details")
                    && el.text.as_ref().is_some_and(|text| {
                        text.contains("Course desktops") && text.contains("Keep current")
                    })
            })
    });
    assert!(
        node(&rt, &row)["name"]
            .as_str()
            .unwrap()
            .contains("web-lab")
    );
    for name in ["ubuntu-26", "win11-build"] {
        rt.click(&format!("group-machine/{name}"));
        assert_eq!(shown_text(&rt, "details-name").as_deref(), Some(name));
        assert_eq!(node(&rt, "vapp-name")["name"], "web-lab");
        rt.click("vapp-name");
    }

    rt.click("vapp-snapshot-take");
    type_over(&mut rt, "snapshot-name", "Before handoff");
    rt.click("snapshot-submit");
    rt.wait_for("the vApp snapshot in the inspector", |ui| {
        shown_text(ui, "vapp-snapshot").is_some_and(|label| label.starts_with("Before handoff"))
            && ui.find("vapp-snapshot-menu-trigger").is_some()
    });
    let detail = || block_on(Groups::get(&*provider, &group)).unwrap();
    let saved = detail()
        .snapshot
        .expect("the provider saved a group snapshot");
    assert_eq!(saved.name, "Before handoff");
    assert_eq!(saved.includes_memory, Some(false));
    rt.click("vapp-snapshot-menu-trigger");
    rt.click("vapp-snapshot-revert");
    assert!(shows(&rt, "Revert web-lab to “Before handoff”?"));
    let power = || {
        block_on(provider.list_vms(false))
            .unwrap()
            .into_iter()
            .find(|vm| vm.name == "ubuntu-26")
            .unwrap()
            .power
    };
    assert_eq!(power(), PowerState::On);
    rt.click("confirm-ok");
    rt.wait_for("the restored vApp to finish", |ui| {
        power() == PowerState::Off && ui.find("vapp/On").is_some() && !disabled(ui, "vapp/On")
    });

    menu(&mut rt, "vapp-owner");
    rt.wait_for("the owner picker", |ui| {
        ui.find("vapp-owner-picker-trigger").is_some()
    });
    assert!(disabled(&rt, "vapp-owner-submit"));
    rt.click("vapp-owner-picker-trigger");
    rt.ime(Ime::Commit("dana".into()));
    rt.wait_for("Dana in the filtered users", |ui| shows(ui, "Dana Reyes"));
    assert!(!shows(&rt, "Course Instructor"));
    rt.key(KeyEvent::from(Key::Enter));
    rt.click("vapp-owner-submit");
    rt.wait_for("the transferred vApp to leave Mine", |ui| {
        ui.find(&row).is_none()
    });
    assert_eq!(
        block_on(Groups::get(&*provider, &group)).unwrap().name,
        "web-lab"
    );

    rt.click("scope/segment1");
    rt.wait_for("the transferred vApp under Everyone's", |ui| {
        ui.find(&row).is_some()
    });
    rt.click(&row);
    assert_eq!(
        shown_text(&rt, "group-owner").as_deref(),
        Some("Owned by dana")
    );
    let vms = block_on(provider.list_vms(false)).unwrap();
    let transferred: Vec<_> = vms
        .iter()
        .filter(|vm| vm.group.as_ref().is_some_and(|g| g.r#ref == group))
        .collect();
    assert_eq!(transferred.len(), 2);
    assert!(
        transferred
            .iter()
            .all(|vm| vm.owner.as_ref().is_some_and(|owner| owner.name == "dana"))
    );
}
