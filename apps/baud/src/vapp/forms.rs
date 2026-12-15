//! The vApp dialogs that edit it: Rename (its name and description), Lease lengths (within the
//! org's limits) and Change owner (a searchable list of the org's users). Each sends its change
//! through `Engine::change_group` and shows a refusal in its footer.

use std::time::Duration;

use baud_core::{
    GroupChange, GroupDetail, LeaseInfo, LeaseLimits, LeaseRenewal, ObjectRef, OrgUser,
};
use baud_engine::{AppState, Seen, no_groups};
use rune::{El, TextEdit, col, row};
use rune_kit::{
    Combobox, ComboboxOption, ComboboxState, Dialog, Field, Kit, NumberField, NumberFieldState,
    Skeleton, TextArea, TextInput,
};

use crate::dialog::{self, Apply, Load, field};
use crate::view::skeleton;
use crate::{Modal, State};

/// A vApp's description holds at most this many characters (Cloud Director's limit).
const DESCRIPTION_MAX: usize = 256;

/// Seconds in a day: the dialog shows lease lengths in days.
const DAY: f64 = 86_400.0;

/// The open vApp dialog.
pub struct Form {
    /// The vApp it changes.
    pub group: ObjectRef,
    /// The vApp's name when the dialog opened, for its title.
    pub name: String,
    /// Which dialog, and what it holds.
    pub kind: Kind,
    /// Its Apply: idle, on its way, or why it failed.
    pub apply: Apply,
}

/// The vApp dialogs.
#[allow(clippy::large_enum_variant)] // one, held in `State`
pub enum Kind {
    /// Its name and description.
    Rename {
        name: TextEdit,
        description: TextEdit,
    },
    /// The lengths in days; empty is "never". `was` is what they were, so only a changed one
    /// is sent.
    Leases {
        limits: Load<LeaseLimits>,
        runtime: NumberFieldState,
        storage: NumberFieldState,
        was: [Option<f64>; 2],
    },
    /// Who owns it, picked from the org's users.
    Owner {
        users: Load<Vec<OrgUser>>,
        picker: ComboboxState,
        /// The owner now, by sign-in name, and the user picked, by id.
        owner: Option<String>,
        chosen: Option<String>,
    },
}

impl Form {
    /// The change the dialog would send, or why it can't yet.
    fn change(&self) -> Result<GroupChange, String> {
        match &self.kind {
            Kind::Rename { name, description } => renamed(&name.text, &description.text),
            Kind::Leases { limits, .. } => {
                let Some(limits) = limits.ready() else {
                    return Err(String::new());
                };
                let renewal = self.renewal();
                if renewal.runtime_lease.is_none() && renewal.storage_lease.is_none() {
                    return Err("Change a length first".into());
                }
                match limits.refuses(&renewal) {
                    Some(why) => Err(why),
                    None => Ok(GroupChange::Leases(renewal)),
                }
            }
            Kind::Owner { chosen, owner, .. } => match (chosen, self.owner_id()) {
                (Some(id), now) if Some(id.as_str()) != now => Ok(GroupChange::Owner(id.clone())),
                _ => Err(match owner {
                    Some(o) => format!("Pick someone other than {o}"),
                    None => "Pick a user".into(),
                }),
            },
        }
    }

    /// The lease lengths the dialog sets: the ones changed, an empty one never ending.
    fn renewal(&self) -> LeaseRenewal {
        let Kind::Leases {
            runtime,
            storage,
            was,
            ..
        } = &self.kind
        else {
            return LeaseRenewal {
                runtime_lease: None,
                storage_lease: None,
            };
        };
        let length = |f: &NumberFieldState, was: Option<f64>| {
            let secs = f.value().map_or(0.0, |d| (d * DAY).round());
            (f.value() != was).then(|| Duration::from_secs(secs as u64))
        };
        LeaseRenewal {
            runtime_lease: length(runtime, was[0]),
            storage_lease: length(storage, was[1]),
        }
    }

    /// The id of the user who owns the vApp now, once the users are read.
    fn owner_id(&self) -> Option<&str> {
        let Kind::Owner { users, owner, .. } = &self.kind else {
            return None;
        };
        let owner = owner.as_deref()?;
        let user = users.ready()?.iter().find(|u| u.name == owner)?;
        Some(&user.id)
    }
}

