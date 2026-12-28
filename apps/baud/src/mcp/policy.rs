//! What agents may do: the action keys and their classes, the owner's modes and rules, and
//! [`decide`], the one place a call is allowed, asked about or refused. A tool maps its call to
//! one [`Key`], says whether it touches someone else's machine ([`others_affected`]) and does
//! what `decide` says; nothing else checks permissions.
//!
//! The rules, the mode everywhere and each connection's mode are saved in the connections
//! file (`config::mcp`). YOLO and timed console access live in memory only.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use baud_core::{ConnectionId, ObjectKind, ObjectRef, PlatformKind, PowerOp};
use baud_engine::{AppState, Cached};

/// What an action risks, which is what a mode goes by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Write,
    /// Loses something that can't be got back, or reads a file on this computer.
    Dangerous,
    /// Seeing and using a machine's console.
    Console,
    /// Someone else's machine, checked on top of the call's own key.
    Others,
}

/// One thing an agent may be allowed to do: the app's own `baud_core::Action`s that agents can
/// reach, four that only agents need, and `others`. A key's class never depends on the call's
/// parameters, and the same key covers a machine and a group. Reading needs no key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// One key per operation: `power_off` is a hard power off, `power_shutdown` the guest's.
    Power(PowerOp),
    SnapshotCreate,
    SnapshotRevert,
    SnapshotDelete,
    Reconfigure,
    EditBoot,
    BootIntoSetup,
    EditNotes,
    /// Adding, changing or removing a network adapter.
    Network,
    InsertMedia,
    EjectMedia,
    InstallGuestTools,
    Rename,
    RenewLease,
    EditLease,
    DiscardSuspended,
    ChangeOwner,
    Delete,
    /// A new machine from the server's own media.
    CreateVm,
    /// Canceling an upload or new machine the agent didn't start itself.
    CancelTransfer,
    /// Any read of a file on this computer: an upload, or a new machine from a local file.
    UploadLocal,
    /// Seeing and using a machine's console.
    Console,
    /// Someone else's machine ([`others_affected`]).
    Others,
}

impl Key {
    /// Every key, in the order the Permissions tab lists them.
    pub const ALL: [Key; 29] = [
        Key::Power(PowerOp::On),
        Key::BootIntoSetup,
        Key::Power(PowerOp::Shutdown),
        Key::Power(PowerOp::Reboot),
        Key::Power(PowerOp::Suspend),
        Key::Power(PowerOp::Resume),
        Key::Power(PowerOp::Off),
        Key::Power(PowerOp::Reset),
        Key::SnapshotCreate,
        Key::SnapshotRevert,
        Key::SnapshotDelete,
        Key::Reconfigure,
        Key::EditBoot,
        Key::EditNotes,
        Key::Network,
        Key::InsertMedia,
        Key::EjectMedia,
        Key::InstallGuestTools,
        Key::Rename,
        Key::RenewLease,
        Key::EditLease,
        Key::DiscardSuspended,
        Key::ChangeOwner,
        Key::Delete,
        Key::CreateVm,
        Key::CancelTransfer,
        Key::UploadLocal,
        Key::Console,
        Key::Others,
    ];

