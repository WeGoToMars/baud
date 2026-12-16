//! Boot options: a row in the Details section (firmware, Secure Boot, boot delay, a pending
//! "enter setup") with an Edit button, and the "Boot options" dialog. The row reads the options
//! through the engine only while Details is open, once per VM, and again when the VM's power
//! state moves on (booting clears "enter setup"). The dialog reads them itself when it opens,
//! and again when the power moves on; it checks every edit with `BootConfig::check`, so a
//! running VM says what needs a shutdown, and applies through `Engine::apply_boot`, staying
//! open with a loading Apply until the platform's task ends.

use std::sync::Arc;

use baud_core::{
    Action, BootChange, BootConfig, BootDevice, BootPart, DenyReason, Firmware, ObjectRef,
    PowerState, Problem, Provider, Verdict, delay_label,
};
use baud_engine::{AppState, Facet, Op, Seen, VmRow, no_boot};
use rune::machine::Attempt;
use rune::{El, col, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, DescriptionList, Dialog, Field, IconButton,
    IconButtonVariant, Kit, NumberField, NumberFieldState, Switch,
};

use crate::dialog::{self, Apply, Load, form, powered_on};
use crate::view::{fact, skeleton, with_action};
use crate::{Modal, State};

/// Whether the cached answer for `r` is missing or from another power state.
pub fn stale(app: &AppState, r: &VmRow) -> bool {
    let vm = &r.vm.r#ref;
    match app.boot(vm) {
        None => true,
        Some(v) => {
            !app.loading(vm, Facet::Boot)
                && app.pending_power(vm).is_none()
                && r.vm.power != PowerState::Transitioning
                && v.power != r.vm.power
        }
    }
}

/// "EFI · Secure Boot · 3 s delay", plus "Setup on next boot" while that's pending.
pub fn summary(c: &BootConfig) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(f) = c.firmware {
        parts.push(f.label().into());
    }
    if c.secure_boot == Some(true) {
        parts.push("Secure Boot".into());
    }
    match c.delay_ms {
        Some(0) => parts.push("No delay".into()),
        Some(ms) => parts.push(format!("{} delay", delay_label(ms))),
        None => {}
    }
    if c.enter_setup == Some(true) {
        parts.push("Setup on next boot".into());
    }
    if parts.is_empty() {
        "Default".into()
    } else {
        parts.join(" · ")
    }
}

