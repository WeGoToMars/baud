//! The adapter dialog: change an adapter, add one, or remove it after asking.

use baud_core::{IpMode, NicField};
use rune::{El, col, row};
use rune_kit::{
    Button, ButtonVariant, Callout, Dialog, Kit, SegmentedControl, Select, SelectAppearance,
    SelectOption, Switch, TextInput,
};

use super::{NicForm, apply, edit, form_mut, remove};
use crate::State;
use crate::dialog::{self, Apply, Load, field, powered_on};

/// The picker's entry for no network.
const NO_NETWORK: &str = "No network";

const ATTACHED: &str = "Networks";

const OTHERS: &str = "Add to the vApp";

pub fn dialog(s: &State, f: &NicForm, k: &Kit, layer: &mut Vec<El>) {
    let pad = crate::view::dialog_padding(k);
    let on = powered_on(s, &f.vm);
    if f.confirm_remove {
        return confirm_remove(f, k, pad, layer);
    }
    // The pickers' listboxes go over the dialog, so they're added after it.
    let mut popups = Vec::new();
    let body = form(f, on, k, &mut popups).px(pad).pb(pad);

    let mut lead = row().grow(1.0);
    if f.nic.is_some() && f.config.rules.can_add {
        let reason = (on && !f.config.rules.remove_while_on).then_some(baud_core::SHUT_DOWN_FIRST);
        let mut b = Button::new("Remove")
            .variant(ButtonVariant::Danger)
            .disabled(f.apply.running() || reason.is_some());
        if let Some(why) = reason {
            b = b.help(why);
        }
        lead = lead.child(
            b.on_press(|s: &mut State| edit(s, |f| f.confirm_remove = true))
                .build(k)
                .key("nic-remove"),
        );
    }
    let label = if f.nic.is_some() { "Apply" } else { "Add" };
    let ready = f.ready(on);
    let buttons = dialog::buttons(
        "nic",
        (label, "Applying…"),
        &f.apply,
        ready,
        Some(lead),
        apply,
        k,
    );

    let title = match f.nic {
        Some(_) => format!("{} of {}", f.title(), f.vm_name),
        None => format!("Add network adapter to {}", f.vm_name),
    };
    Dialog::new("nic", title)
        .open(true)
        .fit()
        .width(420.0)
        .on_close(dialog::close)
        .child(body)
        .footer(buttons)
        .build(k, layer);
    layer.extend(popups);
}

fn confirm_remove(f: &NicForm, k: &Kit, pad: f32, layer: &mut Vec<El>) {
    let what = f.current().map(|n| match &n.network {
        Some(net) => format!("{} on {net}", n.name),
        None => n.name.clone(),
    });
    let mut body = col().key("nic-remove-body").w_full().px(pad);
    if let Apply::Failed(why) = &f.apply {
        body = body.pb(pad).child(dialog::alert(why, k).key("nic-failure"));
    }
    let busy = f.apply.running();
    let buttons = row()
        .key("nic-remove-buttons")
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .disabled(busy)
                .on_press(|s: &mut State| edit(s, |f| f.confirm_remove = false))
                .build(k)
                .key("nic-remove-cancel"),
        )
        .child(
            Button::new(if busy { "Removing…" } else { "Remove" })
                .variant(if busy {
                    ButtonVariant::Loading
                } else {
                    ButtonVariant::Danger
                })
                .disabled(busy)
                .on_press(remove)
                .build(k)
                .key("nic-remove-ok"),
        );
    Dialog::new(
        "nic",
        format!("Remove {}?", what.unwrap_or_else(|| "this adapter".into())),
    )
    .description(format!("{} loses this connection.", f.vm_name))
    .open(true)
    .fit()
    .width(400.0)
    .on_close(dialog::close)
    .child(body)
    .footer(buttons)
    .build(k, layer);
}

