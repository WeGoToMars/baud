//! `group_change`: one change to a whole group (a Cloud Director vApp), as its controls in the
//! window make it, through `Engine::change_group`. The group stands for its machines: their
//! owners count for `others` and their own rules hold (`policy::decide`), the ask lists them,
//! and the owner's answer covers those machines only, since the engine refuses the change once
//! the platform lists others in the group ([`Leave::seen`](crate::mcp::permit::Leave)).

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use baud_core::tuning::{LIST_WAIT, USERS_NAMED};
use baud_core::{
    ConnectionId, GroupChange, GroupDetail, LeaseRenewal, PowerState, Provider, SnapshotSpec,
};
use baud_engine::{AppState, Seen, no_groups};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{Op, possible, sent};
use crate::dialog::Done;
use crate::mcp::asks::plain;
use crate::mcp::bridge::{self, Bridge};
use crate::mcp::machines::{self, Detail};
use crate::mcp::permit::{Need, key_label};
use crate::mcp::policy::Key;
use crate::mcp::{Handler, ToolError, input, json as reply};
use crate::snapshots::{default_name, name_problem};
use crate::vapp;

/// Seconds in a day: lease lengths are given in days, as the window shows them.
const DAY: f64 = 86_400.0;

/// Why a change is refused when baud read other machines in the group after the ask named them.
const CHANGED: &str = "the vApp's machines changed while baud checked them; call again";

#[tool_router(router = group_tools, vis = "pub(in crate::mcp)")]
impl Handler {
    /// Changes a whole group.
    #[tool(
        description = "Changes a whole vApp (a Cloud Director group of machines) at once. It can change its power (off also stops its runtime lease), discard its suspended state, rename it, renew or set its leases, take, revert or remove its snapshot, change its owner, or delete it with its machines. group_get shows what's allowed. Returns its machines as vm_list shows them, or `state: \"running\"`.",
        input_schema = input::<GroupChangeParams>(),
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn group_change(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<GroupChangeParams>,
    ) -> Result<String, ToolError> {
        group_change(&self.bridge(&cx).await?, p).await.map(reply)
    }
}

/// `group_change`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupChangeParams {
    /// Group id, or exact name as vm_list shows it.
    pub group: String,
    pub change: Change,
}

/// One change to the whole group.
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    /// Powers its machines, as vm_power's `op`; `off` also stops its runtime lease.
    Power(Op),
    /// Throws away its suspended machines' saved memory, leaving them off.
    DiscardSuspended,
    /// A new name, and description: an empty one clears it, and left out it stays.
    Rename {
        name: String,
        description: Option<String>,
    },
    /// `{}` renews its leases, keeping their lengths; days set new lengths, 0 never ending.
    Leases {
        runtime_days: Option<f64>,
        storage_days: Option<f64>,
    },
    /// Takes its one snapshot: named from the time unless given; `memory` keeps its running
    /// machines' memory.
    TakeSnapshot {
        name: Option<String>,
        description: Option<String>,
        memory: Option<bool>,
    },
    /// Returns every machine in it to its snapshot; changes since are lost.
    RevertSnapshot,
    RemoveSnapshot,
    /// Gives it, with its machines, to this user of its org, by the name they sign in with.
    Owner(String),
    /// Deletes it and its machines, with their disks; they must be off.
    Delete,
}

impl Change {
    /// The call's key: the same as for one machine.
    fn key(&self) -> Key {
        match self {
            Change::Power(op) => Key::Power((*op).into()),
            Change::DiscardSuspended => Key::DiscardSuspended,
            Change::Rename { .. } => Key::Rename,
            Change::Leases {
                runtime_days: None,
                storage_days: None,
            } => Key::RenewLease,
            Change::Leases { .. } => Key::EditLease,
            Change::TakeSnapshot { .. } => Key::SnapshotCreate,
            Change::RevertSnapshot => Key::SnapshotRevert,
            Change::RemoveSnapshot => Key::SnapshotDelete,
            Change::Owner(_) => Key::ChangeOwner,
            Change::Delete => Key::Delete,
        }
    }
}

