//! `vm_snapshot`: take, revert or delete a machine's snapshot, as the Snapshots section does,
//! through `Engine::change_snapshot`.

use std::time::SystemTime;

use baud_core::{
    DenyReason, GuestAgentState, ObjectKind, PowerState, Snapshot, SnapshotFeatures, SnapshotSpec,
};
use baud_engine::{AppState, Cached, Facet, Op as Busy, SnapshotOp};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{apply, fresh, listed, possible, powered_on, refuse, with};
use crate::mcp::asks::plain;
use crate::mcp::bridge::Bridge;
use crate::mcp::details;
use crate::mcp::machines::cut;
use crate::mcp::permit::{Need, key_label};
use crate::mcp::policy::Key;
use crate::mcp::{Handler, ToolError, input, json as reply};
use crate::snapshots::{default_name, name_problem};

#[tool_router(router = snapshot_tools, vis = "pub(in crate::mcp)")]
impl Handler {
    /// Takes, reverts to or deletes a snapshot.
    #[tool(
        description = "Takes a snapshot of a VM, reverts the VM to one, or deletes one (its children stay). Reverting loses every change since the snapshot, and leaves a running VM off unless the snapshot kept its memory. Snapshots are named by id or name from vm_get's snapshots part. Returns the snapshots.",
        input_schema = input::<SnapshotParams>(),
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn vm_snapshot(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SnapshotParams>,
    ) -> Result<String, ToolError> {
        vm_snapshot(&self.bridge(&cx).await?, p).await.map(reply)
    }
}

/// `vm_snapshot`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    pub action: SnapshotAction,
    /// For revert and delete: the snapshot's id or name.
    pub snapshot: Option<String>,
    /// For take: its name, made from the time unless given.
    pub name: Option<String>,
    /// For take: what it's for.
    pub description: Option<String>,
    /// For take, on a running VM: keep its memory, so a revert resumes it as it was.
    pub memory: Option<bool>,
    /// For take, on a running VM whose guest tools run: quiesce its file systems first; not
    /// with memory.
    pub quiesce: Option<bool>,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotAction {
    Take,
    Revert,
    Delete,
}