fn form(f: &NicForm, on: bool, k: &Kit, popups: &mut Vec<El>) -> El {
    let problems = f.problems(on);
    let busy = f.apply.running();

    // Network: the vApp's, then the org networks that would join it. A network is picked by its
    // name, the empty one is none.
    let mut options = vec![SelectOption::new("", NO_NETWORK)];
    if let Load::Ready(list) = &f.networks {
        options.extend(list.iter().map(|n| {
            let option = SelectOption::new(&n.name, &n.name);
            let option = option.group(if n.attached { ATTACHED } else { OTHERS });
            match &n.detail {
                Some(d) => option.detail(d),
                None => option,
            }
        }));
    }
    // The current network stays pickable while the list loads or if the platform didn't list it.
    if let Some(cur) = &f.network
        && !options.iter().any(|o| o.id() == cur)
    {
        options.push(SelectOption::new(cur, cur).group(ATTACHED));
    }
    let mut picker = Select::options("nic-network", options)
        .appearance(SelectAppearance::Field)
        .fill()
        .match_trigger_width()
        .label("Network")
        .current(Some(f.network.as_deref().unwrap_or_default()))
        .open_state(&f.network_list, |s: &mut State| {
            &mut form_mut(s).network_list
        })
        .invalid(f.problem(&problems, NicField::Network).is_some())
        .disabled(busy)
        .on_choose(|s: &mut State, v: &str, _| {
            let v = Some(v.to_owned()).filter(|v| !v.is_empty());
            edit(s, |f| {
                if f.network.is_none() && v.is_some() {
                    f.connected = true;
                }
                if v.is_none() {
                    f.ip_mode = IpMode::None;
                }
                f.network = v;
            });
        });
    if let Load::Loading(_) = f.networks {
        picker = picker.placeholder("Loading networks…");
    }
    // Not re-keyed: the list anchors to the trigger by its own key (`nic-network-trigger`).
    let picker = picker.build(k, popups);
    let mut network_problem = f.problem(&problems, NicField::Network);
    if let Load::Failed(why) = &f.networks {
        network_problem =
            network_problem.or_else(|| Some(format!("Couldn't list networks. {why}")));
    }
    let joins = f.network.as_ref().is_some_and(|n| {
        matches!(&f.networks, Load::Ready(list) if list.iter().any(|c| &c.name == n && !c.attached))
    });
    let network = field("Network", network_problem, picker, k);
    let network = if joins {
        network.help("Adds this network to the vApp first")
    } else {
        network
    };

    // Cable and primary.
    let plugged = Switch::new(f.connected && f.network.is_some())
        .label("Connected")
        .disabled(busy || f.network.is_none())
        .on_toggle(|s: &mut State| edit(s, |f| f.connected = !f.connected))
        .build(k)
        .key("nic-connected");
    let plugged = if f.network.is_none() {
        plugged.help("Pick a network first")
    } else {
        plugged
    };
    let was_primary = f.current().is_some_and(|n| n.primary);
    let primary = Switch::new(f.primary)
        .label("Primary")
        .disabled(busy || was_primary)
        .on_toggle(|s: &mut State| edit(s, |f| f.primary = !f.primary))
        .build(k)
        .key("nic-primary");
    let primary = if was_primary {
        primary.help("Make another adapter primary to change this")
    } else {
        primary.help("The adapter the VM's address comes from")
    };
    let switches = row().gap(24.0).center_y().child(plugged).child(primary);

    // IP mode, and the address for a manual one.
    let modes = &f.config.rules.ip_modes;
    let labels: Vec<&str> = modes.iter().map(|m| short_mode(*m)).collect();
    let mut seg = SegmentedControl::new(&labels, modes.iter().position(|m| *m == f.ip_mode))
        .label("IP mode")
        .width(None)
        .on_pick({
            let modes = modes.clone();
            move |s: &mut State, i, _| {
                if let Some(m) = modes.get(i).copied() {
                    edit(s, |f| f.ip_mode = m);
                }
            }
        });
    for (i, m) in modes.iter().enumerate() {
        seg = seg.help(i, mode_help(*m));
        if busy || (f.network.is_none() && *m != IpMode::None) {
            seg = seg.segment_state(i, rune_kit::State::Disabled);
        }
    }
    let ip_problem = f.problem(&problems, NicField::Ip);
    let mut ip_col = col().w_full().gap(8.0).child(seg.build(k).key("nic-mode"));
    if f.ip_mode == IpMode::Manual {
        let input = TextInput::new(&f.ip)
            .label("IP address")
            .placeholder("10.0.0.10")
            .width(None)
            .invalid(ip_problem.is_some())
            .disabled(busy)
            .on_edit(|s: &mut State| &mut form_mut(s).ip)
            .on_change(|s: &mut State, _| form_mut(s).apply.edited())
            .on_submit(|s: &mut State, _| apply(s))
            .build(k)
            .key("nic-ip");
        ip_col = ip_col.child(input);
    }
    let ip = field("IP address", ip_problem, ip_col, k);

    let mut out = col()
        .key("nic-form")
        .w_full()
        .gap(16.0)
        .child(network)
        .child(switches)
        .child(ip);

    // Model: some platforms set it only when adding; others fix it while the VM runs.
    if !f.config.rules.adapters.is_empty() {
        let current = f
            .adapter
            .clone()
            .or_else(|| f.current().and_then(|n| n.adapter.clone()));
        let rules = &f.config.rules;
        let why = match () {
            _ if f.nic.is_none() => None,
            _ if !rules.adapter_change => Some(baud_core::ADAPTER_FIXED),
            _ if on && !rules.adapter_while_on => Some(baud_core::SHUT_DOWN_FIRST),
            _ => None,
        };
        let locked = why.is_some();
        let picker = Select::new("nic-adapter", &f.config.rules.adapters)
            .appearance(SelectAppearance::Field)
            .fill()
            .match_trigger_width()
            .label("Adapter type")
            .current(current.as_deref())
            .open_state(&f.adapter_list, |s: &mut State| {
                &mut form_mut(s).adapter_list
            })
            .invalid(f.problem(&problems, NicField::Adapter).is_some())
            .disabled(busy || locked)
            .on_choose(|s: &mut State, v: &str, _| {
                let v = v.to_owned();
                edit(s, |f| f.adapter = Some(v));
            })
            // Not re-keyed: the list anchors to `nic-adapter-trigger`.
            .build(k, popups);
        let picker = match why {
            Some(why) => picker.help(why),
            None => picker,
        };
        out = out.child(field(
            "Adapter type",
            f.problem(&problems, NicField::Adapter),
            picker,
            k,
        ));
    }
    if let Some(p) = f.problem(&problems, NicField::Change) {
        out = out.child(Callout::danger().description(p).build(k).key("nic-problem"));
    }
    if let Apply::Failed(why) = &f.apply {
        out = out.child(dialog::alert(why, k).key("nic-failure"));
    }
    out
}

fn short_mode(m: IpMode) -> &'static str {
    match m {
        IpMode::Dhcp => "DHCP",
        IpMode::Pool => "Pool",
        IpMode::Manual => "Manual",
        IpMode::None => "None",
    }
}

fn mode_help(m: IpMode) -> &'static str {
    match m {
        IpMode::Dhcp => "From a DHCP server on the network",
        IpMode::Pool => "The platform picks one from the network's static pool",
        IpMode::Manual => "An address you choose",
        IpMode::None => "No address from the platform",
    }
}
