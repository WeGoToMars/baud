//! The inspector's Network section: one card per network adapter (network, cable, address,
//! MAC, model, primary), and a dialog per adapter to change it, add one or remove it.
//!
//! Adapters load only while the section is open: `poll` asks the engine (`sync_reads`) when
//! nothing is cached for the VM, the cache is older than [`STALE`], or the VM's power changed
//! since. Edits go through
//! `Engine::change_network`; the dialog stays open with a working Apply until the platform's
//! task ends, and checks every edit with `NetworkConfig::check` so a refusal is explained
//! before anything is sent.

mod editor;

use std::sync::Arc;
use std::time::Duration;

use baud_core::{
    IpMode, NetworkChoice, NetworkConfig, Nic, NicChange, NicField, NicSpec, ObjectRef, PowerState,
    Problem, Provider,
};
use baud_engine::{Cached, Op, Seen, VmRow, no_network};
use rune::machine::Attempt;
use rune::{El, Icon, TextEdit, col, el, row, text};
use rune_kit::{
    Badge, BadgeVariant, IconButton, IconButtonMetrics, IconButtonVariant, Kit, SelectState,
    Skeleton, glyphs,
};

use crate::dialog::{self, Apply, Load, form, powered_on};
use crate::view::{Section, skeleton};
use crate::{Modal, State};

pub use editor::dialog;

/// How long adapters read from the platform are shown before the open section reads them again.
pub const STALE: Duration = Duration::from_secs(120);

static EDIT: Icon = Icon {
    name: "baud-nic-edit",
    view: 16.0,
    body: r#"<path d="M10.4 3.6l2 2M3.5 12.5l.6-2.6 6.6-6.6a1 1 0 0 1 1.4 0l.6.6a1 1 0 0 1 0 1.4l-6.6 6.6-2.6.6z" stroke="currentColor" stroke-width="1.1" stroke-linejoin="round" fill="none"/>"#,
};

/// The open "Edit adapter" / "Add adapter" dialog.
pub struct NicForm {
    pub vm: ObjectRef,
    pub vm_name: String,
    /// The machine it was opened for (`AppState::seen`): the engine refuses the change if the
    /// VM was removed and found again since, or made again under its id.
    pub seen: Seen,
    /// The adapter being edited; `None` adds one.
    pub nic: Option<String>,
    /// The adapters when the dialog opened.
    pub config: NetworkConfig,
    /// The networks to pick from.
    pub networks: Load<Vec<NetworkChoice>>,
    pub network: Option<String>,
    pub connected: bool,
    pub ip_mode: IpMode,
    pub ip: TextEdit,
    /// `None` keeps the adapter's model (or takes the platform's default).
    pub adapter: Option<String>,
    pub primary: bool,
    pub network_list: SelectState,
    pub adapter_list: SelectState,
    /// Remove was pressed; the dialog asks before sending it.
    pub confirm_remove: bool,
    pub apply: Apply,
}

/// A new adapter's settings before any are picked: on no network yet, plugged in, DHCP where
/// the platform has it, its first adapter type, and primary if it's the machine's only one.
pub fn added(config: &NetworkConfig) -> NicSpec {
    NicSpec {
        network: None,
        connected: true,
        ip_mode: if config.rules.ip_modes.contains(&IpMode::Dhcp) {
            IpMode::Dhcp
        } else {
            IpMode::None
        },
        ip: None,
        adapter: config.rules.adapters.first().cloned(),
        primary: config.nics.is_empty(),
    }
}

impl NicForm {
    /// A form for `nic` of `config`, or a new adapter ([`added`]) for `None`.
    pub fn new(
        vm: ObjectRef,
        vm_name: String,
        seen: Seen,
        attempt: Attempt,
        config: NetworkConfig,
        nic: Option<&Nic>,
    ) -> Self {
        let spec = nic.map_or_else(|| added(&config), Nic::spec);
        Self {
            vm,
            vm_name,
            seen,
            nic: nic.map(|n| n.id.clone()),
            config,
            networks: Load::Loading(attempt),
            network: spec.network,
            connected: spec.connected,
            ip_mode: spec.ip_mode,
            ip: TextEdit::new(spec.ip.as_deref().unwrap_or("")),
            adapter: spec.adapter,
            primary: spec.primary,
            network_list: SelectState::new(),
            adapter_list: SelectState::new(),
            confirm_remove: false,
            apply: Apply::Idle,
        }
    }

