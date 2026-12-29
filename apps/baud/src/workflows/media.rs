use std::path::Path;

use baud_core::{
    IsoImage, Media, ObjectKind, ObjectRef, Provider,
    mock::{Call, MockProvider},
};
use rune::a11y::Action;
use rune::{Ime, Key, KeyEvent};

use crate::dialog::Load;
use crate::testing::{Rt, SIZE, demo, iso_file, modal, node, shown_text, states};

fn open_picker(rt: &mut Rt, provider: &MockProvider) -> baud_core::ObjectRef {
    let pve = futures::executor::block_on(provider.list_vms(false))
        .unwrap()
        .into_iter()
        .find(|vm| vm.name == "pve-test")
        .expect("a VM with an empty drive")
        .r#ref;
    let row = crate::row_key(&pve);
    rt.wait_for("the VM row", |ui| ui.find(&row).is_some());
    rt.click(&row);
    rt.wait_for("Insert ISO", |ui| ui.find("media-insert").is_some());
    rt.click("media-insert");
    rt.wait_for("the ISO picker", |ui| ui.find("iso-search").is_some());
    pve
}

fn choose(rt: &mut Rt, file: &Path) {
    rt.click("iso-upload");
    let (_, options) = rt.file_dialog().expect("the file picker opens");
    assert!(
        options
            .filters
            .iter()
            .any(|(_, extensions)| extensions.iter().any(|e| e == "iso"))
    );
    rt.resolve_file_dialog(Some(file.to_owned())).unwrap();
    rt.wait_for("the ISO and its destinations", |ui| {
        ui.find("iso-upload-image").is_some() && ui.find("iso-store-trigger").is_some()
    });
}

fn select_option(rt: &mut Rt, label: &str, key_prefix: &str) {
    rt.wait_for(label, |ui| {
        ui.elements()
            .iter()
            .any(|e| !e.exiting && e.path.contains(key_prefix) && e.text.as_deref() == Some(label))
    });
    let path = rt
        .elements()
        .into_iter()
        .find(|e| !e.exiting && e.path.contains(key_prefix) && e.text.as_deref() == Some(label))
        .unwrap()
        .path;
    rt.click(&path);
}

/// Change… opens the picker on the ISO in the drive, highlighted and, in a long list, scrolled
/// into view. Escape closes the picker and gives focus back to Change….
#[test]
fn opens_the_iso_picker_on_the_iso_in_the_drive() {
    let (mut rt, provider) = demo(SIZE);
    let vm = super::select_vm(&mut rt, &*provider, "pfsense-edge");
    rt.wait_for("Change…", |ui| ui.find("media-change").is_some());
    assert!(rt.accessibility_action("media-change", Action::Focus, None));
    assert!(rt.accessibility_action("media-change", Action::Click, None));
    let installer = ObjectRef::new(
        vm.conn,
        ObjectKind::Media,
        "media-pfSense-CE-2.7.2-RELEASE-amd64.iso",
    );
    let option = format!("iso-list-item-{}", installer.id);
    rt.wait_for("the installer in the list", |ui| ui.find(&option).is_some());
    let picker = modal!(rt.state, Media).expect("the ISO picker");
    assert_eq!(picker.chosen.as_ref(), Some(&installer));
    assert!(states(&rt, "iso-submit").iter().any(|s| s == "disabled"));

    // Forty images ahead of it push it below the fold; the list scrolls to it.
    rt.update(|s, _| {
        let attempt = s.ui.seq.next();
        let p = modal!(mut s, Media).unwrap();
        let mut all = p.isos.ready().unwrap().clone();
        let early = (0..40).map(|n| IsoImage {
            r#ref: ObjectRef::new(vm.conn, ObjectKind::Media, format!("media-aa-{n:02}.iso")),
            name: format!("aa-{n:02}.iso"),
            catalog: Some("Lab".into()),
            size_bytes: None,
        });
        all.splice(0..0, early);
        p.isos = Load::Loading(attempt);
        p.chosen = None;
        crate::media::listed(s, attempt, Ok(all));
    });
    let shown = |ui: &rune::Runtime<crate::State>| {
        let (Some((_, y)), Some(([_, top, _, h], _))) =
            (ui.find(&option), ui.presented("iso-list"))
        else {
            return false;
        };
        y > top && y < top + h
    };
    rt.wait_for("the installer scrolled into view", |ui| {
        shown(ui)
            && ui
                .scroll_offset_f64("iso-list")
                .is_some_and(|(_, y)| y > 0.0)
    });
    let picker = modal!(rt.state, Media).expect("the ISO picker");
    assert_eq!(picker.chosen.as_ref(), Some(&installer));

    rt.key(KeyEvent::from(Key::Escape));
    rt.wait_for("focus back on Change…", |ui| {
        ui.find("iso-search").is_none() && ui.presented_focus_key() == Some("media-change")
    });
}

