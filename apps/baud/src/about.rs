//! The inspector's About section: the machine's notes, drawn as Markdown and editable in
//! place, over its facts (when it was made, its snapshot count and whatever else the platform
//! says) as a two-column table. Closed by default, and read only while open (`Facet::About`).
//!
//! Edit turns the notes into a multi-line box with Save and Cancel. Save goes through
//! `Engine::set_notes`, which reads the notes again first: if they changed on the server since
//! Edit, nothing is written and the section shows a diff from theirs to the draft, with
//! Overwrite (save the draft over theirs) and Keep theirs (drop the draft). Links open in the
//! browser; pictures on the web are never fetched, so an image shows as its alt text.
//!
//! A vApp's group view shows its description with the same notes and editor ([`notes`]); its
//! save is a `GroupChange::Edit`, without the check for a change on the server.

use std::time::SystemTime;

use baud_core::{Action, DenyReason, GroupChange, ObjectKind, ObjectRef, Verdict, VmDetail};
use baud_engine::{AppState, Command, NOTES_CHANGED, NoticeKind, Op, Seen, VmRow};
use rune::machine::Attempt;
use rune::{El, TextEdit, Tx, col, el, row, text};
use rune_kit::diff::{DiffState, DiffView, FileDiff};
use rune_kit::{
    Button, ButtonVariant, ControlSize, DescriptionList, Kit, Markdown, MissingImage, TextArea,
    TextAreaMetrics,
};

use crate::dialog::{Apply, failure};
use crate::view::{Section, skeleton};
use crate::{State, format};

/// The notes of one machine (or vApp) being edited. Each keeps its own draft, so looking at or
/// editing another's doesn't lose it.
pub struct NotesEdit {
    pub vm: ObjectRef,
    /// The machine when Edit was pressed: the save can't land on another machine.
    seen: Seen,
    /// The notes the draft started from (theirs, after Overwrite): the save checks the server
    /// still has them.
    was: Option<String>,
    pub text: TextEdit,
    pub apply: Apply,
    /// The server's notes changed since Edit: the section shows a diff from theirs to the draft.
    pub conflict: bool,
    /// That diff.
    pub diff: DiffState,
    /// Their notes as the diff has them.
    diffed: Option<String>,
}

/// The About section.
pub fn section(r: &VmRow, s: &State, k: &Kit) -> El {
    crate::view::section(s, k, Section::About, None, move || body(r, s, k))
}

fn body(r: &VmRow, s: &State, k: &Kit) -> El {
    let vm = &r.vm.r#ref;
    let detail = match s.app.about(vm).map(|c| &c.result) {
        None => {
            // The Notes head and a line of notes, then facts: a label beside its value.
            let line = || {
                row()
                    .h(k.ty.ui.line_height)
                    .center_y()
                    .child(skeleton::label(k))
            };
            let fact = || {
                row()
                    .gap(12.0)
                    .child(line().w(112.0))
                    .child(skeleton::value(k))
            };
            let body = col().w_full().gap(16.0).child(notes_outline(k));
            return skeleton::loading("about-loading", body.child(skeleton::rows(3, 6.0, fact)));
        }
        Some(Err(why)) => {
            return col()
                .key("about-failed")
                .w_full()
                .gap(4.0)
                .child(muted("Couldn’t read the details", k))
                .child(failure(why, k));
        }
        Some(Ok(d)) => d,
    };
    let edit = vm_edit_button(r, s, k);
    col()
        .key("about")
        .w_full()
        .gap(16.0)
        .child(notes(s, vm, detail.notes.as_deref(), edit, k))
        .child(facts(detail, s.ui.now, k))
}

/// The Notes head and a line of notes, while they're read.
pub fn notes_outline(k: &Kit) -> El {
    let head = row().h(k.ty.ui.line_height).center_y();
    let head = head.child(skeleton::label(k));
    col().gap(6.0).child(head).child(skeleton::label(k))
}

