use std::sync::Arc;

use baud_core::{
    ObjectRef, Provider,
    mock::{Call, MockProvider},
};
use rune::{Ime, Key, KeyEvent, Mods};
use rune_kit::diff::{Line, LineKind};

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

/// Anyone who can edit a VM can write its notes, so a click opens only web and mail links.
#[test]
fn opens_only_web_and_mail_links() {
    let (mut rt, _, _) = open_notes("agentbox");
    edit(
        &mut rt,
        "[Call](tel:1234567) [Text](sms:1234567) [Mail](MAILTO:ops@example.com)",
    );
    rt.click("notes-save");
    rt.wait_for("the links", |ui| ui.find("tel:1234567").is_some());
    rt.click("tel:1234567");
    rt.click("sms:1234567");
    assert!(rt.take_url_requests().is_empty());
    rt.click("MAILTO:ops@example.com");
    assert_eq!(rt.take_url_requests().len(), 1);
}

/// The conflict's diff as it stands: their lines (old side) and the draft's (new side), each
/// as the diff lists them.
fn sides(rt: &rune::Runtime<crate::State>) -> (Vec<String>, Vec<String>) {
    let ed = rt.state.ui.notes.values().next().expect("the notes editor");
    let lines = ed.diff.files().iter().flat_map(|f| &f.hunks);
    let lines: Vec<_> = lines.flat_map(|h| &h.lines).collect();
    let side = |on: fn(&Line) -> bool| {
        let shown = lines.iter().filter(|l| on(l));
        shown.map(|l| l.text.clone()).collect()
    };
    (side(|l| l.old.is_some()), side(|l| l.new.is_some()))
}

fn conflict(rt: &mut Rt) {
    rt.click("notes-save");
    rt.wait_for("the conflict actions", |ui| {
        ui.find("notes-overwrite").is_some() && ui.find("notes-diff").is_some()
    });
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
        conflict(&mut rt);
        rt.wait_for("their notes in the diff", |ui| {
            sides(ui) == (vec![theirs.to_owned()], vec!["my draft".to_owned()])
        });
        assert_eq!(provider.calls(Call::SetNotes), 0);
        rt.click(action);
        rt.wait_for("the notes to close the editor", |ui| {
            ui.find("notes-edit").is_some()
        });
    }
    assert_eq!(provider.calls(Call::SetNotes), 1);
    assert_eq!(stored().as_deref(), Some("my draft"));
}

/// If their notes change again while the conflict shows, Overwrite is refused once more and the
/// diff follows; only the next Overwrite writes the draft.
#[test]
fn a_second_remote_edit_raises_another_conflict() {
    let (mut rt, provider, vm) = open_notes("pfsense-edge");
    edit(&mut rt, "my draft");
    provider.put_notes(&vm, "first remote edit");
    conflict(&mut rt);
    rt.wait_for("the first edit in the diff", |ui| {
        sides(ui).0 == ["first remote edit"]
    });

    provider.put_notes(&vm, "second remote edit");
    rt.click("notes-overwrite");
    rt.wait_for("the second edit in the diff", |ui| {
        ui.find("notes-overwrite").is_some() && sides(ui).0 == ["second remote edit"]
    });
    assert_eq!(provider.calls(Call::SetNotes), 0);

    rt.click("notes-overwrite");
    rt.wait_for("the notes to close the editor", |ui| {
        ui.find("notes-edit").is_some()
    });
    assert_eq!(provider.calls(Call::SetNotes), 1);
    let stored = futures::executor::block_on(provider.get_vm(&vm)).unwrap();
    assert_eq!(stored.notes.as_deref(), Some("my draft"));
}

