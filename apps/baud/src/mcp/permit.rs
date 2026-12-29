//! How a tool gets permission to act. A tool names
//! its action key and what it acts on ([`Need`]) and calls [`Bridge::permit`]; a read tool
//! calls [`Bridge::read`]. Either way Calls records how the call was permitted. A call that
//! acts for a while checks [`Bridge::holds`] before each step.
//!
//! `permit` reads the machine's permissions first, which carry its identity: without it no
//! Proxmox machine gets "this VM", and rules for an earlier machine under its id never drop.
//! Then [`decide`] runs on the UI thread, where the owner's settings live, and the call runs,
//! is refused, or waits for the owner's answer in baud. An answer is decided again on what
//! the app knows then, so a machine that changed meanwhile is judged afresh, and one removed
//! and found again meanwhile isn't the machine it was given for. The [`Leave`] names the machine
//! as it was before any ask ([`Leave::seen`]): the engine's change, or a console's ticket, is
//! refused once the platform has made another machine under its id.

use std::time::Instant;

use baud_core::tuning::{PERMISSIONS_FRESH, PERMISSIONS_WAIT};
use baud_core::{ObjectKind, ObjectRef};
use baud_engine::{AppState, Command, Facet, Seen};
use serde_json::json;

use super::ToolError;
use super::asks::{Ask, Fingerprint, Outcome, TOO_MANY};
use super::bridge::{self, Bridge};
use super::calls::Status;
use super::policy::{Call, Check, Decision, Key, Mode, Scope, Source, Target, Value, decide};

/// What a call needs permission for: its action key, and the machine or group it acts on, or where
/// a new machine or an upload goes.
pub struct Need {
    pub key: Key,
    /// A machine, or a group (`ObjectKind::VmGroup`), whose machines the call covers too: their
    /// owners count for `others`, and their own rules hold. For a new machine or an upload
    /// (`create_vm`, `upload_local`), where it goes ([`Target::Into`]): the group it joins, or
    /// else its place or store.
    pub vm: ObjectRef,
    /// It reads a file on this computer too, which `upload_local` covers: a new machine from a
    /// local file.
    pub local: bool,
    /// What else the call takes with it, for an ask to say: "It's the last machine in the vApp
    /// lab, so the vApp goes too."
    pub also: Option<String>,
    /// The snapshot it reverts to or deletes, which the owner's answer is for.
    pub snapshot: Option<ObjectRef>,
}

impl Need {
    /// `key` on the machine or group `vm`.
    pub fn vm(key: Key, vm: ObjectRef) -> Self {
        Self {
            key,
            vm,
            local: false,
            also: None,
            snapshot: None,
        }
    }

    /// A new machine or an upload, or canceling one: the call is on the connection, with `vm`
    /// where it goes.
    fn is_into(&self) -> bool {
        matches!(
            self.key,
            Key::CreateVm | Key::CancelTransfer | Key::UploadLocal
        )
    }

    /// The call as `app` knows it now.
    fn call(&self, app: &AppState, approved: Vec<Key>) -> Call {
        let target = match self.vm.kind {
            _ if self.is_into() => Target::Into(&self.vm),
            ObjectKind::VmGroup => Target::Group(&self.vm),
            _ => Target::Vm(&self.vm),
        };
        Call {
            local: self.local,
            ..Call::on(app, self.key, target, approved)
        }
    }
}

/// Permission to act, as [`Bridge::permit`] gave it: what the policy allowed, for
/// [`Bridge::holds`] to decide again.
pub struct Leave {
    pub(super) call: Call,
    need: Need,
    /// The machine as it was before any ask, which the owner's answer is for: every engine
    /// change and console ticket the call asks for takes it, never a newer one.
    pub seen: Seen,
}

impl Bridge {
    /// Permits a read tool, which always runs. Calls records it, with the machine or group its
    /// `vm` or `group` names.
    pub fn read(&self) {
        let Some(call) = &self.call else { return };
        let args: serde_json::Value = serde_json::from_str(&call.args).unwrap_or_default();
        let app = self.app();
        let name = match (args["vm"].as_str(), args["group"].as_str()) {
            (Some(vm), _) => bridge::machine(&app, vm).map(|r| r.vm.name.clone()).ok(),
            (_, Some(group)) => bridge::group(&app, group).map(|g| g.name).ok(),
            _ => None,
        };
        if let Some(name) = name {
            call.reads(&name);
        }
        call.permitted("Always runs".into(), Status::Running, None);
    }

