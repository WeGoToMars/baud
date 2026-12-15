//! CD/DVD media: the inspector's CD/DVD row (what's in the drive, Eject, Insert… or Change…)
//! and the ISO picker, a searchable list of the images the platform offers. The row reads the
//! drives through the engine the first time it shows a machine; Eject goes straight to the
//! engine, and the picker inserts through `Engine::insert_media`, staying open with a loading
//! Insert until the platform's task ends. Where the platform takes uploads, the picker's
//! "Upload ISO…" adds one (`upload`).

mod upload;

use std::sync::Arc;

use baud_core::{
    Action, CdDrive, DenyReason, ImageStore, IsoImage, ObjectRef, PowerState, Provider, Verdict,
    search_isos, size_label,
};
use baud_engine::{AppState, Op, Seen, VmRow, no_media};
use rune::machine::Attempt;
use rune::{El, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, icon, row, text};
use rune_kit::headless::{Listbox, ListboxItem};
use rune_kit::{
    Button, ButtonVariant, ControlSize, DescriptionList, Dialog, Kit, Spinner, TextInput,
};

use crate::dialog::{self, Apply, Load, form};
use crate::view::{skeleton, with_action};
use crate::{Modal, State};

pub use upload::{UploadForm, Uploads, iso_stores, on_snapshot, poll};

/// The dialog's width in points.
const WIDTH: f32 = 460.0;

/// The open "Insert ISO" dialog.
pub struct IsoPicker {
    pub vm: ObjectRef,
    /// The machine's name, for a notice if the insert fails after the dialog closed.
    pub name: String,
    pub drive: String,
    /// The machine it was opened for (`AppState::seen`): the engine refuses the change if the
    /// VM was removed and found again since, or made again under its id.
    pub seen: Seen,
    pub isos: Load<Vec<IsoImage>>,
    pub search: TextEdit,
    /// The highlighted image.
    pub chosen: Option<ObjectRef>,
    /// What the drive holds now, marked in the list.
    pub current: Option<ObjectRef>,
    pub apply: Apply,
    /// The platform takes uploads: "Upload ISO…" shows.
    pub can_upload: bool,
    /// Where ISOs may be uploaded, read once "Upload ISO…" asks.
    pub stores: Option<Load<Vec<ImageStore>>>,
    /// "Upload ISO…"'s form, while it shows in place of the list.
    pub upload: Option<UploadForm>,
    /// The option to scroll into view once the list shows: what the drive holds, or a new ISO.
    pub reveal: Option<String>,
}

impl IsoPicker {
    /// The images matching the search, best first.
    pub fn matches(&self) -> Vec<&IsoImage> {
        self.isos
            .ready()
            .map(|all| search_isos(all, &self.search.text))
            .unwrap_or_default()
    }