    /// What the connections file calls it. Saved rules depend on it: never rename one.
    pub fn name(self) -> &'static str {
        match self {
            Key::Power(op) => match op {
                PowerOp::On => "power_on",
                PowerOp::Shutdown => "power_shutdown",
                PowerOp::Reboot => "power_reboot",
                PowerOp::Suspend => "power_suspend",
                PowerOp::Resume => "power_resume",
                PowerOp::Off => "power_off",
                PowerOp::Reset => "power_reset",
            },
            Key::SnapshotCreate => "snapshot_create",
            Key::SnapshotRevert => "snapshot_revert",
            Key::SnapshotDelete => "snapshot_delete",
            Key::Reconfigure => "reconfigure",
            Key::EditBoot => "edit_boot",
            Key::BootIntoSetup => "boot_into_setup",
            Key::EditNotes => "edit_notes",
            Key::Network => "network",
            Key::InsertMedia => "insert_media",
            Key::EjectMedia => "eject_media",
            Key::InstallGuestTools => "install_guest_tools",
            Key::Rename => "rename",
            Key::RenewLease => "renew_lease",
            Key::EditLease => "edit_lease",
            Key::DiscardSuspended => "discard_suspended",
            Key::ChangeOwner => "change_owner",
            Key::Delete => "delete",
            Key::CreateVm => "create_vm",
            Key::CancelTransfer => "cancel_transfer",
            Key::UploadLocal => "upload_local",
            Key::Console => "console",
            Key::Others => "others",
        }
    }

    /// The key the file calls `name`.
    pub fn named(name: &str) -> Option<Key> {
        Key::ALL.into_iter().find(|k| k.name() == name)
    }

    /// Fixed per key. Dangerous loses data, a guest's unsaved state, a vApp that was yours or
    /// a lease's time, or reads a local file.
    pub fn class(self) -> Class {
        match self {
            Key::Power(PowerOp::Off | PowerOp::Reset)
            | Key::SnapshotRevert
            | Key::SnapshotDelete
            | Key::Delete
            | Key::DiscardSuspended
            | Key::EditLease
            | Key::ChangeOwner
            | Key::CancelTransfer
            | Key::UploadLocal => Class::Dangerous,
            Key::Console => Class::Console,
            Key::Others => Class::Others,
            _ => Class::Write,
        }
    }
}

/// What a rule or a mode does with a key, ordered as two combine: the stricter wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Value {
    Allow,
    Ask,
    Deny,
}

impl Value {
    pub const ALL: [Value; 3] = [Value::Allow, Value::Ask, Value::Deny];

    /// What the connections file calls it.
    pub fn name(self) -> &'static str {
        match self {
            Value::Allow => "allow",
            Value::Ask => "ask",
            Value::Deny => "deny",
        }
    }

    pub fn named(name: &str) -> Option<Value> {
        Value::ALL.into_iter().find(|v| v.name() == name)
    }
}

/// The defaults that apply where no rule does, set everywhere and per connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    ReadOnly,
    /// Ask every time: the first mode.
    #[default]
    Ask,
    ApproveMost,
    Full,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::ReadOnly, Mode::Ask, Mode::ApproveMost, Mode::Full];

    /// What the connections file calls it.
    pub fn name(self) -> &'static str {
        match self {
            Mode::ReadOnly => "read-only",
            Mode::Ask => "ask",
            Mode::ApproveMost => "approve-most",
            Mode::Full => "full",
        }
    }

    pub fn named(name: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.name() == name)
    }

    /// What the mode does with a key of `class` that no rule covers. Full access includes
    /// consoles, which a lab wants, but someone else's machines still ask.
    pub fn default_for(self, class: Class) -> Value {
        match (self, class) {
            (Mode::ReadOnly, _) => Value::Deny,
            (Mode::ApproveMost, Class::Write) => Value::Allow,
            (Mode::Full, Class::Write | Class::Dangerous | Class::Console) => Value::Allow,
            (Mode::Ask | Mode::ApproveMost | Mode::Full, _) => Value::Ask,
        }
    }
}

/// Where a rule applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    All,
    Connection(ConnectionId),
    /// One machine or group. Where the platform hands ids out again (Proxmox) `identity` is
    /// its `ActionSet::identity`, so the rule ends with the machine; `name` is only shown.
    Machine {
        vm: ObjectRef,
        identity: Option<u64>,
        name: String,
    },
}

impl Scope {
    /// Whether `other` is the same place, whatever its name and identity.
    pub fn is(&self, other: &Scope) -> bool {
        match (self, other) {
            (Scope::All, Scope::All) => true,
            (Scope::Connection(a), Scope::Connection(b)) => a == b,
            (Scope::Machine { vm: a, .. }, Scope::Machine { vm: b, .. }) => a == b,
            _ => false,
        }
    }

