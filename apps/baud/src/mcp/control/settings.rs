//! The tools that change a machine's settings: `vm_set_hardware`, `vm_set_boot`,
//! `vm_set_notes` and `vm_nic`. Each checks its parameters with the rules the window's dialog
//! checks its fields with (`HardwareConfig::check` and the like), so a problem comes back
//! after the parameter it's about, before anyone is asked; then it sends the change through
//! the engine call that dialog's Apply makes.

use std::sync::Arc;

use baud_core::{
    BootChange, BootPart, HardwareChange, HardwarePart, IpMode, NicChange, NicField, NicSpec,
    Provider,
};
use baud_engine::{AppState, Cached, Facet, NOTES_CHANGED, Op as Busy, no_hardware};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::{Changed, apply, fresh, listed, nothing, possible, powered_on, refuse, with};
use crate::mcp::asks::plain;
use crate::mcp::bridge::Bridge;
use crate::mcp::details::{self, PART_WAIT};
use crate::mcp::machines::cut;
use crate::mcp::permit::Need;
use crate::mcp::policy::Key;
use crate::mcp::{Handler, ToolError, input, json};

#[tool_router(router = settings_tools, vis = "pub(in crate::mcp)")]
impl Handler {
    /// Changes a machine's virtual hardware.
    #[tool(
        description = "Changes a VM's CPUs, memory, disk sizes (grow only), video memory, guest OS type or hardware virtualization, or adds an empty disk. What's left out stays. Each value is first checked against the platform's limits (vm_get's hardware part, detail \"full\"), and problems come back per parameter. Most changes need the VM off.",
        input_schema = input::<HardwareParams>(),
        annotations(destructive_hint = false, open_world_hint = false)
    )]
    async fn vm_set_hardware(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<HardwareParams>,
    ) -> Result<String, ToolError> {
        vm_set_hardware(&self.bridge(&cx).await?, p).await.map(json)
    }

    /// Changes a machine's boot options.
    #[tool(
        description = "Changes a VM's boot options, as vm_get's boot part shows them: Secure Boot, the boot delay, its BIOS or UEFI setup on the next boot, and the boot order; what's left out stays. Problems come back per parameter (Secure Boot needs EFI firmware, and usually the VM off).",
        input_schema = input::<BootParams>(),
        annotations(destructive_hint = false, open_world_hint = false)
    )]
    async fn vm_set_boot(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<BootParams>,
    ) -> Result<String, ToolError> {
        vm_set_boot(&self.bridge(&cx).await?, p).await.map(json)
    }

    /// Replaces a machine's notes.
    #[tool(
        description = "Replaces a VM's notes (Markdown) whole, only if they're still the notes you read: pass vm_get's about.notes as expected_current (\"\" when it had none). If someone changed them since, nothing is replaced: read them again and merge.",
        input_schema = input::<NotesParams>(),
        annotations(idempotent_hint = true, destructive_hint = false, open_world_hint = false)
    )]
    async fn vm_set_notes(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<NotesParams>,
    ) -> Result<String, ToolError> {
        vm_set_notes(&self.bridge(&cx).await?, p).await.map(json)
    }

    /// Adds, changes or removes a network adapter.
    #[tool(
        description = "Adds, changes or removes one of a VM's network adapters, as vm_get's network part shows them. A change starts from the adapter as it is, and a new one from no network with DHCP: give only what differs. Problems come back per parameter (some platforms add or remove adapters only while the VM is off). A network the VM's vApp lacks is added to it. Returns the adapters.",
        input_schema = input::<NicParams>(),
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn vm_nic(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<NicParams>,
    ) -> Result<String, ToolError> {
        vm_nic(&self.bridge(&cx).await?, p).await.map(json)
    }
}

/// `vm_set_hardware`'s parameters: what's left out stays as it is.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HardwareParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    pub cpus: Option<u32>,
    /// Memory in MiB, in the platform's steps.
    pub memory_mib: Option<u64>,
    /// Disks to grow, each to its new size.
    pub grow_disks: Option<Vec<Grow>>,
    /// A new, empty disk of this many GiB.
    pub add_disk_gib: Option<u64>,
    /// Video memory in MiB: one of the sizes in the hardware part's limits.
    pub video_memory_mib: Option<u64>,
    /// A guest OS type's id: vm_create_options lists common ones; others the platform knows
    /// work too.
    pub guest_os: Option<String>,
    /// Expose hardware virtualization to the guest, so it can run a hypervisor (ESXi, nested
    /// VMs). Not on Proxmox VE.
    pub nested_virtualization: Option<bool>,
}

