//! The call log: every agent call since launch, as the Agents window's Calls tab shows it, and
//! the owner's Stop for a running one. Each call also writes one line to baud's log folder: its
//! tool, its machine, how it was permitted and how it ended, never its arguments. Screenshots
//! stay in memory only.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use baud_core::ObjectRef;
use baud_core::tuning::{LOG_CALLS, LOG_SHOTS, LOG_TEXT_CHARS};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use super::policy::Machine;

/// A screenshot as the PNG the agent got, shared by the calls that show it.
pub type Png = Arc<[u8]>;

/// Where a call stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    /// Its ask waits for the owner, or it returned `waiting_for_owner` and the owner hasn't
    /// answered yet.
    Waiting,
    Done,
    Failed,
    /// The owner's settings refused it.
    Blocked,
    /// The owner answered Deny.
    Denied,
    /// The owner stopped it, or the agent or the server went away.
    Stopped,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Running => "Running",
            Status::Waiting => "Waiting for you",
            Status::Done => "Done",
            Status::Failed => "Failed",
            Status::Blocked => "Blocked",
            Status::Denied => "Denied",
            Status::Stopped => "Stopped",
        }
    }
}

/// One call, as Calls shows it.
#[derive(Clone, Debug)]
pub struct Call {
    pub id: u64,
    pub at: SystemTime,
    /// What the client calls itself, cut to 80 characters.
    pub client: String,
    pub tool: String,
    /// What the call does, in the app's words: its tool's [`title`], and once it acts on a
    /// machine, the action and the machine ("Hard power off · ubuntu-22").
    pub action: String,
    /// Its machine's id for agents, for the log line.
    pub machine: Option<String>,
    /// The call as the policy decides it, once it named what it acts on: what Calls' Allow ▾
    /// and Block ▾ write rules for.
    pub on: Option<super::policy::Call>,
    /// The arguments as formatted JSON, with typed text masked.
    pub params: String,
    pub status: Status,
    /// How it was permitted, or why it wasn't.
    pub permitted: Option<String>,
    /// The ask it left for the agent's next call, when it returned `waiting_for_owner`.
    pub ask: Option<String>,
    /// What the agent got back.
    pub result: Option<String>,
    /// The screenshot it returned.
    pub screenshot: Option<Png>,
    /// For `console_act`: the screenshot of that console this server returned last before the
    /// batch's first action.
    pub before: Option<Png>,
    pub took: Option<Duration>,
    started: Instant,
    stop: CancellationToken,
    stopped_by_owner: bool,
}

/// The calls since launch, newest last.
pub struct Calls {
    list: Mutex<VecDeque<Call>>,
    next: AtomicU64,
    /// Tells the window to draw again.
    on_change: Box<dyn Fn() + Send + Sync>,
}