    /// Leave for the call to act, after asking the owner if their settings say so. An `Err` is
    /// what the agent gets: a block, the owner's denial with their reason, or
    /// `waiting_for_owner` once the wait for an answer runs out.
    pub async fn permit(&self, need: Need) -> Result<Leave, ToolError> {
        let ids = bridge::short_ids(&self.app());
        self.load_permissions(&need.vm).await?;
        // The machine the owner is asked about, which their answer is for.
        let seen = self.app().seen(&need.vm);
        let (mut approved, mut answered) = (Vec::new(), None::<Vec<Key>>);
        loop {
            let app = self.app();
            let call = need.call(&app, approved.clone());
            let conn = app
                .connection(call.conn)
                .map_or("", |c| c.name.as_str())
                .to_owned();
            let name = call
                .machine
                .as_ref()
                .map_or(conn.clone(), |m| m.name.clone());
            if let Some(c) = &self.call {
                let action = format!("{} · {name}", act_label(need.key, &c.tool));
                c.acts_on(action, bridge::machine_id(&ids, &need.vm), &call);
            }
            let decision = self.decide(&call).await?;
            let check = strictest(&decision);
            let how = source_label(&check.source, &conn);
            let record = |status, ask| {
                if let Some(c) = &self.call {
                    c.permitted(how.clone(), status, ask);
                }
            };
            let (tool, args, client) = match &self.call {
                Some(c) => (&*c.tool, &*c.args, &*c.client),
                None => ("", "", ""),
            };
            // An answer is for the machine as it was then, or the machines a group had, and
            // for the snapshot found then: with others, it asks again.
            let fingerprint =
                Fingerprint::new(tool, args, call.machine.as_ref()).on(seen, need.snapshot.clone());
            match decision.value() {
                Value::Allow => {
                    // An answer the call didn't need, as the rule or grant it made allows by
                    // itself: left, it would run the same call once more after that's revoked.
                    self.asks().used(&fingerprint);
                    record(Status::Running, None);
                    return Ok(Leave { call, need, seen });
                }
                Value::Deny => {
                    // An approval this call hasn't used yet goes with the block: the owner
                    // blocked it, so going back to asking later asks again.
                    self.asks().used(&fingerprint);
                    record(Status::Blocked, None);
                    let (what, setting) = (key_label(check.key), setting(check, &conn));
                    return Err(ToolError(format!(
                        "Blocked by the owner's setting for \"{what}\" on {name} ({setting}). \
                         Ask them to allow it under Agents in baud."
                    )));
                }
                Value::Ask => {}
            }
            // The owner approved this call alone. Decided first without that, so a rule or
            // grant their answer made allows by itself, and revoking it stops a long call:
            // the answer covers only the keys that still ask.
            if let Some(keys) = answered.take() {
                let asking = decision.asking();
                approved.extend(keys.into_iter().filter(|k| asking.contains(k)));
                continue;
            }
            record(Status::Waiting, None);
            let ask = Ask {
                what: key_label(need.key),
                why: why(&decision, &conn),
                also: need.also.clone(),
                ..Ask::new(
                    fingerprint,
                    decision.asking(),
                    client,
                    call.conn,
                    call.machine,
                )
            };
            match self.wait_for_owner(ask).await? {
                // A console has no engine change to refuse a machine made again, so it's
                // refused here. A new machine's answer is about no machine: it's decided again
                // below, on where it goes as that is now.
                Outcome::Approved(_)
                    if !need.is_into() && replaced(seen, self.app().seen(&need.vm)) =>
                {
                    record(Status::Failed, None);
                    let what = match need.vm.kind {
                        ObjectKind::VmGroup => format!("{name}'s machines changed"),
                        _ => format!("{name} was replaced"),
                    };
                    return Err(ToolError(format!(
                        "{what} while the owner was asked, so their answer doesn't cover it. \
                         Call again to ask about it now."
                    )));
                }
                // Decided again: a refusal made meanwhile still holds, and a key that asks
                // now and didn't before asks anew.
                Outcome::Approved(keys) => answered = Some(keys),
                Outcome::Denied(why) => {
                    record(Status::Denied, None);
                    return Err(ToolError(match why {
                        Some(why) => format!("The owner denied this and said “{why}”"),
                        None => "The owner denied this.".into(),
                    }));
                }
                Outcome::WaitingForOwner { ask } => {
                    record(Status::Waiting, Some(ask.clone()));
                    // After two waits the user hears it waits for them, rather than the agent
                    // asking on.
                    let hint = "The owner hasn't answered in baud yet. Call again once with the \
                                same arguments to wait for their answer; if it still waits, tell \
                                the user it waits for them in baud.";
                    let waiting = json!({"state": "waiting_for_owner", "ask": ask, "hint": hint});
                    return Err(ToolError(waiting.to_string()));
                }
                Outcome::Withdrawn => return Err(ToolError(STOPPED.into())),
                Outcome::TooMany => {
                    record(Status::Failed, None);
                    return Err(ToolError(TOO_MANY.into()));
                }
            }
        }
    }