/// A long Markdown draft with empty lines diffs line by line, empty lines included, and
/// Overwrite saves it exactly.
#[test]
fn a_conflict_diffs_long_markdown_with_empty_lines() {
    let (mut rt, provider, vm) = open_notes("pfsense-edge");
    let items: String = (1..=30).map(|n| format!("- item {n}\n")).collect();
    let long = "Step two, in a line long enough to wrap in the inspector's narrow column, as notes often are";
    let draft = format!("# Runbook\n\nStep one\n\n\n{long}\n{items}");
    let theirs = format!("# Runbook\n\nStep 1\n\n{long}\n{items}");
    edit(&mut rt, &draft);
    provider.put_notes(&vm, &theirs);
    conflict(&mut rt);
    rt.wait_for("their notes in the diff", |ui| {
        sides(ui).0.contains(&"Step 1".to_owned())
    });
    let ed = rt.state.ui.notes.values().next().unwrap();
    let file = &ed.diff.files()[0];
    assert_eq!((file.additions(), file.deletions()), (2, 1));
    let added = file.hunks.iter().flat_map(|h| &h.lines);
    let added: Vec<_> = added.filter(|l| l.kind == LineKind::Added).collect();
    assert!(
        added.iter().any(|l| l.text.is_empty()),
        "the extra empty line"
    );
    assert!(added.iter().any(|l| l.text == "Step one"));
    assert!(sides(&rt).1.contains(&long.to_owned()));

    rt.click("notes-overwrite");
    rt.wait_for("the notes to close the editor", |ui| {
        ui.find("notes-edit").is_some()
    });
    let stored = futures::executor::block_on(provider.get_vm(&vm)).unwrap();
    assert_eq!(stored.notes.as_deref(), Some(draft.as_str()));
}

/// While the notes conflict, the whole draft is still there to copy before Keep theirs drops
/// it: every line of the diff shows, and a copy of all of it is the draft, not their notes.
#[test]
fn a_conflict_keeps_the_whole_draft_to_copy() {
    let (mut rt, provider, vm) = open_notes("pfsense-edge");
    let board = rune::clipboard::memory();
    rt.use_clipboard(&board);
    let items: String = (1..=30).map(|n| format!("- item {n}\n")).collect();
    let draft = format!("my draft\n{items}");
    edit(&mut rt, &draft);
    provider.put_notes(&vm, &format!("remote edit\n{items}"));
    conflict(&mut rt);
    rt.wait_for("their notes in the diff", |ui| {
        sides(ui).0.contains(&"remote edit".to_owned())
    });
    let line = rt
        .elements()
        .into_iter()
        .find(|e| e.path.ends_with("/code/text") && e.text.as_deref() == Some("my draft"));
    let [x, y, _, h] = line.expect("the draft's first line").rect;
    rt.pointer_down(x + 4.0, y + h / 2.0);
    rt.pointer_up(x + 4.0, y + h / 2.0);
    rt.frame(0.0);
    for c in ['a', 'c'] {
        let mods = Mods {
            cmd: true,
            ..Mods::default()
        };
        rt.key(KeyEvent {
            key: Key::Command(c),
            mods,
        });
        rt.frame(0.0);
    }
    rt.frame(0.0);
    let copied = board.text().map(|t| t.to_string());
    assert_eq!(copied.as_deref(), Some(draft.trim_end()));
}

/// A draft stays with its machine: editing another's notes, or saving them, doesn't lose it.
#[test]
fn a_draft_stays_while_another_machines_notes_are_edited() {
    let (mut rt, provider, vm) = open_notes("agentbox");
    edit(&mut rt, "half-written runbook");
    let other = super::select_vm(&mut rt, &*provider, "pfsense-edge");
    rt.wait_for("the other's notes", |ui| ui.find("notes-edit").is_some());
    edit(&mut rt, "the other's");
    rt.click("notes-save");
    rt.wait_for("the save", |ui| ui.find("notes-edit").is_some());
    let stored = futures::executor::block_on(provider.get_vm(&other)).unwrap();
    assert_eq!(stored.notes.as_deref(), Some("the other's"));

    super::select_vm(&mut rt, &*provider, "agentbox");
    rt.wait_for("the draft", |ui| ui.find("notes-text").is_some());
    rt.click("notes-save");
    rt.wait_for("the save", |ui| ui.find("notes-edit").is_some());
    let stored = futures::executor::block_on(provider.get_vm(&vm)).unwrap();
    assert_eq!(stored.notes.as_deref(), Some("half-written runbook"));
}