impl Calls {
    pub fn new(on_change: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            list: Mutex::new(VecDeque::new()),
            next: AtomicU64::new(1),
            on_change: Box::new(on_change),
        }
    }

    fn list_mut(&self) -> MutexGuard<'_, VecDeque<Call>> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The calls, newest last.
    pub fn list(&self) -> Vec<Call> {
        self.list_mut().iter().cloned().collect()
    }

    /// Whether a call is running, past its permission check.
    pub fn running(&self) -> bool {
        self.list_mut().iter().any(|c| c.status == Status::Running)
    }

    /// Records a call as it starts. `cancelled` is its cancellation: the client's, or the
    /// server's stop; [`Calls::stop`] cancels the token it returns as well.
    pub fn start(
        self: &Arc<Self>,
        tool: &str,
        args: Option<&Map<String, Value>>,
        client: &str,
        cancelled: &CancellationToken,
    ) -> Handle {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut args = Value::Object(args.cloned().unwrap_or_default());
        let args_text = args.to_string();
        mask(&mut args);
        // A tool name is the agent's own text too, until the router refuses one it made up.
        let (tool, client) = (super::asks::plain(tool), super::asks::plain(client));
        let stop = cancelled.child_token();
        let call = Call {
            id,
            at: SystemTime::now(),
            client: client.clone(),
            tool: tool.clone(),
            action: title(&tool).into(),
            machine: None,
            on: None,
            params: cut(&serde_json::to_string_pretty(&args).unwrap_or_default()),
            status: Status::Running,
            permitted: None,
            ask: None,
            result: None,
            screenshot: None,
            before: None,
            took: None,
            started: Instant::now(),
            stop: stop.clone(),
            stopped_by_owner: false,
        };
        let mut list = self.list_mut();
        if list.len() == LOG_CALLS {
            list.pop_front();
        }
        list.push_back(call);
        drop(list);
        (self.on_change)();
        Handle {
            id,
            calls: self.clone(),
            stop,
            tool: tool.into(),
            args: args_text.into(),
            client: client.into(),
        }
    }

    /// The owner answered ask `id`: the calls that returned `waiting_for_owner` for it wait no
    /// more, and show `status`. The agent's next call gets the answer, in a row of its own.
    pub fn answered(&self, id: &str, status: Status) {
        let waited = |c: &&mut Call| c.status == Status::Waiting && c.ask.as_deref() == Some(id);
        for c in self.list_mut().iter_mut().filter(waited) {
            c.status = status;
        }
        (self.on_change)();
    }

    /// Changes call `id`, if it's still kept.
    fn change(&self, id: u64, f: impl FnOnce(&mut Call)) {
        if let Some(c) = self.list_mut().iter_mut().find(|c| c.id == id) {
            f(c);
        }
        (self.on_change)();
    }

    /// The owner's Stop: the running call ends, and the agent gets "The owner stopped this
    /// call." Its ask, if it waits on one, is withdrawn with it.
    pub fn stop(&self, id: u64) {
        let mut list = self.list_mut();
        if let Some(c) = list.iter_mut().find(|c| c.id == id && c.took.is_none()) {
            c.stopped_by_owner = true;
            c.stop.cancel();
        }
    }

    /// Stops every running call: the owner's Stop all, or the server stopping.
    pub fn stop_all(&self, by_owner: bool) {
        for c in self.list_mut().iter_mut().filter(|c| c.took.is_none()) {
            c.stopped_by_owner |= by_owner;
            c.stop.cancel();
        }
    }

    /// The last `n` calls on machine `vm`, newest first.
    pub fn last_on(&self, vm: &ObjectRef, n: usize) -> Vec<Call> {
        let list = self.list_mut();
        let on = |c: &&Call| c.vm().is_some_and(|m| m.r#ref == *vm);
        list.iter().rev().filter(on).take(n).cloned().collect()
    }

    /// Call `id`'s screenshots: the one before, then the one it returned.
    pub fn shots(&self, id: u64) -> [Option<Png>; 2] {
        let list = self.list_mut();
        let c = list.iter().find(|c| c.id == id);
        c.map(|c| [c.before.clone(), c.screenshot.clone()])
            .unwrap_or_default()
    }

    /// Changes call `id`'s screenshots, then drops those of calls older than the [`LOG_SHOTS`]
    /// newest that hold one.
    fn keep(&self, id: u64, f: impl FnOnce(&mut Call)) {
        let mut list = self.list_mut();
        if let Some(c) = list.iter_mut().find(|c| c.id == id) {
            f(c);
        }
        let holding = |c: &&mut Call| c.screenshot.is_some() || c.before.is_some();
        for c in list.iter_mut().rev().filter(holding).skip(LOG_SHOTS) {
            (c.screenshot, c.before) = (None, None);
        }
        drop(list);
        (self.on_change)();
    }

    /// Forgets the calls that ended.
    pub fn clear(&self) {
        self.list_mut().retain(|c| c.took.is_none());
        (self.on_change)();
    }
}

/// A running call's entry in the log, for its tool and permission check to fill in.
#[derive(Clone)]
pub struct Handle {
    pub id: u64,
    calls: Arc<Calls>,
    /// Cancelled by the owner's Stop, and with the call's own cancellation.
    pub stop: CancellationToken,
    pub tool: Arc<str>,
    /// The arguments as given, compact with their keys sorted: the same call reads the same.
    pub args: Arc<str>,
    pub client: Arc<str>,
}

impl Handle {
    /// Whether the owner stopped it, rather than the agent or the server.
    pub fn stopped_by_owner(&self) -> bool {
        self.read(|c| c.stopped_by_owner).unwrap_or(false)
    }

    /// Whether it ends telling the agent to call again for the owner's answer, even if the
    /// owner gave it since.
    pub fn waiting_for_owner(&self) -> bool {
        self.read(|c| c.ask.is_some()) == Some(true)
    }

    fn read<T>(&self, f: impl FnOnce(&Call) -> T) -> Option<T> {
        self.calls
            .list_mut()
            .iter()
            .find(|c| c.id == self.id)
            .map(f)
    }

    /// The machine it acts on: what it does, in the app's words, its id for agents, and the
    /// call as the policy decides it.
    pub fn acts_on(&self, action: String, machine: String, on: &super::policy::Call) {
        self.calls.change(self.id, |c| {
            c.action = action;
            c.machine = Some(machine);
            c.on = Some(on.clone());
        });
    }

    /// A read names the machine or group it reads, as an action does: "Read details ·
    /// agentbox".
    pub fn reads(&self, name: &str) {
        self.calls
            .change(self.id, |c| c.action = format!("{} · {name}", c.action));
    }

    /// How it was permitted, or why not, where it stands now, and the ask it waits on.
    pub fn permitted(&self, how: String, status: Status, ask: Option<String>) {
        self.calls.change(self.id, |c| {
            c.permitted = Some(how);
            c.status = status;
            c.ask = ask;
        });
    }

    /// Keeps the screenshot the agent got, as it got it, for Calls to show.
    pub fn returned(&self, png: Png) {
        self.calls.keep(self.id, |c| c.screenshot = Some(png));
    }