/// Rename's change for a vApp called `name` with `description`, or why not: the name can't be
/// empty, and the description has Cloud Director's limit.
pub(crate) fn renamed(name: &str, description: &str) -> Result<GroupChange, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Name the vApp".into());
    }
    if description.chars().count() > DESCRIPTION_MAX {
        return Err(format!(
            "The description can be at most {DESCRIPTION_MAX} characters"
        ));
    }
    let (name, description) = (name.to_owned(), description.trim().to_owned());
    Ok(GroupChange::Edit { name, description })
}

/// The vApp's details as last read.
fn detail<'a>(s: &'a State, group: &ObjectRef) -> Option<&'a GroupDetail> {
    s.app.group_detail(group)?.ok()
}

/// Opens `kind` for `d`'s vApp unless a dialog is up, and says whether it did.
fn open(s: &mut State, d: &GroupDetail, kind: Kind) -> bool {
    s.ui.open(Modal::Vapp(Form {
        group: d.r#ref.clone(),
        name: d.name.clone(),
        kind,
        apply: Apply::Idle,
    }))
}

/// Opens Rename for `group`, filled with its name and description.
pub fn open_rename(s: &mut State, group: &ObjectRef) {
    let Some(d) = detail(s, group).cloned() else {
        return;
    };
    let name = TextEdit::new(d.name.clone());
    let description = TextEdit::new(d.description.clone().unwrap_or_default());
    open(s, &d, Kind::Rename { name, description });
}

/// The vApp's lease lengths, as the first of its listed machines whose leases are read has
/// them: a machine's leases are its vApp's.
pub fn lengths<'a>(app: &'a AppState, group: &ObjectRef) -> Option<&'a LeaseInfo> {
    super::members(app, group).find_map(|r| app.leases(&r.vm.r#ref)?.ok())
}

/// Opens Lease lengths for `group`, filled with its lengths, and reads the org's limits.
pub fn open_leases(s: &mut State, group: &ObjectRef) {
    let (Some(d), Some(leases)) = (detail(s, group).cloned(), lengths(&s.app, group).cloned())
    else {
        return;
    };
    // In days to two places; zero never ends, as an empty field says.
    let days = |l: Option<Duration>| {
        let l = l.filter(|l| !l.is_zero())?;
        Some((l.as_secs_f64() / DAY * 100.0).round() / 100.0)
    };
    let was = [days(leases.runtime_lease), days(leases.storage_lease)];
    let attempt = s.ui.seq.next();
    let kind = Kind::Leases {
        limits: Load::Loading(attempt),
        runtime: NumberFieldState::new(was[0]),
        storage: NumberFieldState::new(was[1]),
        was,
    };
    if !open(s, &d, kind) {
        return;
    }
    let g = d.r#ref.clone();
    let read = |p: std::sync::Arc<dyn baud_core::Provider>| async move {
        p.groups().ok_or_else(no_groups)?.lease_limits(&g).await
    };
    dialog::ask(s, d.r#ref.conn, attempt, read, |s, attempt, result| {
        if let Some(Kind::Leases { limits, .. }) = kind_mut(s) {
            // Limits that can't be read show as none: the server decides.
            limits.take(attempt, Ok(result.unwrap_or_default()));
        }
    });
}

/// Opens Change owner for `group`, and reads the org's users.
pub fn open_owner(s: &mut State, group: &ObjectRef) {
    let Some(d) = detail(s, group).cloned() else {
        return;
    };
    let attempt = s.ui.seq.next();
    let kind = Kind::Owner {
        users: Load::Loading(attempt),
        picker: ComboboxState::default(),
        owner: d.owner.as_ref().map(|o| o.name.clone()),
        chosen: None,
    };
    if !open(s, &d, kind) {
        return;
    }
    let g = d.r#ref.clone();
    let read = |p: std::sync::Arc<dyn baud_core::Provider>| async move {
        p.groups().ok_or_else(no_groups)?.users(&g).await
    };
    dialog::ask(s, d.r#ref.conn, attempt, read, |s, attempt, result| {
        if let Some(Kind::Owner { users, .. }) = kind_mut(s) {
            users.take(attempt, result);
        }
    });
}

/// The open vApp dialog's form, if one is open.
fn kind_mut(s: &mut State) -> Option<&mut Kind> {
    match &mut s.ui.modal {
        Modal::Vapp(f) => Some(&mut f.kind),
        _ => None,
    }
}

