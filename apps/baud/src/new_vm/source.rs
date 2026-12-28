//! The source pickers: an ISO from the platform's catalogs, or a local file.

use std::path::{Path, PathBuf};

use baud_core::{ImageClass, ImageKind, LocalImage, size_label};
use rune::{El, TextEdit, Tx, col, row, text};
use rune_kit::{Button, ButtonVariant, Callout, Kit, Spinner, TextInput};

use super::view::picker;
use super::{NewVmForm, edit, form_mut, probe};
use crate::dialog::{Apply, Load, field};
use crate::view::skeleton;
use crate::{Modal, State};

pub(super) fn catalog_iso(f: &NewVmForm, k: &Kit, popups: &mut Vec<El>) -> El {
    match &f.isos {
        // The picker under its label.
        None | Some(Load::Loading(_)) => {
            let bar = skeleton::block(skeleton::CONTROL, k);
            field("ISO", None, skeleton::loading("newvm-isos-loading", bar), k)
        }
        Some(Load::Failed(why)) => Callout::danger()
            .title("Couldn't list ISOs")
            .description(why.clone())
            .build(k)
            .key("newvm-isos-failed"),
        Some(Load::Ready(isos)) if isos.is_empty() => {
            text("No ISOs here. Upload one with Local file.")
                .key("newvm-isos-none")
                .font(k.ty.small)
                .color(k.c.text_muted)
        }
        Some(Load::Ready(isos)) => {
            let choices: Vec<_> = isos
                .iter()
                .map(|i| {
                    (
                        i.r#ref.id.0.to_string(),
                        i.name.clone(),
                        i.catalog.clone().or_else(|| i.size_bytes.map(size_label)),
                    )
                })
                .collect();
            let current = f.iso.as_ref().map(|i| i.id.0.to_string());
            let el = picker(
                "newvm-iso",
                "ISO",
                &choices,
                current.as_deref(),
                f,
                Some("Pick an ISO"),
                k,
                popups,
                |s, id| {
                    edit(s, |f| {
                        let picked = f
                            .isos
                            .as_ref()
                            .and_then(Load::ready)
                            .and_then(|l| l.iter().find(|i| i.r#ref.id.0.to_string() == id));
                        f.iso = picked.map(|i| i.r#ref.clone());
                    });
                },
            );
            field("ISO", None, el, k).key("newvm-isos")
        }
    }
}

pub(super) fn file(f: &NewVmForm, k: &Kit, popups: &mut Vec<El>) -> El {
    let choose = |_: &mut State, tx: &mut Tx| {
        choose_file(tx, &IMAGES, probe, |s, why| {
            // The dialog may have closed behind the file picker.
            if let Modal::NewVm(f) = &mut s.ui.modal {
                f.apply = Apply::Failed(why);
            }
        });
    };
    let path: fn(&mut State) -> &mut TextEdit = |s| &mut form_mut(s).path;
    let edited: fn(&mut State) = |s| edit(s, |f| f.image = None);
    let image = f.image.as_ref();
    let mut c =
        file_field("newvm", &f.path, image, path, edited, probe, choose, k).key("newvm-file");
    if f.drop_hover {
        c = c.fill(k.c.surface_raised_hover);
    }
    if let Some(Load::Ready(image)) = image {
        if let Some(why) = f.unconvertible() {
            let why = Callout::danger().description(why).build(k);
            c = c.child(why.key("newvm-unconvertible"));
        }
        for w in &image.warnings {
            c = c.child(Callout::warning().description(w.clone()).build(k));
        }
        let stores = f.stores();
        if !stores.is_empty() && (image.kind.class() == ImageClass::Optical || stores.len() > 1) {
            let label = if image.kind.class() == ImageClass::Optical {
                "Upload to"
            } else {
                "Stage in"
            };
            let choices: Vec<_> = stores
                .iter()
                .map(|st| {
                    (
                        st.r#ref.id.0.to_string(),
                        st.name.clone(),
                        st.free_bytes.map(|b| format!("{} free", size_label(b))),
                    )
                })
                .collect();
            let current = f.store.as_ref().map(|r| r.id.0.to_string());
            let el = picker(
                "newvm-store",
                label,
                &choices,
                current.as_deref(),
                f,
                Some("Pick a store"),
                k,
                popups,
                |s, id| {
                    edit(s, |f| {
                        f.store = f
                            .stores()
                            .into_iter()
                            .find(|st| st.r#ref.id.0.to_string() == id)
                            .map(|st| st.r#ref.clone())
                    });
                },
            );
            c = c.child(field(label, None, el, k));
        }
    }
    c
}

/// A local file's field: its path, read on Return or chosen with Choose… (`choose`), then what
/// `probe` made of the file. Typing calls `edited`, which drops what was read of the last one. Keys: `{key}-path`, `-choose`, `-probing`, `-probe-failed` and
/// `-image`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn file_field(
    key: &str,
    path: &TextEdit,
    image: Option<&Load<LocalImage>>,
    edit: fn(&mut State) -> &mut TextEdit,
    edited: fn(&mut State),
    probe: fn(&mut State, PathBuf),
    choose: fn(&mut State, &mut Tx),
    k: &Kit,
) -> El {
    let input = TextInput::new(path)
        .label("File")
        .placeholder("Drop a file here, or type its path")
        .on_edit(edit)
        .on_change(move |s: &mut State, _| edited(s))
        .on_submit(move |s: &mut State, _| {
            let typed = edit(s).text.trim().to_owned();
            if !typed.is_empty() {
                probe(s, expand_home(&typed));
            }
        })
        .build(k)
        .key(format!("{key}-path"))
        .grow(1.0)
        .shrink()
        .min_w(0.0);
    let choose = Button::new("Choose…")
        .variant(ButtonVariant::Neutral)
        .on_press(choose)
        .build(k)
        .key(format!("{key}-choose"));
    let input = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(input)
        .child(choose);
    let c = col()
        .w_full()
        .gap(8.0)
        .radius(k.radius.md)
        .child(field("File", None, input, k));
    let note = |t: String, color| text(t).font(k.ty.small).color(color).wrap().w_full();
    match image {
        None => c,
        Some(Load::Loading(_)) => c.child(
            row()
                .key(format!("{key}-probing"))
                .gap(6.0)
                .center_y()
                .child(Spinner::new().size(12.0).build(k))
                .child(note("Reading the file…".into(), k.c.text_muted)),
        ),
        Some(Load::Failed(why)) => {
            let why = Callout::danger().description(why.clone()).build(k);
            c.child(why.key(format!("{key}-probe-failed")))
        }
        Some(Load::Ready(image)) => {
            c.child(note(describe(image), k.c.text_muted).key(format!("{key}-image")))
        }
    }
}

/// "QCOW2 disk · 20 GB disk · 1.3 GB file".
pub fn describe(image: &LocalImage) -> String {
    let mut parts = vec![image.kind.label().to_owned()];
    if image.compression.is_some() {
        parts[0] = format!("{} (gzip-compressed)", parts[0]);
    }
    match image.kind {
        ImageKind::Iso => parts.push(size_label(image.file_bytes)),
        _ => {
            if let Some(v) = image.virtual_bytes {
                parts.push(format!("{} disk", size_label(v)));
            }
            parts.push(format!("{} file", size_label(image.file_bytes)));
        }
    }
    parts.join(" · ")
}

/// What a file picker offers: its title, its filter's name, and the extensions it shows. The
/// probe sniffs content, so the extensions only steer.
pub(crate) type Kinds = (&'static str, &'static str, &'static [&'static str]);

/// Every kind of file `probe` recognizes. It refuses VHD, VHDX and VDI, and says why.
const IMAGES: Kinds = (
    "Choose an ISO, disk image or appliance",
    "ISOs, disk images and appliances",
    &[
        "iso", "ova", "ovf", "vmdk", "qcow2", "qcow", "img", "raw", "bin", "vhd", "vhdx", "vdi",
        "gz", "udf",
    ],
);

/// Opens the system file picker on `kinds` and hands the file the user picks to `picked`, or
/// why the picker didn't open to `failed`. The dialog that asked may be gone by then.
pub(crate) fn choose_file(
    tx: &mut Tx,
    &(title, filter, extensions): &Kinds,
    picked: fn(&mut State, PathBuf),
    failed: fn(&mut State, String),
) {
    let options = rune::FileDialogOptions {
        title: title.into(),
        ..Default::default()
    }
    .filter(filter, extensions)
    .add_to_recent(false);
    tx.open_file(options, move |s: &mut State, answer, _| match answer {
        Ok(Some(path)) => picked(s, path),
        Ok(None) => {}
        Err(_) => failed(
            s,
            "Couldn't open the file picker. Drop the file here instead.".into(),
        ),
    });
}

/// `~/x` → `x` in the home folder, since a typed path often starts there.
fn expand_home(typed: &str) -> PathBuf {
    let path = Path::new(typed);
    match (path.strip_prefix("~"), rune::dirs::home()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_path_from_home_opens_in_the_home_folder() {
        let home = rune::dirs::home().expect("a home folder");
        assert_eq!(expand_home("~/isos/x.iso"), home.join("isos").join("x.iso"));
        assert_eq!(expand_home("~"), home);
        assert_eq!(expand_home("~user/x.iso"), PathBuf::from("~user/x.iso"));
        assert_eq!(expand_home("isos/~/x.iso"), PathBuf::from("isos/~/x.iso"));
    }
}
