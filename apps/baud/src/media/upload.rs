//! "Upload ISO…" in the Insert ISO dialog: one local ISO at a time to a store the user may
//! upload to, chosen from a menu that opens on the store last used on that connection. Upload
//! hands the file to the engine (`Engine::upload_iso`), whose Activity list shows its progress
//! and Cancel, and the dialog goes back to its list: closing it doesn't stop the upload, and
//! another may start meanwhile. If the dialog is open on that connection when an upload ends,
//! the new ISO shows in its list, highlighted.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use baud_core::{
    ConnectionId, ImageClass, ImageStore, IsoImage, LocalImage, NewVmOptions, ObjectRef, Provider,
    Upload, search_isos, size_label,
};
use baud_engine::{Made, TransferState, no_provisioning};
use rune::{El, TextEdit, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, Dialog, Kit, Placement, Select, SelectAppearance, SelectOption,
    SelectState, TextInput,
};

use super::{IsoPicker, option_key, picker_mut};
use crate::dialog::{self, Apply, Load, field};
use crate::new_vm::{Kinds, choose_file, file_field};
use crate::view::skeleton;
use crate::{Modal, State};

/// What the picker keeps while the app runs, across its openings.
#[derive(Default)]
pub struct Uploads {
    /// The store last uploaded to on each connection. Kept in memory only: the app forgets it
    /// when it quits.
    last: HashMap<ConnectionId, ObjectRef>,
    /// Uploads under way, whose names count as taken in their store until they end.
    running: Vec<Running>,
}

struct Running {
    /// The transfer's id in `AppState::transfers`.
    id: u64,
    store: ObjectRef,
    name: String,
}

/// The upload form, shown in the dialog in place of the list.
pub struct UploadForm {
    pub path: TextEdit,
    /// What the file at `path` is, once read; only an ISO is `Ready`.
    pub image: Option<Load<LocalImage>>,
    pub name: TextEdit,
    pub store: Option<ObjectRef>,
    /// The store menu.
    pub menu: SelectState,
    /// Why the name was changed: the store has an ISO of that name already.
    pub clash: Option<String>,
    /// A file is being dragged over the form.
    pub drop_hover: bool,
}

/// What the file picker shows: ISOs, gzip-compressed ones too (the engine unpacks those).
const ISOS: Kinds = ("Choose an ISO", "ISO images", &["iso", "udf", "gz"]);

fn form_mut(s: &mut State) -> &mut UploadForm {
    picker_mut(s)
        .upload
        .as_mut()
        .expect("the upload form's handlers run only while it shows")
}

/// The stores of the connection's places that take ISOs, each once.
pub fn iso_stores(options: &NewVmOptions) -> Vec<ImageStore> {
    let mut stores: Vec<ImageStore> = Vec::new();
    for store in options.places.iter().flat_map(|p| &p.stores) {
        if store.isos && !stores.iter().any(|s| s.r#ref == store.r#ref) {
            stores.push(store.clone());
        }
    }
    stores
}