    /// Closer scopes win: a machine's rule, then its connection's, then everywhere's.
    fn distance(&self) -> u8 {
        match self {
            Scope::Machine { .. } => 0,
            Scope::Connection(_) => 1,
            Scope::All => 2,
        }
    }
}

/// One key at one scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub key: Key,
    pub value: Value,
    pub scope: Scope,
    /// When timed console access ("30 minutes") ends. Such a rule is never saved.
    pub until: Option<Instant>,
}

impl Rule {
    /// Whether it holds where it names, as `app` knows that now and as [`decide`] sees it: a
    /// machine's rule not for another machine made since under the id, and while the machine's
    /// identity can't be read, only one that asks or blocks. Until its permissions are read, it
    /// shows as it is.
    pub fn holds(&self, app: &AppState) -> bool {
        match &self.scope {
            Scope::Machine { vm, identity, .. } => {
                !self.unsure(*identity, Machine::reuses_ids(app, vm.conn))
                    && Machine::read(app, vm).is_none_or(|now| self.reaches(*identity, now))
            }
            _ => true,
        }
    }

    /// Whether this rule, made for the machine whose identity was `made_for`, holds for one read
    /// as `now`. While that can't be read, a rule that allows doesn't: it may be another
    /// machine. One that asks or blocks does: it may be the same.
    fn reaches(&self, made_for: Option<u64>, now: Option<u64>) -> bool {
        same(made_for, now) || now.is_none() && self.value != Value::Allow
    }

    /// Whether it allows without naming which machine, where the platform gives ids out again
    /// (`reuses_ids`): written by hand, it would allow the id's next machine too, so it never
    /// holds. One that asks or blocks does.
    fn unsure(&self, made_for: Option<u64>, reuses_ids: bool) -> bool {
        reuses_ids && made_for.is_none() && self.value == Value::Allow
    }
}

/// Whether a rule made for the machine whose identity was `made_for` holds for one read as
/// `now`: not for another made since under the id, nor while its identity can't be read.
fn same(made_for: Option<u64>, now: Option<u64>) -> bool {
    made_for.is_none() || made_for == now
}

/// The machine or group a call acts on, as the tool found it before any ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub r#ref: ObjectRef,
    /// On one line and cut at 80 characters, as an ask shows it: an agent may have named it.
    pub name: String,
    /// `ActionSet::identity` as read now.
    pub identity: Option<u64>,
    /// Its platform hands a deleted machine's id to the next one (Proxmox).
    pub reuses_ids: bool,
}

impl Machine {
    /// `vm`, a machine or a group, as `app` knows it now.
    pub fn of(app: &AppState, vm: &ObjectRef) -> Machine {
        let group = app.group_detail(vm).and_then(Cached::ok);
        let name = (app.row(vm).map(|r| &r.vm.name))
            .or(group.map(|g| &g.name))
            .map_or_else(|| vm.id.to_string(), |n| super::asks::plain(n));
        Machine {
            r#ref: vm.clone(),
            name,
            identity: Machine::read(app, vm).flatten(),
            reuses_ids: Machine::reuses_ids(app, vm.conn),
        }
    }

    /// Whether `conn`'s platform hands a deleted machine's id to the next one.
    fn reuses_ids(app: &AppState, conn: ConnectionId) -> bool {
        (app.connection(conn)).is_some_and(|c| c.kind == PlatformKind::Proxmox)
    }

    /// `vm`'s identity as read with its permissions, or `None` before they are read.
    fn read(app: &AppState, vm: &ObjectRef) -> Option<Option<u64>> {
        let group = app.group_detail(vm).and_then(Cached::ok);
        let actions = app.actions(vm).or(group.map(|g| &g.actions));
        actions.map(|a| a.identity)
    }

