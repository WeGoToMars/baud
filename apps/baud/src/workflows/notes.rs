use std::sync::Arc;

use baud_core::{
    ObjectRef, Provider,
    mock::{Call, MockProvider},
};
use rune::{Ime, Key, KeyEvent, Mods};

use crate::testing::{Rt, demo};

fn open_notes(name: &str) -> (Rt, Arc<MockProvider>, ObjectRef) {
    let (mut rt, provider) = demo((1240.0, 1800.0));
    let vm = futures::executor::block_on(provider.list_vms(false))
        .unwrap()
        .into_iter()
        .find(|vm| vm.name == name)
        .unwrap()
        .r#ref;
    let row = crate::row_key(&vm);
    rt.wait_for("the VM row", |ui| ui.find(&row).is_some());
    rt.click(&row);
    rt.click("section/About");
    rt.wait_for("the notes", |ui| ui.find("notes-edit").is_some());
    (rt, provider, vm)
}

fn edit(rt: &mut Rt, first_line: &str) {
    rt.click("notes-edit");
    rt.click("notes-text");
    rt.key(KeyEvent {
        key: Key::Command('a'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.ime(Ime::Commit(first_line.into()));
}

#[test]
fn edits_markdown_with_real_input_and_opens_its_links() {
    let (mut rt, provider, vm) = open_notes("agentbox");
    let stored = || {
        futures::executor::block_on(provider.get_vm(&vm))
            .unwrap()
            .notes
    };
    let original = stored();
    edit(&mut rt, "Discard this");
    rt.click("notes-cancel");
    assert_eq!(stored(), original);

    edit(&mut rt, "# Runbook");
    rt.key(KeyEvent::from(Key::Enter));
    assert_eq!(provider.calls(Call::SetNotes), 0, "Enter continues editing");
    let text = "[Read me](https://example.com/runbook) ![diagram](https://example.com/diagram.png)";
    rt.ime(Ime::Commit(text.into()));
    rt.click("notes-save");
    rt.wait_for("the rendered Markdown link", |ui| {
        ui.find("https://example.com/runbook").is_some()
    });
    assert_eq!(
        stored().as_deref(),
        Some(format!("# Runbook\n{text}").as_str())
    );
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.role == "image" && e.label.as_deref() == Some("diagram"))
    );
    rt.click("https://example.com/runbook");
    assert_eq!(rt.take_url_requests(), ["https://example.com/runbook"]);
}

#[test]
fn a_concurrent_note_edit_can_be_kept_or_overwritten_explicitly() {
    let (mut rt, provider, vm) = open_notes("pfsense-edge");
    let stored = || {
        futures::executor::block_on(provider.get_vm(&vm))
            .unwrap()
            .notes
    };
    for (theirs, action) in [
        ("remote edit", "notes-keep"),
        ("later remote edit", "notes-overwrite"),
    ] {
        edit(&mut rt, "my draft");
        provider.put_notes(&vm, theirs);
        rt.click("notes-save");
        rt.wait_for("the conflict actions", |ui| {
            ui.find("notes-overwrite").is_some()
        });
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some(theirs))
        );
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("my draft"))
        );
        assert_eq!(provider.calls(Call::SetNotes), 0);
        rt.click(action);
        rt.wait_for("the notes to close the editor", |ui| {
            ui.find("notes-edit").is_some()
        });
    }
    assert_eq!(provider.calls(Call::SetNotes), 1);
    assert_eq!(stored().as_deref(), Some("my draft"));
}
