//! Live check of the MCP machine tools on a real lab, driven by rmcp's client under each
//! mode the owner picks for the connection in Permissions, with the platform's own word on
//! what each step did.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

use baud_core::{
    ConnectionId, Error, NewVm, ObjectKind, ObjectRef, PlatformKind, PowerOp, PowerState, Provider,
    Snapshot, SnapshotSpec, TaskHandle, TaskState, VmSource,
};
use baud_engine::{Command, ConnStatus, Engine, Op, SnapshotOp};
use futures::StreamExt;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use super::{
    Client, Progress, Served, approve, call_params, calls_shown, client, lab_profile, log_requests,
    serve_engine, sign_in,
};
use crate::agents::KEY;
use crate::mcp::calls::Status;
use crate::mcp::permit::mode_label;
use crate::mcp::policy::Mode;
use crate::testing::Rt;

mod provision;

/// The scratch machine this run makes, or the one `BAUD_MCP_VM` names, made for it.
const NAME: &str = "baud-test-p3";

/// How long a call, a sign-in or a change on the platform may take.
const LONG: Duration = Duration::from_secs(300);

/// What the platform says of the scratch machine.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Is {
    On,
    Off,
    Snapshot,
    NoSnapshot,
}

/// The round trip: each step, its tool and that tool's `op` or `action`, whether its key is
/// dangerous, and what the platform says of the machine before and after it runs.
const STEPS: [Step; 6] = [
    ("power on", "vm_power", "on", false, Is::Off, Is::On),
    ("hard power off", "vm_power", "off", true, Is::On, Is::Off),
    ("power on again", "vm_power", "on", false, Is::Off, Is::On),
    (
        "take a snapshot",
        "vm_snapshot",
        "take",
        false,
        Is::NoSnapshot,
        Is::Snapshot,
    ),
    (
        "revert to it",
        "vm_snapshot",
        "revert",
        true,
        Is::Snapshot,
        Is::Snapshot,
    ),
    (
        "delete it",
        "vm_snapshot",
        "delete",
        true,
        Is::Snapshot,
        Is::NoSnapshot,
    ),
];

/// On the lab `BAUD_P3_LAB` names (`pve`, `vcd` or `esxi`), the agent server on
/// 127.0.0.1:28478 and rmcp's client as the agent. Under each mode, picked for the lab's
/// connection in Permissions, the agent powers the scratch machine on, off and on, then takes
/// a snapshot, reverts to it and deletes it. Each step is blocked, asks (the owner's Approve
/// answers) or runs as the mode expects, and the platform is asked what it did. A step that
/// that Read only blocked leaves the next one's start to the owner, in baud. Then a call Read
/// only blocked is allowed from Calls in one pick, and runs.
///
/// The machine is `BAUD_MCP_VM` ("qemu/<vmid>") on Proxmox; elsewhere the run makes
/// `baud-test-p3` and deletes it. The window lists only it, so no one else's machine is read.
/// `BAUD_CONFIG_FILE` names a temporary file. Each step is a row of the table it prints; the
/// calls, as Calls shows them, go to the file `BAUD_MCP_CALLS`. It always signs out.
#[test]
#[ignore = "needs a lab; run by hand"]
fn power_and_snapshots_under_each_mode_on_a_lab() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let (name, calls) = (var("BAUD_P3_LAB"), var("BAUD_MCP_CALLS"));
    assert!(!var("BAUD_CONFIG_FILE").is_empty(), "a temporary file");
    log_requests();
    let mut s = serve_engine(Engine::new(), 0, 28478, None);
    let profile = lab_profile(&name, s._dir.path());
    let (conn, kind) = (profile.id, profile.kind);
    let given = std::env::var("BAUD_MCP_VM").ok();
    let vm = given.map(|id| ObjectRef::new(profile.id, ObjectKind::Vm, id));
    sign_in(&mut s, profile, vm.clone());
    let mut lab = Lab {
        name,
        s,
        client: None,
        conn,
        made: vm.is_none(),
        vm,
        id: String::new(),
        rows: Vec::new(),
        failed: 0,
    };
    let run = catch_unwind(AssertUnwindSafe(|| lab.run(kind)));
    let cleaned = catch_unwind(AssertUnwindSafe(|| lab.clean_up()));
    std::fs::write(calls, calls_shown(&lab.s.rt.state)).unwrap();
    crate::mcp::stop(&mut lab.s.rt.state);
    lab.s.rt.state.engine.take().expect("an engine").shutdown();
    eprintln!("signed out");
    for row in &lab.rows {
        println!("{row}");
    }
    assert!(run.is_ok() && cleaned.is_ok(), "stopped early: see above");
    assert_eq!(lab.failed, 0, "steps failed: see the table");
}

