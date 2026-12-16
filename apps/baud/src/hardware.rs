//! The "Edit hardware" dialog: edits CPU, memory, disk, video memory, guest OS, and
//! nested virtualization settings where supported by the platform. Checks changes against
//! `HardwareConfig::check` before applying through `Engine::reconfigure`.

use std::sync::Arc;

use baud_core::tuning::NEW_DISK_GIB;
use baud_core::{
    HardwareChange, HardwareConfig, HardwarePart, ObjectRef, Problem, Provider, video_memory_label,
};
use baud_engine::{Seen, no_hardware};
use rune::machine::Attempt;
use rune::{El, col, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, Field, IconButton, IconButtonVariant, Kit,
    NumberField, NumberFieldState, Select, SelectAppearance, SelectOption, SelectState, Switch,
};

use crate::dialog::{self, Apply, Load, field, form, powered_on};
use crate::{Modal, State};

pub struct HardwareForm {
    pub vm: ObjectRef,
    pub name: String,
    /// The machine it was opened for (`AppState::seen`): the engine refuses the change if the
    /// VM was removed and found again since, or made again under its id.
    pub seen: Seen,
    /// The VM's current hardware.
    pub config: Load<HardwareConfig>,
    pub cpus: NumberFieldState,
    pub memory_gb: NumberFieldState,
    /// One per `config.disks`, in GB.
    pub disks: Vec<NumberFieldState>,
    /// The disk to add, in GB, once "Add disk" is pressed.
    pub new_disk: Option<NumberFieldState>,
    /// The video memory picked, in MiB; `None` keeps what the VM has.
    pub video_mib: Option<u64>,
    /// The video memory list.
    pub video_list: SelectState,
    /// The guest OS type picked; `None` keeps what the VM has.
    pub guest_os: Option<String>,
    /// The guest OS list.
    pub os_list: SelectState,
    /// Hardware virtualization switched; `None` keeps what the VM has.
    pub nested: Option<bool>,
    pub apply: Apply,
    /// Stands in for a field that's gone (a lens must return something).
    spare: NumberFieldState,
}

fn gib(mib: u64) -> f64 {
    (mib as f64 / 1024.0 * 100.0).round() / 100.0
}

fn mib(gib: f64) -> u64 {
    (gib * 1024.0).round().max(0.0) as u64
}

/// A field's value when the user changed it from what it first showed. Comparing with the
/// shown value (not the exact size) means rounding to two decimals is never a change.
fn edited(field: &NumberFieldState, shown: f64) -> Option<f64> {
    field.value().filter(|v| (v - shown).abs() > 1e-9)
}

impl HardwareForm {
    pub fn new(vm: ObjectRef, name: String, seen: Seen, attempt: Attempt) -> Self {
        Self {
            vm,
            name,
            seen,
            config: Load::Loading(attempt),
            cpus: NumberFieldState::empty(),
            memory_gb: NumberFieldState::empty(),
            disks: Vec::new(),
            new_disk: None,
            video_mib: None,
            video_list: SelectState::new(),
            guest_os: None,
            os_list: SelectState::new(),
            nested: None,
            apply: Apply::Idle,
            spare: NumberFieldState::empty(),
        }
    }

    /// Fills the fields from the hardware just read.
    fn fill(&mut self) {
        let Load::Ready(config) = &self.config else {
            return;
        };
        self.cpus = NumberFieldState::new(Some(f64::from(config.cpus)));
        self.memory_gb = NumberFieldState::new(Some(gib(config.memory_mib)));
        self.disks = config
            .disks
            .iter()
            .map(|d| NumberFieldState::new(Some(gib(d.size_mib))))
            .collect();
        self.new_disk = None;
        self.video_mib = None;
        self.guest_os = None;
        self.nested = None;
    }

    /// What the fields ask for, against the loaded hardware. Fields left as they were, or
    /// cleared, ask for nothing.
    pub fn change(&self) -> HardwareChange {
        let Some(c) = self.config.ready() else {
            return HardwareChange::default();
        };
        HardwareChange {
            cpus: edited(&self.cpus, f64::from(c.cpus)).map(|v| v.round().max(0.0) as u32),
            memory_mib: edited(&self.memory_gb, gib(c.memory_mib))
                .map(|v| c.limits.round_memory(mib(v))),
            grow_disks: c
                .disks
                .iter()
                .zip(&self.disks)
                .filter_map(|(d, f)| Some((d.id.clone(), mib(edited(f, gib(d.size_mib))?))))
                .collect(),
            add_disk_mib: self
                .new_disk
                .as_ref()
                .and_then(NumberFieldState::value)
                .map(mib),
            video_memory_mib: self.video_mib.filter(|&m| Some(m) != c.video_memory_mib),
            guest_os: (self.guest_os.clone()).filter(|o| Some(o) != c.guest_os.as_ref()),
            nested_virtualization: self.nested.filter(|&n| Some(n) != c.nested_virtualization),
        }
    }

