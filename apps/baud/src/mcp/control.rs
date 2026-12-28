//! The tools that change a machine: `vm_power` and `vm_delete` here, its settings in
//! [`settings`], its snapshots in [`snapshots`] and its drives in [`media`]; and a whole
//! group's, in [`groups`]. Each one, in order:
//! 1. finds the listed machine, and refuses what the platform says can't be done to it now
//!    ([`possible`]), or can't be done with these parameters ([`refuse`]), before anyone is
//!    asked;
//! 2. gets permission from [`Bridge::permit`] once, before it touches anything;
//! 3. hands the change to the engine's typed call with the machine as it was before any ask
//!    ([`Leave::seen`](super::permit::Leave)), so a machine made again meanwhile is refused;
//! 4. waits for the platform's task ([`TASK_WAIT`]), then for baud's list to show what it did
//!    ([`LIST_WAIT`]), and answers with the machine as `vm_list` shows it ([`Changed`]).
//!
//! None of them takes more than one step, so permission is checked once.
//!
//! A canceled call stops waiting, but a task already sent runs on, as when the owner closes a
//! dialog. A failure is the agent's error, and shows with the call in Agents → Calls.

use std::time::Duration;

use baud_core::tuning::LIST_WAIT;
use baud_core::{ObjectRef, PowerOp, PowerState, Verdict};
use baud_engine::{AppState, Cached, Engine, Facet, Seen};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::bridge::{self, Bridge};
use super::machines::{self, Detail, Machine};
use super::permit::{Need, key_label};
use super::policy::Key;
use super::{Handler, ToolError, details, input, json};
use crate::dialog::Done;

mod groups;
mod media;
mod settings;
mod snapshots;

/// How long a change waits for its platform task before answering that it still runs: shorter
/// in tests.
const TASK_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(3)
} else {
    baud_core::tuning::TASK_WAIT
};

#[tool_router(router = control_tools, vis = "pub(super)")]
impl Handler {
    /// Powers a machine.
    #[tool(
        description = "Changes a VM's power: `on`, `off`, `shutdown`, `reboot`, `reset`, `suspend` or `resume`. `shutdown` and `reboot` ask the guest. `off` and `reset` cut the power at once and lose unsaved work in the guest. `into_firmware_setup` with `on` stops it in its BIOS or UEFI setup. Returns the machine as vm_list shows it, or `state: \"running\"` and what to wait_for. `wait: false` returns once the change is sent.",
        input_schema = input::<PowerParams>(),
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn vm_power(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PowerParams>,
    ) -> Result<String, ToolError> {
        vm_power(&self.bridge(&cx).await?, p).await.map(json)
    }

    /// Deletes a machine.
    #[tool(
        description = "Deletes a VM and its disks; it can't be undone. The VM must be off. On Cloud Director, deleting a vApp's last VM deletes the vApp too. If it returns `state: \"running\"`, call wait_for with `until: \"gone\"`.",
        input_schema = input::<DeleteParams>(),
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn vm_delete(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DeleteParams>,
    ) -> Result<String, ToolError> {
        vm_delete(&self.bridge(&cx).await?, p).await.map(json)
    }
}

/// `vm_power`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PowerParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    pub op: Op,
    /// Only with op "on": stop in its BIOS or UEFI setup on this boot.
    pub into_firmware_setup: Option<bool>,
    /// Wait for the platform's task and the new power state: true unless given.
    pub wait: Option<bool>,
}

/// What `vm_power` does: `shutdown` and `reboot` ask the guest; `off` and `reset` cut the
/// power at once.
#[derive(Deserialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    On,
    Shutdown,
    Reboot,
    Suspend,
    Resume,
    Off,
    Reset,
}

impl From<Op> for PowerOp {
    fn from(op: Op) -> Self {
        match op {
            Op::On => PowerOp::On,
            Op::Shutdown => PowerOp::Shutdown,
            Op::Reboot => PowerOp::Reboot,
            Op::Suspend => PowerOp::Suspend,
            Op::Resume => PowerOp::Resume,
            Op::Off => PowerOp::Off,
            Op::Reset => PowerOp::Reset,
        }
    }
}

/// `vm_delete`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
}