/// The notes of `obj`, a machine or a vApp, as the server has them: "Notes" with `edit` beside
/// it over the notes, or the editor while it's open on `obj`.
pub fn notes(s: &State, obj: &ObjectRef, notes: Option<&str>, edit: Option<El>, k: &Kit) -> El {
    let editing = s.ui.notes.get(obj);
    let mut head = row()
        .w_full()
        .center_y()
        .justify_between()
        .child(text("Notes").font(k.ty.small).color(k.c.text_faint));
    if editing.is_none()
        && let Some(edit) = edit
    {
        head = head.child(edit);
    }
    let body = match editing {
        Some(ed) => editor(s, ed, k),
        None => shown(notes, k),
    };
    col().w_full().gap(6.0).child(head).child(body)
}

fn muted(what: &str, k: &Kit) -> El {
    text(what.to_owned()).font(k.ty.small).color(k.c.text_muted)
}

/// The notes as Markdown: selectable, links open in the browser, and an image is its alt text.
fn shown(notes: Option<&str>, k: &Kit) -> El {
    let Some(notes) = notes else {
        return muted("No notes", k).key("notes-none");
    };
    Markdown::new(notes)
        .selectable(true)
        .wrap_anywhere(true)
        .missing_image(MissingImage::AltText)
        .on_link_tx(|_: &mut State, url: &str, tx: &mut Tx| {
            // Only web and mail links open; others do nothing.
            let scheme = url.split(':').next().unwrap_or_default();
            if ["http", "https", "mailto"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s))
            {
                let _ = tx.open_url_redacted(url);
            }
        })
        .build(k)
        .key("notes")
}

/// The machine's Edit: dimmed with the platform's reason where the user may not change its
/// notes.
fn vm_edit_button(r: &VmRow, s: &State, k: &Kit) -> Option<El> {
    let (vm, app) = (&r.vm.r#ref, &*s.app);
    let denied = match app.actions(vm).map(|a| a.verdict(Action::EditNotes)) {
        Some(Verdict::Denied(DenyReason::NotSupported)) => return None,
        Some(Verdict::Denied(reason)) => Some(reason.message()),
        None => Some(
            app.permission_error(vm)
                .map_or_else(|| "Checking permissions…".into(), str::to_owned),
        ),
        Some(_) => None,
    };
    Some(edit_button(vm, denied, app.busy(vm, Op::Notes), k))
}

/// Edit for the notes of `obj`, dimmed with why where `denied`, and working while a save runs.
pub fn edit_button(obj: &ObjectRef, denied: Option<String>, saving: bool, k: &Kit) -> El {
    let vm = obj.clone();
    let b = Button::new(if saving { "Saving…" } else { "Edit" })
        .variant(if saving {
            ButtonVariant::Loading
        } else {
            ButtonVariant::Neutral
        })
        .control_size(ControlSize::Small)
        .disabled(denied.is_some() || saving)
        .help(denied.unwrap_or_else(|| "Edit notes".into()))
        .on_press(move |s: &mut State| start(s, vm.clone()));
    b.build(k).key("notes-edit")
}

/// The server's notes as last read: a machine's, or a vApp's description.
fn theirs(app: &AppState, obj: &ObjectRef) -> Option<String> {
    if obj.kind == ObjectKind::VmGroup {
        return app.group_detail(obj)?.ok()?.description.clone();
    }
    app.about(obj)?.ok()?.notes.clone()
}

fn start(s: &mut State, vm: ObjectRef) {
    let was = theirs(&s.app, &vm);
    let ed = NotesEdit {
        text: TextEdit::new(was.clone().unwrap_or_default()),
        seen: s.app.seen(&vm),
        vm: vm.clone(),
        was,
        apply: Apply::Idle,
        conflict: false,
        diff: DiffState::default(),
        diffed: None,
    };
    s.ui.notes.insert(vm, ed);
}

/// Diffs from `theirs` to the draft while they conflict, unless the diff already shows them.
fn rediff(ed: &mut NotesEdit, theirs: Option<String>) {
    let theirs = theirs.unwrap_or_default();
    if !ed.conflict || ed.diffed.as_ref() == Some(&theirs) {
        return;
    }
    ed.diff
        .set_files(vec![FileDiff::from_texts("Notes", &theirs, &ed.text.text)]);
    ed.diff.set_wrap(true);
    // Every line shows, so the whole draft can be selected and copied before Keep theirs.
    ed.diff.set_gaps_expanded(true);
    ed.diffed = Some(theirs);
}

/// Called with every new snapshot: a conflict's diff follows their notes as they're read again.
pub fn on_snapshot(s: &mut State) {
    for ed in s.ui.notes.values_mut() {
        rediff(ed, theirs(&s.app, &ed.vm));
    }
}

/// The open editor of `vm`'s notes, for its handlers: Rune runs them only while it's drawn.
fn editing<'s>(s: &'s mut State, vm: &ObjectRef) -> &'s mut NotesEdit {
    s.ui.notes.get_mut(vm).expect("the editor is open")
}