    /// Everything wrong with the change for a VM that is (or isn't) running, plus empty fields.
    pub fn problems(&self, powered_on: bool) -> Vec<Problem<HardwarePart>> {
        let Some(c) = self.config.ready() else {
            return Vec::new();
        };
        let mut out = c.check(&self.change(), powered_on);
        let empty = |part: HardwarePart| Problem {
            part,
            message: "Enter a size.".into(),
        };
        if self.cpus.is_empty() {
            out.push(Problem {
                part: HardwarePart::Cpus,
                message: "Enter a number.".into(),
            });
        }
        if self.memory_gb.is_empty() {
            out.push(empty(HardwarePart::Memory));
        }
        out.extend(
            c.disks
                .iter()
                .zip(&self.disks)
                .filter(|(_, f)| f.is_empty())
                .map(|(d, _)| empty(HardwarePart::Disk(d.id.clone()))),
        );
        if self
            .new_disk
            .as_ref()
            .is_some_and(NumberFieldState::is_empty)
        {
            out.push(empty(HardwarePart::NewDisk));
        }
        out
    }

    /// One line per change, for the summary above the buttons.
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

    fn problem(&self, problems: &[Problem<HardwarePart>], part: &HardwarePart) -> Option<String> {
        problems
            .iter()
            .find(|p| &p.part == part)
            .map(|p| p.message.clone())
    }
}

/// Opens the dialog for `vm` and reads its hardware.
pub fn open(s: &mut State, vm: ObjectRef, name: String) {
    let attempt = s.ui.seq.next();
    let form = HardwareForm::new(vm.clone(), name, s.app.seen(&vm), attempt);
    if !s.ui.open(Modal::Hardware(form)) {
        return;
    }
    let conn = vm.conn;
    let read =
        |p: Arc<dyn Provider>| async move { p.hardware().ok_or_else(no_hardware)?.get(&vm).await };
    dialog::ask(s, conn, attempt, read, |s, attempt, result| {
        if let Modal::Hardware(f) = &mut s.ui.modal
            && f.config.take(attempt, result)
        {
            f.fill();
        }
    });
}

/// Sends the change if it has one and nothing is wrong with it (`dialog::submit`).
pub fn apply(s: &mut State) {
    let Modal::Hardware(f) = &s.ui.modal else {
        return;
    };
    if f.ready(powered_on(s, &f.vm)).is_err() {
        return;
    }
    let (vm, seen, change) = (f.vm.clone(), f.seen, f.change());
    let what = format!("Edit hardware of {}", f.name);
    dialog::submit(s, what, |e, done| e.reconfigure(vm, seen, change, done));
}

fn form_mut(s: &mut State) -> &mut HardwareForm {
    form!(s, Hardware)
}

fn disk_mut(s: &mut State, i: usize) -> &mut NumberFieldState {
    let f = form_mut(s);
    match f.disks.get_mut(i) {
        Some(d) => d,
        None => &mut f.spare,
    }
}

fn new_disk_mut(s: &mut State) -> &mut NumberFieldState {
    let f = form_mut(s);
    match &mut f.new_disk {
        Some(d) => d,
        None => &mut f.spare,
    }
}

fn clear_failure(s: &mut State) {
    form_mut(s).apply.edited();
}

// ── View ────────────────────────────────────────────────────────────────────────────────

pub fn dialog(s: &State, f: &HardwareForm, k: &Kit, layer: &mut Vec<El>) {
    let mut popups = Vec::new();
    let on = powered_on(s, &f.vm);
    let body = match &f.config {
        Load::Ready(c) => form(f, c, on, k, &mut popups),
        load => {
            let words = (
                "Reading the current hardware…",
                "Couldn't read this VM's hardware.",
            );
            dialog::unready(load, "hw", words, shape(k), k)
        }
    };
    let ready = f.ready(on);
    let buttons = dialog::buttons(
        "hw",
        ("Apply", "Applying…"),
        &f.apply,
        ready,
        None,
        apply,
        k,
    );
    Dialog::new("hardware", format!("Edit hardware of {}", f.name))
        .open(true)
        .fit()
        .width(460.0)
        .on_close(dialog::close)
        .body_padded(true)
        .body_scrollable(true)
        .child(body)
        .footer(buttons)
        .build(k, layer);
    layer.extend(popups);
}

