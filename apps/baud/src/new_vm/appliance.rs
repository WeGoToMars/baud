//! Appliance size picker and property fields for the New VM dialog.

use std::collections::HashMap;

use baud_core::{Appliance, ApplianceProperty, PropertyKind, PropertyValues};
use rune::{El, TextEdit, col, text};
use rune_kit::{Field, Kit, Select, SelectAppearance, SelectOption, SelectState, TextInput};

use super::view::picker;
use super::{NewVmForm, edit, form_mut};
use crate::State;

/// The chosen size and the property fields of the appliance being made.
#[derive(Default)]
pub struct ApplianceForm {
    /// The chosen size's id; `None` when the appliance has no sizes.
    pub size: Option<String>,
    /// Text fields' values, by property id.
    pub texts: HashMap<String, TextEdit>,
    /// Pickers' values, by property id.
    pub picks: HashMap<String, String>,
    /// The pickers' lists, by property id; one not here is closed.
    pub lists: HashMap<String, SelectState>,
}

/// Choice list for a dropdown property, or true/false matching the default's casing.
/// Returns `None` for free-text properties.
fn choices(p: &ApplianceProperty) -> Option<Vec<String>> {
    if !p.choices.is_empty() {
        return Some(p.choices.clone());
    }
    let upper = p.default.starts_with(char::is_uppercase);
    let both = match upper {
        true => ["True", "False"],
        false => ["true", "false"],
    };
    (p.kind == PropertyKind::Boolean).then(|| both.map(String::from).to_vec())
}

impl ApplianceForm {
    /// Initializes the form with the appliance's default size and property defaults.
    pub fn new(a: &Appliance) -> Self {
        let mut f = Self {
            size: a.size(None).map(|s| s.id.clone()),
            ..Self::default()
        };
        for p in a.settable() {
            f.set(p, p.default_at(f.size.as_deref()));
        }
        f
    }

    fn set(&mut self, p: &ApplianceProperty, value: &str) {
        let id = p.id.clone();
        match choices(p) {
            Some(_) => _ = self.picks.insert(id, value.to_owned()),
            None => _ = self.texts.insert(id, TextEdit::new(value)),
        }
    }

    /// What `p`'s field holds.
    fn value(&self, p: &ApplianceProperty) -> Option<String> {
        match choices(p) {
            Some(_) => self.picks.get(&p.id).cloned(),
            None => self.texts.get(&p.id).map(|t| t.text.clone()),
        }
    }

    /// Returns only properties whose value differs from the selected size's default.
    pub fn values(&self, a: &Appliance) -> PropertyValues {
        let size = self.size.as_deref();
        let set = a.settable().filter_map(|p| {
            let v = self.value(p)?;
            (v != p.default_at(size)).then(|| (p.id.clone(), v))
        });
        PropertyValues(set.collect())
    }

    /// Switches to size `id` and updates fields that are still at the previous size's default.
    pub fn resize(&mut self, a: &Appliance, id: String) {
        let old = self.size.replace(id);
        for p in a.settable() {
            if self.value(p).as_deref() == Some(p.default_at(old.as_deref())) {
                self.set(p, p.default_at(self.size.as_deref()));
            }
        }
    }
}

/// Renders the Size picker, or a notice explaining why size and properties are unsupported.
pub(super) fn size(f: &NewVmForm, k: &Kit, popups: &mut Vec<El>) -> Option<El> {
    let a = f.appliance()?;
    if let Some(why) = f.options().and_then(|o| o.sizes_and_properties_refused) {
        let has = !a.sizes.is_empty() || a.settable().next().is_some();
        let why = text(why).font(k.ty.small).color(k.c.text_muted).wrap();
        return has.then(|| why.w_full().key("newvm-appliance-refused"));
    }
    if a.sizes.is_empty() {
        return None;
    }
    let choices: Vec<_> = (a.sizes.iter())
        .map(|s| {
            let hw = a.hardware(Some(&s.id)).map(|h| h.summary());
            (s.id.clone(), s.label.clone(), hw.filter(|h| !h.is_empty()))
        })
        .collect();
    let current = f.appliance.size.as_deref();
    let el = picker(
        "newvm-size",
        "Size",
        &choices,
        current,
        f,
        None,
        k,
        popups,
        |s, id| edit(s, |f| f.resize(id)),
    );
    let description = a.size(current).and_then(|s| s.description.clone());
    let fl = Field::new().label("Size").control(el);
    Some(
        match description {
            Some(d) => fl.suffix(d),
            None => fl,
        }
        .build(k)
        .key("newvm-size-field"),
    )
}

/// Renders the Properties section grouped by category when supported by the platform.
pub(super) fn properties(f: &NewVmForm, k: &Kit, popups: &mut Vec<El>) -> Option<El> {
    let a = f.appliance().filter(|a| a.settable().next().is_some())?;
    if f.options()?.sizes_and_properties_refused.is_some() {
        return None;
    }
    let title = text("Properties").font(k.ty.ui_medium);
    let mut out = col()
        .key("newvm-properties")
        .w_full()
        .gap(14.0)
        .child(title);
    let mut category = None;
    for p in a.settable() {
        if p.category != category {
            category = p.category.clone();
            if let Some(c) = &category {
                out = out.child(text(c).font(k.ty.small_medium).color(k.c.text_muted));
            }
        }
        out = out.child(property(f, p, k, popups));
    }
    Some(out)
}

/// Renders one property input with its description and validation error (if changed from default).
fn property(f: &NewVmForm, p: &ApplianceProperty, k: &Kit, popups: &mut Vec<El>) -> El {
    let key = format!("newvm-prop-{}", p.id);
    let size = f.appliance.size.as_deref();
    let value = f.appliance.value(p);
    let why = (value.as_deref())
        .filter(|v| *v != p.default_at(size))
        .and_then(|v| p.why_not(v));
    let id = p.id.clone();
    let control = match choices(p) {
        // Not re-keyed: its list anchors to the trigger by the key `Select` gives it.
        Some(choices) => {
            let list = f.appliance.lists.get(&p.id).copied().unwrap_or_default();
            let lists = id.clone();
            Select::options(&key, choices.iter().map(|c| SelectOption::new(c, c)))
                .appearance(SelectAppearance::Field)
                .fill()
                .match_trigger_width()
                .placement(rune_kit::Placement::BottomStart)
                .label(&p.label)
                .current(value.as_deref())
                .open_state(&list, move |s: &mut State| {
                    form_mut(s)
                        .appliance
                        .lists
                        .entry(lists.clone())
                        .or_default()
                })
                .on_choose(move |s: &mut State, choice: &str, _| {
                    let (id, choice) = (id.clone(), choice.to_owned());
                    edit(s, |f| _ = f.appliance.picks.insert(id, choice))
                })
                .build(k, popups)
        }
        None => {
            let blank = TextEdit::default();
            let state = f.appliance.texts.get(&p.id).unwrap_or(&blank);
            let input = TextInput::new(state)
                .label(&p.label)
                .width(None)
                .invalid(why.is_some())
                .on_edit(move |s: &mut State| {
                    form_mut(s).appliance.texts.entry(id.clone()).or_default()
                })
                .on_change(|s: &mut State, _| form_mut(s).apply.edited());
            match p.password {
                true => input.secure(),
                false => input,
            }
            .build(k)
            .key(key)
        }
    };
    let mut fl = Field::new().label(p.label.clone()).control(control);
    if let Some(d) = &p.description {
        fl = fl.suffix(d);
    }
    fl.error_opt(why).build(k)
}