/// One disk to grow.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Grow {
    /// The disk's id or name, from vm_get's hardware part.
    pub disk: String,
    /// Its new size in GiB: more than it has.
    pub size_gib: u64,
}

/// `vm_set_boot`'s parameters: what's left out stays as it is.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BootParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    pub secure_boot: Option<bool>,
    /// The pause before it boots, in milliseconds.
    pub delay_ms: Option<u32>,
    /// Stop in its BIOS or UEFI setup on the next boot; the flag clears itself then.
    pub setup_on_next_boot: Option<bool>,
    /// Every device of the boot part's order, by id or label, first tried first.
    pub order: Option<Vec<String>>,
}

/// `vm_set_notes`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotesParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    /// The new notes, which replace the old ones whole.
    pub notes: String,
    /// The notes as you read them in vm_get's about part; "" for none.
    pub expected_current: String,
}

/// `vm_nic`'s parameters. The adapter's settings are for add and change.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NicParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    pub action: NicAction,
    /// The adapter to change or remove: its id or name from vm_get's network part.
    pub nic: Option<String>,
    /// The network to put it on, by name; "" for none.
    pub network: Option<String>,
    /// Whether its virtual cable is plugged in.
    pub connected: Option<bool>,
    pub ip_mode: Option<Address>,
    /// Its address, with ip_mode "static_manual".
    pub ip: Option<String>,
    /// Its model, one the network part lists with detail "full".
    pub adapter: Option<String>,
    /// Make it the adapter the machine's address and default route go by.
    pub primary: Option<bool>,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NicAction {
    Add,
    Change,
    Remove,
}

/// How an adapter gets its address, as vm_get's network part names it.
#[derive(Deserialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Address {
    Dhcp,
    StaticPool,
    StaticManual,
    None,
}

impl From<Address> for IpMode {
    fn from(a: Address) -> Self {
        match a {
            Address::Dhcp => IpMode::Dhcp,
            Address::StaticPool => IpMode::Pool,
            Address::StaticManual => IpMode::Manual,
            Address::None => IpMode::None,
        }
    }
}

/// Changes the hardware as the Edit hardware dialog does: read, checked, then
/// `Engine::reconfigure`.
pub async fn vm_set_hardware(b: &Bridge, p: HardwareParams) -> Result<Changed, ToolError> {
    let key = Key::Reconfigure;
    let (vm, name) = listed(b, &p.vm)?;
    possible(b, key, &vm, &name).await?;
    let v = vm.clone();
    let read =
        |pr: Arc<dyn Provider>| async move { pr.hardware().ok_or_else(no_hardware)?.get(&v).await };
    let config = (b.fetch(vm.conn, PART_WAIT, read).await).map_err(|e| {
        ToolError(format!(
            "Couldn't read {name}'s hardware: {}.",
            e.0.trim_end_matches('.')
        ))
    })?;
    let gib = |g: u64| g.saturating_mul(1024);
    let disk = |given: &str| {
        config
            .disks
            .iter()
            .find(|d| d.id == given || d.name == given)
    };
    let grow = (p.grow_disks.unwrap_or_default().into_iter())
        .map(|g| {
            let id = disk(g.disk.as_str()).map_or(g.disk, |d| d.id.clone());
            (id, gib(g.size_gib))
        })
        .collect();
    let edit = config.trim(&HardwareChange {
        cpus: p.cpus,
        memory_mib: p.memory_mib,
        grow_disks: grow,
        add_disk_mib: p.add_disk_gib.map(gib),
        video_memory_mib: p.video_memory_mib,
        guest_os: p.guest_os,
        nested_virtualization: p.nested_virtualization,
    });
    let field = |part: HardwarePart| match part {
        HardwarePart::Cpus => "cpus".to_owned(),
        HardwarePart::Memory => "memory_mib".to_owned(),
        HardwarePart::Disk(id) => {
            let known = disk(id.as_str()).map(|d| d.name.clone());
            format!("grow_disks {}", known.unwrap_or(id))
        }
        HardwarePart::NewDisk => "add_disk_gib".to_owned(),
        HardwarePart::VideoMemory => "video_memory_mib".to_owned(),
        HardwarePart::GuestOs => "guest_os".to_owned(),
        HardwarePart::NestedVirtualization => "nested_virtualization".to_owned(),
    };
    let problems = config.check(&edit, powered_on(b, &vm));
    refuse(
        key,
        &name,
        problems
            .into_iter()
            .map(|p| (field(p.part), p.message))
            .collect(),
    )?;
    if edit.is_empty() {
        return Err(nothing(&name, "it has that hardware already"));
    }
    let also = Some(format!("{}.", config.describe(&edit).join("; ")));
    let need = Need {
        also,
        ..Need::vm(key, vm)
    };
    let doing = format!("Edit hardware of {name}");
    apply(b, need, Busy::Reconfigure, &doing, |e, vm, seen, done| {
        e.reconfigure(vm, seen, edit, done)
    })
    .await
}

