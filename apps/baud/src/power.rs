//! The inspector's machine controls, in three tiers:
//!
//! 1. Open console is primary when available, with Resume also shown for paused machines.
//!    Otherwise Power on or Resume takes the primary spot. The Power on menu can open the
//!    console as soon as the machine runs or start the machine in firmware setup.
//! 2. The everyday power operations, side by side at equal width: Shut down and Reboot, which
//!    ask the guest.
//! 3. Everything else behind "More": Suspend, then the hard Power off and Reset, red and
//!    confirmed, since they skip the guest; last, Delete, red and confirmed, and offered only
//!    once the machine is off (dimmed with the reason before).
//!
//! Operations that don't fit the machine's state are left out; ones the user may not do stay
//! visible, dimmed, with the platform's reason. A vApp's controls (`vapp.rs`) offer its power
//! the same way, with these pieces.

use std::rc::Rc;

use baud_core::{
    Action, ActionSet, DenyReason, ObjectRef, PowerOp, PowerState, Verdict, VmSummary,
};
use baud_engine::{AppState, Command, Op, Seen, VmRow};
use rune::{El, col, row, text};
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, IconButton, IconButtonVariant, Kit, Menu, MenuItem,
};

use crate::{Confirm, Modal, Popup, State};

/// What turns the machine on, preferred over Open console when the console can't open.
pub const START: [PowerOp; 2] = [PowerOp::On, PowerOp::Resume];
/// Side by side under the primary action.
pub const EVERYDAY: [PowerOp; 2] = [PowerOp::Shutdown, PowerOp::Reboot];
/// In the "More" menu, in this order; a separator goes before the first destructive one.
pub const MORE: [PowerOp; 3] = [PowerOp::Suspend, PowerOp::Off, PowerOp::Reset];

/// One operation the platform offers for this machine (or vApp) now.
pub struct Offer {
    op: PowerOp,
    /// Why the user may not, if they may not.
    denied: Option<String>,
}

/// What a block of power controls runs on: one machine, or a whole vApp.
pub struct Power {
    /// Each operation's control is keyed `{key}/{op:?}`.
    pub key: &'static str,
    /// After each operation's label, naming what it acts on (" vApp"), or empty.
    pub noun: &'static str,
    /// A change is on its way: every control waits.
    pub busy: bool,
    /// The operation on its way, whose button shows it working.
    pub pending: Option<PowerOp>,
    /// Starts an operation, through its confirmation when it skips the guest.
    pub run: Run,
}

/// What starts an operation from a [`Power`]'s controls.
pub type Run = Rc<dyn Fn(&mut State, PowerOp)>;

/// Whether and how a control with `verdict` shows: `None` where the platform doesn't have it,
/// `Some(Some(why))` when it's dimmed.
pub fn offer(verdict: Verdict) -> Option<Option<String>> {
    match verdict {
        Verdict::Denied(DenyReason::NotSupported) => None,
        Verdict::Denied(reason) => Some(Some(reason.message())),
        Verdict::Allowed | Verdict::Unknown => Some(None),
    }
}

/// The power operations `set` offers: those that don't fit the state are left out.
pub fn offers(set: &ActionSet) -> Vec<Offer> {
    PowerOp::ALL
        .into_iter()
        .filter_map(|op| match set.verdict(Action::Power(op)) {
            Verdict::Denied(DenyReason::WrongState { .. } | DenyReason::NotSupported) => None,
            Verdict::Denied(reason) => Some(Offer {
                op,
                denied: Some(reason.message()),
            }),
            Verdict::Allowed | Verdict::Unknown => Some(Offer { op, denied: None }),
        })
        .collect()
}

/// The offers for `ops`, in the order given rather than the platform's.
pub fn pick<'a>(offers: &'a [Offer], ops: &[PowerOp]) -> Vec<&'a Offer> {
    ops.iter()
        .filter_map(|op| offers.iter().find(|o| o.op == *op))
        .collect()
}