/// The open dialog's form, for its handlers: Rune runs them only while it's up.
fn form_mut(s: &mut State) -> &mut Form {
    dialog::form!(s, Vapp)
}

/// Sends the dialog's change, unless it isn't ready.
fn submit(s: &mut State) {
    let Modal::Vapp(f) = &s.ui.modal else { return };
    let Ok(change) = f.change() else { return };
    let (group, what) = (f.group.clone(), format!("{} {}", change.label(), f.name));
    dialog::submit(s, what, move |engine, done| {
        engine.change_group(group, Seen::default(), change, done)
    });
}

/// Draws the open vApp dialog into `layer`.
pub fn dialog(f: &Form, k: &Kit, layer: &mut Vec<El>) {
    let mut popups = Vec::new();
    let (key, title, label, working, body) = match &f.kind {
        Kind::Rename { name, description } => (
            "vapp-rename",
            format!("Rename {}", f.name),
            "Rename",
            "Renaming…",
            rename(name, description, k),
        ),
        Kind::Leases {
            limits,
            runtime,
            storage,
            ..
        } => (
            "vapp-leases",
            format!("Lease lengths of {}", f.name),
            "Apply",
            "Applying…",
            match limits {
                Load::Ready(limits) => leases(f, limits, runtime, storage, k),
                // Limits that can't be read show as none, so this only reads.
                load => {
                    let words = ("Reading the org's lease limits…", "");
                    dialog::unready(load, "vapp-leases", words, outline(2, k), k)
                }
            },
        ),
        Kind::Owner { users, picker, .. } => (
            "vapp-owner",
            format!("Change owner of {}", f.name),
            "Change owner",
            "Changing…",
            match users {
                Load::Ready(users) => owner(f, users, picker, k, &mut popups),
                load => {
                    let words = ("Reading the org's users…", "Couldn't read the org's users.");
                    dialog::unready(load, "vapp-owner", words, outline(1, k), k)
                }
            },
        ),
    };
    let change = f.change();
    let ready = change.as_ref().map(|_| ()).map_err(String::as_str);
    let buttons = dialog::buttons(key, (label, working), &f.apply, ready, None, submit, k);
    Dialog::new(key, title)
        .open(true)
        .fit()
        .width(400.0)
        .on_close(dialog::close)
        .body_padded(true)
        .body_scrollable(true)
        .child(body.key(format!("{key}-form")))
        .footer(buttons)
        .build(k, layer);
    layer.extend(popups);
}

fn rename(name: &TextEdit, description: &TextEdit, k: &Kit) -> El {
    let edited = |s: &mut State, _: &mut rune::Tx| form_mut(s).apply.edited();
    let name = TextInput::new(name)
        .label("Name")
        .width(None)
        .invalid(name.text.trim().is_empty())
        .on_edit(|s: &mut State| match &mut form_mut(s).kind {
            Kind::Rename { name, .. } => name,
            _ => unreachable!("the Rename dialog's field"),
        })
        .on_change(edited)
        .on_submit(|s: &mut State, _| submit(s))
        .build(k)
        .key("vapp-rename-name");
    let count = description.text.chars().count();
    let over =
        (count > DESCRIPTION_MAX).then(|| format!("{count} of {DESCRIPTION_MAX} characters"));
    let description = TextArea::new(description)
        .label("Description")
        .width(None)
        .auto_grow(3, 8)
        .return_inserts_newline(true)
        .invalid(over.is_some())
        .on_edit(|s: &mut State| match &mut form_mut(s).kind {
            Kind::Rename { description, .. } => description,
            _ => unreachable!("the Rename dialog's field"),
        })
        .on_change(edited)
        .build(k)
        .key("vapp-rename-description");
    col()
        .w_full()
        .gap(14.0)
        .child(field("Name", None, name, k))
        .child(field("Description", over, description, k))
}

/// `n` fields, each with a note under it, while what fills them is read.
fn outline(n: usize, k: &Kit) -> El {
    // rune-kit's `Field`: its note is an 11 point line, 8 points under the control.
    let note = || Skeleton::new().size(160.0, 11.0).build(k);
    let field = || {
        col()
            .w_full()
            .gap(8.0)
            .child(skeleton::field(None, k))
            .child(note())
    };
    skeleton::rows(n, 14.0, field)
}