    /// The scope of a rule for this machine alone, or `None` where such a rule couldn't tell
    /// it from a machine made later under the same id: then there is no "this VM".
    pub fn scope(&self) -> Option<Scope> {
        (!self.reuses_ids || self.identity.is_some()).then(|| Scope::Machine {
            vm: self.r#ref.clone(),
            identity: self.identity,
            name: self.name.clone(),
        })
    }
}

/// One call, as [`decide`] sees it.
#[derive(Clone, Debug)]
pub struct Call {
    pub key: Key,
    pub conn: ConnectionId,
    /// `None` for a call on a connection, such as an upload. A new machine has the vApp it
    /// goes into, if any: that vApp's rules hold for it, though not its machines'.
    pub machine: Option<Machine>,
    /// It reads a file on this computer besides doing its key's work, as a new machine from a
    /// local file does: `upload_local` is decided too, as `others` is.
    pub local: bool,
    /// It touches someone else's machine ([`others_affected`]).
    pub others_affected: bool,
    /// For a group, its machines, and for the last machine of a vApp that goes with it, the
    /// vApp: each one's own rule for the key holds too.
    pub members: Vec<Machine>,
    /// The keys the owner approved for this call alone, from its ask (`asks::Outcome`).
    pub approved: Vec<Key>,
}

impl Call {
    /// `key` on `target` as `app` knows it now, with the keys the owner approved for this call
    /// alone: how every call is put to [`decide`], whether a tool acts or `vm_get` only shows
    /// what would happen.
    pub fn on(app: &AppState, key: Key, target: Target, approved: Vec<Key>) -> Self {
        let members = match target {
            Target::Group(group) => members(app, group)
                .iter()
                .map(|m| Machine::of(app, m))
                .collect(),
            // Its vApp goes with the last machine in it, so the vApp's own rules hold too.
            Target::Vm(vm) if key == Key::Delete => (app.deleted_group(vm).into_iter())
                .map(|g| Machine {
                    name: super::asks::plain(&g.name),
                    ..Machine::of(app, &g.r#ref)
                })
                .collect(),
            Target::Vm(_) | Target::Into(_) => Vec::new(),
        };
        let (Target::Vm(on) | Target::Group(on) | Target::Into(on)) = target;
        // A new machine has no rules yet, but the vApp it goes into may: they hold for it. A
        // place or a store has none.
        let place = matches!(target, Target::Into(at) if at.kind != ObjectKind::VmGroup);
        Self {
            key,
            conn: on.conn,
            machine: (!place).then(|| Machine::of(app, on)),
            local: false,
            others_affected: others_affected(app, target),
            members,
            approved,
        }
    }
}

/// Where a key's value came from, for the call log and the errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Rule(Scope),
    /// The connection's own mode.
    Connection(Mode),
    /// The mode everywhere.
    Global(Mode),
    Yolo,
    /// The owner approved this call.
    Answer,
}

/// One key of a call and what it got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub key: Key,
    pub value: Value,
    pub source: Source,
}

/// What [`decide`] found: the call's key, then `upload_local` when it reads a local file too,
/// then `others` when someone else's machine is touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub checks: Vec<Check>,
}

impl Decision {
    /// Run, ask or refuse: the stricter of the checks.
    pub fn value(&self) -> Value {
        self.checks
            .iter()
            .map(|c| c.value)
            .max()
            .unwrap_or(Value::Allow)
    }

    /// The keys an ask is about.
    pub fn asking(&self) -> Vec<Key> {
        let asks = self.checks.iter().filter(|c| c.value == Value::Ask);
        asks.map(|c| c.key).collect()
    }
}

/// Writes the settings; run it off the UI thread. A failure means the change holds until baud
/// quits but wasn't saved.
pub type Save = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// What baud changed since its last save, which is all the next one writes: what the owner changed in the
/// file by hand meanwhile stays.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Touched {
    pub mode: bool,
    pub connection_modes: HashSet<ConnectionId>,
    pub rules: Vec<(Key, Scope)>,
}

