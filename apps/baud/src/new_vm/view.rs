//! The dialog: connection, name, location, source, hardware, network and storage.

use baud_core::tuning::{NEW_VM_DISK_MOST_GB, NEW_VM_MEMORY_MIN_MIB};
use baud_core::{ImageClass, NewVmOptions, size_label};
use rune::{El, col, row};
use rune_kit::{
    Dialog, Field, Kit, NumberField, SegmentedControl, Select, SelectAppearance, SelectOption,
    Skeleton, Switch, TextInput,
};

use super::appliance::{properties, size};
use super::source::{catalog_iso, file};
use super::{
    NewVmForm, Source, connections, create, edit, form_mut, load_isos, probe, switch_connection,
};
use crate::State;
use crate::dialog::{self, Load, field};
use crate::view::skeleton;

const SOURCES: [(Source, &str); 3] = [
    (Source::Blank, "Empty"),
    (Source::CatalogIso, "Catalog ISO"),
    (Source::File, "Local file"),
];

/// The dialog's width in points.
const DIALOG_WIDTH: f32 = 520.0;

/// The gap between two pickers side by side.
const ROW_GAP: f32 = 12.0;

/// The picker entry for no network.
const NO_NETWORK: &str = "No network";

/// The storage picker's entry for the place's default.
const DEFAULT_STORAGE: &str = "Default";

/// The vApp picker's entry for a vApp of the VM's own, as before there was a choice.
const NEW_VAPP: &str = "A new vApp";

/// A picker of `(id, label, detail)` choices; `choose` gets the chosen id. Its list is as wide
/// as the field, so long OS names aren't cut short, and opens as `f.lists` has it.
#[allow(clippy::too_many_arguments)]
pub(super) fn picker(
    key: &'static str,
    label: &str,
    choices: &[(String, String, Option<String>)],
    current: Option<&str>,
    f: &NewVmForm,
    placeholder: Option<&str>,
    k: &Kit,
    popups: &mut Vec<El>,
    choose: fn(&mut State, String),
) -> El {
    let options = choices.iter().map(|(id, label, detail)| {
        let option = SelectOption::new(id, label);
        match detail {
            Some(d) => option.detail(d),
            None => option,
        }
    });
    let list = f.lists.get(key).copied().unwrap_or_default();
    let mut select = Select::options(key, options)
        .appearance(SelectAppearance::Field)
        .match_trigger_width()
        .placement(rune_kit::Placement::BottomStart)
        .label(label)
        .current(current)
        .open_state(&list, move |s: &mut State| {
            form_mut(s).lists.entry(key).or_default()
        })
        .on_choose(move |s: &mut State, id: &str, _| choose(s, id.to_owned()));
    if let Some(p) = placeholder {
        select = select.placeholder(p);
    }
    // Not re-keyed: the list anchors to the trigger by the key `Select` gives it (`{key}-trigger`).
    select.build(k, popups)
}

pub fn dialog(s: &State, f: &NewVmForm, k: &Kit, layer: &mut Vec<El>) {
    let mut popups = Vec::new();
    // The connection and name don't need the options: they take input while those are read.
    let rest = match &f.options {
        Load::Loading(_) => {
            let vapps = s.app.platform(f.conn).is_some_and(|p| p.groups);
            skeleton::loading("newvm-loading", outline(vapps, k))
        }
        Load::Failed(why) => dialog::alert(why, k).key("newvm-load-failed"),
        Load::Ready(o) => form(f, o, k, &mut popups),
    };
    let body = head(s, f, k, &mut popups)
        .child(rest)
        .on_drop_files(|s: &mut State, files, _| {
            form_mut(s).drop_hover = false;
            if let Some(path) = files.first().cloned() {
                probe(s, path);
            }
        })
        .on_drop_hover(|s: &mut State, over, _| form_mut(s).drop_hover = over);
    let problem = f.problem();
    let ready = problem.as_deref().map_or(Ok(()), Err);
    let buttons = dialog::buttons("newvm", ("Create", ""), &f.apply, ready, None, create, k);
    let title = match s.app.connection(f.conn) {
        Some(c) if connections(s).len() > 1 => format!("New VM on {}", c.name),
        _ => "New VM".into(),
    };
    Dialog::new("new-vm", title)
        .open(true)
        .fit()
        .width(DIALOG_WIDTH)
        .on_close(dialog::close)
        .body_padded(true)
        .body_scrollable(true)
        .child(body)
        .footer(buttons)
        .build(k, layer);
    layer.extend(popups);
}