    /// Whether the permission [`Bridge::permit`] gave still holds, decided again on the machine and
    /// its owner as they are now: a grant revoked or run out meanwhile ends it, and so does
    /// another machine under its id.
    pub async fn holds(&self, leave: &Leave) -> Result<bool, ToolError> {
        let app = self.app();
        let now = app.seen(&leave.need.vm);
        // While baud doesn't list the machine, as after a lost connection, what it knew stands.
        if now.record.is_none() {
            return Ok(self.decide(&leave.call).await?.value() == Value::Allow);
        }
        if replaced(leave.seen, now) {
            return Ok(false);
        }
        let mut call = leave.need.call(&app, leave.call.approved.clone());
        // Its permissions are read again after each change of state: until then it's the
        // machine it was, as its record says.
        if let (Some(m), Some(then)) = (&mut call.machine, &leave.call.machine) {
            m.identity = m.identity.or(then.identity);
        }
        Ok(self.decide(&call).await?.value() == Value::Allow)
    }

    /// The policy's verdict on `call`, on the UI thread where the owner's settings live.
    async fn decide(&self, call: &Call) -> Result<Decision, ToolError> {
        let (call, now) = (call.clone(), Instant::now());
        self.on_ui(move |s, _| decide(&call, &mut s.mcp.settings.policy, now))
            .await
    }

    /// Reads what the user may do to `vm` unless it was read within [`PERMISSIONS_FRESH`], as
    /// the window does: its identity comes with it, so one kept from long ago can't vouch for a
    /// machine made again since. A read that fails or takes too long leaves it unknown, and the
    /// call goes on as it would in the window.
    pub(super) async fn load_permissions(&self, vm: &ObjectRef) -> Result<(), ToolError> {
        match vm.kind {
            ObjectKind::VmGroup => return self.load_group(vm).await,
            ObjectKind::Vm | ObjectKind::Container => {}
            // Where a new machine or an upload goes: nothing there is decided on.
            _ => return Ok(()),
        }
        let now = Instant::now();
        let read = |app: &AppState| {
            let read = app.vm(vm).and_then(|v| v.permissions.as_ref());
            read.is_some_and(|c| now.saturating_duration_since(c.at) < PERMISSIONS_FRESH)
        };
        if read(&self.app()) {
            return Ok(());
        }
        let load = Command::Load(vm.clone(), Facet::Permissions);
        self.on_ui(move |s, _| s.dispatch(load)).await?;
        let say = |_: &AppState| "Reading what may be done to the machine".to_owned();
        self.wait(PERMISSIONS_WAIT, read, say).await.map(drop)
    }

    /// Reads `group`'s details, its machines and what may be done to it among them, unless
    /// they're fresh, as its view in the window does; then waits for them. A read that fails
    /// or takes too long leaves them as they were.
    pub(super) async fn load_group(&self, group: &ObjectRef) -> Result<(), ToolError> {
        let g = group.clone();
        let asked_at = (self.on_ui(move |s, _| {
            s.dispatch(Command::LoadGroup(g));
            super::read::revision(s)
        }))
        .await?;
        let read = |app: &AppState| {
            let read = |v: &baud_engine::GroupView| !v.loading() && v.detail.is_some();
            app.revision >= asked_at && app.group(group).is_some_and(read)
        };
        let say = |_: &AppState| "Reading the group".to_owned();
        self.wait(PERMISSIONS_WAIT, read, say).await.map(drop)
    }
}

/// Whether `now` is another machine than the one `then` saw: removed since, found again under
/// its id, or made again there by the platform. For a group, whether its machines changed.
fn replaced(then: Seen, now: Seen) -> bool {
    let other = |a: Option<u64>, b: Option<u64>| a.is_some() && b.is_some() && a != b;
    (then.record.is_some() && then.record != now.record) || other(then.identity, now.identity)
}

/// What an agent gets when the owner stops its call.
pub const STOPPED: &str = "The owner stopped this call.";

/// The check that settled `d`: the strictest, the call's own key first.
fn strictest(d: &Decision) -> &Check {
    let check = (d.checks.iter().rev()).max_by_key(|c| c.value);
    check.expect("a decision checks the call's key")
}