fn editor(s: &State, ed: &NotesEdit, k: &Kit) -> El {
    let small = |label: &str, variant, on: fn(&mut State, &ObjectRef)| {
        let vm = ed.vm.clone();
        Button::new(label)
            .variant(variant)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut State| on(s, &vm))
    };
    let running = ed.apply.running();
    let mut out = col().key("notes-editor").w_full().gap(8.0);
    let buttons = if ed.conflict {
        out = out.child(conflict(ed, s, k));
        [
            small("Keep theirs", ButtonVariant::Ghost, close)
                .build(k)
                .key("notes-keep"),
            small("Overwrite", ButtonVariant::Danger, overwrite)
                .build(k)
                .key("notes-overwrite"),
        ]
    } else {
        let (typed, changed) = (ed.vm.clone(), ed.vm.clone());
        let area = TextArea::new(&ed.text)
            .label("Notes")
            .description("Markdown")
            .placeholder("Notes, in Markdown")
            .auto_grow(6, 20)
            .return_inserts_newline(true)
            .read_only(running)
            .on_edit(move |s: &mut State| &mut editing(s, &typed).text)
            .on_change(move |s: &mut State, _| editing(s, &changed).apply.edited())
            .build(k)
            .key("notes-text");
        out = out.child(area);
        let save = small(
            if running { "Saving…" } else { "Save" },
            if running {
                ButtonVariant::Loading
            } else {
                ButtonVariant::Submit
            },
            save,
        );
        [
            small("Cancel", ButtonVariant::Ghost, close)
                .build(k)
                .key("notes-cancel"),
            save.disabled(running).build(k).key("notes-save"),
        ]
    };
    if let Apply::Failed(why) = &ed.apply {
        out = out.child(failure(why, k).key("notes-failed"));
    }
    let [a, b] = buttons;
    out.child(
        row()
            .w_full()
            .gap(8.0)
            .child(el().grow(1.0))
            .child(a)
            .child(b),
    )
}

/// What Overwrite would change: their notes to the draft, line by line, wrapped.
fn conflict(ed: &NotesEdit, s: &State, k: &Kit) -> El {
    let (shown, scrolled) = (ed.vm.clone(), ed.vm.clone());
    let (font, color) = (k.ty.small_medium, k.c.text_muted);
    let diff = DiffView::new(
        move |s: &State| &s.ui.notes.get(&shown).expect("the editor is open").diff,
        move |s: &mut State| &mut editing(s, &scrolled).diff,
    )
    .key("notes-diff")
    // The draft's own face, not the kit's code font: notes are prose.
    .code_font(TextAreaMetrics::kit(k).style)
    .whole(true)
    .sticky_headers(false)
    .file_header(move |_: &State, _, _| text("Theirs → yours").font(font).color(color).px(10.0))
    .build(s, k);
    col()
        .w_full()
        .gap(8.0)
        .child(
            text("Someone else changed these notes")
                .font(k.ty.small)
                .color(k.c.warning.fg)
                .wrap(),
        )
        .child(diff)
}