/// The connection, when there's a choice, and the name.
fn head(s: &State, f: &NewVmForm, k: &Kit, popups: &mut Vec<El>) -> El {
    let mut out = col().key("newvm-form").w_full().gap(14.0);

    // Connection, when there's a choice.
    let conns = connections(s);
    if conns.len() > 1 {
        let choices: Vec<_> = conns
            .iter()
            .map(|(c, n)| (c.0.to_string(), n.clone(), None))
            .collect();
        let current = f.conn.0.to_string();
        let el = picker(
            "newvm-conn",
            "Connection",
            &choices,
            Some(&current),
            f,
            None,
            k,
            popups,
            switch_connection,
        );
        out = out.child(field("Connection", None, el, k));
    }

    // What the platform will make of the name: a help line, or why it won't take it.
    let typed = baud_core::clean_name(&f.name.text, 80);
    let note = match f.options().and_then(|o| o.vm_name).map(|rule| rule(&typed)) {
        Some(Ok(n)) if n != typed => Some(Ok(format!("Will be created as {n}"))),
        Some(Err(e)) if !typed.is_empty() => Some(Err(e.to_string())),
        _ if typed != f.name.text.trim() => Some(Ok(format!("Will be created as {typed}"))),
        _ => None,
    };
    let name = TextInput::new(&f.name)
        .label("Name")
        .placeholder("my-vm")
        .invalid(matches!(note, Some(Err(_))))
        .on_edit(|s: &mut State| &mut form_mut(s).name)
        .on_change(|s: &mut State, _| form_mut(s).apply.edited())
        .on_submit(|s: &mut State, _| create(s))
        .build(k)
        .key("newvm-name");
    let fl = Field::new().label("Name").control(name);
    out.child(
        match note {
            Some(Ok(help)) => fl.suffix(help),
            Some(Err(why)) => fl.error(why),
            None => fl,
        }
        .build(k),
    )
}

/// The rest of the form while the options are read, at its usual height: the vApp choice where
/// the platform has vApps, Install from, the hardware, the guest OS, network and storage, and
/// the power switch.
fn outline(vapps: bool, k: &Kit) -> El {
    let part = || skeleton::field(None, k).grow(1.0).shrink().min_w(0.0);
    let hardware = row().w_full().gap(12.0);
    let hardware = hardware.child(part()).child(part()).child(part());
    let place = row().w_full().gap(ROW_GAP).child(part()).child(part());
    // The power switch's line is 16 points tall.
    let power = Skeleton::new().size(160.0, 16.0).build(k);
    let vapp = vapps.then(|| skeleton::field(None, k));
    col()
        .w_full()
        .gap(14.0)
        .children(vapp)
        .child(skeleton::field(None, k))
        .child(hardware)
        .child(skeleton::field(None, k))
        .child(place)
        .child(power)
}