/// The chosen store, if the menu still offers it.
fn chosen<'a>(p: &'a IsoPicker, f: &UploadForm) -> Option<&'a ImageStore> {
    let stores = p.stores.as_ref()?.ready()?;
    stores.iter().find(|s| Some(&s.r#ref) == f.store.as_ref())
}

/// Keeps the form on a store the menu offers: the one last used on the connection, or the
/// first.
fn fit_store(p: &mut IsoPicker, last: Option<&ObjectRef>) {
    let (Some(all), Some(f)) = (p.stores.as_ref().and_then(Load::ready), &mut p.upload) else {
        return;
    };
    if !all.iter().any(|s| Some(&s.r#ref) == f.store.as_ref()) {
        let last = all.iter().find(|s| Some(&s.r#ref) == last);
        f.store = last.or(all.first()).map(|s| s.r#ref.clone());
    }
}

/// "Upload ISO…": shows the form, reads where ISOs can go the first time, and opens the file
/// picker.
fn open_form(s: &mut State, tx: &mut Tx) {
    let attempt = s.ui.seq.next();
    let p = picker_mut(s);
    let conn = p.vm.conn;
    p.upload = Some(UploadForm {
        path: TextEdit::new(""),
        image: None,
        name: TextEdit::new(""),
        store: None,
        menu: SelectState::new(),
        clash: None,
        drop_hover: false,
    });
    let read = p.stores.is_none();
    if read {
        p.stores = Some(Load::Loading(attempt));
    }
    let last = s.ui.iso_uploads.last.get(&conn).cloned();
    fit_store(picker_mut(s), last.as_ref());
    if read {
        let read = |p: Arc<dyn Provider>| async move {
            let p = p.provisioning().ok_or_else(no_provisioning)?;
            Ok(iso_stores(&p.options().await?))
        };
        dialog::ask(s, conn, attempt, read, |s, attempt, result| {
            let Modal::Media(p) = &mut s.ui.modal else {
                return;
            };
            if let Some(stores) = &mut p.stores
                && stores.take(attempt, result)
            {
                let last = s.ui.iso_uploads.last.get(&p.vm.conn);
                fit_store(p, last);
            }
        });
    }
    pick_file(s, tx);
}

fn pick_file(_: &mut State, tx: &mut Tx) {
    choose_file(tx, &ISOS, probe, |s, why| {
        if let Some(f) = open_form_mut(s) {
            f.image = Some(Load::Failed(why));
        }
    });
}

/// The upload form, unless it closed behind the file picker.
fn open_form_mut(s: &mut State) -> Option<&mut UploadForm> {
    match &mut s.ui.modal {
        Modal::Media(p) => p.upload.as_mut(),
        _ => None,
    }
}

/// Reads what the file at `path` is; anything but an ISO is refused. A file read fills in its
/// name.
fn probe(s: &mut State, path: PathBuf) {
    let attempt = s.ui.seq.next();
    let Some(f) = open_form_mut(s) else { return };
    f.path = TextEdit::new(path.display().to_string());
    f.image = Some(Load::Loading(attempt));
    f.clash = None;
    dialog::probe(s, path, attempt, |s, attempt, result| {
        let Modal::Media(IsoPicker {
            upload: Some(f), ..
        }) = &mut s.ui.modal
        else {
            return;
        };
        let Some(image) = &mut f.image else { return };
        if image.take(attempt, result.and_then(only_iso))
            && let Load::Ready(iso) = image
        {
            f.name = TextEdit::new(iso.file_name());
        }
    });
}

fn only_iso(image: LocalImage) -> Result<LocalImage, String> {
    match image.kind.class() {
        ImageClass::Optical => Ok(image),
        _ => Err(format!(
            "{} isn't an ISO image ({}).",
            image.file_name(),
            image.kind.label()
        )),
    }
}

/// What stops Upload, for its tooltip; `None` when it can go.
fn problem(p: &IsoPicker, f: &UploadForm) -> Option<String> {
    match &f.image {
        None if !f.path.text.trim().is_empty() => {
            return Some("Press Return to read the file".into());
        }
        None => return Some("Choose an ISO".into()),
        Some(Load::Loading(_)) => return Some("Reading the file…".into()),
        Some(Load::Failed(why)) => return Some(why.clone()),
        Some(Load::Ready(_)) => {}
    }
    if f.name.text.trim().is_empty() {
        return Some("Name the ISO".into());
    }
    match p.stores.as_ref() {
        Some(Load::Ready(stores)) if stores.is_empty() => Some("No store here takes ISOs".into()),
        Some(Load::Ready(_)) => chosen(p, f)
            .is_none()
            .then(|| "Pick where the ISO goes".into()),
        Some(Load::Failed(why)) => Some(why.clone()),
        _ => Some("Loading where ISOs can go…".into()),
    }
}

/// Whether `store` holds an ISO called `name`: among the `listed` ones or on its way there.
/// Names are compared ignoring case, as some stores do.
fn taken(listed: &[IsoImage], running: &[Running], store: &ImageStore, name: &str) -> bool {
    let listed = listed.iter().any(|i| {
        i.catalog.as_deref() == Some(store.name.as_str()) && i.name.eq_ignore_ascii_case(name)
    });
    listed
        || running
            .iter()
            .any(|u| u.store == store.r#ref && u.name.eq_ignore_ascii_case(name))
}

/// `name` with " (2)" before its extension, or the next number `taken` leaves free. A number
/// it ends in already is replaced: "debian (2).iso" → "debian (3).iso".
fn free_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    let numbered = stem
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once(" ("))
        .filter(|(_, n)| n.parse::<u32>().is_ok());
    let stem = numbered.map_or(stem, |(base, _)| base);
    (2..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|n| !taken(n))
        .expect("a free number")
}

/// Upload: hands the file to the engine and goes back to the list, unless the store has the
/// name already; then the name gets a number and nothing starts.
fn start(s: &mut State) {
    let Modal::Media(p) = &s.ui.modal else { return };
    let Some(f) = &p.upload else { return };
    if problem(p, f).is_some() {
        return;
    }
    let (Some(Load::Ready(image)), Some(store)) = (&f.image, chosen(p, f)) else {
        return;
    };
    let name = f.name.text.trim().to_owned();
    let (listed, running) = (
        p.isos.ready().map_or(&[][..], |l| l),
        &s.ui.iso_uploads.running,
    );
    if taken(listed, running, store, &name) {
        let free = free_name(&name, |n| taken(listed, running, store, n));
        let why = format!("{} already has {name}", store.name);
        let f = form_mut(s);
        f.name = TextEdit::new(free);
        f.clash = Some(why);
        return;
    }
    let conn = p.vm.conn;
    let upload = Upload {
        image: image.clone(),
        store: store.r#ref.clone(),
        name: name.clone(),
    };
    let Some(engine) = &s.engine else { return };
    let store = upload.store.clone();
    let id = engine.upload_iso(conn, upload);
    let uploads = &mut s.ui.iso_uploads;
    uploads.last.insert(conn, store.clone());
    uploads.running.push(Running { id, store, name });
    picker_mut(s).upload = None;
}

/// Follows the uploads started here: one that ended no longer holds its name, and the ISO it
/// made shows highlighted in a picker open on its connection. A snapshot taken before an
/// upload started doesn't list it yet; that doesn't end it.
pub fn on_snapshot(s: &mut State) {
    let app = s.app.clone();
    let running = &mut s.ui.iso_uploads.running;
    let ended = running.extract_if(.., |u| app.transfer(u.id).is_some_and(|t| !t.is_running()));
    let made: Vec<IsoImage> = ended
        .filter_map(|u| match &app.transfer(u.id)?.state {
            TransferState::Done(Made::Iso(iso)) => Some(iso.clone()),
            _ => None,
        })
        .collect();
    if let Modal::Media(p) = &mut s.ui.modal {
        let conn = p.vm.conn;
        for iso in made.into_iter().filter(|i| i.r#ref.conn == conn) {
            show(p, iso);
        }
    }
}

/// Lists `iso` (where the list doesn't have it yet) and highlights it, clearing a search that
/// would hide it.
fn show(p: &mut IsoPicker, iso: IsoImage) {
    if let Load::Ready(all) = &mut p.isos
        && !all.iter().any(|i| i.r#ref == iso.r#ref)
    {
        let name = iso.name.to_lowercase();
        let at = all.partition_point(|i| i.name.to_lowercase() <= name);
        all.insert(at, iso.clone());
    }
    if search_isos(std::slice::from_ref(&iso), &p.search.text).is_empty() {
        p.search = TextEdit::new("");
    }
    p.reveal = Some(option_key(iso.r#ref.id.as_str()));
    p.chosen = Some(iso.r#ref);
    p.apply.edited();
}

/// Scrolls the list to a new ISO once it shows.
pub fn poll(s: &mut State, tx: &mut Tx) -> bool {
    let Modal::Media(p) = &mut s.ui.modal else {
        return false;
    };
    if p.upload.is_some() || p.isos.ready().is_none() {
        return false;
    }
    let Some(key) = p.reveal.take() else {
        return false;
    };
    tx.scroll_into_view(key);
    true
}

/// "Upload ISO…", left of the list's buttons, with the insert's refusal beside it.
pub(super) fn lead(p: &IsoPicker, k: &Kit) -> Option<El> {
    if !p.can_upload {
        return None;
    }
    // An insert that lands closes the dialog, form and all.
    let button = Button::new("Upload ISO…")
        .variant(ButtonVariant::Neutral)
        .disabled(p.apply.running())
        .on_press(open_form)
        .build(k)
        .key("iso-upload");
    let mut lead = row()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(12.0)
        .center_y()
        .child(button);
    if let Apply::Failed(why) = &p.apply {
        let why = dialog::failure(why, k).key("iso-failure");
        lead = lead.child(why.grow(1.0).shrink().min_w(0.0));
    }
    Some(lead)
}

/// The dialog while the form shows: Back returns to the list, Cancel closes the dialog.
pub(super) fn dialog(p: &IsoPicker, f: &UploadForm, k: &Kit, layer: &mut Vec<El>) {
    let mut popups = Vec::new();
    let pad = crate::view::dialog_padding(k);
    let body = form(p, f, k, &mut popups)
        .px(pad)
        .pb(pad)
        .on_drop_files(|s: &mut State, files, _| {
            form_mut(s).drop_hover = false;
            if let Some(path) = files.first().cloned() {
                probe(s, path);
            }
        })
        .on_drop_hover(|s: &mut State, over, _| form_mut(s).drop_hover = over);
    let back = Button::new("Back")
        .variant(ButtonVariant::Ghost)
        .on_press(|s: &mut State| picker_mut(s).upload = None)
        .build(k)
        .key("iso-upload-back");
    let lead = row().grow(1.0).child(back);
    let problem = problem(p, f);
    let ready = problem.as_deref().map_or(Ok(()), Err);
    let buttons = dialog::buttons(
        "iso-upload",
        ("Upload", ""),
        &Apply::Idle,
        ready,
        Some(lead),
        start,
        k,
    );
    Dialog::new("iso-picker", "Upload ISO")
        .open(true)
        .fit()
        .width(super::WIDTH)
        .on_close(dialog::close)
        .child(body)
        .footer(buttons)
        .build(k, layer);
    layer.extend(popups);
}

fn form(p: &IsoPicker, f: &UploadForm, k: &Kit, popups: &mut Vec<El>) -> El {
    let path: fn(&mut State) -> &mut TextEdit = |s| &mut form_mut(s).path;
    let edited: fn(&mut State) = |s| form_mut(s).image = None;
    let image = f.image.as_ref();
    let mut file = file_field(
        "iso-upload",
        &f.path,
        image,
        path,
        edited,
        probe,
        pick_file,
        k,
    );
    if f.drop_hover {
        file = file.fill(k.c.surface_raised_hover);
    }
    let name = TextInput::new(&f.name)
        .label("Name")
        .on_edit(|s: &mut State| &mut form_mut(s).name)
        .on_change(|s: &mut State, _| form_mut(s).clash = None)
        .on_submit(|s: &mut State, _| start(s))
        .build(k)
        .key("iso-upload-name");
    col()
        .key("iso-upload-form")
        .w_full()
        .gap(14.0)
        .child(file)
        .child(field("Name", f.clash.clone(), name, k))
        .child(store_menu(p, f, k, popups))
}

/// What a store is picked by: its id, which two stores of one name don't share.
fn store_id(r: &ObjectRef) -> String {
    r.id.0.to_string()
}

/// The menu of stores, or why there's none.
fn store_menu(p: &IsoPicker, f: &UploadForm, k: &Kit, popups: &mut Vec<El>) -> El {
    let note = |t: String, color| text(t).font(k.ty.small).color(color).wrap().w_full();
    let stores = match &p.stores {
        Some(Load::Ready(stores)) => stores,
        Some(Load::Failed(why)) => {
            let why = format!("Couldn't list where ISOs can go. {why}");
            return note(why, k.c.danger.fg).key("iso-stores-failed");
        }
        _ => {
            let bar = skeleton::block(skeleton::CONTROL, k);
            return skeleton::loading("iso-stores-loading", bar);
        }
    };
    if stores.is_empty() {
        let none = "No store here takes ISOs".into();
        return note(none, k.c.text_muted).key("iso-stores-none");
    }
    let free = |s: &ImageStore| s.free_bytes.map(|b| format!("{} free", size_label(b)));
    let options = stores.iter().map(|s| {
        let option = SelectOption::new(store_id(&s.r#ref), s.name.as_str());
        match free(s) {
            Some(d) => option.detail(d),
            None => option,
        }
    });
    let menu = Select::options("iso-store", options)
        .appearance(SelectAppearance::Field)
        .match_trigger_width()
        .placement(Placement::BottomStart)
        .label("Upload to")
        .current(chosen(p, f).map(|s| store_id(&s.r#ref)).as_deref())
        .open_state(&f.menu, |s: &mut State| &mut form_mut(s).menu)
        .on_choose(|s: &mut State, id: &str, _| {
            let p = picker_mut(s);
            let stores = p.stores.as_ref().and_then(Load::ready);
            let store = stores.and_then(|all| all.iter().find(|st| store_id(&st.r#ref) == id));
            let store = store.map(|st| st.r#ref.clone());
            let f = form_mut(s);
            f.clash = None;
            if store.is_some() {
                f.store = store;
            }
        })
        .build(k, popups);
    field("Upload to", None, menu, k)
}