/// Changes the boot options as the Boot options dialog does: read, checked, then
/// `Engine::apply_boot`.
pub async fn vm_set_boot(b: &Bridge, p: BootParams) -> Result<Changed, ToolError> {
    let key = Key::EditBoot;
    let (vm, name) = listed(b, &p.vm)?;
    possible(b, key, &vm, &name).await?;
    let what = format!("{name}'s boot options");
    let config = fresh(b, &vm, Facet::Boot, AppState::boot, &what).await?;
    let mut found = Vec::new();
    let order = p.order.and_then(|given| {
        let Some(now) = &config.order else {
            return Some(given);
        };
        let id = |g: &String| {
            now.iter()
                .find(|d| &d.id == g || &d.label == g)
                .map(|d| &d.id)
        };
        let ids: Vec<String> = given.iter().filter_map(id).cloned().collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        if ids.len() != given.len() || sorted.len() != now.len() || ids.len() != now.len() {
            let why = "Name every device of the boot part's order once, first tried first";
            found.push(("order".to_owned(), why.to_owned()));
            return None;
        }
        Some(ids)
    });
    let edit = config.trim(&BootChange {
        delay_ms: p.delay_ms,
        enter_setup: p.setup_on_next_boot,
        secure_boot: p.secure_boot,
        order,
    });
    let field = |part: BootPart| match part {
        BootPart::Delay => "delay_ms",
        BootPart::EnterSetup => "setup_on_next_boot",
        BootPart::SecureBoot => "secure_boot",
        BootPart::Order => "order",
    };
    let problems = config.check(&edit, powered_on(b, &vm)).into_iter();
    found.extend(problems.map(|p| (field(p.part).to_owned(), p.message)));
    refuse(key, &name, found)?;
    if edit.is_empty() {
        return Err(nothing(&name, "its boot options are set that way already"));
    }
    let also = Some(format!("{}.", config.describe(&edit).join("; ")));
    let need = Need {
        also,
        ..Need::vm(key, vm)
    };
    let doing = format!("Edit boot options of {name}");
    apply(b, need, Busy::Boot, &doing, |e, vm, seen, done| {
        e.apply_boot(vm, seen, edit, done)
    })
    .await
}

/// Replaces the notes as the notes editor does, through `Engine::set_notes`, which reads them
/// again first and stops if they're no longer the ones the agent read.
pub async fn vm_set_notes(b: &Bridge, p: NotesParams) -> Result<Changed, ToolError> {
    let key = Key::EditNotes;
    let (vm, name) = listed(b, &p.vm)?;
    possible(b, key, &vm, &name).await?;
    let what = format!("{name}'s notes");
    let was = fresh(b, &vm, Facet::About, AppState::about, &what)
        .await?
        .notes;
    let changed_since = || {
        ToolError(format!(
            "{name}'s notes weren't replaced because they changed since you read them. Read \
             them again with vm_get (include \"about\") and pass them as expected_current."
        ))
    };
    let now = was.as_deref().unwrap_or_default();
    // vm_get shows long notes cut: replacing them would lose what the agent never read.
    if cut(now) != now {
        return Err(ToolError(format!(
            "{name}'s notes are longer than vm_get shows, so an agent can't replace them \
             unseen; ask the owner to edit them in baud."
        )));
    }
    if now != p.expected_current {
        return Err(changed_since());
    }
    if now == p.notes {
        return Err(nothing(&name, "its notes are these already"));
    }
    let doing = format!("Edit notes of {name}");
    let notes = p.notes;
    let sent = apply(
        b,
        Need::vm(key, vm),
        Busy::Notes,
        &doing,
        |e, vm, seen, done| e.set_notes(vm, seen, was, notes, done),
    );
    // The engine reads them again first, and someone may have changed them during the ask.
    sent.await.map_err(|e| {
        if e.0.contains(NOTES_CHANGED) {
            changed_since()
        } else {
            e
        }
    })
}