/// Makes the change once the owner's settings allow it, and answers with the group's machines
/// after.
pub async fn group_change(b: &Bridge, p: GroupChangeParams) -> Result<Value, ToolError> {
    let (group, name) = {
        let g = bridge::group(&b.app(), &p.group)?;
        (g.r#ref, g.name)
    };
    let key = p.change.key();
    possible(b, key, &group, &name).await?;
    let refused = |why: &str| {
        let why = why.trim_end_matches('.');
        ToolError(format!(
            "{} isn't possible on {name}: {why}.",
            key_label(key)
        ))
    };
    // The machines the ask names, and the answer covers: refused once baud reads others.
    let (d, shown) = {
        let app = b.app();
        match app.group_detail(&group).map(|c| c.result.clone()) {
            Some(Ok(d)) => (d, app.seen(&group)),
            Some(Err(why)) => return Err(refused(&why)),
            None => {
                return Err(ToolError(format!(
                    "baud is still reading {name}; call again."
                )));
            }
        }
    };
    let change = checked(b, &d, p.change, refused).await?;
    let also = {
        let app = b.app();
        let mut lines = Vec::new();
        if change != GroupChange::Delete {
            lines.push(format!("Affects {}.", vapp::machines(&app, &d, plain)));
        }
        let warning = vapp::warning(&app, &d, &change, plain).map(|(_, what)| what);
        lines.extend(warning.filter(|what| !what.is_empty()));
        lines.extend(more(&change));
        lines.join(" ")
    };
    let snapshot = match &change {
        GroupChange::RevertSnapshot(at) | GroupChange::RemoveSnapshot(at) => Some(at.clone()),
        _ => None,
    };
    let need = Need {
        also: Some(also),
        snapshot,
        ..Need::vm(key, group.clone())
    };
    let doing = format!("{} {name}", change.label());
    let deleted = change == GroupChange::Delete;
    let send = move |e: &baud_engine::Engine, group, seen: Seen, done: Done| match seen == shown {
        true => e.change_group(group, seen, change, done),
        false => done(Err(CHANGED.into())),
    };
    let answer = |state, note: String, hint: Option<String>| {
        let app = b.app();
        let ids = bridge::short_ids(&app);
        let each =
            vapp::members(&app, &group).map(|r| machines::machine(&app, &ids, r, Detail::Concise));
        let mut out = json!({
            "group": bridge::machine_id(&ids, &group),
            "state": state,
            "note": note,
            "machines": each.collect::<Vec<_>>(),
        });
        if let Some(hint) = hint {
            out["hint"] = hint.into();
        }
        out
    };
    if !sent(b, need, &doing, send).await? {
        let hint = format!(
            "Call vm_list with group \"{}\" later: it's through once its machines' `changing` no \
             longer says \"group change\".",
            plain(&name)
        );
        return Ok(answer(
            "running",
            format!("{doing} is on its way."),
            Some(hint),
        ));
    }
    let free = |app: &AppState| app.group(&group).is_none_or(|v| v.pending.is_none());
    let say = |_: &AppState| format!("{doing}: waiting for baud's list");
    b.wait(LIST_WAIT, free, say).await?;
    let note = match deleted {
        true => format!("{name} was deleted, with its machines."),
        false => format!("{doing}: done."),
    };
    Ok(answer("done", note, None))
}

/// The change as the window's dialog for it would make it, refused (`refused`) as its fields
/// would be: a name for Rename, lengths within the org's limits, a snapshot's name and memory,
/// and a new owner from the org's users.
async fn checked(
    b: &Bridge,
    d: &GroupDetail,
    change: Change,
    refused: impl Fn(&str) -> ToolError,
) -> Result<GroupChange, ToolError> {
    let (group, conn) = (d.r#ref.clone(), d.r#ref.conn);
    Ok(match change {
        Change::Power(op) => GroupChange::Power(op.into()),
        Change::DiscardSuspended => GroupChange::DiscardSuspended,
        Change::Rename { name, description } => {
            let description = description.or_else(|| d.description.clone());
            vapp::forms::renamed(&name, &description.unwrap_or_default())
                .map_err(|w| refused(&w))?
        }
        Change::Leases {
            runtime_days,
            storage_days,
        } => {
            let length = |days: Option<f64>, what: &str| match days {
                Some(days) if !(days >= 0.0 && days.is_finite()) => {
                    Err(refused(&format!("{what}_days: 0 (never ends) or more")))
                }
                days => Ok(days.map(|d| Duration::from_secs((d * DAY).round() as u64))),
            };
            let renewal = LeaseRenewal {
                runtime_lease: length(runtime_days, "runtime")?,
                storage_lease: length(storage_days, "storage")?,
            };
            if renewal.runtime_lease.is_some() || renewal.storage_lease.is_some() {
                let read = move |p: Arc<dyn Provider>| async move {
                    p.groups().ok_or_else(no_groups)?.lease_limits(&group).await
                };
                // Limits that can't be read are none, as in the window: the server decides.
                let limits = ask(b, conn, "the org's lease limits", read).await;
                if let Some(why) = limits.unwrap_or_default().refuses(&renewal) {
                    return Err(refused(&why));
                }
            }
            GroupChange::Leases(renewal)
        }
        Change::TakeSnapshot {
            name,
            description,
            memory,
        } => {
            let app = b.app();
            let Some(features) = app.platform(conn).and_then(|p| p.snapshots) else {
                return Err(refused(&baud_core::DenyReason::NotSupported.message()));
            };
            let ids = features.identifier_names;
            let name = (name.as_deref().map(str::trim).map(str::to_owned))
                .unwrap_or_else(|| default_name(ids, crate::format::local(SystemTime::now())));
            if let Some(why) = name_problem(ids, &name) {
                return Err(refused(&format!("name: {why}")));
            }
            let on = vapp::members(&app, &group).any(|r| r.vm.power == PowerState::On);
            let memory = memory.unwrap_or(false);
            if memory && !(features.memory && on) {
                return Err(refused(
                    "memory: Only running machines' memory can be kept here",
                ));
            }
            GroupChange::TakeSnapshot(SnapshotSpec {
                name,
                description,
                memory,
                quiesce: false,
            })
        }
        Change::RevertSnapshot | Change::RemoveSnapshot => {
            let Some(snapshot) = d.snapshot.as_ref().map(|s| s.r#ref.clone()) else {
                return Err(refused("The vApp has no snapshot"));
            };
            match change {
                Change::RevertSnapshot => GroupChange::RevertSnapshot(snapshot),
                _ => GroupChange::RemoveSnapshot(snapshot),
            }
        }
        Change::Owner(user) => {
            let read = move |p: Arc<dyn Provider>| async move {
                p.groups().ok_or_else(no_groups)?.users(&group).await
            };
            let users = ask(b, conn, "the org's users", read).await?;
            let found = users.iter().find(|u| u.name.eq_ignore_ascii_case(&user));
            let Some(found) = found else {
                let names: Vec<&str> = users
                    .iter()
                    .take(USERS_NAMED)
                    .map(|u| u.name.as_str())
                    .collect();
                let why = format!(
                    "its org has no user \"{}\"; its users: {}",
                    plain(&user),
                    names.join(", ")
                );
                return Err(refused(&why));
            };
            if let Some(owner) = d
                .owner
                .as_ref()
                .filter(|o| o.name.eq_ignore_ascii_case(&found.name))
            {
                return Err(refused(&format!("Pick someone other than {}", owner.name)));
            }
            GroupChange::Owner(found.id.clone())
        }
        Change::Delete => GroupChange::Delete,
    })
}

/// What else the ask says about `change`, beyond the window's confirmation.
fn more(change: &GroupChange) -> Option<String> {
    let days = |l: Option<Duration>| match l {
        Some(l) if l.is_zero() => "never ends".to_owned(),
        Some(l) => format!("{} days", (l.as_secs_f64() / DAY * 100.0).round() / 100.0),
        None => "stays as it is".to_owned(),
    };
    match change {
        GroupChange::Edit { name, .. } => Some(format!("New name: “{}”.", plain(name))),
        GroupChange::Leases(LeaseRenewal {
            runtime_lease: None,
            storage_lease: None,
        }) => None,
        GroupChange::Leases(r) => Some(format!(
            "The runtime lease {}; the storage lease {}.",
            days(r.runtime_lease),
            days(r.storage_lease)
        )),
        _ => None,
    }
}

/// What `call` reads from `conn`'s platform, as the window's dialogs read it (`Engine::ask`),
/// within [`LIST_WAIT`]; `what` names it in the error.
async fn ask<T, F>(
    b: &Bridge,
    conn: ConnectionId,
    what: &str,
    call: impl FnOnce(Arc<dyn Provider>) -> F + Send + 'static,
) -> Result<T, ToolError>
where
    T: Send + 'static,
    F: Future<Output = baud_core::Result<T>> + Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    b.on_ui(move |s, _| {
        if let Some(e) = &s.engine {
            e.ask(conn, call, move |r| _ = tx.send(r));
        }
    })
    .await?;
    let say = || format!("Reading {what}");
    match b.wait_on(rx, LIST_WAIT, say).await? {
        Some(Ok(Ok(t))) => Ok(t),
        Some(Ok(Err(why))) => Err(ToolError(format!(
            "Couldn't read {what}: {}.",
            why.trim_end_matches('.')
        ))),
        None => Err(ToolError(format!(
            "baud is still reading {what}; call again."
        ))),
        // No engine to ask: baud is closing.
        Some(Err(_)) => Err(bridge::canceled()),
    }
}