/// The Details row, added to `list` where the platform has boot options.
pub fn row(list: DescriptionList, r: &VmRow, s: &State, k: &Kit) -> DescriptionList {
    let verdict = s
        .app
        .actions(&r.vm.r#ref)
        .map(|a| a.verdict(Action::EditBoot));
    let Some(verdict) = verdict.filter(|v| *v != Verdict::Denied(DenyReason::NotSupported)) else {
        return list;
    };
    let vm = &r.vm.r#ref;
    let view = s.app.boot(vm);
    let value = match view.map(|v| &v.result) {
        Some(Ok(c)) => fact(summary(c), k).key("boot-summary"),
        Some(Err(why)) => text("Unknown")
            .key("boot-summary")
            .font(k.ty.ui)
            .color(k.c.text_muted)
            .help(why.clone()),
        None => skeleton::loading("boot-loading", skeleton::value(k)),
    };
    let denied = match &verdict {
        Verdict::Denied(reason) => Some(reason.message()),
        _ => None,
    };
    let busy = s.app.busy(vm, Op::Boot);
    let unsettled = s.app.pending_power(vm).is_some() || r.vm.power == PowerState::Transitioning;
    let mut b = Button::new(if busy { "Applying…" } else { "Edit…" })
        .variant(if busy {
            ButtonVariant::Loading
        } else {
            ButtonVariant::Neutral
        })
        .control_size(ControlSize::Small)
        .disabled(denied.is_some() || busy || unsettled);
    b = b.help(denied.unwrap_or_else(|| "Edit boot options".into()));
    let (vm, name) = (vm.clone(), r.vm.name.clone());
    let button = b
        .on_press(move |s: &mut State| open(s, vm.clone(), name.clone()))
        .build(k)
        .key("edit-boot");
    list.item_el("Boot", with_action(value, Some(button)).key("boot"))
}

// ── The dialog ──────────────────────────────────────────────────────────────────────────

pub struct BootForm {
    pub vm: ObjectRef,
    pub name: String,
    /// The machine it was opened for (`AppState::seen`): the engine refuses the change if the
    /// VM was removed and found again since, or made again under its id.
    pub seen: Seen,
    pub config: Load<BootConfig>,
    /// The VM's power state when the options were asked for.
    pub power: PowerState,
    /// In seconds.
    pub delay: NumberFieldState,
    pub enter_setup: bool,
    pub secure_boot: bool,
    /// The boot order as arranged in the dialog.
    pub order: Vec<BootDevice>,
    pub apply: Apply,
}

fn seconds(ms: u32) -> f64 {
    f64::from(ms) / 1000.0
}

impl BootForm {
    pub fn new(vm: ObjectRef, name: String, seen: Seen, attempt: Attempt) -> Self {
        Self {
            vm,
            name,
            seen,
            config: Load::Loading(attempt),
            power: PowerState::Unknown,
            delay: NumberFieldState::empty(),
            enter_setup: false,
            secure_boot: false,
            order: Vec::new(),
            apply: Apply::Idle,
        }
    }

    /// Fills the fields from the options just read.
    fn fill(&mut self) {
        let Load::Ready(config) = &self.config else {
            return;
        };
        self.delay = NumberFieldState::new(config.delay_ms.map(seconds));
        self.enter_setup = config.enter_setup.unwrap_or(false);
        self.secure_boot = config.secure_boot.unwrap_or(false);
        self.order = config.order.clone().unwrap_or_default();
    }

    /// What the fields ask for, against the loaded options; only real changes.
    pub fn change(&self) -> BootChange {
        let Some(c) = self.config.ready() else {
            return BootChange::default();
        };
        let delay = self
            .delay
            .value()
            .map(|s| (s * 1000.0).round().max(0.0) as u32);
        let asked = BootChange {
            // A value equal to the shown one isn't a change, even if the exact one differs.
            delay_ms: delay.filter(|_| {
                c.delay_ms.is_some_and(|ms| {
                    self.delay
                        .value()
                        .is_some_and(|v| (v - seconds(ms)).abs() > 1e-9)
                })
            }),
            enter_setup: c.enter_setup.map(|_| self.enter_setup),
            secure_boot: c.secure_boot.map(|_| self.secure_boot),
            order: c
                .order
                .as_ref()
                .map(|_| self.order.iter().map(|d| d.id.clone()).collect()),
        };
        c.trim(&asked)
    }

    /// Everything wrong with the change for a VM that is (or isn't) running, plus an empty delay.
    pub fn problems(&self, powered_on: bool) -> Vec<Problem<BootPart>> {
        let Some(c) = self.config.ready() else {
            return Vec::new();
        };
        let mut out = c.check(&self.change(), powered_on);
        if c.delay_ms.is_some() && self.delay.is_empty() {
            out.push(Problem {
                part: BootPart::Delay,
                message: "Enter a number.".into(),
            });
        }
        out
    }

    pub fn summary(&self) -> Vec<String> {
        self.config
            .ready()
            .map(|c| c.describe(&self.change()))
            .unwrap_or_default()
    }

    /// Whether Apply may send the change, or why not ("" where the fields say why).
    fn ready(&self, powered_on: bool) -> Result<(), &'static str> {
        match &self.config {
            Load::Ready(_) if self.change().is_empty() => Err("Nothing has changed yet"),
            Load::Ready(_) if self.problems(powered_on).is_empty() => Ok(()),
            _ => Err(""),
        }
    }

    fn problem(&self, problems: &[Problem<BootPart>], part: BootPart) -> Option<String> {
        problems
            .iter()
            .find(|p| p.part == part)
            .map(|p| p.message.clone())
    }
}

/// Opens the dialog for `vm` and reads its options.
pub fn open(s: &mut State, vm: ObjectRef, name: String) {
    let attempt = s.ui.seq.next();
    let form = BootForm::new(vm.clone(), name, s.app.seen(&vm), attempt);
    if s.ui.open(Modal::Boot(form)) {
        read(s, attempt);
    }
}

/// Called with every new snapshot: reads the open dialog's options again once the VM's power
/// state has moved on since they were asked for (booting clears "enter setup"), unless its
/// change is on its way.
pub fn on_snapshot(s: &mut State) {
    let Modal::Boot(f) = &s.ui.modal else { return };
    let moved = |p| p != f.power && p != PowerState::Transitioning;
    if !f.apply.running() && s.app.row(&f.vm).is_some_and(|r| moved(r.vm.power)) {
        let attempt = s.ui.seq.next();
        read(s, attempt);
    }
}