    fn current(&self) -> Option<&Nic> {
        self.config.nic(self.nic.as_deref()?)
    }

    pub fn title(&self) -> String {
        match self.current() {
            Some(n) => n.name.clone(),
            None => "Add network adapter".into(),
        }
    }

    /// What the fields ask for.
    pub fn spec(&self) -> NicSpec {
        let ip = self.ip.text.trim();
        NicSpec {
            network: self.network.clone(),
            connected: self.connected && self.network.is_some(),
            ip_mode: self.ip_mode,
            ip: (self.ip_mode == IpMode::Manual && !ip.is_empty()).then(|| ip.to_owned()),
            adapter: self
                .adapter
                .clone()
                .filter(|a| self.current().is_none_or(|n| n.adapter.as_ref() != Some(a))),
            primary: self.primary,
        }
    }

    pub fn change(&self) -> NicChange {
        match &self.nic {
            Some(nic) => NicChange::Update {
                nic: nic.clone(),
                spec: self.spec(),
            },
            None => NicChange::Add(self.spec()),
        }
    }

    pub fn problems(&self, powered_on: bool) -> Vec<Problem<NicField>> {
        self.config.check(&self.change(), powered_on)
    }

    fn problem(&self, problems: &[Problem<NicField>], field: NicField) -> Option<String> {
        problems
            .iter()
            .find(|p| p.part == field)
            .map(|p| p.message.clone())
    }

    /// Whether Apply would send something that may be sent, or why not ("" where the fields
    /// say why).
    pub fn ready(&self, powered_on: bool) -> Result<(), &'static str> {
        let change = self.change();
        if self.config.is_noop(&change) {
            Err("Nothing has changed yet")
        } else if self.config.check(&change, powered_on).is_empty() {
            Ok(())
        } else {
            Err("")
        }
    }
}

/// Why adapters can't be changed right now, or `None` when they can. `Some("")` hides the
/// controls: the platform only shows adapters. Whether the user may is the rules' to say.
fn locked(r: &VmRow, s: &State, config: &NetworkConfig) -> Option<String> {
    if !config.rules.editable {
        return Some(config.rules.read_only_reason.clone().unwrap_or_default());
    }
    if s.app.busy(&r.vm.r#ref, Op::Network) {
        return Some("A network change is running".into());
    }
    if s.app.pending_power(&r.vm.r#ref).is_some() || r.vm.power == PowerState::Transitioning {
        return Some("The VM is busy".into());
    }
    (r.vm.power == PowerState::Suspended).then(|| "Resume or power off the VM first".into())
}

/// Opens the dialog for adapter `nic` of `vm` (or a new one for `None`) and loads the networks.
pub fn open(s: &mut State, vm: ObjectRef, nic: Option<String>) {
    let Some(config) = s.app.network(&vm).and_then(Cached::ok).cloned() else {
        return;
    };
    let name = s
        .app
        .row(&vm)
        .map(|r| r.vm.name.clone())
        .unwrap_or_default();
    let current = nic.as_deref().and_then(|n| config.nic(n)).cloned();
    if nic.is_some() && current.is_none() {
        return;
    }
    let (seen, attempt) = (s.app.seen(&vm), s.ui.seq.next());
    let form = NicForm::new(vm.clone(), name, seen, attempt, config, current.as_ref());
    if !s.ui.open(Modal::Nic(form)) {
        return;
    }
    let conn = vm.conn;
    let read = |p: Arc<dyn Provider>| async move {
        p.network().ok_or_else(no_network)?.networks(&vm).await
    };
    dialog::ask(s, conn, attempt, read, |s, attempt, result| {
        if let Modal::Nic(f) = &mut s.ui.modal {
            f.networks.take(attempt, result);
        }
    });
}

fn form_mut(s: &mut State) -> &mut NicForm {
    form!(s, Nic)
}

fn edit(s: &mut State, f: impl FnOnce(&mut NicForm)) {
    let form = form_mut(s);
    f(form);
    form.apply.edited();
}