struct Lab {
    name: String,
    s: Served,
    client: Option<Arc<Client>>,
    vm: Option<ObjectRef>,
    /// The lab's connection.
    conn: ConnectionId,
    /// Whether this run makes the machine, so deletes it.
    made: bool,
    /// The machine's id for agents.
    id: String,
    rows: Vec<String>,
    failed: usize,
}

impl Lab {
    fn vm(&self) -> ObjectRef {
        self.vm.clone().expect("the scratch machine")
    }

    /// Signs in, makes the machine if it must, selects it, then runs the steps under each
    /// mode, and the allow from Calls.
    fn run(&mut self, kind: PlatformKind) {
        let ready = |rt: &mut Rt| (rt.state.app.connections.first()).map(|c| c.status.clone());
        self.pump(LONG, |rt| {
            ready(rt).is_some_and(|s| s != ConnStatus::Loading)
        });
        let status = ready(&mut self.s.rt);
        assert_eq!(status, Some(ConnStatus::Ready), "signed in");
        if self.made {
            let vm = self
                .make(kind)
                .unwrap_or_else(|why| panic!("{NAME}: {why}"));
            eprintln!("made {NAME}");
            self.vm = Some(vm.clone());
            let state = &mut self.s.rt.state;
            state.ui.favorites.stars.insert(vm.clone());
            state.dispatch(Command::Refresh(vm.conn));
        }
        let vm = self.vm();
        self.pump(LONG, |rt| rt.state.app.row(&vm).is_some());
        self.s.rt.state.ui.table.select(crate::row_key(&vm));
        let mine = |rt: &mut Rt| rt.state.selected().is_some_and(|r| r.vm.r#ref == vm);
        assert!(self.pump(LONG, mine), "{NAME}, selected");
        let agent = self
            .s
            .tokio
            .block_on(client(self.s.port, Progress::default()));
        self.client = Some(Arc::new(agent));
        // The window lists it; the agent may not yet: what each look saw, against the window.
        let end = Instant::now() + Duration::from_secs(60);
        let listed = loop {
            let (listed, _) = self.call("vm_list", json!({"query": NAME}));
            let listed: Value = serde_json::from_str(&said(&listed)).unwrap();
            let feed = self
                .s
                .rt
                .state
                .mcp
                .feed
                .as_ref()
                .map(|(f, _)| f.borrow().clone());
            let window = &self.s.rt.state.app;
            eprintln!(
                "vm_list: {listed}; the window's revision {}, listing it: {}; the server's {:?}, listing it: {:?}",
                window.revision,
                window.row(&vm).is_some(),
                feed.as_ref().map(|f| f.revision),
                feed.as_ref().map(|f| f.row(&vm).is_some()),
            );
            if listed["total"] != 0 || Instant::now() >= end {
                break listed;
            }
            self.pump(Duration::from_secs(2), |_| false);
        };
        let machines = listed["machines"].as_array().expect("machines");
        assert_eq!(machines.len(), 1, "{listed}");
        self.id = machines[0]["id"].as_str().unwrap().to_owned();
        self.s.rt.click("agents-row");
        for mode in Mode::ALL {
            self.set_mode(mode);
            for step in STEPS {
                self.step(mode, step);
            }
        }
        self.allow_from_calls();
    }

    /// A blank machine (1 CPU, 512 MB, a 1 GB disk, no network) as the providers' lab tests
    /// make one, in its own vApp on Cloud Director, in the VDC `BAUD_VCD_VDC` names.
    fn make(&mut self, kind: PlatformKind) -> Result<ObjectRef, String> {
        let vdc = std::env::var("BAUD_VCD_VDC").unwrap_or_default();
        let os = match kind {
            PlatformKind::Vcd => "ubuntu64Guest",
            PlatformKind::Proxmox => "l26",
            _ => "otherLinux64Guest",
        };
        // `BAUD_P3_REMOVE` first deletes one a killed run left.
        let replace = std::env::var_os("BAUD_P3_REMOVE").is_some();
        self.platform(move |p| async move {
            for old in p.list_vms(true).await?.iter().filter(|v| v.name == NAME) {
                if !replace {
                    let why = "one is there already; not touching it";
                    return Err(fail(why));
                }
                remove(&*p, &old.r#ref, NAME).await?;
            }
            let make = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
            let places = make.options().await?.places;
            let place = places
                .into_iter()
                .find(|pl| pl.r#ref.id.as_str().ends_with(&vdc));
            let place = place.ok_or_else(|| fail("nowhere to make it"))?;
            let spec = NewVm {
                name: NAME.into(),
                place: place.r#ref,
                storage: None,
                network: None,
                cpus: Some(1),
                memory_mib: Some(512),
                guest_os: Some(os.into()),
                firmware: None,
                nested_virtualization: false,
                source: VmSource::Blank {
                    disk_gib: 1,
                    iso: None,
                },
                power_on: false,
                group: None,
            };
            make.create_vm(spec, baud_core::Progress::ignore()).await
        })
    }

    /// Picks `mode` for the lab's connection in Agents → Permissions, as the owner does, then
    /// shows Calls, where asks show while Agents is in front.
    fn set_mode(&mut self, mode: Mode) {
        let conn = self.conn;
        let i = 1 + Mode::ALL.iter().position(|&m| m == mode).unwrap();
        let place = format!("place/{}", conn.0);
        let item = format!("mode/items/item{i}");
        let picked = self.s.rt.with_window(KEY, |w| {
            for key in [
                "agents-tab/segment1",
                place.as_str(),
                &item,
                "agents-tab/segment0",
            ] {
                w.frame(0.0);
                w.click(key);
            }
            w.frame(0.0);
        });
        assert!(picked.is_some(), "the Agents window");
        let modes = &self.s.rt.state.mcp.settings.policy.connection_modes;
        assert_eq!(modes.get(&conn), Some(&mode));
        eprintln!("the lab's mode: {}", mode_label(mode));
    }

    /// Runs one of [`STEPS`] as the agent under `mode`, from the state it starts in, and
    /// records what the mode expects against what the agent got and what the platform says.
    fn step(&mut self, mode: Mode, (step, tool, op, dangerous, before, after): Step) {
        let expect = match mode {
            Mode::ReadOnly => "blocked",
            Mode::Ask => "asks",
            Mode::ApproveMost if dangerous => "asks",
            _ => "runs",
        };
        let start = Instant::now();
        let field = if tool == "vm_power" { "op" } else { "action" };
        let mut args = json!({"vm": self.id});
        args[field] = json!(op);
        let ready = self.reach(before).and_then(|()| {
            if matches!(op, "revert" | "delete") {
                args["snapshot"] = json!(self.snapshot()?);
            }
            Ok(())
        });
        let (got, platform, there) = match ready {
            Err(why) => (format!("not run: {why}"), String::new(), false),
            Ok(()) => {
                let (result, asked) = self.call(tool, args);
                let text = said(&result);
                let got = match (result.is_error == Some(true), asked) {
                    (true, false) if text.contains("mode is Read only") => "blocked".into(),
                    (true, _) => format!("error: {text}"),
                    (false, true) => format!("asks, approved: {}", state(&text)),
                    (false, false) => format!("runs: {}", state(&text)),
                };
                if state(&text) == "running" {
                    self.settled();
                }
                let (want, secs) = match got.as_str() {
                    "blocked" => (before, 0),
                    _ => (after, 60),
                };
                match self.holds(want, secs) {
                    Ok(there) => (got, format!("{want:?}"), there),
                    Err(why) => (got, format!("{want:?}? {why}"), false),
                }
            }
        };
        let ok = got.starts_with(expect) && there;
        let platform = if there {
            platform
        } else {
            format!("not {platform}")
        };
        let cells = [mode_label(mode), step, expect, &got, &platform];
        self.record(cells, ok, start);
    }

    /// A call Read only blocked, allowed from Calls in one pick (Allow from now on ▾ → On the
    /// machine), runs when the agent makes it again.
    fn allow_from_calls(&mut self) {
        let start = Instant::now();
        self.set_mode(Mode::ReadOnly);
        if let Err(why) = self.reach(Is::Off) {
            let got = format!("not run: {why}");
            return self.record(
                ["Read only", "allow from Calls", "", &got, ""],
                false,
                start,
            );
        }
        let args = json!({"vm": self.id, "op": "on"});
        let (first, _) = self.call("vm_power", args.clone());
        let blocked = said(&first).contains("mode is Read only");
        let calls = self.s.rt.state.mcp.calls.list();
        let call = calls.iter().rev().find(|c| c.status == Status::Blocked);
        let row = format!("call/{}", call.map_or(0, |c| c.id));
        let picked = self.s.rt.with_window(KEY, |w| {
            for key in ["agents-tab/segment0", row.as_str(), "call-allow-trigger"] {
                w.frame(0.0);
                w.click(key);
            }
            w.frame(0.0);
            let item = w.find("call-allow/Machine").map(|_| {
                let label = crate::testing::node(w, "call-allow/Machine")["name"].clone();
                w.click("call-allow/Machine");
                label.as_str().unwrap_or_default().to_owned()
            });
            w.frame(0.0);
            item
        });
        let item = picked.flatten().unwrap_or_default();
        let rules: Vec<String> = (self.s.rt.state.mcp.settings.policy.rules.iter())
            .map(|r| format!("{} {}", r.key.name(), r.value.name()))
            .collect();
        let (then, asked) = self.call("vm_power", args);
        let ran = then.is_error != Some(true) && !asked;
        let there = self.holds(Is::On, 60).unwrap_or(false);
        let got = format!(
            "blocked: {blocked}; picked {item} (rules: {rules:?}); then {}: {}",
            if ran { "runs" } else { "doesn't run" },
            said(&then)
        );
        let platform = if there { "On" } else { "not On" };
        let ok = blocked && item == format!("On {NAME}") && ran && there;
        let cells = [
            "Read only",
            "allow from Calls",
            "blocked, then runs",
            &got,
            platform,
        ];
        self.record(cells, ok, start);
    }

    /// Leaves no snapshot and the machine off, then deletes it if this run made it, and lists
    /// the machines named baud-test-* or baud-audit-* left on the lab.
    fn clean_up(&mut self) {
        if self.vm.is_none() {
            return;
        }
        for want in [Is::NoSnapshot, Is::Off] {
            if let Err(why) = self.reach(want) {
                eprintln!("cleanup: {why}");
            }
        }
        if !self.made {
            return;
        }
        // A task of the platform's own may still hold the machine for a moment.
        let mut removed = Err(String::new());
        for _ in 0..3 {
            let vm = self.vm();
            removed = self.platform(move |p| async move { remove(&*p, &vm, NAME).await });
            eprintln!("deleting {NAME}: {removed:?}");
            if removed.is_ok() {
                break;
            }
            self.pump(Duration::from_secs(10), |_| false);
        }
        let left = self.platform(|p| async move {
            let named = |n: &String| n.starts_with("baud-test-") || n.starts_with("baud-audit-");
            let vms = p.list_vms(true).await?.into_iter().map(|v| v.name);
            Ok(vms.filter(named).collect::<Vec<_>>())
        });
        eprintln!("listing: the lab's machines named baud-test-* or baud-audit-*: {left:?}");
        assert!(removed.is_ok() && left == Ok(Vec::new()), "cleaned up");
    }

    /// A row of the table: the lab, then the mode, the step, what the mode expects, what the
    /// agent got and what the platform says; how long it took, and whether it passed.
    fn record(&mut self, cells: [&str; 5], ok: bool, start: Instant) {
        let verdict = if ok { "pass" } else { "FAIL" };
        self.failed += usize::from(!ok);
        let took = start.elapsed().as_secs_f64();
        let row = format!(
            "| {} | {} | {took:.1} s | {verdict} |",
            self.name,
            cells.join(" | ")
        );
        eprintln!("{row}");
        self.rows.push(row);
    }

    /// Calls `tool` as the agent until it answers for good, the owner answering each ask with
    /// Approve; the answer, and whether it asked.
    fn call(&mut self, tool: &'static str, args: Value) -> (CallToolResult, bool) {
        let client = self.client.clone().expect("a client");
        let mut asked = false;
        loop {
            let (client, args) = (client.clone(), args.clone());
            let call = (self.s.tokio).spawn(async move {
                let call = client.call_tool(call_params(tool, args)).await;
                call.expect("answered")
            });
            let answered = self.pump(LONG, |rt| {
                asked |= approve(rt).is_some();
                call.is_finished()
            });
            assert!(answered, "{tool} answers");
            let result = self.s.tokio.block_on(call).unwrap();
            if result.is_error == Some(true) || state(&said(&result)) != "waiting_for_owner" {
                return (result, asked);
            }
        }
    }

    /// Brings the machine to `want` as the owner would in baud, where a step before left it
    /// otherwise; then waits for baud's list to show the platform's power.
    fn reach(&mut self, want: Is) -> Result<(), String> {
        for _ in 0..3 {
            if self.is(want)? {
                break;
            }
            eprintln!("the owner makes {NAME} {want:?} in baud");
            let first = match want {
                Is::NoSnapshot => self.snapshots()?.into_iter().next(),
                _ => None,
            };
            let vm = self.vm();
            let seen = self.s.rt.state.app.seen(&vm);
            let (tx, rx) = std::sync::mpsc::channel();
            let done = move |r| _ = tx.send(r);
            let engine = self.s.rt.state.engine.as_ref().expect("an engine");
            match (want, first) {
                (Is::On, _) => engine.power_then(vm, PowerOp::On, seen, done),
                (Is::Off, _) => engine.power_then(vm, PowerOp::Off, seen, done),
                (Is::Snapshot, _) => {
                    let spec = SnapshotSpec {
                        name: "p3".into(),
                        description: None,
                        memory: false,
                        quiesce: false,
                    };
                    engine.change_snapshot(vm, seen, SnapshotOp::Create(spec), done);
                }
                (Is::NoSnapshot, Some(s)) => {
                    let op = SnapshotOp::Delete(s.r#ref);
                    engine.change_snapshot(vm, seen, op, done);
                }
                (Is::NoSnapshot, None) => break,
            }
            let mut got = None;
            self.pump(LONG, |_| {
                got = rx.try_recv().ok();
                got.is_some()
            });
            got.unwrap_or(Err("no answer".into()))?;
            self.settled();
        }
        if !self.holds(want, 60)? {
            return Err(format!("the platform isn't {want:?}"));
        }
        let (vm, power) = (self.vm(), self.power()?);
        self.pump(LONG, |rt| {
            (rt.state.app.row(&vm)).is_some_and(|r| r.vm.power == power)
        });
        Ok(())
    }

    /// Waits until baud's list has no change on its way to the machine, as `vm_list`'s
    /// `changing` shows it.
    fn settled(&mut self) {
        let vm = self.vm();
        self.pump(LONG, |rt| {
            let app = &rt.state.app;
            app.pending_power(&vm).is_none() && !app.busy(&vm, Op::Snapshot)
        });
    }

    /// Whether the platform says `want` within `secs`.
    fn holds(&mut self, want: Is, secs: u64) -> Result<bool, String> {
        let end = Instant::now() + Duration::from_secs(secs);
        while !self.is(want)? {
            if Instant::now() >= end {
                return Ok(false);
            }
            self.pump(Duration::from_secs(2), |_| false);
        }
        Ok(true)
    }

    fn is(&mut self, want: Is) -> Result<bool, String> {
        Ok(match want {
            Is::On => self.power()? == PowerState::On,
            Is::Off => self.power()? == PowerState::Off,
            Is::Snapshot => !self.snapshots()?.is_empty(),
            Is::NoSnapshot => self.snapshots()?.is_empty(),
        })
    }

    fn power(&mut self) -> Result<PowerState, String> {
        let vm = self.vm();
        self.platform(move |p| async move { Ok(p.get_vm(&vm).await?.summary.power) })
    }

    fn snapshots(&mut self) -> Result<Vec<Snapshot>, String> {
        let vm = self.vm();
        self.platform(move |p| async move {
            let snapshots = p.snapshots().ok_or_else(|| fail("no snapshots"))?;
            snapshots.list(&vm).await
        })
    }

    /// The id of the machine's snapshot, from the platform.
    fn snapshot(&mut self) -> Result<String, String> {
        let first = self.snapshots()?.into_iter().next();
        Ok(first.ok_or("no snapshot")?.r#ref.id.to_string())
    }

    /// Asks the platform, in the app's own session, while the window runs.
    fn platform<T, F>(&mut self, ask: impl FnOnce(Arc<dyn Provider>) -> F) -> Result<T, String>
    where
        T: Send + 'static,
        F: Future<Output = baud_core::Result<T>> + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let engine = self.s.rt.state.engine.as_ref().expect("an engine");
        engine.ask(self.conn, ask, move |r| _ = tx.send(r));
        let mut got = None;
        self.pump(LONG, |_| {
            got = rx.try_recv().ok();
            got.is_some()
        });
        got.unwrap_or(Err("the platform didn't answer".into()))
    }

    /// Draws frames until `done` holds, for up to `within`; whether it held.
    fn pump(&mut self, within: Duration, mut done: impl FnMut(&mut Rt) -> bool) -> bool {
        let end = Instant::now() + within;
        while !done(&mut self.s.rt) {
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
            self.s.rt.frame(1.0 / 60.0);
        }
        true
    }
}

type Step = (&'static str, &'static str, &'static str, bool, Is, Is);

/// A result's one text block.
fn said(result: &CallToolResult) -> String {
    let text = result.content.first().and_then(|c| c.as_text());
    text.map_or_else(String::new, |t| t.text.clone())
}

/// The `state` an answer gives: "done", "running" or "waiting_for_owner".
fn state(said: &str) -> String {
    let answer: Value = serde_json::from_str(said).unwrap_or_default();
    answer["state"].as_str().unwrap_or_default().to_owned()
}

/// Deletes the run's machine once it's off, if its name still starts with `named` and it isn't
/// someone else's, and checks it's gone.
pub(crate) async fn remove(p: &dyn Provider, vm: &ObjectRef, named: &str) -> baud_core::Result<()> {
    let s = p.get_vm(vm).await?.summary;
    if !s.name.starts_with(named) || s.owned_by_me == Some(false) {
        return Err(fail("not this run's machine"));
    }
    if s.power != PowerState::Off {
        ended(p, p.power(vm, PowerOp::Off).await?).await?;
    }
    let make = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
    ended(p, make.delete_vm(vm, None).await?).await?;
    match p.get_vm(vm).await {
        Err(Error::NotFound { .. } | Error::NotFoundOrForbidden { .. }) => Ok(()),
        Ok(_) => Err(fail("it's still there")),
        Err(e) => Err(e),
    }
}

/// A lab step that didn't go as planned, in words the failure shows.
pub(crate) fn fail(why: impl Into<String>) -> Error {
    Error::Invalid {
        message: why.into(),
        ctx: baud_core::ErrorCtx::new("lab"),
    }
}

/// Waits for the platform's task to end; an error unless it succeeded.
pub(crate) async fn ended(p: &dyn Provider, task: TaskHandle) -> baud_core::Result<()> {
    let mut last = task.info.clone();
    if !last.state.is_terminal() {
        let mut watch = p.tasks().watch(task.info.r#ref.clone());
        while let Some(info) = watch.next().await {
            last = info?;
        }
    }
    match last.state {
        TaskState::Succeeded => Ok(()),
        state => Err(fail(format!("the task ended {state:?}"))),
    }
}