/// Reads the open dialog's options as `attempt`, starting it over.
fn read(s: &mut State, attempt: Attempt) {
    let Modal::Boot(f) = &mut s.ui.modal else {
        return;
    };
    f.power = s.app.row(&f.vm).map_or(PowerState::Unknown, |r| r.vm.power);
    f.config = Load::Loading(attempt);
    f.apply = Apply::Idle;
    let vm = f.vm.clone();
    let conn = vm.conn;
    let read = |p: Arc<dyn Provider>| async move { p.boot().ok_or_else(no_boot)?.get(&vm).await };
    dialog::ask(s, conn, attempt, read, |s, attempt, result| {
        if let Modal::Boot(f) = &mut s.ui.modal
            && f.config.take(attempt, result)
        {
            f.fill();
        }
    });
}

/// Sends the change if it has one and nothing is wrong with it (`dialog::submit`).
pub fn apply(s: &mut State) {
    let Modal::Boot(f) = &s.ui.modal else { return };
    if f.ready(powered_on(s, &f.vm)).is_err() {
        return;
    }
    let (vm, seen, change) = (f.vm.clone(), f.seen, f.change());
    let what = format!("Edit boot options of {}", f.name);
    dialog::submit(s, what, |e, done| e.apply_boot(vm, seen, change, done));
}

fn form_mut(s: &mut State) -> &mut BootForm {
    form!(s, Boot)
}

fn edited(s: &mut State) {
    form_mut(s).apply.edited();
}

/// Moves the device at `i` one place up (`up`) or down the order.
fn shift(s: &mut State, i: usize, up: bool) {
    let f = form_mut(s);
    let j = if up { i.checked_sub(1) } else { Some(i + 1) };
    if let Some(j) = j.filter(|&j| j < f.order.len()) {
        f.order.swap(i, j);
        f.apply.edited();
    }
}

// ── View ────────────────────────────────────────────────────────────────────────────────

pub fn dialog(s: &State, f: &BootForm, k: &Kit, layer: &mut Vec<El>) {
    let on = powered_on(s, &f.vm);
    let body = match &f.config {
        Load::Ready(c) => form(f, c, on, k),
        load => {
            let words = (
                "Reading the boot options…",
                "Couldn't read this VM's boot options.",
            );
            // Cloud Director's four settings, each a label and its control: Firmware's word,
            // the Secure Boot switch, the Boot delay field and the setup switch.
            let controls = [
                (40.0, 14.0),
                (32.0, 20.0),
                (120.0, skeleton::CONTROL),
                (32.0, 20.0),
            ];
            let shape = controls
                .into_iter()
                .fold(col().w_full().gap(14.0), |c, (w, h)| {
                    let control = rune_kit::Skeleton::new().size(w, h).build(k);
                    let line = rune::row().w_full().justify_between().center_y();
                    c.child(line.child(skeleton::value(k)).child(control))
                });
            dialog::unready(load, "boot-dialog", words, shape, k)
        }
    };
    let ready = f.ready(on);
    let buttons = dialog::buttons(
        "boot",
        ("Apply", "Applying…"),
        &f.apply,
        ready,
        None,
        apply,
        k,
    );
    Dialog::new("boot", format!("Boot options of {}", f.name))
        .open(true)
        .fit()
        .width(420.0)
        .on_close(dialog::close)
        .body_padded(true)
        .body_scrollable(true)
        .child(body)
        .footer(buttons)
        .build(k, layer);
}

/// A label on the left, its control on the right, a problem under both.
fn setting(k: &Kit, label: &str, control: El, problem: Option<String>) -> El {
    let line = rune::row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            text(label.to_owned())
                .font(k.ty.ui)
                .color(k.c.text_base)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap(),
        )
        .child(control);
    Field::new().control(line).error_opt(problem).build(k)
}