/// Why `d` asks, when a rule made it: "A rule on agentbox asks first." An ask that follows
/// the mode says nothing, as Permissions shows the mode.
pub fn why(d: &Decision, conn: &str) -> Option<String> {
    let mut clauses = Vec::new();
    let by_rule = |c: &&Check| c.value == Value::Ask && matches!(c.source, Source::Rule(_));
    for c in d.checks.iter().filter(by_rule) {
        let clause = setting(c, conn);
        if !clauses.contains(&clause) {
            clauses.push(clause);
        }
    }
    (!clauses.is_empty()).then(|| capital(format!("{}.", clauses.join(" and "))))
}

/// `clause` as a sentence starts: "a rule …" reads "A rule …".
pub fn capital(mut clause: String) -> String {
    if let Some(first) = clause.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    clause
}

/// The setting behind `c`, as a clause: "Demo lab's mode is Read only", "a rule on agentbox
/// asks first".
pub fn setting(c: &Check, conn: &str) -> String {
    let does = match c.value {
        Value::Allow => "allows it",
        Value::Ask => "asks first",
        Value::Deny => "blocks it",
    };
    match &c.source {
        Source::Rule(Scope::All) => format!("a rule everywhere {does}"),
        Source::Rule(Scope::Connection(_)) => format!("a rule on {conn} {does}"),
        Source::Rule(Scope::Machine { name, .. }) => format!("a rule on {name} {does}"),
        Source::Connection(mode) => format!("{conn}'s mode is {}", mode_label(*mode)),
        Source::Global(mode) => format!("the mode everywhere is {}", mode_label(*mode)),
        Source::Yolo => "YOLO is on".into(),
        Source::Answer => "you approved it".into(),
    }
}

/// Where a setting came from, in a few words: "Approve most (everywhere)", "Lab VCD rule".
pub fn source_label(source: &Source, conn: &str) -> String {
    match source {
        Source::Rule(Scope::All) => "Everywhere rule".into(),
        Source::Rule(Scope::Connection(_)) => format!("{conn} rule"),
        Source::Rule(Scope::Machine { name, .. }) => format!("{name} rule"),
        Source::Connection(mode) => format!("{} ({conn})", mode_label(*mode)),
        Source::Global(mode) => format!("{} (everywhere)", mode_label(*mode)),
        Source::Yolo => "YOLO".into(),
        Source::Answer => "Your answer".into(),
    }
}

/// A mode's name in the window.
pub fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::ReadOnly => "Read only",
        Mode::Ask => "Ask every time",
        Mode::ApproveMost => "Approve most",
        Mode::Full => "Full access",
    }
}

/// The title of a permitted call that acts. It is the call's action, except that a console
/// call shows what it did ("Look at the screen"), which says more than its permission ("See and
/// use the console").
pub fn act_label(key: Key, tool: &str) -> &'static str {
    match key {
        Key::Console => super::calls::title(tool),
        _ => key_label(key),
    }
}

/// What a key lets an agent do, in the app's words.
pub fn key_label(key: Key) -> &'static str {
    use baud_core::PowerOp;
    match key {
        Key::Power(PowerOp::Off) => "Hard power off",
        Key::Power(PowerOp::Reset) => "Hard reset",
        Key::Power(op) => op.label(),
        Key::SnapshotCreate => "Take a snapshot",
        Key::SnapshotRevert => "Revert to a snapshot",
        Key::SnapshotDelete => "Delete a snapshot",
        Key::Reconfigure => "Change hardware",
        Key::EditBoot => "Change boot options",
        Key::BootIntoSetup => "Power on into firmware setup",
        Key::EditNotes => "Edit notes",
        Key::Network => "Change network adapters",
        Key::InsertMedia => "Insert an ISO",
        Key::EjectMedia => "Eject an ISO",
        Key::InstallGuestTools => "Install VMware Tools",
        Key::Rename => "Rename",
        Key::RenewLease => "Renew the lease",
        Key::EditLease => "Change lease lengths",
        Key::DiscardSuspended => "Discard the suspended state",
        Key::ChangeOwner => "Change the owner",
        Key::Delete => "Delete",
        Key::CreateVm => "Create a machine",
        Key::CancelTransfer => "Cancel an upload or new machine",
        Key::UploadLocal => "Read a file on this computer",
        Key::Console => "See and use the console",
        Key::Others => "Act on someone else's machine",
    }
}

#[cfg(test)]
mod tests;