/// Sends `change` through the engine (`dialog::submit`).
fn send(s: &mut State, change: NicChange) {
    let Modal::Nic(f) = &s.ui.modal else {
        return;
    };
    let (vm, seen) = (f.vm.clone(), f.seen);
    let what = format!("Edit network of {}", f.vm_name);
    dialog::submit(s, what, |e, done| e.change_network(vm, seen, change, done));
}

pub fn apply(s: &mut State) {
    let Modal::Nic(f) = &s.ui.modal else { return };
    if f.ready(powered_on(s, &f.vm)).is_err() {
        return;
    }
    let change = f.change();
    send(s, change);
}

fn remove(s: &mut State) {
    let Modal::Nic(f) = &s.ui.modal else { return };
    let Some(nic) = f.nic.clone() else { return };
    let change = NicChange::Remove { nic };
    // The VM may have started since Remove was pressed.
    if let Some(p) = f
        .config
        .check(&change, powered_on(s, &f.vm))
        .into_iter()
        .next()
    {
        form_mut(s).apply = Apply::Failed(p.message);
        return;
    }
    send(s, change);
}

// ── Section ─────────────────────────────────────────────────────────────────────────────

/// The inspector's Network section, or `None` where the platform doesn't show adapters.
pub fn section(r: &VmRow, s: &State, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let _ = layer;
    let vm = &r.vm.r#ref;
    if !s.app.platform(vm.conn).is_some_and(|p| p.networking) {
        return None;
    }
    let view = s.app.network(vm);
    let config = view.and_then(Cached::ok);
    let lock = config.map(|c| locked(r, s, c));
    let trailing = match (s.app.busy(vm, Op::Network), config, &lock) {
        (true, _, _) => Some(
            crate::progress::mark(
                crate::progress::of_vm(&s.app, vm),
                12.0,
                "Network change",
                k,
            )
            .key("nic-busy")
            .help("Applying a network change…"),
        ),
        // A platform that only shows adapters, or can't add them and has nothing to explain.
        (false, Some(_), Some(Some(why))) if why.is_empty() => None,
        (false, Some(c), Some(None)) if !c.rules.can_add => None,
        (false, Some(c), Some(why)) => Some(add_button(r, c, why.as_deref(), k)),
        _ => None,
    };
    let body = || match view.map(|v| &v.result) {
        // An adapter's card: its name and Edit, the network it's on and its address, then
        // its MAC and type.
        None => {
            let line = |h: f32, w: f32| {
                let bar = Skeleton::new().width(w).build(k);
                row().h(h).center_y().child(bar)
            };
            let edit = IconButtonMetrics::kit(k).regular.size;
            let (ui, mono) = (k.ty.ui.line_height, k.ty.mono.line_height);
            let about = col().pl(13.0).gap(2.0);
            let about = about.child(line(ui, 96.0)).child(line(mono, 120.0));
            let card = col()
                .w_full()
                .px(10.0)
                .py(8.0)
                .gap(3.0)
                .child(line(edit, 64.0));
            let card = card.child(about).child(line(mono, 160.0).pl(13.0));
            skeleton::loading("nic-loading", card)
        }
        Some(Err(why)) => col()
            .key("nic-failed")
            .w_full()
            .gap(2.0)
            .child(
                text("Couldn't read the adapters")
                    .font(k.ty.ui)
                    .color(k.c.text_base),
            )
            .child(
                text(why.clone())
                    .font(k.ty.small)
                    .color(k.c.danger.fg)
                    .wrap()
                    .w_full(),
            ),
        Some(Ok(c)) if c.nics.is_empty() => text("No network adapters")
            .key("nic-none")
            .font(k.ty.small)
            .color(k.c.text_muted),
        Some(Ok(c)) => {
            let why = lock.clone().flatten();
            c.nics
                .iter()
                .fold(col().key("nics").w_full().gap(6.0), |list, n| {
                    list.child(card(r, n, why.as_deref(), k))
                })
        }
    };
    Some(crate::view::section(s, k, Section::Network, trailing, body))
}