#[test]
fn uploads_the_selected_file_to_a_catalog_then_inserts_and_ejects_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = iso_file(dir.path(), "zz-install.iso");
    let (mut rt, provider) = demo((1240.0, 1300.0));
    let vm = open_picker(&mut rt, &provider);
    rt.click("iso-search");
    rt.ime(Ime::Commit("linux amd64".into()));
    let option = |ui: &rune::Runtime<crate::State>, name: &str| {
        ui.elements().iter().any(|el| {
            !el.exiting && el.path.contains("iso-list-item-") && el.text.as_deref() == Some(name)
        })
    };
    rt.wait_for("the filtered ISO list", |ui| {
        option(ui, "debian-12.7.0-amd64-netinst.iso")
    });
    assert!(option(&rt, "kali-linux-2025.3-installer-amd64.iso"));
    assert!(!option(&rt, "Win_Server_2022.ISO"));

    choose(&mut rt, &file);
    rt.click("iso-store-trigger");
    select_option(&mut rt, "Lab", "iso-store-option");
    rt.click("iso-upload-submit");
    rt.wait_for("the uploaded ISO in the picker", |ui| {
        ui.find("iso-upload-submit").is_none() && option(ui, "zz-install.iso")
    });
    rt.click("iso-search");
    rt.key(KeyEvent::from(Key::Down));
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Home));
    rt.frame(0.0);
    let first = rt.presented_focus_key().map(str::to_owned);
    rt.key(KeyEvent::from(Key::End));
    rt.frame(0.0);
    assert_ne!(rt.presented_focus_key(), first.as_deref());
    rt.key(KeyEvent::from(Key::Enter));
    rt.wait_for("the inserted ISO", |ui| {
        shown_text(ui, "media-iso").as_deref() == Some("zz-install.iso")
            && ui.find("media-eject").is_some()
    });
    let catalog = futures::executor::block_on(provider.isos(&vm)).unwrap();
    assert!(
        catalog
            .iter()
            .any(|iso| iso.name == "zz-install.iso" && iso.catalog.as_deref() == Some("Lab"))
    );

    rt.click("media-eject");
    rt.wait_for("the empty drive", |ui| {
        shown_text(ui, "media-iso").as_deref() == Some("Empty")
    });

    let windows = super::select_vm(&mut rt, &*provider, "win11-build");
    let install = "guest-tools-install";
    rt.wait_for("Install Tools on the suspended guest", |ui| {
        ui.find(install).is_some()
    });
    assert!(states(&rt, install).iter().any(|s| s == "disabled"));
    rt.wait_for("Power on for the suspended guest", |ui| {
        ui.find("power/On").is_some()
    });
    rt.click("power/On");
    rt.wait_for("Install Tools to become available", |ui| {
        ui.find(install).is_some() && !states(ui, install).iter().any(|s| s == "disabled")
    });
    rt.click(install);
    assert!(
        node(&rt, "confirm-dialog")
            .to_string()
            .contains("Install VMware Tools on win11-build?")
    );
    rt.click("confirm-ok");
    let installer = baud_core::mock::TOOLS_INSTALLER;
    rt.wait_for("the guest tools installer in the drive", |ui| {
        shown_text(ui, "media-iso").as_deref() == Some(installer)
    });
    assert!(
        futures::executor::block_on(provider.drives(&windows))
            .unwrap()
            .iter()
            .any(|drive| {
                drive
                    .inserted
                    .as_ref()
                    .is_some_and(|media| media.name == installer)
            })
    );
}