impl Touched {
    pub fn rule(&self, key: Key, scope: &Scope) -> bool {
        self.rules.iter().any(|(k, s)| *k == key && s.is(scope))
    }

    fn touch(&mut self, key: Key, scope: &Scope) {
        if !self.rule(key, scope) {
            self.rules.push((key, scope.clone()));
        }
    }
}

/// The owner's settings for agents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// The mode everywhere, as saved.
    pub mode: Mode,
    /// Full access everywhere, other people's machines included, until baud quits. Rules still
    /// beat it. Never saved.
    pub yolo: bool,
    /// The connections that have a mode of their own.
    pub connection_modes: HashMap<ConnectionId, Mode>,
    /// At most one per key and scope, and a timed one over it, listed first.
    pub rules: Vec<Rule>,
    pub touched: Touched,
    /// The file they're saved to; `None` saves nothing (headless runs).
    pub file: Option<PathBuf>,
}

impl Policy {
    pub fn set_mode(&mut self, mode: Mode) -> Save {
        self.mode = mode;
        self.touched.mode = true;
        self.save()
    }

    /// Gives `conn` a mode of its own, or with `None` has it follow the mode everywhere.
    pub fn set_connection_mode(&mut self, conn: ConnectionId, mode: Option<Mode>) -> Save {
        self.touched.connection_modes.insert(conn);
        match mode {
            Some(mode) => _ = self.connection_modes.insert(conn, mode),
            None => _ = self.connection_modes.remove(&conn),
        }
        self.save()
    }

    /// Sets `key` at `scope`, or clears it with `None`, replacing what was set there before,
    /// timed console access included.
    pub fn set_rule(&mut self, key: Key, scope: Scope, value: Option<Value>) -> Save {
        self.put(key, scope, value, None);
        self.save()
    }

    /// Console access to `machine` until `until`; never saved. It takes the place of an Always,
    /// which the write drops, and a rule that asks or blocks holds again after it. `None`, and
    /// nothing changes, where no rule can name the machine ([`Machine::scope`]).
    pub fn grant_console(&mut self, machine: &Machine, until: Instant) -> Option<Save> {
        let scope = machine.scope()?;
        let always = |r: &Rule| r.until.is_none() && r.value == Value::Allow;
        if (self.rules.iter()).any(|r| r.key == Key::Console && r.scope.is(&scope) && always(r)) {
            self.put(Key::Console, scope.clone(), None, None);
        }
        self.put(Key::Console, scope, Some(Value::Allow), Some(until));
        Some(self.save())
    }

    /// Ends timed console access to `vm`: its saved rule, if any, holds again.
    pub fn end_grant(&mut self, vm: &ObjectRef) {
        let its = |s: &Scope| matches!(s, Scope::Machine { vm: v, .. } if v == vm);
        self.rules
            .retain(|r| r.until.is_none() || r.key != Key::Console || !its(&r.scope));
    }

    /// [`Policy::set_rule`] without the write, for changes that write once for several.
    pub(crate) fn put(
        &mut self,
        key: Key,
        scope: Scope,
        value: Option<Value>,
        until: Option<Instant>,
    ) {
        let timed = until.is_some();
        self.rules
            .retain(|r| r.key != key || !r.scope.is(&scope) || timed && r.until.is_none());
        if !timed {
            self.touched.touch(key, &scope);
        }
        if let Some(value) = value {
            let rule = Rule {
                key,
                value,
                scope,
                until,
            };
            // Before the saved rule it stands over, where every lookup finds it first.
            let at = if timed { 0 } else { self.rules.len() };
            self.rules.insert(at, rule);
        }
    }