/// Runs `op`, through the confirmation dialog when it skips the guest.
fn run(s: &mut State, r: &VmRow, op: PowerOp) {
    if op.is_destructive() {
        let target = Target::of(&s.app, r);
        s.ui.open(Modal::Confirm(Confirm::Power { target, op }));
    } else {
        s.dispatch(Command::Power(r.vm.r#ref.clone(), op, Seen::default()));
    }
}

/// The machine a confirmation is for: its name as shown, whose it is (where the platform
/// says), and which machine it is now, so the engine refuses the change once it's another.
#[derive(Clone)]
pub struct Target {
    pub vm: ObjectRef,
    pub name: String,
    pub owner: Option<Owner>,
    pub seen: Seen,
}

impl Target {
    pub fn of(app: &AppState, r: &VmRow) -> Self {
        Self {
            vm: r.vm.r#ref.clone(),
            name: r.vm.name.clone(),
            owner: Owner::of(&r.vm),
            seen: app.seen(&r.vm.r#ref),
        }
    }
}

/// Who owns a machine or vApp, on platforms that record owners. `mine` says whether it's the
/// signed-in user. `name` is how baud shows the owner: "you", their name, or "someone else"
/// when the platform gives no name.
#[derive(Clone)]
pub struct Owner {
    pub mine: bool,
    pub name: String,
}

impl Owner {
    /// `vm`'s owner; `None` where the platform doesn't record one (Proxmox, vSphere).
    pub fn of(vm: &VmSummary) -> Option<Self> {
        let mine = vm.owned_by_me?;
        let name = owner(vm).unwrap_or("someone else").to_owned();
        Some(Self { mine, name })
    }

    /// A confirmation's body under its text: yellow on the user's own, and red on another
    /// account's, which the user may not mean to touch.
    pub fn callout(&self, k: &Kit) -> El {
        let tone = if self.mine {
            Callout::warning()
        } else {
            Callout::danger()
        };
        let callout = tone.description(format!("Owned by {}", self.name)).build(k);
        let pad = crate::view::dialog_padding(k);
        col().w_full().px(pad).pb(pad).child(callout)
    }
}

/// Who owns `vm`, as baud says it: "you", or the owner's name where the platform says.
pub fn owner(vm: &VmSummary) -> Option<&str> {
    match vm.owned_by_me {
        Some(true) => Some("you"),
        _ => vm.owner.as_ref().map(|o| o.name.as_str()),
    }
}

/// The vApp deleting `r` takes with it: the one its actions name, unless another listed
/// machine is in it.
pub(crate) fn deleted_with(app: &AppState, r: &VmRow) -> Option<String> {
    let group = r.vm.group.as_ref();
    let others = app
        .vms()
        .iter()
        .any(|o| o.vm.r#ref != r.vm.r#ref && o.vm.group.as_ref() == group);
    if group.is_some() && others {
        return None;
    }
    app.actions(&r.vm.r#ref)?.deletes_group.clone()
}

/// What the Delete confirmation says.
pub fn delete_text(vapp: Option<&str>) -> String {
    let vapp = vapp.map_or_else(String::new, |v| {
        format!(" It's the last machine in the vApp {v}, so the vApp goes too.")
    });
    format!("This deletes the machine and its disks from the server.{vapp} It can't be undone.")
}

pub fn confirm_delete(s: &mut State, r: &VmRow) {
    let vapp = deleted_with(&s.app, r);
    let target = Target::of(&s.app, r);
    s.ui.open(Modal::Confirm(Confirm::Delete { target, vapp }));
}

/// The whole block. The "More" and Power on menus open as `popup` says, into `layer`.
pub fn controls(r: &VmRow, app: &AppState, popup: &Popup, k: &Kit, layer: &mut Vec<El>) -> El {
    let Some(actions) = app.actions(&r.vm.r#ref) else {
        return crate::view::skeleton::loading(
            "actions",
            outline(r.vm.power == PowerState::On, true, k),
        );
    };
    let pending = app.pending_power(&r.vm.r#ref);
    let deleting = app.busy(&r.vm.r#ref, Op::Delete);
    if deleting {
        return row()
            .key("actions")
            .gap(8.0)
            .center_y()
            .child(crate::progress::mark(
                crate::progress::of_vm(app, &r.vm.r#ref),
                12.0,
                "Delete",
                k,
            ))
            .child(text("Deleting…").font(k.ty.small).color(k.c.text_muted));
    }
    // A change to its vApp holds it too.
    let busy = pending.is_some()
        || r.vm.power == PowerState::Transitioning
        || app.busy(&r.vm.r#ref, Op::Group);
    let open = |menu: fn(ObjectRef) -> Popup| *popup == menu(r.vm.r#ref.clone());
    let offers = offers(actions);
    let pick = |ops: &[PowerOp]| pick(&offers, ops);
    let vm = r.clone();
    let power = Power {
        key: "power",
        noun: "",
        busy,
        pending,
        run: Rc::new(move |s, op| run(s, &vm, op)),
    };

    let console_verdict = actions.verdict(Action::OpenConsole);
    let console_enabled = console_verdict.is_enabled();
    let start = pick(&START)
        .into_iter()
        .find(|o| !console_enabled || o.op == PowerOp::Resume);
    let console_variant = if console_enabled || start.is_none() {
        ButtonVariant::Submit
    } else {
        ButtonVariant::Neutral
    };
    let console = console_button(r, &console_verdict, console_variant, k);
    let start = start.map(|offer| {
        let variant = if console_enabled {
            ButtonVariant::Neutral
        } else {
            ButtonVariant::Submit
        };
        let action = power.button(offer, variant, k);
        match start_menu(r, actions, offer, open(Popup::Start), busy, k, layer) {
            Some(menu) => row()
                .key("power-start")
                .w_full()
                .gap(2.0)
                .child(action.grow(1.0).shrink())
                .child(menu),
            None => action.w_full(),
        }
    });
    let top = if console_enabled {
        [console, start]
    } else {
        [start, console]
    };
    let top = top.into_iter().flatten().collect();
    let everyday = pick(&EVERYDAY).into_iter();
    let everyday = everyday
        .map(|o| power.button(o, ButtonVariant::Neutral, k))
        .collect();
    let more = pick(&MORE);
    let delete = offer(actions.verdict(Action::Delete));
    let more = (!more.is_empty() || delete.is_some())
        .then(|| more_menu(r, &power, &more, delete, open(Popup::PowerMore), k, layer));
    arrange("actions", top, everyday, more)
}

/// Power controls keyed `key`: each of `top` full width, then `everyday` side by side with ⋯
/// (`more`) at the end of their row. With no everyday one, ⋯ sits beside the last of `top`
/// rather than alone on a row under it.
pub fn arrange(key: &str, mut top: Vec<El>, everyday: Vec<El>, more: Option<El>) -> El {
    let line = row().key("power-row").w_full().gap(8.0).justify_end();
    let fill = |b: El| b.grow(1.0).shrink();
    let line = match everyday.is_empty() {
        true => line.children(top.pop().map(fill)),
        false => line.children(everyday.into_iter().map(fill)),
    };
    let line = line.children(more);
    let block = top.into_iter().map(El::w_full);
    block
        .fold(col().key(key).w_full().gap(8.0), El::child)
        .child(line)
}

/// The block's outline while what's allowed is read, as tall as its buttons will be: a
/// full-width button over a row of two when `two_rows`, else one row; and ⋯ if `more`. So
/// what's under it stays put when the buttons come.
pub fn outline(two_rows: bool, more: bool, k: &Kit) -> El {
    use crate::view::skeleton::block;
    let h = rune_kit::ButtonMetrics::kit(k).small.height;
    let half = || block(h, k).grow(1.0).shrink();
    let line = row().w_full().gap(8.0).child(half());
    let line = line.children(two_rows.then(half));
    let line = line.children(more.then(|| more_outline(k)));
    let top = two_rows.then(|| block(h, k));
    col().w_full().gap(8.0).children(top).child(line)
}

/// ⋯'s outline, while what's in it is read.
pub fn more_outline(k: &Kit) -> El {
    let h = rune_kit::ButtonMetrics::kit(k).small.height;
    rune_kit::Skeleton::new().size(h, h).build(k)
}

/// Shows Open console in machine states that support it, including when permission is denied.
fn console_button(r: &VmRow, verdict: &Verdict, variant: ButtonVariant, k: &Kit) -> Option<El> {
    let mut b = Button::new("Open console")
        .variant(variant)
        .control_size(ControlSize::Small);
    match verdict {
        Verdict::Denied(DenyReason::NotSupported | DenyReason::WrongState { .. }) => return None,
        Verdict::Denied(reason) => b = b.disabled(true).help(reason.message()),
        Verdict::Allowed | Verdict::Unknown => b = b.shortcut("Return"),
    }
    let (vm, name) = (r.vm.r#ref.clone(), r.vm.name.clone());
    Some(
        b.on_press(move |s: &mut State| crate::console::open(s, vm.clone(), name.clone()))
            .build(k)
            .key("open-console")
            .w_full(),
    )
}

impl Power {
    /// The button for `o`, keyed `{key}/{op:?}`: dimmed with the reason when denied or while
    /// a change is on its way, and working while its own operation is.
    pub fn button(&self, o: &Offer, variant: ButtonVariant, k: &Kit) -> El {
        let op = o.op;
        let variant = if self.pending == Some(op) {
            ButtonVariant::Loading
        } else {
            variant
        };
        let mut b = Button::new(format!("{}{}", op.label(), self.noun))
            .variant(variant)
            .control_size(ControlSize::Small)
            .disabled(o.denied.is_some() || self.busy);
        if let Some(why) = &o.denied {
            b = b.help(why.clone());
        }
        let run = self.run.clone();
        b.on_press(move |s: &mut State| run(s, op))
            .build(k)
            .key(format!("{}/{op:?}", self.key))
    }

    /// Adds `more` to `menu`, with a separator before the first that skips the guest. Each
    /// says why it's denied, or else what it does, as `about` puts it.
    pub fn items(
        &self,
        mut menu: Menu,
        more: &[&Offer],
        about: fn(PowerOp) -> &'static str,
    ) -> Menu {
        let mut destructive_seen = false;
        for o in more {
            let op = o.op;
            if op.is_destructive() && !destructive_seen {
                destructive_seen = true;
                if menu_has_items(more, op) {
                    menu = menu.separator();
                }
            }
            let about = o.denied.clone().unwrap_or_else(|| about(op).into());
            let mut item = MenuItem::new(format!("{}{}", op.label(), self.noun))
                .key(format!("{}/{op:?}", self.key))
                .danger(op.is_destructive());
            if !about.is_empty() {
                item = item.description(about);
            }
            let run = self.run.clone();
            let item =
                item.disabled(o.denied.is_some() || self.busy)
                    .on_select(move |s: &mut State| {
                        s.ui.popup = Popup::None;
                        run(s, op);
                    });
            menu = menu.item(item);
        }
        menu
    }
}

/// The ⋯ menu of `obj`, a machine or a vApp, keyed `key`: open while `Popup::PowerMore(obj)`
/// is, which its trigger toggles. `help` names what's in it.
pub fn more_shell(key: &str, obj: &ObjectRef, open: bool, help: &str, k: &Kit) -> Menu {
    let obj = obj.clone();
    let trigger = IconButton::new(&crate::view::MORE)
        .variant(IconButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .expanded(open)
        .label("More actions")
        .help(help)
        .on_press(move |s: &mut State| s.ui.popup.toggle(Popup::PowerMore(obj.clone())))
        .build(k);
    Menu::new(key)
        .label("More actions")
        .trigger(trigger)
        .open(open)
        .placement(rune_kit::Placement::BottomEnd)
        .on_close(|s: &mut State| s.ui.popup = Popup::None)
}

fn more_menu(
    r: &VmRow,
    power: &Power,
    more: &[&Offer],
    delete: Option<Option<String>>,
    open: bool,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let help = match (more.is_empty(), delete.is_some()) {
        (false, true) => "Suspend, power off, reset or delete",
        (false, false) => "Suspend, power off or reset",
        (true, _) => "Delete",
    };
    let busy = power.busy;
    let menu = more_shell("power-more", &r.vm.r#ref, open, help, k);
    let mut menu = power.items(menu, more, |op| match op {
        PowerOp::Off => "Cut power without shutting the guest down",
        PowerOp::Reset => "Restart without shutting the guest down",
        PowerOp::Suspend => "Save the machine's memory and pause it",
        _ => "",
    });
    if let Some(denied) = delete {
        if !more.is_empty() {
            menu = menu.separator();
        }
        let row = r.clone();
        let about = denied
            .clone()
            .unwrap_or_else(|| "Remove the machine and its disks".into());
        menu = menu.item(
            MenuItem::new("Delete…")
                .key("vm-delete")
                .danger(true)
                .description(about)
                .disabled(denied.is_some() || busy)
                .on_select(move |s: &mut State| {
                    s.ui.popup = Popup::None;
                    confirm_delete(s, &row);
                }),
        );
    }
    menu.build(k, layer)
}

/// Whether any item comes before `op` in the menu, so a separator above it divides something.
fn menu_has_items(more: &[&Offer], op: PowerOp) -> bool {
    more.iter().take_while(|o| o.op != op).count() > 0
}

// ── Power on, then the console ──────────────────────────────────────────────────────────

/// Whether the console can open once the machine runs: the platform has one and the user may
/// use it, it's just off now.
fn console_after_start(actions: &ActionSet) -> bool {
    match actions.verdict(Action::OpenConsole) {
        Verdict::Denied(DenyReason::WrongState { .. }) | Verdict::Allowed | Verdict::Unknown => {
            true
        }
        Verdict::Denied(_) => false,
    }
}

/// The menu beside Power on, for a machine that's off with a console to open. `None` when it
/// would offer nothing.
fn start_menu(
    r: &VmRow,
    actions: &ActionSet,
    start: &Offer,
    open: bool,
    busy: bool,
    k: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    if start.op != PowerOp::On || start.denied.is_some() || !console_after_start(actions) {
        return None;
    }
    let setup = Some(actions.verdict(Action::BootIntoSetup));
    let vm = r.vm.r#ref.clone();
    let trigger = IconButton::new(k.glyph.chevron_down)
        .variant(IconButtonVariant::Submit)
        .control_size(ControlSize::Small)
        .expanded(open)
        .disabled(busy)
        .label("More ways to power on")
        .help("Power on and open the console, or into firmware setup")
        .on_press(move |s: &mut State| s.ui.popup.toggle(Popup::Start(vm.clone())))
        .build(k);
    let row = r.clone();
    let mut menu = Menu::new("power-start")
        .label("More ways to power on")
        .trigger(trigger)
        .open(open && !busy)
        .placement(rune_kit::Placement::BottomEnd)
        .on_close(|s: &mut State| s.ui.popup = Popup::None)
        .item(
            MenuItem::new("Power on and open console")
                .key("power/OnConsole")
                .on_select(move |s: &mut State| {
                    s.ui.popup = Popup::None;
                    start_with_console(s, &row, false);
                }),
        );
    match setup {
        None | Some(Verdict::Denied(DenyReason::NotSupported)) => {}
        Some(verdict) => {
            let row = r.clone();
            let mut item = MenuItem::new("Power on into firmware setup")
                .key("power/OnSetup")
                .disabled(!verdict.is_enabled());
            if let Verdict::Denied(reason) = &verdict {
                item = item.description(reason.message());
            }
            menu = menu.item(item.on_select(move |s: &mut State| {
                s.ui.popup = Popup::None;
                start_with_console(s, &row, true);
            }));
        }
    }
    Some(menu.build(k, layer))
}

/// Powers the machine on (into its firmware's setup if `setup`) and opens its console as soon
/// as it runs: when the platform's task ends, or when a snapshot shows it on, whichever is
/// first.
pub fn start_with_console(s: &mut State, r: &VmRow, setup: bool) {
    let vm = r.vm.r#ref.clone();
    s.ui.console_when_on.insert(vm.clone(), r.vm.name.clone());
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return;
    };
    let (seen, target) = (s.app.seen(&vm), vm.clone());
    let done = move |result: Result<(), String>| {
        post(Box::new(move |s: &mut State| match result {
            Ok(()) => open_waiting_console(s, &target),
            // The engine shows why as a notice.
            Err(_) => {
                s.ui.console_when_on.remove(&target);
            }
        }));
    };
    if setup {
        engine.power_on_into_setup(vm, seen, done);
    } else {
        engine.power_then(vm, PowerOp::On, seen, done);
    }
}

/// Opens the console `vm` was waiting for, if it still is.
fn open_waiting_console(s: &mut State, vm: &ObjectRef) {
    if let Some(name) = s.ui.console_when_on.remove(vm) {
        crate::console::open(s, vm.clone(), name);
    }
}

/// Called with every new snapshot: opens the consoles of machines now running, and forgets
/// machines that are gone.
pub fn on_snapshot(s: &mut State) {
    if s.ui.console_when_on.is_empty() {
        return;
    }
    let running: Vec<ObjectRef> =
        s.ui.console_when_on
            .keys()
            .filter(|vm| s.app.row(vm).is_some_and(|r| r.vm.power == PowerState::On))
            .cloned()
            .collect();
    // While the engine knows the VM, even if the scope hides its row.
    s.ui.console_when_on.retain(|vm, _| s.app.vm(vm).is_some());
    for vm in running {
        open_waiting_console(s, &vm);
    }
}