/// "+" in the section's header: dimmed with the reason when adding isn't possible now.
fn add_button(r: &VmRow, c: &NetworkConfig, lock: Option<&str>, k: &Kit) -> El {
    let on = r.vm.power == PowerState::On;
    let reason = match lock {
        Some(why) => Some(why.to_owned()),
        None if !c.rules.can_add => Some("Adding adapters isn't supported here".to_owned()),
        None if c.nics.len() as u32 >= c.rules.max_nics => {
            Some("This VM has as many adapters as it can".into())
        }
        None if on && !c.rules.add_while_on => {
            Some(baud_core::SHUT_DOWN_FIRST.trim_end_matches('.').to_owned())
        }
        None => None,
    };
    let vm = r.vm.r#ref.clone();
    IconButton::new(&glyphs::PLUS)
        .variant(IconButtonVariant::GhostMuted)
        .label("Add network adapter")
        .help(
            reason
                .clone()
                .unwrap_or_else(|| "Add network adapter".into()),
        )
        .disabled(reason.is_some())
        .on_press(move |s: &mut State| open(s, vm.clone(), None))
        .build(k)
        .key("nic-add")
}

/// How an adapter gets its address, as its card says it.
fn mode_text(n: &Nic) -> Option<&'static str> {
    Some(match n.ip_mode? {
        IpMode::None if n.ip.is_none() => "No IP",
        IpMode::None => return None,
        m => m.label(),
    })
}

/// One adapter: cable dot, name, primary, network; address and mode; MAC and model.
fn card(r: &VmRow, n: &Nic, lock: Option<&str>, k: &Kit) -> El {
    let plugged = n.connected && n.network.is_some();
    let dot = el()
        .size(7.0, 7.0)
        .radius(3.5)
        .fill(if plugged {
            k.c.success.icon
        } else {
            k.c.icon_faint
        })
        .help(if plugged { "Connected" } else { "Disconnected" });
    let mut head = row().w_full().gap(6.0).center_y().child(dot).child(
        text(n.name.clone())
            .font(k.ty.ui_medium)
            .color(k.c.text_base),
    );
    if n.primary {
        head = head.child(
            Badge::new("Primary")
                .variant(BadgeVariant::Subtle)
                .build(k)
                .key("primary"),
        );
    }
    head = head.child(el().grow(1.0));
    // A platform that only shows adapters gets no button; one that refuses says why.
    if lock != Some("") {
        let (vm, id) = (r.vm.r#ref.clone(), n.id.clone());
        head = head.child(
            IconButton::new(&EDIT)
                .variant(IconButtonVariant::GhostMuted)
                .label(format!("Edit {}", n.name))
                .help(lock.map_or_else(|| format!("Edit {}", n.name), str::to_owned))
                .disabled(lock.is_some())
                .on_press(move |s: &mut State| open(s, vm.clone(), Some(id.clone())))
                .build(k)
                .key(format!("nic-edit/{}", n.id)),
        );
    }
    let network = match &n.network {
        Some(net) => text(net.clone())
            .font(k.ty.ui)
            .color(k.c.text_base)
            .truncate()
            .help_when_truncated(net.clone()),
        None => text("No network").font(k.ty.ui).color(k.c.text_muted),
    };
    let mut address = row().gap(6.0).center_y();
    if let Some(ip) = &n.ip {
        address = address.child(
            text(ip.clone())
                .font(k.ty.mono)
                .color(k.c.text_base)
                .selectable(true),
        );
    }
    if let Some(mode) = mode_text(n) {
        address = address.child(text(mode).font(k.ty.small).color(k.c.text_muted));
    }
    let hw = [n.mac.clone(), n.adapter.clone()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    let mut out = col()
        .key(format!("nic/{}", n.id))
        .w_full()
        .gap(3.0)
        .px(10.0)
        .py(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_02)
        .child(head)
        .child(
            col()
                .pl(13.0)
                .gap(2.0)
                .w_full()
                .child(network)
                .child(address),
        );
    if !hw.is_empty() {
        out = out.child(
            el().pl(13.0).child(
                text(hw)
                    .font(k.ty.mono)
                    .color(k.c.text_muted)
                    .selectable(true),
            ),
        );
    }
    out
}