/// Takes, reverts or deletes a snapshot once the owner's settings allow it, and answers with
/// the snapshots after.
pub async fn vm_snapshot(b: &Bridge, p: SnapshotParams) -> Result<Value, ToolError> {
    let key = match p.action {
        SnapshotAction::Take => Key::SnapshotCreate,
        SnapshotAction::Revert => Key::SnapshotRevert,
        SnapshotAction::Delete => Key::SnapshotDelete,
    };
    let (vm, name) = listed(b, &p.vm)?;
    possible(b, key, &vm, &name).await?;
    let features = b.app().platform(vm.conn).and_then(|pl| pl.snapshots);
    let Some(features) = features else {
        let why = DenyReason::NotSupported.message();
        return Err(ToolError(format!(
            "{} isn't possible on {name}: {why}.",
            key_label(key)
        )));
    };
    let (op, doing, also) = match p.action {
        SnapshotAction::Take => take(b, &vm, &name, features, p)?,
        _ => {
            let Some(given) = p.snapshot else {
                return Err(ToolError(
                    "Pass snapshot: its id or name from vm_get's snapshots part.".into(),
                ));
            };
            let what = format!("{name}'s snapshots");
            let list = fresh(b, &vm, Facet::Snapshots, AppState::snapshots, &what).await?;
            let snap = pick(&list, &given, &name)?;
            // The name may be an agent's, from a take: one line on the card.
            let at = format!("“{}”", plain(&snap.name));
            if p.action == SnapshotAction::Delete {
                let doing = format!("Delete snapshot {at} of {name}");
                let op = SnapshotOp::Delete(snap.r#ref.clone());
                (op, doing.clone(), Some(format!("{doing}.")))
            } else {
                if !features.revert_any && !snap.is_current {
                    let why = "Only the current snapshot can be reverted";
                    refuse(key, &name, vec![("snapshot".into(), why.into())])?;
                }
                // The confirmation's words: what a revert throws away.
                let off = if powered_on(b, &vm) && snap.includes_memory != Some(true) {
                    ", and the machine will be off"
                } else {
                    ""
                };
                let doing = format!("Revert {name} to {at}");
                let also = format!("{doing}: changes since then are lost{off}.");
                (SnapshotOp::Revert(snap.r#ref.clone()), doing, Some(also))
            }
        }
    };
    let snapshot = match &op {
        SnapshotOp::Revert(at) | SnapshotOp::Delete(at) => Some(at.clone()),
        _ => None,
    };
    let need = Need {
        also,
        snapshot,
        ..Need::vm(key, vm.clone())
    };
    let answer = apply(b, need, Busy::Snapshot, &doing, |e, vm, seen, done| {
        e.change_snapshot(vm, seen, op, done)
    });
    Ok(with(b, answer.await?, |app| {
        let list = app.snapshots(&vm).and_then(Cached::ok)?;
        let each = list.iter().map(|s| details::snapshot(s, false));
        Some(("snapshots", json!(each.collect::<Vec<_>>())))
    }))
}

/// A new snapshot as the Take dialog makes one, refused as its fields would be: a name the
/// platform takes, and memory or quiescing only where the dialog offers them.
fn take(
    b: &Bridge,
    vm: &baud_core::ObjectRef,
    name: &str,
    features: SnapshotFeatures,
    p: SnapshotParams,
) -> Result<(SnapshotOp, String, Option<String>), ToolError> {
    let app = b.app();
    let Some(r) = app.row(vm) else {
        return Err(ToolError(format!(
            "{name} is no longer listed; call vm_list."
        )));
    };
    let on = r.vm.power == PowerState::On;
    let tools = !matches!(
        r.vm.agent,
        GuestAgentState::NotRunning | GuestAgentState::NotInstalled
    );
    let ids = features.identifier_names;
    let called = (p.name.as_deref().map(str::trim).map(str::to_owned))
        .unwrap_or_else(|| default_name(ids, crate::format::local(SystemTime::now())));
    let (memory, quiesce) = (p.memory.unwrap_or(false), p.quiesce.unwrap_or(false));
    let mut found = Vec::new();
    if let Some(why) = name_problem(ids, &called) {
        found.push(("name".to_owned(), why.to_owned()));
    }
    // Containers have no memory to keep.
    if memory && !(features.memory && on && vm.kind != ObjectKind::Container) {
        let why = "Only a running machine's memory can be kept here";
        found.push(("memory".to_owned(), why.to_owned()));
    }
    if quiesce && !(features.quiesce && on && tools) {
        let why = "Only a running machine whose guest tools run can be quiesced here";
        found.push(("quiesce".to_owned(), why.to_owned()));
    } else if quiesce && memory {
        found.push(("quiesce".to_owned(), "Not with memory".to_owned()));
    }
    refuse(Key::SnapshotCreate, name, found)?;
    let doing = format!("Snapshot {name} as “{called}”");
    let spec = SnapshotSpec {
        name: called,
        description: p.description,
        memory,
        quiesce,
    };
    Ok((SnapshotOp::Create(spec), doing, None))
}

/// The snapshot of `name` that `given` names: by id, else by a name only one has.
fn pick<'a>(list: &'a [Snapshot], given: &str, name: &str) -> Result<&'a Snapshot, ToolError> {
    if let Some(s) = list.iter().find(|s| s.r#ref.id.as_str() == given) {
        return Ok(s);
    }
    let named: Vec<&Snapshot> = list.iter().filter(|s| s.name == given).collect();
    let given = cut(given);
    match named.as_slice() {
        [one] => Ok(one),
        [] => Err(ToolError(format!(
            "{name} has no snapshot \"{given}\"; vm_get with include \"snapshots\" lists them."
        ))),
        _ => Err(ToolError(format!(
            "{name} has {} snapshots named \"{given}\"; pass one's id from vm_get's snapshots part.",
            named.len()
        ))),
    }
}