#[test]
fn canceling_one_activity_row_leaves_the_other_upload_running() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = iso_file(dir.path(), "cancel-me.iso");
    let keep = iso_file(dir.path(), "keep-me.iso");
    let (mut rt, provider) = demo(SIZE);
    let vm = open_picker(&mut rt, &provider);

    choose(&mut rt, &cancel);
    let first = provider.hold(Call::Upload, None);
    rt.click("iso-upload-submit");
    first.wait_entered();
    choose(&mut rt, &keep);
    let second = provider.hold(Call::Upload, None);
    rt.click("iso-upload-submit");
    second.wait_entered();
    rt.click("iso-cancel");
    for close in [true, false] {
        if close {
            assert_eq!(rt.request_close(), rune::CloseResponse::Defer);
        } else {
            assert_eq!(
                rt.request_quit(rune::QuitReason::User),
                rune::QuitResponse::Defer
            );
        }
        rt.wait_for("the quit warning", |ui| {
            super::shows(ui, "Quit while 2 transfers run?")
        });
        rt.key(KeyEvent::from(Key::Escape));
        rt.wait_for("the warning to close", |ui| {
            !super::shows(ui, "Quit while 2 transfers run?")
        });
    }

    rt.click("activity/trigger");
    let row = |name: &str| {
        let title = format!("Upload {name}");
        let elements = rt.elements();
        let mut el = elements
            .iter()
            .find(|e| e.text.as_deref() == Some(&title))
            .expect("the named upload in Activity");
        while !el
            .key
            .as_ref()
            .is_some_and(|key| key.starts_with("transfer/"))
        {
            el = &elements[el.parent.expect("the title belongs to a transfer row")];
        }
        el.path.clone()
    };
    let (first_row, second_row) = (row("cancel-me.iso"), row("keep-me.iso"));
    let (x, y) = rt.find(&first_row).expect("the transfer is reachable");
    rt.pointer_move(x, y);
    rt.frame(0.0);
    rt.click(&format!("{first_row}/status/close"));
    let says = |ui: &rune::Runtime<crate::State>, row: &str, words: &str| {
        ui.elements().iter().any(|e| {
            e.path.starts_with(row) && e.text.as_ref().is_some_and(|t| t.starts_with(words))
        })
    };
    rt.wait_for("the first upload to cancel", |ui| {
        says(ui, &first_row, "Canceling")
    });
    assert!(!says(&rt, &second_row, "Canceling"));
    first.open();
    rt.wait_for("the first upload to finish canceling", |ui| {
        says(ui, &first_row, "Canceled")
    });
    second.open();
    rt.wait_for("the other upload to finish", |ui| {
        says(ui, &second_row, "Done")
    });

    let catalog = futures::executor::block_on(provider.isos(&vm)).unwrap();
    assert!(catalog.iter().any(|iso| iso.name == "keep-me.iso"));
    assert!(!catalog.iter().any(|iso| iso.name == "cancel-me.iso"));
    open_picker(&mut rt, &provider);
    choose(&mut rt, &cancel);
    assert!(
        !states(&rt, "iso-upload-submit")
            .iter()
            .any(|s| s == "disabled")
    );
}

/// The dialog can close behind the system's file picker: the file picked then goes nowhere.
#[test]
fn a_file_picked_after_the_dialog_closed_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let file = iso_file(dir.path(), "late.iso");
    let (mut rt, provider) = demo((1240.0, 1300.0));
    open_picker(&mut rt, &provider);
    rt.click("iso-upload");
    assert!(rt.file_dialog().is_some());
    rt.update(|s, _| crate::dialog::close(s));
    rt.resolve_file_dialog(Some(file)).unwrap();
    rt.frame(0.0);
    assert!(modal!(rt.state, Media).is_none());
}

/// Once its path is edited, the file read before no longer counts: Upload waits for Return,
/// which reads the file the path names now.
#[test]
fn an_edited_path_is_read_again_before_the_upload() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (
        iso_file(dir.path(), "a.iso"),
        iso_file(dir.path(), "a.iso2"),
    );
    let (mut rt, provider) = demo((1240.0, 1300.0));
    open_picker(&mut rt, &provider);
    choose(&mut rt, &first);
    let waits = |rt: &Rt| {
        states(rt, "iso-upload-submit")
            .iter()
            .any(|s| s == "disabled")
    };
    assert!(!waits(&rt));
    rt.click("iso-upload-path");
    rt.key(KeyEvent::from(Key::End));
    rt.ime(Ime::Commit("2".into()));
    rt.frame(0.0);
    assert!(waits(&rt));
    assert!(rt.find("iso-upload-image").is_none());
    rt.key(KeyEvent::from(Key::Enter));
    rt.wait_for("the file read again", |ui| {
        ui.find("iso-upload-image").is_some()
    });
    let picker = modal!(rt.state, Media).unwrap();
    let image = picker.upload.as_ref().unwrap().image.as_ref();
    assert_eq!(image.unwrap().ready().unwrap().path, second);
}