/// Where, what from, and the hardware, network and storage: all from the options.
fn form(f: &NewVmForm, o: &NewVmOptions, k: &Kit, popups: &mut Vec<El>) -> El {
    let mut out = col().w_full().gap(14.0);

    // Where: only when there's a choice.
    if o.places.len() > 1 {
        let choices: Vec<_> = o
            .places
            .iter()
            .map(|p| (p.r#ref.id.0.to_string(), p.name.clone(), p.detail.clone()))
            .collect();
        let current = f.place.as_ref().map(|p| p.id.0.to_string());
        let el = picker(
            "newvm-place",
            "Location",
            &choices,
            current.as_deref(),
            f,
            None,
            k,
            popups,
            |s, id| {
                edit(s, |f| {
                    let place = f.options().and_then(|o| {
                        o.places
                            .iter()
                            .find(|p| p.r#ref.id.0.to_string() == id)
                            .map(|p| p.r#ref.clone())
                    });
                    f.pick_place(place);
                });
                if form_mut(s).source == Source::CatalogIso {
                    load_isos(s);
                }
            },
        );
        out = out.child(field("Location", None, el, k));
    }

    // Which vApp, where the place has some the VM may join. `Select` draws only labels, so
    // each vApp's machine count, and whose it is if it isn't the user's, go in its label.
    if let Some(place) = f.place().filter(|p| !p.groups.is_empty()) {
        let mut choices = vec![(String::new(), NEW_VAPP.to_owned(), None)];
        choices.extend(place.groups.iter().map(|g| {
            let label = match &g.detail {
                Some(d) => format!("{} · {d}", g.name),
                None => g.name.clone(),
            };
            (g.id.clone(), label, None)
        }));
        let current = f.group.clone().unwrap_or_default();
        let el = picker(
            "newvm-vapp",
            "vApp",
            &choices,
            Some(&current),
            f,
            None,
            k,
            popups,
            |s, id| edit(s, |f| f.group = Some(id).filter(|i| !i.is_empty())),
        );
        out = out.child(field("vApp", None, el, k));
    }

    // Source.
    let labels: Vec<&str> = SOURCES.iter().map(|s| s.1).collect();
    let seg = SegmentedControl::new(&labels, SOURCES.iter().position(|s| s.0 == f.source))
        .label("Install from")
        .width(None)
        .help(
            2,
            "An ISO to upload, a disk image (QCOW2, VMDK, raw) or an OVF/OVA appliance",
        )
        .on_pick(|s: &mut State, i, _| {
            let Some(&(source, _)) = SOURCES.get(i) else {
                return;
            };
            edit(s, |f| {
                f.source = source;
                f.fit_store();
            });
            if source == Source::CatalogIso {
                load_isos(s);
            }
        })
        .build(k)
        .key("newvm-source");
    out = out.child(field("Install from", None, seg, k));

    match f.source {
        Source::Blank => {}
        Source::CatalogIso => out = out.child(catalog_iso(f, k, popups)),
        Source::File => out = out.child(file(f, k, popups)),
    }
    out = out.children(size(f, k, popups));

    // Hardware.
    let appliance = f.file_class() == Some(ImageClass::Appliance);
    let cpus = NumberField::new(&f.cpus)
        .label("CPUs")
        .select_all_on_focus(true)
        .integer()
        .range(1.0..=f64::from(o.max_cpus.max(1)))
        .allow_empty(appliance)
        .stepper(true)
        .width(None)
        .on_edit(|s: &mut State| &mut form_mut(s).cpus)
        .on_change(|s: &mut State, _| form_mut(s).apply.edited())
        .build(k)
        .key("newvm-cpus");
    let memory = NumberField::new(&f.memory_gb)
        .label("Memory")
        .select_all_on_focus(true)
        .decimals(2)
        .range(NEW_VM_MEMORY_MIN_MIB as f64 / 1024.0..=o.max_memory_mib.max(1024) as f64 / 1024.0)
        .allow_empty(appliance)
        .suffix("GB")
        .stepper(true)
        .width(None)
        .on_edit(|s: &mut State| &mut form_mut(s).memory_gb)
        .on_change(|s: &mut State, _| form_mut(s).apply.edited())
        .build(k)
        .key("newvm-memory");
    // Side by side, each a third of the row.
    let third = |el: El| el.grow(1.0).shrink().min_w(0.0);
    let mut hw = row()
        .w_full()
        .gap(12.0)
        .child(third(field("CPUs", None, cpus, k)))
        .child(third(field("Memory", None, memory, k)));
    if f.has_disk_field() {
        let disk = NumberField::new(&f.disk_gb)
            .label("Disk")
            .select_all_on_focus(true)
            .integer()
            .min(f.min_disk_gb())
            .max(NEW_VM_DISK_MOST_GB as f64)
            .allow_empty(false)
            .suffix("GB")
            .stepper(true)
            .width(None)
            .on_edit(|s: &mut State| &mut form_mut(s).disk_gb)
            .on_change(|s: &mut State, _| form_mut(s).apply.edited())
            .build(k)
            .key("newvm-disk");
        hw = hw.child(third(field("Disk", None, disk, k)));
    } else {
        hw = hw.child(third(row()));
    }
    out = out.child(hw);

    // Guest OS, network, storage.
    if !o.guest_os.is_empty() {
        let mut choices: Vec<_> = o
            .guest_os
            .iter()
            .map(|g| (g.id.clone(), g.label.clone(), None))
            .collect();
        if appliance {
            choices.insert(0, (String::new(), "As the appliance says".into(), None));
        }
        let current = if appliance {
            Some(f.guest_os.clone().unwrap_or_default())
        } else {
            f.guest_os.clone()
        };
        let el = picker(
            "newvm-os",
            "Guest OS",
            &choices,
            current.as_deref(),
            f,
            Some("Select…"),
            k,
            popups,
            |s, id| {
                edit(s, |f| f.guest_os = Some(id).filter(|i| !i.is_empty()));
            },
        );
        out = out.child(field("Guest OS", None, el, k));
    }
    if let Some(place) = f.place() {
        let mut row2 = row().w_full().gap(ROW_GAP);
        let mut nets: Vec<_> = vec![(String::new(), NO_NETWORK.to_owned(), None)];
        nets.extend(
            place
                .networks
                .iter()
                .map(|n| (n.id.clone(), n.name.clone(), n.detail.clone())),
        );
        let current = f.network.clone().unwrap_or_default();
        let el = picker(
            "newvm-network",
            "Network",
            &nets,
            Some(&current),
            f,
            None,
            k,
            popups,
            |s, id| {
                edit(s, |f| f.network = Some(id).filter(|i| !i.is_empty()));
            },
        );
        row2 = row2.child(field("Network", None, el, k).grow(1.0).shrink().min_w(0.0));
        if !place.storages.is_empty() {
            let mut stores: Vec<_> = vec![(String::new(), DEFAULT_STORAGE.to_owned(), None)];
            stores.extend(place.storages.iter().map(|c| {
                (
                    c.id.clone(),
                    c.name.clone(),
                    c.free_bytes.map(|b| format!("{} free", size_label(b))),
                )
            }));
            let current = f.storage.clone().unwrap_or_default();
            let el = picker(
                "newvm-storage",
                "Storage",
                &stores,
                Some(&current),
                f,
                None,
                k,
                popups,
                |s, id| {
                    edit(s, |f| f.storage = Some(id).filter(|i| !i.is_empty()));
                },
            );
            row2 = row2.child(field("Storage", None, el, k).grow(1.0).shrink().min_w(0.0));
        }
        out = out.child(row2);
    }

    let power = Switch::new(f.power_on)
        .label("Power on when created")
        .on_toggle(|s: &mut State| edit(s, |f| f.power_on = !f.power_on))
        .build(k)
        .key("newvm-power-on");
    // Shares the power switch's row to match the loading skeleton height.
    let mut switches = row().w_full().gap(24.0).child(power);
    if o.nested_virtualization {
        let nested = Switch::new(f.nested)
            .label("Expose hardware virtualization")
            .on_toggle(|s: &mut State| edit(s, |f| f.nested = !f.nested))
            .build(k)
            .key("newvm-nested")
            .help("Lets the guest run a hypervisor of its own, such as ESXi");
        switches = switches.child(nested);
    }
    out.child(switches).children(properties(f, k, popups))
}
