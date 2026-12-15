use std::path::Path;

use baud_core::mock::{Call, MockProvider};
use baud_core::{
    Change, ChangeHint, ConnectionId, ObjectKind, ObjectRef, PowerState, Principal, Provider,
};
use baud_engine::Engine;
use futures::executor::block_on;
use rune::{Key, KeyEvent};

use super::{select_vm, shows};
use crate::testing::{Rt, demo, node, rt_with, shown_text, states};

const TALL: (f32, f32) = (1240.0, 1400.0);

fn open_inventory(conn: ConnectionId, config: &Path) -> (Rt, std::sync::Arc<MockProvider>) {
    let engine = Engine::new();
    let provider = MockProvider::demo(conn);
    engine.add_provider(provider.clone());
    let config = config.to_owned();
    let rt = rt_with(Some(engine), TALL, move || {
        crate::config::load_from(&config)
    });
    (rt, provider)
}

#[test]
fn favorites_survive_reopening_and_are_forgotten_when_removing_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("connections.toml");
    let before = "# my lab\n[capture]\nscreenshot = \"copy\" # for slides\n";
    std::fs::write(&config, before).unwrap();
    let saved = || std::fs::read_to_string(&config).unwrap();
    let conn = ConnectionId::new();

    let (mut rt, provider) = open_inventory(conn, &config);
    let vm = select_vm(&mut rt, &*provider, "pfsense-edge");
    rt.click("details-favorite");
    let group = ObjectRef::new(conn, ObjectKind::VmGroup, "vapp-desktop-lab");
    let lab_row = crate::row_key(&group);
    let member = select_vm(&mut rt, &*provider, "ubuntu-26");
    let member_row = crate::row_key(&member);
    assert_eq!(node(&rt, &member_row)["level"], 2);
    rt.click(&format!("{lab_row}/name/chevron"));
    assert!(rt.find(&member_row).is_none());
    assert_eq!(
        shown_text(&rt, "group-name").as_deref(),
        Some("desktop-lab")
    );
    rt.key(KeyEvent::from(Key::Right));
    rt.frame(0.0);
    assert!(rt.find(&member_row).is_some());
    rt.key(KeyEvent::from(Key::Right));
    rt.frame(0.0);
    assert_eq!(
        shown_text(&rt, "details-name").as_deref(),
        Some("ubuntu-26")
    );
    rt.key(KeyEvent::from(Key::Left));
    rt.frame(0.0);
    assert_eq!(
        shown_text(&rt, "group-name").as_deref(),
        Some("desktop-lab")
    );
    for _ in 0..2 {
        rt.click("header/name");
    }
    rt.settle_all();
    rt.frame(0.0);
    let sibling_row = crate::row_key(&ObjectRef::new(conn, ObjectKind::Vm, "vm-win11"));
    let y = |key: &str| rt.presented(key).expect("the sorted row").0[1];
    assert!(y(&crate::row_key(&vm)) < y(&lab_row));
    assert!(y(&lab_row) < y(&sibling_row) && y(&sibling_row) < y(&member_row));
    rt.set_viewport((900.0, 520.0), 1.0);
    rt.frame(0.0);
    rt.click("sidebar-toggle");
    rt.settle_all();
    rt.frame(0.0);
    let elements = rt.elements();
    let live = |el: &&rune::ElementInfo| !el.exiting;
    let title = |rt: &rune::Runtime<crate::State>| {
        rt.elements()
            .into_iter()
            .find(|el| !el.exiting && el.key.as_deref() == Some("machines-title"))
            .unwrap()
    };
    let [x, _, width, _] = rt.presented("table").unwrap().0;
    let [sx, _, size, _] = elements
        .iter()
        .filter(live)
        .find(|el| el.path.ends_with("/header/size"))
        .unwrap()
        .rect;
    assert!(sx + size <= x + width + 0.5);
    let state = elements
        .iter()
        .filter(live)
        .find(|el| el.text.as_deref() == Some("1 of 2 on"))
        .unwrap();
    assert!(!state.text_cut);
    assert_eq!(title(&rt).opacity, 0.0);

    rt.set_viewport(TALL, 1.0);
    rt.wait_for("the full title in the wider window", |ui| {
        let el = title(ui);
        el.opacity == 1.0 && !el.text_cut
    });
    rt.click("group-favorite");

    rt.click("conn/favorites");
    assert_eq!(
        shown_text(&rt, "machines-title").as_deref(),
        Some("Favorites")
    );
    assert!(rt.find(&crate::row_key(&vm)).is_some());
    for name in ["desktop-lab", "ubuntu-26", "win11-build"] {
        assert!(shows(&rt, name), "{name} in Favorites");
    }
    assert!(!shows(&rt, "pve-test"));
    rt.wait_for("both favorites saved", |_| {
        let doc = saved();
        doc.contains("vm:vm-pfsense") && doc.contains("group:vapp-desktop-lab")
    });
    assert!(saved().starts_with(before));
    drop(rt);

    let (mut rt, provider) = open_inventory(conn, &config);
    rt.click("conn/favorites");
    rt.wait_for("the saved favorites to reappear", |ui| {
        ui.find(&lab_row).is_some() && ui.find(&crate::row_key(&vm)).is_some()
    });
    rt.click(&lab_row);
    rt.click("group-favorite");
    rt.wait_for(
        "the removed vApp favorite and its members to disappear",
        |ui| ui.find(&lab_row).is_none() && !shows(ui, "win11-build") && !shows(ui, "ubuntu-26"),
    );
    assert!(rt.find(&crate::row_key(&vm)).is_some());

    let connection = format!("conn/{}", conn.0);
    let path = rt
        .elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some(connection.as_str()) && !el.exiting)
        .unwrap()
        .path;
    let (x, y) = rt.find(&path).expect("the connection in the sidebar");
    rt.pointer_move(x, y);
    rt.frame(0.0);
    let close = format!("{path}/status/close");
    rt.click(&close);
    assert!(shows(&rt, "Remove Demo lab?"));
    rt.click("confirm-cancel");
    assert!(!provider.is_logged_out());
    assert!(rt.find(&crate::row_key(&vm)).is_some());

    rt.pointer_move(x, y);
    rt.frame(0.0);
    rt.click(&close);
    rt.click("confirm-ok");
    rt.wait_for("the removed connection to disappear", |ui| {
        ui.find(&connection).is_none()
    });
    rt.wait_for("logout and favorites cleanup", |_| {
        provider.is_logged_out() && !saved().contains("vm:vm-pfsense")
    });
    assert!(saved().starts_with(before));
    assert!(
        block_on(provider.list_vms(false))
            .unwrap()
            .iter()
            .any(|v| v.r#ref == vm)
    );
}