fn leases(
    f: &Form,
    limits: &LeaseLimits,
    runtime: &NumberFieldState,
    storage: &NumberFieldState,
    k: &Kit,
) -> El {
    // A length over the org's limit turns its field red: the server would cut it without a word.
    let asked = f.renewal();
    let over = |runtime_lease, storage_lease| {
        let one = LeaseRenewal {
            runtime_lease,
            storage_lease,
        };
        limits.refuses(&one).is_some()
    };
    // Each with the org's limit under it, where it has one.
    let length = |state: &NumberFieldState, which: &str, key: &str, edit: Lens, max, over| {
        let input = NumberField::new(state)
            .label(which)
            .decimals(2)
            .min(0.01)
            .allow_empty(true)
            .placeholder("Never")
            .suffix("days")
            .width(None)
            .invalid(over)
            .on_edit(edit)
            .on_change(|s: &mut State, _| form_mut(s).apply.edited())
            .build(k)
            .key(key.to_owned());
        let fl = Field::new().label(which).control(input);
        match Option::map(max, at_most) {
            Some(most) if over => fl.error(most),
            Some(most) => fl.suffix(most),
            None => fl,
        }
        .build(k)
    };
    let runtime = length(
        runtime,
        "Runtime lease",
        "vapp-lease-runtime",
        runtime_mut,
        limits.runtime,
        over(asked.runtime_lease, None),
    );
    let storage = length(
        storage,
        "Storage lease",
        "vapp-lease-storage",
        storage_mut,
        limits.storage,
        over(None, asked.storage_lease),
    );
    col().w_full().gap(14.0).child(runtime).child(storage)
}

/// The org's limit as a lease field says it: in days, as the field takes them, when it's a
/// whole number of them.
fn at_most(max: Duration) -> String {
    let days = max.as_secs_f64() / DAY;
    match days {
        1.0 => "At most 1 day".into(),
        d if d.fract() == 0.0 => format!("At most {d} days"),
        _ => format!("At most {}", baud_core::span_label(max)),
    }
}

/// Where a Lease lengths field keeps what's typed in it.
type Lens = fn(&mut State) -> &mut NumberFieldState;

fn runtime_mut(s: &mut State) -> &mut NumberFieldState {
    match &mut form_mut(s).kind {
        Kind::Leases { runtime, .. } => runtime,
        _ => unreachable!("the Lease lengths dialog's field"),
    }
}

fn storage_mut(s: &mut State) -> &mut NumberFieldState {
    match &mut form_mut(s).kind {
        Kind::Leases { storage, .. } => storage,
        _ => unreachable!("the Lease lengths dialog's field"),
    }
}

fn owner(f: &Form, users: &[OrgUser], picker: &ComboboxState, k: &Kit, popups: &mut Vec<El>) -> El {
    let options: Vec<ComboboxOption> = users
        .iter()
        .map(|u| {
            let label = u.full_name.clone().unwrap_or_else(|| u.name.clone());
            ComboboxOption::new(u.id.clone(), label).detail(u.name.clone())
        })
        .collect();
    let Kind::Owner { chosen, .. } = &f.kind else {
        unreachable!("the Change owner dialog")
    };
    let current = chosen.as_deref().or(f.owner_id());
    let picker =
        Combobox::new(
            "vapp-owner-picker",
            picker,
            &options,
            |s: &mut State| match &mut form_mut(s).kind {
                Kind::Owner { picker, .. } => picker,
                _ => unreachable!("the Change owner dialog's picker"),
            },
        )
        .label("Owner")
        .current(current)
        .search_placeholder("Search users…")
        .empty_message("No user matches")
        .fill()
        .match_trigger_width()
        .on_choose(|s: &mut State, id: &str, _| {
            let f = form_mut(s);
            if let Kind::Owner { chosen, .. } = &mut f.kind {
                *chosen = Some(id.to_owned());
            }
            f.apply.edited();
        })
        .build(k, popups);
    let note = "Its machines go with it. Someone else's vApp leaves your list of machines.";
    let owner = Field::new().label("Owner").control(picker).suffix(note);
    row().w_full().child(owner.build(k))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn a_limit_in_whole_days_reads_in_days() {
        let hours = |h: u64| super::at_most(Duration::from_secs(h * 3600));
        assert_eq!(hours(14 * 24), "At most 14 days");
        assert_eq!(hours(24), "At most 1 day");
        assert_eq!(hours(36), "At most 36 h");
    }
}