fn form(f: &HardwareForm, c: &HardwareConfig, on: bool, k: &Kit, popups: &mut Vec<El>) -> El {
    let problems = f.problems(on);
    let busy = f.apply.running();
    let cpu_problem = f.problem(&problems, &HardwarePart::Cpus);
    let mut cpus = NumberField::new(&f.cpus)
        .label("CPUs")
        .select_all_on_focus(true)
        .integer()
        .range(1.0..=f64::from(c.limits.max_cpus))
        .allow_empty(false)
        .stepper(true)
        .width(Some(140.0))
        .invalid(cpu_problem.is_some())
        .disabled(busy)
        .on_edit(|s: &mut State| &mut form_mut(s).cpus)
        .on_change(|s: &mut State, _| clear_failure(s));
    // Hot-added CPUs come as whole sockets.
    if on
        && c.cpu_hot_add
        && let Some(cps) = c.cores_per_socket.filter(|&n| n > 1)
    {
        cpus = cpus.step(f64::from(cps));
    }
    let cpus = field("CPUs", cpu_problem, cpus.build(k).key("hw-cpus"), k);

    let mem_problem = f.problem(&problems, &HardwarePart::Memory);
    let memory = NumberField::new(&f.memory_gb)
        .label("Memory")
        .select_all_on_focus(true)
        .decimals(2)
        .range(0.25..=c.limits.max_memory_mib as f64 / 1024.0)
        .allow_empty(false)
        .suffix("GB")
        .stepper(true)
        .width(Some(140.0))
        .invalid(mem_problem.is_some())
        .disabled(busy)
        .on_edit(|s: &mut State| &mut form_mut(s).memory_gb)
        .on_change(|s: &mut State, _| clear_failure(s))
        .build(k)
        .key("hw-memory");
    let memory = field("Memory", mem_problem, memory, k);

    let mut disks = col().w_full().gap(10.0);
    for (i, (d, state)) in c.disks.iter().zip(&f.disks).enumerate() {
        let problem = f.problem(&problems, &HardwarePart::Disk(d.id.clone()));
        let detail = [d.slot.clone(), d.storage_policy.clone()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let input = NumberField::new(state)
            .label(d.name.clone())
            .select_all_on_focus(true)
            .decimals(2)
            .min(gib(d.size_mib))
            .max(c.limits.max_disk_mib as f64 / 1024.0)
            .allow_empty(false)
            .suffix("GB")
            .stepper(true)
            .width(Some(140.0))
            .invalid(problem.is_some())
            .disabled(busy || !d.can_grow)
            .on_edit(move |s: &mut State| disk_mut(s, i))
            .on_change(|s: &mut State, _| clear_failure(s))
            .build(k)
            .key(format!("hw-disk-{i}"));
        let input = if d.can_grow {
            input
        } else {
            input.help("This disk can't grow")
        };
        disks = disks.child(disk_row(k, d.name.clone(), detail, problem, input));
    }
    if let Some(state) = &f.new_disk {
        let problem = f.problem(&problems, &HardwarePart::NewDisk);
        let input = NumberField::new(state)
            .label("New disk")
            .select_all_on_focus(true)
            .decimals(2)
            .range(1.0..=c.limits.max_disk_mib as f64 / 1024.0)
            .allow_empty(false)
            .suffix("GB")
            .stepper(true)
            .width(Some(140.0))
            .invalid(problem.is_some())
            .disabled(busy)
            .on_edit(new_disk_mut)
            .on_change(|s: &mut State, _| clear_failure(s))
            .build(k)
            .key("hw-new-disk");
        let remove = IconButton::new(k.glyph.close)
            .variant(IconButtonVariant::GhostMuted)
            .label("Don't add this disk")
            .disabled(busy)
            .on_press(|s: &mut State| form_mut(s).new_disk = None)
            .build(k)
            .key("hw-new-disk-remove");
        let input = row().gap(4.0).center_y().child(input).child(remove);
        disks = disks.child(disk_row(
            k,
            "New disk".into(),
            String::new(),
            problem,
            input,
        ));
    } else if c.limits.can_add_disk {
        disks = disks.child(
            row().child(
                Button::new("Add disk")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .disabled(busy)
                    .on_press(|s: &mut State| {
                        form_mut(s).new_disk = Some(NumberFieldState::new(Some(NEW_DISK_GIB)))
                    })
                    .build(k)
                    .key("hw-add-disk"),
            ),
        );
    }

    let mut out = col().key("hw-form").w_full().gap(16.0).child(
        row()
            .w_full()
            .gap(16.0)
            .items_start()
            .child(col().grow(1.0).child(cpus))
            .child(col().grow(1.0).child(memory)),
    );
    // With the CPUs, where VMware's own editors have it.
    if let Some(now) = c.nested_virtualization {
        out = out.child(nested(f, now, &problems, k));
    }
    out = out.child(
        Field::new()
            .label("Disks")
            .control(disks)
            .build(k)
            .key("hw-disks"),
    );
    if !c.limits.video_memory_mib.is_empty() {
        out = out.child(video_memory(f, c, &problems, k, popups));
    }
    if !c.limits.guest_os.is_empty() {
        out = out.child(guest_os(f, c, &problems, k, popups));
    }
    out.children(dialog::summary("hw-summary", f.summary(), k))
}

/// Whether the guest sees the CPU's hardware virtualization, so it can run a hypervisor.
fn nested(f: &HardwareForm, now: bool, problems: &[Problem<HardwarePart>], k: &Kit) -> El {
    let label = "Expose hardware virtualization";
    let switch = Switch::new(f.nested.unwrap_or(now))
        .label(label)
        .disabled(f.apply.running())
        .on_toggle(move |s: &mut State| {
            let f = form_mut(s);
            f.nested = Some(!f.nested.unwrap_or(now));
            f.apply.edited();
        })
        .build(k)
        .key("hw-nested");
    let note = "Lets the guest run a hypervisor of its own. Changing it needs the VM off.";
    Field::new()
        .control(switch)
        .suffix(note)
        .error_opt(f.problem(problems, &HardwarePart::NestedVirtualization))
        .build(k)
        .key("hw-nested-field")
}

/// Guest OS dropdown; prepends the VM's current OS if missing from the platform list.
fn guest_os(
    f: &HardwareForm,
    c: &HardwareConfig,
    problems: &[Problem<HardwarePart>],
    k: &Kit,
    popups: &mut Vec<El>,
) -> El {
    let listed = |id: &str| c.limits.guest_os.iter().any(|g| g.id == id);
    let own = (c.guest_os.as_deref())
        .filter(|id| !listed(id))
        .map(|id| SelectOption::new(id, id));
    let options = own.into_iter().chain(
        (c.limits.guest_os.iter()).map(|g| SelectOption::new(g.id.as_str(), g.label.as_str())),
    );
    let current = f.guest_os.as_deref().or(c.guest_os.as_deref());
    let problem = f.problem(problems, &HardwarePart::GuestOs);
    let picker = Select::options("hw-os", options)
        .appearance(SelectAppearance::Field)
        .match_trigger_width()
        .label("Guest OS")
        .current(current)
        .open_state(&f.os_list, |s: &mut State| &mut form_mut(s).os_list)
        .invalid(problem.is_some())
        .disabled(f.apply.running())
        .on_choose(|s: &mut State, v: &str, _| {
            let f = form_mut(s);
            f.guest_os = Some(v.to_owned());
            f.apply.edited();
        })
        // Not re-keyed: the list anchors to `hw-os-trigger`.
        .build(k, popups);
    let note = "Tells the platform what the guest runs. Changing it needs the VM off.";
    Field::new()
        .label("Guest OS")
        .control(picker)
        .suffix(note)
        .error_opt(problem)
        .build(k)
        .key("hw-os-field")
}

/// Video memory: the sizes the platform takes, each with the largest screen it allows. A VM
/// that was never given any shows "Default" (Cloud Director: 4 MB, up to 1280 × 800).
fn video_memory(
    f: &HardwareForm,
    c: &HardwareConfig,
    problems: &[Problem<HardwarePart>],
    k: &Kit,
    popups: &mut Vec<El>,
) -> El {
    let sizes = c.limits.video_memory_mib;
    let options = sizes
        .iter()
        .map(|&m| SelectOption::new(m.to_string(), video_memory_label(m)));
    let current = f.video_mib.or(c.video_memory_mib).map(|m| m.to_string());
    let problem = f.problem(problems, &HardwarePart::VideoMemory);
    let picker = Select::options("hw-video", options)
        .appearance(SelectAppearance::Field)
        .match_trigger_width()
        .label("Video memory")
        .placeholder("Default")
        .current(current.as_deref())
        .open_state(&f.video_list, |s: &mut State| &mut form_mut(s).video_list)
        .invalid(problem.is_some())
        .disabled(f.apply.running())
        .on_choose(|s: &mut State, v: &str, _| {
            let f = form_mut(s);
            f.video_mib = v.parse().ok();
            f.apply.edited();
        })
        // Not re-keyed: the list anchors to `hw-video-trigger`.
        .build(k, popups);
    let note = "Sets the largest screen the guest can show. Changing it needs the VM off.";
    Field::new()
        .label("Video memory")
        .control(picker)
        .suffix(note)
        .error_opt(problem)
        .build(k)
        .key("hw-video-field")
}

/// Loading placeholder shown while hardware details are fetched.
fn shape(k: &Kit) -> El {
    use crate::view::skeleton::{CONTROL, block, field, heading, label, value};
    use rune_kit::{ButtonMetrics, Skeleton};
    // The fields are 140 points wide.
    let half = || col().grow(1.0).child(field(Some(140.0), k));
    let input = Skeleton::new().size(140.0, CONTROL).build(k);
    let name = col().gap(2.0).child(value(k)).child(label(k));
    let disk = row().w_full().justify_between().center_y();
    let disk = disk.child(name).child(input);
    let add = Skeleton::new().size(64.0, ButtonMetrics::kit(k).small.height);
    let disks = col().w_full().gap(10.0).child(disk).child(add.build(k));
    let note = || block(k.ty.small.line_height, k);
    let picker = || col().w_full().gap(4.0).child(field(None, k)).child(note());
    // A switch's line is 16 points tall.
    let switch = col().w_full().gap(4.0);
    let switch = switch
        .child(Skeleton::new().size(220.0, 16.0).build(k))
        .child(note());
    col()
        .w_full()
        .gap(16.0)
        .child(row().w_full().gap(16.0).child(half()).child(half()))
        .child(switch)
        .child(col().w_full().gap(8.0).child(heading(k)).child(disks))
        .child(picker())
        .child(picker())
}

/// A disk's name and where it lives on the left, its size on the right, a problem under both.
fn disk_row(k: &Kit, name: String, detail: String, problem: Option<String>, input: El) -> El {
    let mut label = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(2.0)
        .child(text(name).font(k.ty.ui).color(k.c.text_base));
    if !detail.is_empty() {
        label = label.child(
            text(detail)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
        );
    }
    let line = row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(label)
        .child(input);
    Field::new().control(line).error_opt(problem).build(k)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};

    use baud_core::ConnectionId;
    use baud_core::mock::MockProvider;
    use baud_engine::Engine;

    use super::*;
    use crate::testing::modal;

    /// Hold each posted callback until after another editor opens, independent of engine timing.
    #[test]
    fn stale_hardware_callbacks_leave_the_reopened_editor_alone() {
        let engine = Engine::new();
        let conn = ConnectionId::new();
        let provider = MockProvider::demo(conn);
        engine.add_provider(provider.clone());
        let mut state = State::new(engine.snapshot(), Some(engine));
        let (tx, posts) = mpsc::channel::<Box<dyn FnOnce(&mut State) + Send>>();
        state.post = Some(Arc::new(move |f| {
            let _ = tx.send(f);
        }));
        let next_post = || {
            posts
                .recv_timeout(crate::testing::WAIT)
                .expect("hardware callback")
        };
        let pve = ObjectRef::new(conn, baud_core::ObjectKind::Vm, "vm-pve-test");

        open(&mut state, pve.clone(), "pve-test".into());
        let stale_load = next_post();
        dialog::close(&mut state);
        open(&mut state, pve.clone(), "pve-test".into());
        stale_load(&mut state);
        let reopened = modal!(state, Hardware).expect("reopened editor");
        assert!(matches!(reopened.config, Load::Loading(_)));

        next_post()(&mut state);
        let loaded = modal!(mut state, Hardware).expect("loaded editor");
        assert!(loaded.config.ready().is_some());
        loaded.cpus.set_value(Some(6.0));
        apply(&mut state);
        let stale_apply = next_post();
        let applied =
            futures::executor::block_on(baud_core::Hardware::get(&*provider, &pve)).unwrap();
        assert_eq!(applied.cpus, 6);
        dialog::close(&mut state);
        let ubuntu = ObjectRef::new(conn, baud_core::ObjectKind::Vm, "vm-ubuntu-26");
        open(&mut state, ubuntu.clone(), "ubuntu-26".into());
        stale_apply(&mut state);
        let reopened = modal!(state, Hardware).expect("other VM's editor stays open");
        assert_eq!(reopened.vm, ubuntu);
        assert!(matches!(reopened.config, Load::Loading(_)));
        assert!(matches!(reopened.apply, Apply::Idle));
    }
}