/// Whether the open confirmation says the machine is `who`'s.
fn owned_by(rt: &rune::Runtime<crate::State>, who: &str) -> bool {
    let dialog = node(rt, "confirm-dialog").to_string();
    dialog.contains(&format!("Owned by {who}"))
}

/// Below 1050 points the sidebar gives way first and the inspector stays; widening brings the
/// sidebar back as it was. At the smallest window, Size shows in full beside the inspector, and
/// Lease, which isn't frozen, starts after Size instead of over it.
#[test]
fn a_narrow_window_hides_the_sidebar_first_and_keeps_size_in_view() {
    let (mut rt, provider) = demo(crate::testing::SIZE);
    let vm = select_vm(&mut rt, &*provider, "pfsense-edge");
    let panes = |ui: &rune::Runtime<crate::State>| {
        (
            ui.state.ui.sidebar.is_open(),
            ui.state.ui.inspector.is_open(),
        )
    };
    assert_eq!(panes(&rt), (true, true));
    rt.set_viewport((1049.0, 740.0), 1.0);
    rt.wait_for("the sidebar to give way", |ui| panes(ui) == (false, true));
    rt.set_viewport((1050.0, 740.0), 1.0);
    rt.wait_for("the sidebar back", |ui| panes(ui) == (true, true));
    rt.click("sidebar-toggle");
    rt.wait_for("the sidebar closed", |ui| panes(ui) == (false, true));
    rt.set_viewport((1049.0, 740.0), 1.0);
    rt.frame(0.0);
    rt.set_viewport((1240.0, 740.0), 1.0);
    rt.frame(0.0);
    rt.frame(0.0);
    assert_eq!(
        panes(&rt),
        (false, true),
        "the sidebar stays as it was left"
    );

    rt.set_viewport((900.0, 520.0), 1.0);
    rt.settle_all();
    rt.frame(0.0);
    assert_eq!(panes(&rt), (false, true));
    let ([x, _, width, _], _) = rt.presented("table").expect("the table");
    let size = format!("{}/size", crate::row_key(&vm));
    let ([sx, _, sw, _], _) = rt.presented(&size).expect("the machine's size");
    assert!(sx >= x && sx + sw <= x + width + 0.5, "Size shows in full");
    let lease = rt
        .elements()
        .into_iter()
        .find(|el| !el.exiting && el.path.ends_with("/header/lease"));
    assert!(
        lease.is_none_or(|el| el.rect[0] >= sx + sw - 0.5),
        "Lease starts after Size, not over it"
    );
}