/// What a change answers.
#[derive(Serialize)]
pub struct Changed {
    pub vm: String,
    /// "done" once the platform's task ended; "running" while it still runs.
    pub state: &'static str,
    /// The machine as vm_list shows it now, while it's listed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now: Option<Machine>,
    /// What happened.
    pub note: String,
    /// What to wait for, when the change isn't seen through yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Powers the machine, once the owner's settings allow it, and waits for its new state.
pub async fn vm_power(b: &Bridge, p: PowerParams) -> Result<Changed, ToolError> {
    let op = PowerOp::from(p.op);
    let setup = p.into_firmware_setup.unwrap_or(false);
    if setup && op != PowerOp::On {
        return Err(ToolError(
            "into_firmware_setup works only with op \"on\"; leave it out for other operations."
                .into(),
        ));
    }
    let key = if setup {
        Key::BootIntoSetup
    } else {
        Key::Power(op)
    };
    let (vm, name) = listed(b, &p.vm)?;
    // Setup is armed before the power-on, so a machine that can't be powered on now would
    // be left armed for its next boot: the window offers it only for one it can power on.
    if setup {
        possible(b, Key::Power(op), &vm, &name).await?;
    }
    possible(b, key, &vm, &name).await?;
    let leave = b.permit(Need::vm(key, vm.clone())).await?;
    let mut doing = format!("{} {name}", op.label());
    if setup {
        doing.push_str(" into firmware setup");
    }
    let wait = if p.wait == Some(false) {
        Duration::ZERO
    } else {
        TASK_WAIT
    };
    let (to, seen) = (vm.clone(), leave.seen);
    let ended = change(b, &doing, wait, move |e, done| {
        if setup {
            e.power_on_into_setup(to, seen, done);
        } else {
            e.power_then(to, op, seen, done);
        }
    })
    .await?;
    let want = match op {
        PowerOp::On | PowerOp::Resume | PowerOp::Reboot | PowerOp::Reset => PowerState::On,
        PowerOp::Shutdown | PowerOp::Off => PowerState::Off,
        PowerOp::Suspend => PowerState::Suspended,
    };
    let until = want.label().to_lowercase();
    let wait_for = format!("Call wait_for with until \"{until}\".");
    if !ended {
        let note = format!("{doing} is on its way.");
        return Ok(changed(b, &vm, "running", note, Some(wait_for)));
    }
    // The task's end comes before baud reads the machine again, and its new state before baud
    // lets go of it (vm_list's `changing`).
    let there = |app: &AppState| {
        app.row(&vm)
            .is_none_or(|r| r.vm.power == want && app.pending_power(&vm).is_none())
    };
    let say = |_: &AppState| format!("{doing}: waiting for baud's list");
    let there = b.wait(LIST_WAIT, there, say).await?;
    let app = b.app();
    let power = app.row(&vm).map(|r| r.vm.power.label().to_lowercase());
    Ok(match (power, there) {
        (None, _) => changed(b, &vm, "done", format!("{name} is no longer listed."), None),
        (Some(power), true) => changed(b, &vm, "done", format!("{name} is {power}."), None),
        (Some(power), false) => {
            let note =
                format!("The platform's task ended, but baud still lists {name} as {power}.");
            changed(b, &vm, "done", note, Some(wait_for))
        }
    })
}

/// Deletes the machine the engine's way, as the window's Delete does, so baud forgets what
/// agents may do there; then waits for it to leave the list.
pub async fn vm_delete(b: &Bridge, p: DeleteParams) -> Result<Changed, ToolError> {
    let (vm, name) = listed(b, &p.vm)?;
    possible(b, Key::Delete, &vm, &name).await?;
    let vapp = {
        let app = b.app();
        app.row(&vm)
            .and_then(|r| crate::power::deleted_with(&app, r))
    };
    let also = vapp
        .as_ref()
        .map(|g| format!("It's the last machine in the vApp {g}, so the vApp goes too."));
    let leave = b
        .permit(Need {
            also,
            ..Need::vm(Key::Delete, vm.clone())
        })
        .await?;
    let doing = format!("Delete {name}");
    let (to, seen) = (vm.clone(), leave.seen);
    // The ask said whether a vApp goes too; another machine may have left it since.
    if seen.group.is_some() != vapp.is_some() {
        return Err(ToolError(format!(
            "{doing} failed: its vApp's machines changed meanwhile. Call again."
        )));
    }
    let ended = change(b, &doing, TASK_WAIT, move |e, done| {
        e.delete_vm(to, seen, done)
    })
    .await?;
    if !ended {
        let note = format!("{doing} is on its way.");
        let hint = "Call wait_for with until \"gone\".".to_owned();
        return Ok(changed(b, &vm, "running", note, Some(hint)));
    }
    let gone = |app: &AppState| app.row(&vm).is_none();
    let say = |_: &AppState| format!("{doing}: waiting for baud's list");
    b.wait(LIST_WAIT, gone, say).await?;
    let note = match vapp {
        Some(g) => format!("{name} was deleted, and its vApp {g} with it."),
        None => format!("{name} was deleted."),
    };
    Ok(changed(b, &vm, "done", note, None))
}

/// The listed machine `name` names, and what it's called.
fn listed(b: &Bridge, name: &str) -> Result<(ObjectRef, String), ToolError> {
    let app = b.app();
    let r = bridge::machine(&app, name)?;
    Ok((r.vm.r#ref.clone(), r.vm.name.clone()))
}

/// Refuses `key` on `vm` (called `name`), a machine or a group, when the platform says it
/// can't be done now, before anyone is asked. Reads what may be done to it first, as
/// `permit` does. An unknown verdict goes ahead, as it does in the window.
async fn possible(b: &Bridge, key: Key, vm: &ObjectRef, name: &str) -> Result<(), ToolError> {
    b.load_permissions(vm).await?;
    let app = b.app();
    let verdict = match key {
        // The adapters' rules, as vm_get gives them, once the adapters are read.
        Key::Network => {
            let networking = app.platform(vm.conn).is_some_and(|p| p.networking);
            details::network(&app, vm, networking)
        }
        key => {
            let group = app
                .group_detail(vm)
                .and_then(Cached::ok)
                .map(|d| &d.actions);
            let set = app.actions(vm).or(group);
            (details::action(key).zip(set)).map(|(a, set)| set.verdict(a))
        }
    };
    match verdict {
        Some(Verdict::Denied(why)) => Err(ToolError(format!(
            "{} isn't possible on {name}: {}.",
            key_label(key),
            why.message().trim_end_matches('.')
        ))),
        _ => Ok(()),
    }
}

/// Refuses `key` on `name` when `found` has problems with the call's parameters, each after
/// the parameter it's about (`cpus: Shut the VM down to change this`), before anyone is asked:
/// the rules the window checks a dialog's fields with.
fn refuse(key: Key, name: &str, found: Vec<(String, String)>) -> Result<(), ToolError> {
    if found.is_empty() {
        return Ok(());
    }
    let each: Vec<String> = (found.iter())
        .map(|(field, why)| format!("{field}: {}", why.trim_end_matches('.')))
        .collect();
    Err(ToolError(format!(
        "{} isn't possible on {name}: {}.",
        key_label(key),
        each.join("; ")
    )))
}

/// "Nothing to change on agentbox: {what}."
fn nothing(name: &str, what: &str) -> ToolError {
    ToolError(format!("Nothing to change on {name}: {what}."))
}

/// `vm`'s `facet` as baud keeps it (`get`), read again first where the window would; or why
/// there's nothing to go on. `what` names it: "agentbox's boot options".
async fn fresh<T: Clone>(
    b: &Bridge,
    vm: &ObjectRef,
    facet: Facet,
    get: for<'a> fn(&'a AppState, &ObjectRef) -> Option<&'a Cached<T>>,
    what: &str,
) -> Result<T, ToolError> {
    details::read(b, vm, &[facet]).await?;
    match get(&b.app(), vm).map(|c| &c.result) {
        Some(Ok(t)) => Ok(t.clone()),
        Some(Err(why)) => Err(ToolError(format!(
            "Couldn't read {what}: {}.",
            why.trim_end_matches('.')
        ))),
        None => Err(ToolError(format!(
            "baud is still reading {what}; call again."
        ))),
    }
}

/// Whether `vm` runs now, as the window's dialogs judge what needs it off.
fn powered_on(b: &Bridge, vm: &ObjectRef) -> bool {
    (b.app().row(vm)).is_some_and(|r| r.vm.power == PowerState::On)
}

/// Gets permission for `need` once, then hands the change to the engine through `send` with the
/// machine as it was before any ask ([`Leave::seen`](super::permit::Leave)), as [`change`]
/// does. Once the platform's task ends, it waits for baud's list to let go of the machine
/// (`op`): the engine reads again what the change touched first. While the task still runs it
/// answers `running`: no state of the machine says when it's through, but vm_list's
/// `changing` does.
async fn apply(
    b: &Bridge,
    need: Need,
    op: baud_engine::Op,
    doing: &str,
    send: impl FnOnce(&Engine, ObjectRef, Seen, Done) + Send + 'static,
) -> Result<Changed, ToolError> {
    let vm = need.vm.clone();
    if !sent(b, need, doing, send).await? {
        let note = format!("{doing} is on its way.");
        let hint = "Call vm_get later: it's through once `changing` no longer lists it.";
        return Ok(changed(b, &vm, "running", note, Some(hint.to_owned())));
    }
    let free = |app: &AppState| !app.busy(&vm, op);
    let say = |_: &AppState| format!("{doing}: waiting for baud's list");
    b.wait(LIST_WAIT, free, say).await?;
    Ok(changed(b, &vm, "done", format!("{doing}: done."), None))
}

/// Gets permission for `need` once, then hands the change to the engine through `send` with the
/// machine or group as it was before any ask ([`Leave::seen`](super::permit::Leave)), so one
/// made again meanwhile is refused, and waits for its platform task as [`change`] does.
async fn sent(
    b: &Bridge,
    need: Need,
    doing: &str,
    send: impl FnOnce(&Engine, ObjectRef, Seen, Done) + Send + 'static,
) -> Result<bool, ToolError> {
    let vm = need.vm.clone();
    let seen = b.permit(need).await?.seen;
    change(b, doing, TASK_WAIT, move |e, done| send(e, vm, seen, done)).await
}

/// `answer` as JSON; once the change is through, with what it left where the tool shows it
/// (`more`, from baud's list).
fn with(
    b: &Bridge,
    answer: Changed,
    more: impl FnOnce(&AppState) -> Option<(&'static str, serde_json::Value)>,
) -> serde_json::Value {
    let mut out = serde_json::to_value(&answer).expect("a plain struct");
    if answer.state == "done"
        && let Some((key, value)) = more(&b.app())
    {
        out[key] = value;
    }
    out
}

/// Hands a change to the engine through `send`, on the UI thread where the window's clicks
/// run, and waits up to `wait` for its platform task, with progress: `false` while it still
/// runs. A refusal or a failed task is the agent's error, in the words of `doing`'s notice.
async fn change(
    b: &Bridge,
    doing: &str,
    wait: Duration,
    send: impl FnOnce(&Engine, Done) + Send + 'static,
) -> Result<bool, ToolError> {
    let (tx, rx) = oneshot::channel();
    b.on_ui(move |s, _| {
        if let Some(e) = &s.engine {
            send(e, Box::new(move |r| _ = tx.send(r)));
        }
    })
    .await?;
    let say = || format!("{doing}: waiting for the platform's task");
    match b.wait_on(rx, wait, say).await? {
        None => Ok(false),
        Some(Ok(Ok(()))) => Ok(true),
        Some(Ok(Err(why))) => Err(ToolError(format!(
            "{doing} failed: {}.",
            why.trim_end_matches('.')
        ))),
        // No engine to take it: baud is closing.
        Some(Err(_)) => Err(bridge::canceled()),
    }
}

/// The answer for a change to `vm`, with the machine as vm_list shows it now.
fn changed(
    b: &Bridge,
    vm: &ObjectRef,
    state: &'static str,
    note: String,
    hint: Option<String>,
) -> Changed {
    let app = b.app();
    let ids = bridge::short_ids(&app);
    Changed {
        vm: bridge::machine_id(&ids, vm),
        state,
        now: app
            .row(vm)
            .map(|r| machines::machine(&app, &ids, r, Detail::Concise)),
        note,
        hint,
    }
}