/// Adds, changes or removes an adapter as the adapter dialog does: its settings made as the
/// dialog's fields make them, checked, then `Engine::change_network`.
pub async fn vm_nic(b: &Bridge, p: NicParams) -> Result<Value, ToolError> {
    let key = Key::Network;
    let (vm, name) = listed(b, &p.vm)?;
    // The platform's verdict on adapters is their rules, so they're read first.
    let what = format!("{name}'s network adapters");
    let config = fresh(b, &vm, Facet::Network, AppState::network, &what).await?;
    possible(b, key, &vm, &name).await?;
    let current = match (p.action, p.nic.as_deref()) {
        (NicAction::Add, None) => None,
        (NicAction::Add, Some(_)) => {
            return Err(ToolError(
                "nic names an adapter to change or remove; leave it out to add one.".into(),
            ));
        }
        (_, None) => {
            return Err(ToolError(
                "Pass nic: the adapter's id or name from vm_get's network part.".into(),
            ));
        }
        (_, Some(n)) => match config.nics.iter().find(|x| x.id == n || x.name == n) {
            Some(nic) => Some(nic.clone()),
            None => {
                return Err(ToolError(format!(
                    "{name} has no adapter \"{}\"; vm_get with include \"network\" lists them.",
                    cut(n)
                )));
            }
        },
    };
    let base = current
        .as_ref()
        .map_or_else(|| crate::network::added(&config), |n| n.spec());
    let network = match p.network {
        Some(n) if n.is_empty() => None,
        Some(n) => Some(n),
        None => base.network,
    };
    let ip_mode = p.ip_mode.map_or(base.ip_mode, IpMode::from);
    let ip = (p.ip.or(base.ip).map(|ip| ip.trim().to_owned()))
        .filter(|ip| ip_mode == IpMode::Manual && !ip.is_empty());
    // As the dialog's fields make it: no cable without a network, and the model it has is
    // no change.
    let spec = NicSpec {
        connected: p.connected.unwrap_or(base.connected) && network.is_some(),
        network,
        ip_mode,
        ip,
        adapter: (p.adapter.or(base.adapter)).filter(|a| {
            current
                .as_ref()
                .is_none_or(|n| n.adapter.as_ref() != Some(a))
        }),
        primary: p.primary.unwrap_or(base.primary),
    };
    // The card names the network the adapter goes on. Until the platform takes it, that's
    // the agent's text, so it's cut as an ask cuts what an agent passes.
    let on = |net: &Option<String>| {
        (net.as_deref()).map_or_else(|| "no network".to_owned(), |n| format!("“{}”", plain(n)))
    };
    let (edit, doing, also) = match &current {
        None => {
            let doing = format!("Add a network adapter to {name}");
            let also = format!("{doing}, on {}.", on(&spec.network));
            (NicChange::Add(spec), doing, also)
        }
        Some(n) if p.action == NicAction::Remove => {
            let doing = format!("Remove {} from {name}", n.name);
            let also = format!("{doing}.");
            (NicChange::Remove { nic: n.id.clone() }, doing, also)
        }
        Some(n) => {
            let doing = format!("Edit {} of {name}", n.name);
            let also = if spec.network == n.network {
                format!("{doing}.")
            } else {
                let (from, to) = (on(&n.network), on(&spec.network));
                format!("{doing}, from {from} to {to}.")
            };
            let nic = n.id.clone();
            (NicChange::Update { nic, spec }, doing, also)
        }
    };
    let field = |f: NicField| match f {
        NicField::Change => "action",
        NicField::Network => "network",
        NicField::Ip => "ip",
        NicField::Adapter => "adapter",
    };
    let problems = config.check(&edit, powered_on(b, &vm)).into_iter();
    refuse(
        key,
        &name,
        problems
            .map(|p| (field(p.part).to_owned(), p.message))
            .collect(),
    )?;
    if config.is_noop(&edit) {
        return Err(nothing(&name, "the adapter is set that way already"));
    }
    let need = Need {
        also: Some(also),
        ..Need::vm(key, vm.clone())
    };
    let answer = apply(b, need, Busy::Network, &doing, |e, vm, seen, done| {
        e.change_network(vm, seen, edit, done)
    });
    Ok(with(b, answer.await?, |app| {
        let config = app.network(&vm).and_then(Cached::ok)?;
        Some(("network", details::adapters(config, false)))
    }))
}