#[test]
fn powers_off_before_deleting_and_protects_a_vm_that_reuses_the_id() {
    let (mut rt, provider) = demo(TALL);
    let target = ObjectRef::new(provider.info().conn, ObjectKind::Vm, "vm-pve-test");
    let held = provider.hold(Call::AllowedActions, Some(&target));
    let vm = select_vm(&mut rt, &*provider, "pve-test");
    held.wait_entered();
    rt.wait_for("the permissions indicator", |ui| {
        ui.find("actions").is_some() && node(ui, "actions")["role"] == "progress-indicator"
    });
    let details_y = |ui: &rune::Runtime<crate::State>| {
        ui.presented("section/Details")
            .expect("the Details header")
            .0[1]
    };
    let before = details_y(&rt);
    held.open();
    let row = crate::row_key(&vm);
    let summary = || {
        block_on(provider.list_vms(false))
            .unwrap()
            .into_iter()
            .find(|item| item.r#ref == vm)
    };
    let power = || summary().map(|item| item.power);
    rt.wait_for("Start to become available", |ui| {
        ui.find("power/On").is_some() && !states(ui, "power/On").iter().any(|s| s == "disabled")
    });
    rt.settle_all();
    rt.frame(0.0);
    assert!(
        (details_y(&rt) - before).abs() < 2.0,
        "Details stays in place"
    );
    rt.click("power/On");
    rt.wait_for("Shut down on the running VM", |ui| {
        ui.find("power/Shutdown").is_some()
    });
    assert_eq!(power(), Some(PowerState::On));
    rt.click("power-more-trigger");
    assert!(states(&rt, "vm-delete").iter().any(|s| s == "disabled"));
    rt.click("vm-delete");
    assert!(rt.find("confirm-dialog").is_none());
    assert_eq!(provider.calls(Call::DeleteVm), 0);

    rt.click("power/Off");
    assert!(shows(&rt, "Power off pve-test?"));
    assert!(owned_by(&rt, "you"));
    rt.click("confirm-cancel");
    assert_eq!(power(), Some(PowerState::On));
    rt.click("power-more-trigger");
    rt.click("power/Off");
    rt.click("confirm-ok");
    rt.wait_for("Start on the powered-off VM", |ui| {
        ui.find("power/On").is_some() && !states(ui, "power/On").iter().any(|s| s == "disabled")
    });
    assert_eq!(power(), Some(PowerState::Off));

    // An org admin may delete someone else's machine: the listing names its owner, and the
    // server still lets the user delete it.
    rt.click("scope/segment1");
    let mut theirs = summary().unwrap();
    theirs.owned_by_me = Some(false);
    theirs.owner = Some(Principal {
        name: "instructor".into(),
        realm: None,
    });
    provider.emit(Change::Upsert {
        obj: vm.clone(),
        hint: ChangeHint::Summary(Box::new(theirs)),
    });
    rt.wait_for("the instructor's machine", |ui| {
        shows(ui, "Owned by instructor")
    });
    rt.click("power-more-trigger");
    rt.click("vm-delete");
    assert!(shows(&rt, "Delete pve-test?"));
    assert!(
        node(&rt, "confirm-dialog")["description"]
            .as_str()
            .unwrap()
            .contains("so the vApp goes too")
    );
    assert!(owned_by(&rt, "instructor"));
    assert_eq!(provider.calls(Call::DeleteVm), 0);

    let mut replacement = provider.remove_vm(&vm).unwrap();
    rt.wait_for("the old VM to disappear", |ui| ui.find(&row).is_none());
    replacement.name = "replacement-vm".into();
    // As Proxmox and vSphere list every machine: no owner.
    (replacement.owned_by_me, replacement.owner) = (None, None);
    provider.put_vm(replacement);
    rt.wait_for("the replacement in the table", |ui| {
        shows(ui, "replacement-vm")
    });
    rt.click("confirm-ok");
    rt.wait_for("the stale delete warning", |ui| {
        ui.elements().iter().any(|el| {
            !el.exiting
                && el.text.as_ref().is_some_and(|text| {
                    text.contains("This VM was replaced. Check it and try again.")
                })
        })
    });
    assert_eq!(provider.calls(Call::DeleteVm), 0);
    assert_eq!(power(), Some(PowerState::Off));

    rt.click(&row);
    rt.wait_for("the replacement inspector", |ui| {
        shown_text(ui, "details-name").as_deref() == Some("replacement-vm")
    });
    rt.click("power-more-trigger");
    rt.click("vm-delete");
    assert!(shows(&rt, "Delete replacement-vm?"));
    assert!(!node(&rt, "confirm-dialog").to_string().contains("Owned by"));
    rt.click("confirm-ok");
    rt.wait_for("the replacement to disappear", |ui| ui.find(&row).is_none());
    assert_eq!(provider.calls(Call::DeleteVm), 1);
    assert_eq!(power(), None);
}

#[test]
fn favorites_follow_scope_and_a_group_survives_the_deletion_of_one_member() {
    let (mut rt, provider) = demo(TALL);
    let conn = provider.info().conn;
    let board = ObjectRef::new(conn, ObjectKind::Vm, "vm-scoreboard");
    let board_row = crate::row_key(&board);
    let group = ObjectRef::new(conn, ObjectKind::VmGroup, "vapp-desktop-lab");
    let lab_row = crate::row_key(&group);
    let mut owned = block_on(provider.list_vms(false))
        .unwrap()
        .into_iter()
        .find(|summary| summary.r#ref == board)
        .unwrap();
    owned.r#ref = ObjectRef::new(conn, ObjectKind::Vm, "vm-ctf-db");
    owned.name = "ctf-db".into();
    owned.owned_by_me = Some(true);
    let own_row = crate::row_key(&owned.r#ref);
    provider.put_vm(owned);
    let shared = crate::row_key(&ObjectRef::new(conn, ObjectKind::VmGroup, "vapp-shared"));
    rt.wait_for("the inventory", |ui| ui.find(&lab_row).is_some());
    assert!(rt.find(&board_row).is_none());
    rt.click("scope/segment1");
    rt.wait_for("the other user's VM", |ui| ui.find(&board_row).is_some());
    assert_eq!(node(&rt, &board_row)["level"], 2);
    assert_eq!(node(&rt, &own_row)["level"], 2);
    rt.click(&board_row);
    rt.click("details-favorite");
    rt.click(&shared);
    rt.click("scope/segment0");
    rt.wait_for("Mine to hide other VMs", |ui| ui.find(&board_row).is_none());
    assert!(rt.find(&shared).is_none());
    assert_eq!(node(&rt, &own_row)["level"], 1);
    assert_eq!(shown_text(&rt, "details-name").as_deref(), Some("ctf-db"));
    rt.click("conn/favorites");
    assert!(shows(&rt, "No machines of yours"));
    rt.click("empty/everyone");
    rt.wait_for("the other user's favorite", |ui| {
        ui.find(&board_row).is_some()
    });
    rt.click("scope/segment0");
    rt.wait_for("Mine to hide it again", |ui| ui.find(&board_row).is_none());
    rt.click("conn/all");

    let pve = select_vm(&mut rt, &*provider, "pve-test");
    rt.click("details-favorite");
    rt.wait_for("the single-VM vApp favorite control", |ui| {
        ui.find("vapp-favorite").is_some()
    });
    rt.click("vapp-favorite");
    let pve_row = crate::row_key(&pve);
    let pve_summary = block_on(provider.list_vms(false))
        .unwrap()
        .into_iter()
        .find(|summary| summary.r#ref == pve)
        .unwrap();
    rt.click("power-more-trigger");
    rt.click("vm-delete");
    rt.click("confirm-ok");
    rt.wait_for("the single-VM vApp member to disappear", |ui| {
        ui.find(&pve_row).is_none()
    });

    rt.click(&lab_row);
    rt.click("group-favorite");
    let ubuntu = select_vm(&mut rt, &*provider, "ubuntu-26");
    rt.click("power-more-trigger");
    rt.click("power/Off");
    rt.click("confirm-ok");
    rt.wait_for("Start on the powered-off vApp member", |ui| {
        ui.find("power/On").is_some() && !states(ui, "power/On").iter().any(|s| s == "disabled")
    });
    rt.click("power-more-trigger");
    rt.click("vm-delete");
    rt.click("confirm-ok");
    rt.wait_for("the deleted vApp member to disappear", |ui| {
        ui.find(&crate::row_key(&ubuntu)).is_none()
    });

    let agentbox = select_vm(&mut rt, &*provider, "agentbox");
    let agent_row = crate::row_key(&agentbox);
    rt.click("details-favorite");
    rt.wait_for("the agent vApp's controls", |ui| {
        ui.find("vapp-favorite").is_some()
    });
    rt.click("vapp-favorite");
    let agent_summary = block_on(provider.list_vms(false))
        .unwrap()
        .into_iter()
        .find(|summary| summary.r#ref == agentbox)
        .unwrap();
    rt.click("power-more-trigger");
    rt.click("power/Off");
    rt.click("confirm-ok");
    rt.wait_for("the vApp's Delete action", |ui| {
        ui.find("power/On").is_some() && !states(ui, "power/On").iter().any(|s| s == "disabled")
    });
    rt.click("vapp-more-trigger");
    rt.click("vapp-delete");
    assert!(shows(&rt, "Delete vApp agent-lab?"));
    rt.click("confirm-ok");
    rt.wait_for("the deleted vApp to disappear", |ui| {
        ui.find(&agent_row).is_none()
    });

    provider.put_vm(pve_summary);
    provider.put_vm(agent_summary);
    rt.wait_for("the re-created VMs in the inventory", |ui| {
        ui.find(&pve_row).is_some() && ui.find(&agent_row).is_some()
    });
    rt.click("conn/favorites");
    assert!(rt.find(&pve_row).is_none());
    assert!(rt.find(&agent_row).is_none());
    assert!(shows(&rt, "win11-build"));
    assert!(!shows(&rt, "ubuntu-26"));
    rt.click("scope/segment1");
    rt.wait_for("the other user's favorite", |ui| {
        ui.find(&board_row).is_some()
    });
    assert!(rt.find(&pve_row).is_none());
    assert!(shows(&rt, "win11-build"));
}