    /// What applies to `key` on `conn` (`None`: no connection, as for a setting everywhere)
    /// where no rule does: YOLO while it's on, else the connection's own mode, else the mode
    /// everywhere.
    pub fn fallback(&self, key: Key, conn: Option<ConnectionId>) -> (Value, Source) {
        let own = conn.and_then(|c| self.connection_modes.get(&c));
        match own {
            _ if self.yolo => (Value::Allow, Source::Yolo),
            Some(&mode) => (mode.default_for(key.class()), Source::Connection(mode)),
            None => (
                self.mode.default_for(key.class()),
                Source::Global(self.mode),
            ),
        }
    }

    /// What applies to `key` at `scope` without a rule there: the closest rule further out,
    /// else [`Policy::fallback`]. The Permissions tab names it as each row's first choice.
    pub fn inherited(&self, key: Key, scope: &Scope) -> (Value, Source) {
        let conn = match scope {
            Scope::All => None,
            Scope::Connection(conn) => Some(*conn),
            Scope::Machine { vm, .. } => Some(vm.conn),
        };
        let outer = |s: &Scope| match s {
            Scope::Connection(c) => Some(*c) == conn && s.distance() > scope.distance(),
            _ => s.distance() > scope.distance(),
        };
        let rules = self
            .rules
            .iter()
            .filter(|r| r.key == key && outer(&r.scope));
        match rules.min_by_key(|r| r.scope.distance()) {
            Some(r) => (r.value, Source::Rule(r.scope.clone())),
            None => self.fallback(key, conn),
        }
    }

    /// Drops a removed connection's mode and rules, its machines' included.
    pub fn forget_connection(&mut self, conn: ConnectionId) -> Save {
        self.connection_modes.remove(&conn);
        self.touched.connection_modes.insert(conn);
        self.forget(|scope| match scope {
            Scope::All => false,
            Scope::Connection(c) => *c == conn,
            Scope::Machine { vm, .. } => vm.conn == conn,
        });
        self.save()
    }

    /// Drops the rules of a machine or group baud deleted.
    pub fn forget_machine(&mut self, vm: &ObjectRef) -> Save {
        self.forget(|scope| matches!(scope, Scope::Machine { vm: v, .. } if v == vm));
        self.save()
    }

    fn forget(&mut self, gone: impl Fn(&Scope) -> bool) {
        for r in self.rules.extract_if(.., |r| gone(&r.scope)) {
            self.touched.touch(r.key, &r.scope);
        }
    }

    /// Writes what baud changed since its last save: the mode, the connections' modes and the rules that
    /// last.
    pub fn save(&self) -> Save {
        match &self.file {
            Some(file) if self.touched != Touched::default() => {
                Box::new(crate::config::mcp::save(file, self))
            }
            _ => Box::new(|| Ok(())),
        }
    }
}