fn form(f: &BootForm, c: &BootConfig, on: bool, k: &Kit) -> El {
    let problems = f.problems(on);
    let busy = f.apply.running();
    let r = &c.rules;
    let mut out = col().key("boot-form").w_full().gap(14.0);

    if let Some(fw) = c.firmware {
        out = out.child(setting(
            k,
            "Firmware",
            text(fw.label())
                .key("boot-firmware")
                .font(k.ty.ui)
                .color(k.c.text_muted),
            None,
        ));
    }

    if c.secure_boot.is_some() {
        let why_not = if c.firmware != Some(Firmware::Efi) {
            Some("Secure Boot needs EFI firmware")
        } else if on && r.secure_boot_needs_off {
            Some("Shut the VM down to change this")
        } else {
            None
        };
        let mut switch = Switch::new(f.secure_boot)
            .label("Secure Boot")
            .hide_label()
            .disabled(busy || why_not.is_some())
            .on_toggle(|s: &mut State| {
                let f = form_mut(s);
                f.secure_boot = !f.secure_boot;
                edited(s);
            })
            .build(k)
            .key("boot-secure");
        if let Some(why) = why_not {
            switch = switch.help(why);
        }
        out = out.child(setting(
            k,
            "Secure Boot",
            switch,
            f.problem(&problems, BootPart::SecureBoot),
        ));
    }

    if c.delay_ms.is_some() {
        let problem = f.problem(&problems, BootPart::Delay);
        let locked = on && r.delay_needs_off;
        let mut delay = NumberField::new(&f.delay)
            .label("Boot delay")
            .select_all_on_focus(true)
            .decimals(1)
            .range(0.0..=seconds(r.max_delay_ms))
            .allow_empty(false)
            .suffix("s")
            .stepper(true)
            .width(Some(120.0))
            .invalid(problem.is_some())
            .disabled(busy || locked)
            .on_edit(|s: &mut State| &mut form_mut(s).delay)
            .on_change(|s: &mut State, _| edited(s))
            .build(k)
            .key("boot-delay");
        if locked {
            delay = delay.help("Shut the VM down to change this");
        }
        out = out.child(setting(k, "Boot delay", delay, problem));
    }

    if c.enter_setup.is_some() {
        let label = match c.firmware {
            Some(Firmware::Bios) => "Enter BIOS setup on next boot",
            Some(Firmware::Efi) => "Enter EFI setup on next boot",
            None => "Enter firmware setup on next boot",
        };
        let switch = Switch::new(f.enter_setup)
            .label(label)
            .hide_label()
            .disabled(busy)
            .on_toggle(|s: &mut State| {
                let f = form_mut(s);
                f.enter_setup = !f.enter_setup;
                edited(s);
            })
            .build(k)
            .key("boot-setup");
        out = out.child(setting(
            k,
            label,
            switch,
            f.problem(&problems, BootPart::EnterSetup),
        ));
    }

    if c.order.is_some() {
        out = out.child(order(f, c, on, &problems, k));
    }

    out.children(dialog::summary("boot-summary-box", f.summary(), k))
}

/// The boot order: one line per device, with up and down buttons.
fn order(f: &BootForm, c: &BootConfig, on: bool, problems: &[Problem<BootPart>], k: &Kit) -> El {
    let locked = on && c.rules.order_needs_off;
    let mut list = col().w_full().gap(6.0);
    let n = f.order.len();
    for (i, d) in f.order.iter().enumerate() {
        let arrow = |up: bool| {
            let mut b = IconButton::new(if up {
                k.glyph.chevron_up
            } else {
                k.glyph.chevron_down
            })
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label(if up {
                format!("Move {} up", d.label)
            } else {
                format!("Move {} down", d.label)
            })
            .disabled(f.apply.running() || locked || if up { i == 0 } else { i + 1 == n })
            .on_press(move |s: &mut State| shift(s, i, up));
            if locked {
                b = b.help("Shut the VM down to change this");
            }
            b.build(k)
                .key(format!("boot-order-{i}-{}", if up { "up" } else { "down" }))
        };
        list = list.child(
            rune::row()
                .key(format!("boot-order-{i}"))
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text(format!("{}.", i + 1))
                        .font(k.ty.ui)
                        .color(k.c.text_faint)
                        .w(18.0),
                )
                .child(
                    text(d.label.clone())
                        .font(k.ty.ui)
                        .color(k.c.text_base)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                )
                .child(arrow(true))
                .child(arrow(false)),
        );
    }
    Field::new()
        .label("Boot order")
        .control(list)
        .error_opt(f.problem(problems, BootPart::Order))
        .build(k)
        .key("boot-order")
}