    /// The highlighted image, if the search still shows it.
    pub fn chosen_iso(&self) -> Option<&IsoImage> {
        let chosen = self.chosen.as_ref()?;
        self.matches().into_iter().find(|i| &i.r#ref == chosen)
    }
}

/// Whether the machine is in the middle of something that changes what it may do.
fn unsettled(r: &VmRow, app: &AppState) -> bool {
    app.pending_power(&r.vm.r#ref).is_some() || r.vm.power == PowerState::Transitioning
}

/// The Details rows, a CD/DVD row per drive, added to `list` where the platform has media (and,
/// in a headless scene, something was read).
pub fn rows(list: DescriptionList, r: &VmRow, s: &State, k: &Kit) -> DescriptionList {
    let Some(actions) = s.app.actions(&r.vm.r#ref) else {
        return list;
    };
    let (insert, eject) = (
        actions.verdict(Action::InsertMedia),
        actions.verdict(Action::EjectMedia),
    );
    let unsupported = |v: &Verdict| matches!(v, Verdict::Denied(DenyReason::NotSupported));
    let vm = &r.vm.r#ref;
    let view = s.app.media(vm);
    if (unsupported(&insert) && unsupported(&eject)) || (view.is_none() && s.engine.is_none()) {
        return list;
    }
    let drives = match view.map(|v| &v.result) {
        None => {
            let value = skeleton::loading("media-loading", skeleton::value(k));
            return list.item_el("CD/DVD", value);
        }
        Some(Err(why)) => {
            let value = text("Couldn't read")
                .font(k.ty.ui)
                .color(k.c.danger.fg)
                .help(why.clone());
            return list.item_el("CD/DVD", value);
        }
        Some(Ok(drives)) if drives.is_empty() => return list.item("CD/DVD", "No drive"),
        Some(Ok(drives)) => drives,
    };
    let busy = s.app.busy(vm, Op::Media);
    let unsettled = unsettled(r, &s.app);
    let mut list = list;
    for (i, d) in drives.iter().enumerate() {
        let name = if drives.len() > 1 {
            format!("CD/DVD {}", i + 1)
        } else {
            "CD/DVD".into()
        };
        let value = match &d.inserted {
            Some(m) => text(m.name.clone())
                .key(key("media-iso", i))
                .font(k.ty.ui)
                .color(k.c.text_base)
                .wrap_anywhere()
                .max_lines(2)
                .help(m.name.clone()),
            None => text("Empty")
                .key(key("media-iso", i))
                .font(k.ty.ui)
                .color(k.c.text_muted),
        };
        let buttons = if busy {
            row()
                .h(28.0)
                .center_y()
                .child(Spinner::new().size(12.0).build(k))
        } else {
            buttons(r, unsettled, d, i, &insert, &eject, k)
        };
        let value = with_action(value, Some(buttons));
        list = list.item_el(name, value.key(key("media-drive", i)));
    }
    list
}

/// A key for drive `i`'s element: the first drive's is plain, so tests and scenes can name it.
fn key(base: &str, i: usize) -> String {
    if i == 0 {
        base.into()
    } else {
        format!("{base}-{}", i + 1)
    }
}

fn buttons(
    r: &VmRow,
    unsettled: bool,
    d: &CdDrive,
    i: usize,
    insert: &Verdict,
    eject: &Verdict,
    k: &Kit,
) -> El {
    let small = |label: &str, verdict: &Verdict| {
        let mut b = Button::new(label)
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Small)
            .disabled(!verdict.is_enabled() || unsettled);
        if let Verdict::Denied(reason) = verdict {
            b = b.help(reason.message());
        }
        b
    };
    let (vm, name, drive) = (r.vm.r#ref.clone(), r.vm.name.clone(), d.id.clone());
    let current = d.inserted.as_ref().and_then(|m| m.media.clone());
    let open_picker = {
        let (vm, drive) = (vm.clone(), drive.clone());
        move |s: &mut State| open(s, vm.clone(), name.clone(), drive.clone(), current.clone())
    };
    if d.inserted.is_none() {
        return small("Insert…", insert)
            .on_press(open_picker)
            .build(k)
            .key(key("media-insert", i));
    }
    let change = small("Change…", insert)
        .on_press(open_picker)
        .build(k)
        .key(key("media-change", i));
    let eject = small("Eject", eject)
        .on_press(move |s: &mut State| {
            if let Some(e) = &s.engine {
                e.eject_media(vm.clone(), s.app.seen(&vm), drive.clone(), |_| {});
            }
        })
        .build(k)
        .key(key("media-eject", i));
    row().gap(6.0).child(change).child(eject)
}

/// Opens the picker for the drive and lists the ISOs.
pub fn open(s: &mut State, vm: ObjectRef, name: String, drive: String, current: Option<ObjectRef>) {
    let attempt = s.ui.seq.next();
    let picker = IsoPicker {
        seen: s.app.seen(&vm),
        vm: vm.clone(),
        name,
        drive,
        isos: Load::Loading(attempt),
        search: TextEdit::new(""),
        chosen: None,
        current,
        apply: Apply::Idle,
        can_upload: s.app.platform(vm.conn).is_some_and(|p| p.provisioning),
        stores: None,
        upload: None,
        reveal: None,
    };
    if !s.ui.open(Modal::Media(picker)) {
        return;
    }
    let conn = vm.conn;
    let read =
        |p: Arc<dyn Provider>| async move { p.media().ok_or_else(no_media)?.isos(&vm).await };
    dialog::ask(s, conn, attempt, read, listed);
}

/// Puts the ISO list just read into the picker. What the drive holds starts highlighted and
/// scrolled into view.
pub(crate) fn listed(s: &mut State, attempt: Attempt, result: Result<Vec<IsoImage>, String>) {
    let Modal::Media(p) = &mut s.ui.modal else {
        return;
    };
    if !p.isos.take(attempt, result) {
        return;
    }
    let shown = |iso: &ObjectRef| p.matches().iter().any(|i| &i.r#ref == iso);
    if let Some(current) = p.current.clone().filter(shown) {
        p.reveal = Some(option_key(current.id.as_str()));
        p.chosen = Some(current);
    }
}

/// Inserts the highlighted image (`dialog::submit`).
pub fn insert(s: &mut State) {
    let Modal::Media(p) = &s.ui.modal else { return };
    let Some(iso) = p.chosen_iso().cloned() else {
        return;
    };
    if p.current.as_ref() == Some(&iso.r#ref) {
        return;
    }
    let (vm, seen, drive) = (p.vm.clone(), p.seen, p.drive.clone());
    let what = format!("Insert ISO into {}", p.name);
    dialog::submit(s, what, |e, done| {
        e.insert_media(vm, seen, drive, iso, done)
    });
}

fn picker_mut(s: &mut State) -> &mut IsoPicker {
    form!(s, Media)
}

/// Highlights the listed image with this id.
fn choose(s: &mut State, id: &str) {
    let p = picker_mut(s);
    let iso = p.matches().into_iter().find(|i| i.r#ref.id.as_str() == id);
    if let Some(iso) = iso.map(|i| i.r#ref.clone()) {
        p.chosen = Some(iso);
        p.apply.edited();
    }
}

/// The list option showing the image with this id.
fn option_key(id: &str) -> String {
    format!("iso-list-item-{id}")
}

/// Down in the search field moves into the list, onto the highlighted image or the first.
fn on_search_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key != Key::Down {
        return false;
    }
    let p = picker_mut(s);
    let matches = p.matches();
    let chosen = p.chosen.as_ref();
    let iso = matches.iter().find(|i| Some(&i.r#ref) == chosen);
    let Some(id) = iso.or(matches.first()).map(|i| i.r#ref.id.to_string()) else {
        return false;
    };
    let row = option_key(&id);
    choose(s, &id);
    tx.focus(row.clone(), true);
    tx.scroll_into_view(row);
    true
}

pub fn dialog(p: &IsoPicker, k: &Kit, layer: &mut Vec<El>) {
    if let Some(f) = &p.upload {
        return upload::dialog(p, f, k, layer);
    }
    let pad = crate::view::dialog_padding(k);
    let search = TextInput::new(&p.search)
        .label("Search ISOs")
        .placeholder("Search")
        .leading_icon(k.glyph.search)
        .clear_button()
        .on_edit(|s: &mut State| &mut picker_mut(s).search)
        .on_change(|s: &mut State, _| {
            // Keep a highlight on what the search shows.
            let p = picker_mut(s);
            if p.chosen_iso().is_none() {
                p.chosen = p.matches().first().map(|i| i.r#ref.clone());
            }
        })
        .on_key(on_search_key)
        .on_submit(|s: &mut State, _| insert(s))
        .build(k)
        .key("iso-search");

    let ready = match p.chosen_iso() {
        None => Err(""),
        Some(i) if p.current.as_ref() == Some(&i.r#ref) => Err("Already in the drive"),
        Some(_) => Ok(()),
    };
    let labels = ("Insert", "Inserting…");
    let lead = upload::lead(p, k);
    let buttons = dialog::buttons("iso", labels, &p.apply, ready, lead, insert, k);

    Dialog::new("iso-picker", "Insert ISO")
        .open(true)
        .fit()
        .width(WIDTH)
        .on_close(dialog::close)
        .child(col().w_full().px(pad).child(search))
        .child(list(p, k).mx(pad - 8.0).my(8.0))
        .footer(buttons)
        .build(k, layer);
}

fn list(p: &IsoPicker, k: &Kit) -> El {
    let frame = col().key("iso-list").h(300.0).scroll(ScrollSpec {
        stick_bottom: false,
    });
    let note = |t: &str| {
        col()
            .w_full()
            .h_full()
            .center()
            .child(text(t.to_owned()).font(k.ty.small).color(k.c.text_muted))
    };
    let all = match &p.isos {
        Load::Ready(all) => all,
        Load::Failed(why) => {
            let why = dialog::failure(why, k).key("iso-load-failed").w_full();
            return frame.child(col().w_full().px(8.0).py(6.0).child(why));
        }
        Load::Loading(_) => {
            // Four images, each a name in a row's padding.
            let iso = || row().px(8.0).py(6.0).child(skeleton::value(k));
            return frame.child(skeleton::loading(
                "iso-loading",
                skeleton::rows(4, 1.0, iso),
            ));
        }
    };
    let matches = p.matches();
    if matches.is_empty() {
        return frame.child(note(if all.is_empty() {
            "No ISOs"
        } else {
            "No matches"
        }));
    }
    let chosen = p.chosen.as_ref();
    let items = matches.into_iter().map(|iso| {
        let picked = chosen == Some(&iso.r#ref);
        let mut r = row()
            .w_full()
            .px(8.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .child(
                text(iso.name.clone())
                    .font(k.ty.ui)
                    .color(k.c.text_base)
                    .truncate()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
            );
        if p.current.as_ref() == Some(&iso.r#ref) {
            r = r.child(icon(k.glyph.check_small, 16.0).color(k.c.icon_muted));
        }
        if let Some(cat) = &iso.catalog {
            r = r.child(text(cat.clone()).font(k.ty.small).color(k.c.text_muted));
        }
        if let Some(size) = iso.size_bytes {
            r = r.help(size_label(size));
        }
        r = if picked {
            r.fill(k.c.surface_raised_hover)
        } else {
            r.hover_fill(k.c.surface_raised_hover)
        };
        let open = iso.r#ref.id.clone();
        let r = r.on_double_press(move |s: &mut State| {
            choose(s, open.as_str());
            insert(s);
        });
        ListboxItem::new(iso.r#ref.id.as_str(), iso.name.clone())
            .selected(picked)
            .visual(r)
    });
    // Return inserts, as a double click does; Space and a click only highlight.
    let enter = |s: &mut State, ev: &KeyEvent, _: &mut Tx| {
        ev.key == Key::Enter && {
            insert(s);
            true
        }
    };
    // Options are keyed by image id, so the highlight follows its image as the list filters.
    Listbox::new("iso-list")
        .label("ISOs")
        .container(frame.gap(1.0).on_key_preview(enter))
        .active_id(chosen.map(|r| r.id.as_str()))
        .items(items)
        .on_active_id(choose)
        .on_choose(|s: &mut State, _, id: &str| choose(s, id))
        .build()
}