/// Run, ask or refuse `call`. The closest rule for its key wins; with none, the connection's
/// mode decides, else the mode everywhere. A group's machines' own rules for the key hold too,
/// and so does a rule that asks or blocks for a machine whose identity can't be read now, so
/// the strictest wins: a machine's Deny also stops its group's. When the call reads a file
/// on this computer too, `upload_local` is decided the same way, and so is `others` when
/// someone else's machine is touched, its members' rules included; the strictest wins. Timed
/// console access that ran out by `now` ends here. A rule for a machine that was made again
/// under the same id doesn't hold, but stays: `call` may be the older of the two.
pub fn decide(call: &Call, p: &mut Policy, now: Instant) -> Decision {
    let machine = call.machine.as_ref();
    p.rules.retain(|r| r.until.is_none_or(|t| now < t));

    // The owner's answer settles what asked, never a refusal made since.
    let answered = |c: Check| match c.value == Value::Ask && call.approved.contains(&c.key) {
        true => Check {
            value: Value::Allow,
            source: Source::Answer,
            ..c
        },
        false => c,
    };
    let one = |key: Key| {
        let here = |r: &Rule| match &r.scope {
            // A rule made for one machine holds only while that machine's identity is read
            // again: one made since under the id, whose identity can't be read, isn't it.
            Scope::Machine { vm, identity, .. } => machine.is_some_and(|m| {
                m.r#ref == *vm && same(*identity, m.identity) && !r.unsure(*identity, m.reuses_ids)
            }),
            Scope::Connection(conn) => *conn == call.conn,
            Scope::All => true,
        };
        let rules = p.rules.iter().filter(|r| r.key == key && here(r));
        let (value, source) = match rules.min_by_key(|r| r.scope.distance()) {
            Some(r) => (r.value, Source::Rule(r.scope.clone())),
            None => p.fallback(key, Some(call.conn)),
        };
        answered(Check { key, value, source })
    };
    // A group's machines' own rules for the key hold too, the strictest winning, and the call's
    // own machine's while its identity can't be read.
    let strictest = |key: Key| {
        let mut check = one(key);
        for m in call.members.iter().chain(machine) {
            // Here a rule can only make the call stricter.
            let its = |r: &&Rule| {
                r.key == key
                    && matches!(&r.scope, Scope::Machine { vm, identity, .. }
                        if *vm == m.r#ref && r.reaches(*identity, m.identity))
            };
            if let Some(r) = p.rules.iter().find(its) {
                let source = Source::Rule(r.scope.clone());
                let its = answered(Check {
                    key,
                    value: r.value,
                    source,
                });
                if its.value > check.value {
                    check = its;
                }
            }
        }
        check
    };
    let mut checks = vec![strictest(call.key)];
    if call.local {
        checks.push(one(Key::UploadLocal));
    }
    if call.others_affected {
        checks.push(strictest(Key::Others));
    }
    Decision { checks }
}

/// What a call touches, for [`others_affected`].
#[derive(Clone, Copy, Debug)]
pub enum Target<'a> {
    Vm(&'a ObjectRef),
    /// A group, with each of its machines.
    Group(&'a ObjectRef),
    /// Where a new machine or an upload goes: the group it joins, whose owner and machines
    /// count for `others`, or else its place or store. The call is on the connection, so no
    /// machine's rule holds for it.
    Into(&'a ObjectRef),
}

/// Whether a call touches someone else's machine. Only platforms that record owners (Cloud
/// Director) have any; there, an owner baud doesn't know counts as someone else.
pub fn others_affected(app: &AppState, target: Target) -> bool {
    let records = |conn| app.platform(conn).is_none_or(|p| p.owners);
    let vm = |vm: &ObjectRef| match app.row(vm).and_then(|r| r.vm.owned_by_me) {
        Some(mine) => !mine,
        None => records(vm.conn),
    };
    let detail = |group: &ObjectRef| app.group_detail(group).and_then(Cached::ok);
    let owner = |group: &ObjectRef| match detail(group).and_then(|d| d.owner.as_ref()) {
        Some(owner) => {
            (app.connection(group.conn)).is_none_or(|me| !owner.name.eq_ignore_ascii_case(&me.user))
        }
        None => records(group.conn),
    };
    match target {
        Target::Vm(v) => vm(v),
        Target::Into(at) if at.kind != ObjectKind::VmGroup => false,
        Target::Group(group) | Target::Into(group) => {
            owner(group) || members(app, group).iter().any(vm)
        }
    }
}

/// A group's machines: the listed ones in it, then any others its details name.
fn members(app: &AppState, group: &ObjectRef) -> Vec<ObjectRef> {
    let listed = app.vms().iter().map(|r| &r.vm);
    let listed = listed.filter(|s| s.group.as_ref().is_some_and(|g| g.r#ref == *group));
    let mut all: Vec<ObjectRef> = listed.map(|s| s.r#ref.clone()).collect();
    let detail = app.group_detail(group).and_then(Cached::ok);
    for m in detail.map_or(&[][..], |d| &d.machines[..]) {
        if !all.contains(m) {
            all.push(m.clone());
        }
    }
    all
}

#[cfg(test)]
mod tests;