fn close(s: &mut State, vm: &ObjectRef) {
    s.ui.notes.remove(vm);
}

/// Saves the draft over theirs: the save now checks the server still has theirs.
fn overwrite(s: &mut State, vm: &ObjectRef) {
    let now = theirs(&s.app, vm);
    let ed = editing(s, vm);
    ed.was = now;
    ed.conflict = false;
    save(s, vm);
}

/// Sends the draft, unless a save is on its way; a draft that changes nothing just closes.
fn save(s: &mut State, vm: &ObjectRef) {
    let attempt = s.ui.seq.next();
    let Some(ed) = s.ui.notes.get_mut(vm).filter(|e| !e.apply.running()) else {
        return;
    };
    let notes = ed.text.text.clone();
    if notes == ed.was.as_deref().unwrap_or_default() {
        s.ui.notes.remove(vm);
        return;
    }
    ed.apply = Apply::Running(attempt);
    let (vm, seen, was) = (ed.vm.clone(), ed.seen, ed.was.clone());
    let group = s.app.group_detail(&vm).and_then(|c| c.ok());
    let name = match (s.app.row(&vm), group) {
        (Some(r), _) => r.vm.name.clone(),
        (None, Some(g)) => g.name.clone(),
        (None, None) => String::new(),
    };
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return;
    };
    let (named, of) = (name.clone(), vm.clone());
    let done = move |result| {
        post(Box::new(move |s: &mut State| {
            saved(s, &of, attempt, &name, result)
        }));
    };
    if vm.kind == ObjectKind::VmGroup {
        // A vApp's notes are its description; the change keeps its name.
        let description = notes.trim().to_owned();
        let change = GroupChange::Edit {
            name: named,
            description,
        };
        engine.change_group(vm, Seen::default(), change, done);
    } else {
        engine.set_notes(vm, seen, was, notes, done);
    }
}

/// How the save `attempt` went: done closes the editor, a change on the server shows the diff,
/// and a refusal shows under the box (or, once the editor is gone, as a notice).
fn saved(s: &mut State, vm: &ObjectRef, attempt: Attempt, name: &str, result: Result<(), String>) {
    let ours =
        s.ui.notes
            .get_mut(vm)
            .filter(|e| matches!(e.apply, Apply::Running(a) if a == attempt));
    match (ours, result) {
        (Some(_), Ok(())) => drop(s.ui.notes.remove(vm)),
        (Some(ed), Err(why)) if why == NOTES_CHANGED => {
            ed.apply = Apply::Idle;
            ed.conflict = true;
            ed.diffed = None;
            rediff(ed, theirs(&s.app, &ed.vm));
        }
        (Some(ed), Err(why)) => ed.apply = Apply::Failed(why),
        (None, Ok(())) => {}
        (None, Err(why)) => s.dispatch(Command::Notify(
            NoticeKind::Error,
            format!("Couldn't save the notes of {name}\n{why}"),
        )),
    }
}

/// Created, snapshots, then the platform's facts, as label and value; all of it selectable as
/// one, a tab between label and value.
fn facts(d: &VmDetail, now: SystemTime, k: &Kit) -> El {
    let mut rows = Vec::new();
    if let Some(at) = d.created_at {
        let created = format::day_time(format::local(at), format::local(now));
        rows.push(("Created".to_owned(), created));
    }
    if let Some(n) = d.snapshots_count {
        rows.push(("Snapshots".to_owned(), n.to_string()));
    }
    rows.extend(d.facts.iter().cloned());
    DescriptionList::new()
        .key("about-facts")
        .row_gap(6.0)
        .selectable_labels(true)
        .items(rows)
        .build(k)
}