    /// For `console_act`, before its first action: keeps the last screenshot this server
    /// returned of the machine the call acts on, while Calls still holds it, and never one of
    /// a machine made before it under its id. It takes no new one.
    pub fn before(&self) {
        let list = self.calls.list_mut();
        let Some(vm) = list.iter().find(|c| c.id == self.id).and_then(Call::vm) else {
            return;
        };
        let same = |m: &Machine| (&m.r#ref, m.identity) == (&vm.r#ref, vm.identity);
        let earlier = list.iter().rev().filter(|c| c.id != self.id);
        let last = earlier
            .filter(|c| c.vm().is_some_and(same))
            .find_map(|c| c.screenshot.clone());
        drop(list);
        if let Some(png) = last {
            self.calls.keep(self.id, |c| c.before = Some(png));
        }
    }

    /// The call's end, for whoever runs it: [`Ending::end`] records what the agent got, and a
    /// call dropped before that went away with its client or the server.
    pub fn ending(&self) -> Ending {
        Ending(Some(self.clone()))
    }

    fn finish(&self, result: &str, status: Status) {
        let mut line = String::new();
        self.calls.change(self.id, |c| {
            c.took = Some(c.started.elapsed());
            c.result = Some(cut(result));
            // A refusal or a wait the permission check recorded stays.
            if c.status == Status::Running || status == Status::Stopped {
                c.status = status;
            }
            line = c.log_line();
        });
        tracing::info!("{line}");
    }
}

impl Call {
    /// The machine it acts on.
    fn vm(&self) -> Option<&Machine> {
        self.on.as_ref()?.machine.as_ref()
    }

    /// Its line in baud's log folder: the tool, the machine, how it was permitted and how it
    /// ended, never its arguments.
    fn log_line(&self) -> String {
        format!(
            "agent call {} on {}: {}; {}",
            self.tool,
            self.machine.as_deref().unwrap_or("-"),
            self.permitted.as_deref().unwrap_or("not checked"),
            self.status.label().to_lowercase(),
        )
    }
}

/// See [`Handle::ending`].
pub struct Ending(Option<Handle>);

impl Ending {
    /// The call returned `result` to the agent, an error or not.
    pub fn end(mut self, result: &str, error: bool) {
        let Some(call) = self.0.take() else { return };
        let status = match (error, call.stop.is_cancelled()) {
            (false, _) => Status::Done,
            (true, true) => Status::Stopped,
            (true, false) => Status::Failed,
        };
        call.finish(result, status);
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        if let Some(call) = self.0.take() {
            call.finish("The call was cancelled.", Status::Stopped);
        }
    }
}

/// What a call to `tool` does, in the app's words, as Calls titles it. Once an acting tool
/// names its action ([`Handle::acts_on`]), that action becomes the title. Until then, or if the
/// call fails first, the title says what the tool is for. A console tool keeps this title
/// ([`super::permit::act_label`]).
pub fn title(tool: &str) -> &'static str {
    match tool {
        "connection_list" => "List connections",
        "connection_refresh" => "Refresh machines",
        "vm_list" => "List machines",
        "vm_get" | "group_get" => "Read details",
        "wait_for" => "Wait for a change",
        "iso_list" => "List ISOs",
        "activity_list" => "List activity",
        "activity_cancel" => "Cancel an upload or new machine",
        "vm_create_options" => "Read new machine options",
        "console_screenshot" => "Look at the screen",
        "console_act" => "Use the console",
        "console_close" => "Close the console",
        "vm_power" => "Change power",
        "vm_delete" => "Delete",
        "vm_create" => "Create a machine",
        "iso_upload" => "Upload an ISO",
        "vm_media" => "Insert or eject an ISO",
        "group_change" => "Change a group",
        "vm_snapshot" => "Change snapshots",
        "vm_set_hardware" => "Change hardware",
        "vm_set_boot" => "Change boot options",
        "vm_set_notes" => "Edit notes",
        "vm_nic" => "Change network adapters",
        // A tool the agent made up, which the server refuses.
        _ => "Unknown action",
    }
}

/// `text` up to [`LOG_TEXT_CHARS`] characters, marked where it was cut.
fn cut(text: &str) -> String {
    let mut kept: String = text.chars().take(LOG_TEXT_CHARS).collect();
    if kept.len() < text.len() {
        kept.push_str("\n… (cut here)");
    }
    kept
}

/// Masks typed text and an appliance's property values, either of which may be a password: a
/// `text` reads "•••• (12 characters)", a property "••••". A key's name and the modifiers of a
/// click or scroll stay, so the owner sees what was pressed.
fn mask(v: &mut Value) {
    match v {
        Value::Object(o) => {
            let action = o.get("action").and_then(Value::as_str).unwrap_or_default();
            let pressed = action == "key" || action == "scroll" || action.contains("click");
            for (key, v) in o.iter_mut() {
                match v {
                    Value::String(text) if key == "text" && !pressed => {
                        *v = format!("•••• ({} characters)", text.chars().count()).into();
                    }
                    Value::Object(set) if key == "properties" => {
                        set.values_mut().for_each(|v| *v = "••••".into());
                    }
                    v => mask(v),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(mask),
        _ => {}
    }
}

#[cfg(test)]
mod tests;
