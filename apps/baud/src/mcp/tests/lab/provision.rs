//! Live check of MCP provisioning on a real lab: an agent makes a blank machine booting an
//! ISO on this computer, and `upload_local` asks first. The platform's own reads check what
//! each step did.

use std::io::{Seek, SeekFrom, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use baud_core::{Error, IsoImage, ObjectKind, ObjectRef, Provider};
use baud_engine::{ConnStatus, Engine};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use super::super::control::shows;
use super::super::{
    Progress, approve, call_params, calls_shown, client, lab_profile, log_requests, serve_engine,
    sign_in,
};
use super::{LONG, Lab, said, state};
use crate::agents::KEY;
use crate::mcp::calls::Status;
use crate::mcp::policy::{Key, Mode};

/// The ISO `iso_upload` sends to be cancelled partway: big enough to outlast a second, and
/// under the 256 MiB above which Cloud Director's cleanup of a cancelled upload is its own.
const CANCEL_MIB: u64 = 192;

/// The cells steps 1 and 2 share in the table.
const MOST: &str = "Approve most";
const DENIED: &str = "vm_create, denied";
const NOTHING: &str = "asks for upload_local; nothing made";
const APPROVED: &str = "vm_create, approved";
const MADE: &str = "asks for upload_local; made";

/// On the lab `BAUD_P4_LAB` names (`pve`, `vcd` or `esxi`), the agent server on a loopback
/// port and rmcp's client as the agent. The lab's connection is set to Approve most in
/// Permissions, where a new machine runs and only `upload_local`, which reading a file on this
/// computer needs, asks:
/// 1. `vm_create` of a blank 1 GB machine booting an ISO on this computer asks for
///    `upload_local`, and the card names the file's path. The file is made only then. The
///    owner's Deny leaves no upload and no machine.
/// 2. The same under another name, approved: the call ends done, the platform has the machine
///    with the ISO in its drive and the ISO in the place's first ISO store, and Calls shows the
///    call with what it answered.
/// 3. Under Full access, `iso_upload` of a [`CANCEL_MIB`] MiB ISO runs without asking, and
///    `activity_cancel` stops it partway; no ISO of it is left.
/// 4. `vm_delete` deletes the machine, and the run's ISOs are removed through the platform.
///
/// Only Cloud Director lets baud read which ISO a drive holds. Elsewhere, `BAUD_P4_KEEP=1` stops
/// before step 4 and leaves the machine and its ISO for the lab's own read; a second run with
/// `BAUD_P4_DELETE` set to the first's names (the `baud-test-p4-…` it printed) then does step 4.
///
/// Everything it makes is named `baud-test-p4-<lab>-<hhmmss>…`; at the end it lists the
/// machines named `baud-test-*` or `baud-audit-*` and the place's ISOs of those names. The
/// window lists no machine, so none is read. It wants `BAUD_CONFIG_FILE` (a temporary file),
/// prints a row per step, writes the calls as Calls shows them to `BAUD_MCP_CALLS`, and signs
/// out.
#[test]
#[ignore = "needs a lab; run by hand"]
fn a_blank_vm_from_a_local_iso_on_a_lab() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let (name, calls) = (var("BAUD_P4_LAB"), var("BAUD_MCP_CALLS"));
    assert!(!var("BAUD_CONFIG_FILE").is_empty(), "a temporary file");
    log_requests();
    let mut s = serve_engine(Engine::new(), 0, 0, None);
    let profile = lab_profile(&name, s._dir.path());
    let (conn, connection) = (profile.id, profile.name.clone());
    sign_in(&mut s, profile, None);
    let day = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let t = day.unwrap().as_secs() % 86_400;
    let tag = format!(
        "baud-test-p4-{name}-{:02}{:02}{:02}",
        t / 3600,
        t / 60 % 60,
        t % 60
    );
    let delete = std::env::var("BAUD_P4_DELETE").ok();
    let tag = delete.clone().unwrap_or(tag);
    assert!(tag.starts_with("baud-test-p4-"), "{tag}: not a run's names");
    eprintln!("this run's names start with {tag}");
    let lab = Lab {
        name,
        s,
        client: None,
        vm: None,
        conn,
        made: false,
        id: String::new(),
        rows: Vec::new(),
        failed: 0,
    };
    let mut run = Run {
        lab,
        tag,
        connection,
        files: tempfile::tempdir().unwrap(),
        place: String::new(),
        store: String::new(),
        at: None,
        made: None,
        keep: std::env::var_os("BAUD_P4_KEEP").is_some(),
        delete: delete.is_some(),
    };
    let ran = catch_unwind(AssertUnwindSafe(|| run.steps()));
    let cleaned = catch_unwind(AssertUnwindSafe(|| run.clean_up()));
    let lab = &mut run.lab;
    std::fs::write(calls, calls_shown(&lab.s.rt.state)).unwrap();
    crate::mcp::stop(&mut lab.s.rt.state);
    lab.s.rt.state.engine.take().expect("an engine").shutdown();
    eprintln!("signed out");
    for row in &lab.rows {
        println!("{row}");
    }
    assert!(ran.is_ok() && cleaned.is_ok(), "stopped early: see above");
    assert_eq!(lab.failed, 0, "steps failed: see the table");
}

struct Run {
    lab: Lab,
    /// What this run's machines and ISOs are named, and start with.
    tag: String,
    /// The lab's connection, as agents name it.
    connection: String,
    /// Where the local ISOs are made.
    files: tempfile::TempDir,
    /// The place's id for agents, and its first ISO store's.
    place: String,
    store: String,
    /// The place, for the platform's reads.
    at: Option<ObjectRef>,
    /// The machine step 2 made, until it's deleted.
    made: Option<ObjectRef>,
    /// Steps 1 to 3 only, leaving the machine and its ISO.
    keep: bool,
    /// Step 4 only, on what a run that kept them left.
    delete: bool,
}

impl Run {
    fn steps(&mut self) {
        let lab = &mut self.lab;
        let ready = |rt: &mut crate::testing::Rt| {
            (rt.state.app.connections.first()).map(|c| c.status.clone())
        };
        lab.pump(LONG, |rt| {
            ready(rt).is_some_and(|s| s != ConnStatus::Loading)
        });
        assert_eq!(ready(&mut lab.s.rt), Some(ConnStatus::Ready), "signed in");
        let agent = lab
            .s
            .tokio
            .block_on(client(lab.s.port, Progress::default()));
        lab.client = Some(Arc::new(agent));
        lab.s.rt.click("agents-row");
        self.where_to();
        if self.delete {
            self.lab.set_mode(Mode::Full);
            self.kept();
            return self.deleted();
        }
        self.lab.set_mode(Mode::ApproveMost);
        self.denied();
        self.approved();
        self.lab.set_mode(Mode::Full);
        self.cancelled();
        if !self.keep {
            self.deleted();
        }
    }

    /// The machine a run that kept it made, as vm_list finds it.
    fn kept(&mut self) {
        let (listed, _) = self.lab.call("vm_list", json!({"query": self.tag}));
        let listed: Value = serde_json::from_str(&said(&listed)).unwrap_or_default();
        eprintln!("kept: {listed}");
        let id = listed["machines"][0]["id"]
            .as_str()
            .expect("the kept machine");
        let vm = ObjectRef::new(self.lab.conn, ObjectKind::Vm, id.split_once('/').unwrap().1);
        (self.lab.id, self.made) = (id.to_owned(), Some(vm));
    }

    /// The place (the VDC `BAUD_VCD_VDC` names on Cloud Director, else the first) and its
    /// first ISO store, as `vm_create_options` lists them.
    fn where_to(&mut self) {
        let args = json!({"connection": self.connection});
        let (o, _) = self.lab.call("vm_create_options", args);
        let o: Value = serde_json::from_str(&said(&o)).expect("the options");
        let vdc = std::env::var("BAUD_VCD_VDC").unwrap_or_default();
        let places = o["places"].as_array().expect("places");
        let id = |v: &Value| v["id"].as_str().unwrap_or_default().to_owned();
        let place = (places.iter().find(|p| id(p).ends_with(&vdc))).expect("the place");
        let stores = place["stores"].as_array().expect("stores");
        let store = (stores.iter().find(|s| s["isos"] == true)).expect("an ISO store");
        (self.place, self.store) = (id(place), id(store));
        eprintln!(
            "place {} ({}), ISO store {} ({})",
            self.place, place["name"], self.store, store["name"]
        );
        let at = self.place.clone();
        let found = self.lab.platform(move |p| async move {
            let o = provisioning(&*p)?.options().await?;
            let place = o.places.into_iter().find(|pl| pl.r#ref.id.as_str() == at);
            place
                .map(|pl| pl.r#ref)
                .ok_or_else(|| Error::Protocol("the place isn't listed".into()))
        });
        self.at = Some(found.expect("the place, as the platform lists it"));
    }

    /// Step 1: the ask, then the owner's Deny; nothing reaches the platform.
    fn denied(&mut self) {
        let start = Instant::now();
        let name = format!("{}-denied", self.tag);
        let file = self.files.path().join(format!("{name}.iso"));
        let transfers = self.lab.s.rt.state.app.transfers.len();
        let args = self.create(&name, &file);
        let (asked, got) = match self.ask_then("vm_create", args, &file, false) {
            Ok(done) => done,
            Err(why) => {
                return self
                    .lab
                    .record([MOST, DENIED, NOTHING, &why, ""], false, start);
            }
        };
        let text = said(&got);
        let denied = got.is_error == Some(true) && text.starts_with("The owner denied this");
        let started = self.lab.s.rt.state.app.transfers.len() - transfers;
        let call = self.recorded("vm_create");
        let logged = call.as_ref().is_some_and(|(s, _, _)| *s == Status::Denied);
        let left = self.ours(&name);
        let platform = match &left {
            Ok((vms, isos)) => format!(
                "machines named {name}: {vms:?}; ISOs named {name}.iso: {isos:?}; jobs started: {started}"
            ),
            Err(why) => format!("unread: {why}"),
        };
        let none = left.is_ok_and(|(v, i)| v.is_empty() && i.is_empty()) && started == 0;
        let ok = asked.0 && asked.1 && denied && logged && none;
        let got = format!(
            "{}; then {text}; Calls: {:?}",
            asked.2,
            call.map(|(s, _, _)| s.label())
        );
        self.lab
            .record([MOST, DENIED, NOTHING, &got, &platform], ok, start);
    }

    /// Step 2: the ask, then the owner's Approve; the machine is made with the ISO in it.
    fn approved(&mut self) {
        let start = Instant::now();
        let name = self.tag.clone();
        let file = self.files.path().join(format!("{name}.iso"));
        let mut args = self.create(&name, &file);
        args["wait_s"] = json!(280);
        let (asked, got) = match self.ask_then("vm_create", args, &file, true) {
            Ok(done) => done,
            Err(why) => {
                return self
                    .lab
                    .record([MOST, APPROVED, MADE, &why, ""], false, start);
            }
        };
        let took = start.elapsed().as_secs_f64();
        let text = said(&got);
        let mut answer: Value = serde_json::from_str(&text).unwrap_or_default();
        if answer["state"] == "running" {
            answer = self.follow(answer["id"].as_str().unwrap_or_default());
        }
        let Some(id) = answer["vm"].as_str().map(str::to_owned) else {
            let why = format!("{}; then {text}", asked.2);
            return self
                .lab
                .record([MOST, APPROVED, MADE, &why, ""], false, start);
        };
        let vm = ObjectRef::new(self.lab.conn, ObjectKind::Vm, id.split_once('/').unwrap().1);
        eprintln!("made {name}: {id}");
        self.made = Some(vm.clone());
        self.lab.id = id.clone();
        let iso = format!("{name}.iso");
        // Proxmox lists a new machine by its id for a few seconds before its name.
        let end = Instant::now() + Duration::from_secs(60);
        let read = loop {
            let vm = vm.clone();
            let read = self.lab.platform(move |p| async move {
                let vm = p.get_vm(&vm).await?.summary;
                let drives = match p.media() {
                    Some(m) => Some(m.drives(&vm.r#ref).await?),
                    None => None,
                };
                Ok((vm, drives))
            });
            if read.as_ref().is_ok_and(|(v, _)| v.name == name) || Instant::now() >= end {
                break read;
            }
            self.lab.pump(Duration::from_secs(3), |_| false);
        };
        let stored = (self.isos().unwrap_or_default().into_iter()).find(|i| i.name == iso);
        let call = self.recorded("vm_create");
        // Calls shows what the agent got, cut where it's long.
        let logged = call.as_ref().is_some_and(|(s, how, result)| {
            let shown = result.split("\n… (cut here)").next().unwrap_or_default();
            *s == Status::Done && !shown.is_empty() && text.starts_with(shown) && !how.is_empty()
        });
        let (platform, there) = match &read {
            Ok((vm, drives)) => {
                let held: Option<Vec<_>> = drives.as_ref().map(|d| {
                    let held = d.iter().filter_map(|d| d.inserted.as_ref());
                    held.map(|m| m.name.clone()).collect()
                });
                // Where baud can't read drives, the lab reads the machine this run keeps.
                let attached = match &held {
                    Some(held) => held.iter().any(|m| m.ends_with(&iso)),
                    None => self.keep,
                };
                let held = held.map_or("? (the lab reads it)".into(), |h| format!("{h:?}"));
                let platform = format!(
                    "{} ({:?}) after {:.0} s, drives hold {held}; the store has {:?}",
                    vm.name,
                    vm.power,
                    start.elapsed().as_secs_f64() - took,
                    stored.as_ref().map(|i| (&i.name, &i.catalog, i.size_bytes)),
                );
                (platform, vm.name == name && attached && stored.is_some())
            }
            Err(why) => (format!("unread: {why}"), false),
        };
        let done = answer["state"] == "done" && got.is_error != Some(true);
        let ok = asked.0 && asked.1 && done && logged && there;
        let got = format!(
            "{}; then {} in {took:.1} s: {}; Calls: {:?}",
            asked.2,
            answer["state"],
            answer["note"],
            call.map(|(s, how, _)| format!("{} · {how}", s.label()))
        );
        self.lab
            .record([MOST, APPROVED, MADE, &got, &platform], ok, start);
    }

    /// Step 3: under Full access an upload runs without asking; cancelled partway, it leaves no
    /// ISO behind.
    fn cancelled(&mut self) {
        let start = Instant::now();
        let name = format!("{}-cancel.iso", self.tag);
        let file = big_iso(self.files.path(), &name, CANCEL_MIB);
        let args =
            json!({"connection": self.connection, "path": file, "store": self.store, "wait_s": 1});
        let (up, asked) = self.lab.call("iso_upload", args);
        let up: Value = serde_json::from_str(&said(&up)).unwrap_or_default();
        let id = up["id"].as_str().unwrap_or_default().to_owned();
        let n: u64 = id.trim_start_matches("transfer/").parse().unwrap_or(0);
        // Partway: once some of it is on the server.
        let mut fraction = None;
        self.lab.pump(Duration::from_secs(60), |rt| {
            let t = rt.state.app.transfer(n);
            fraction = t.and_then(|t| t.fraction());
            t.is_none_or(|t| !t.is_running()) || fraction.is_some_and(|f| f > 0.02)
        });
        let sent = start.elapsed().as_secs_f64();
        let (stop, _) = self.lab.call("activity_cancel", json!({"id": id}));
        let mut stopped: Value = serde_json::from_str(&said(&stop)).unwrap_or_default();
        // It may take longer to clean up than activity_cancel waits.
        if stopped["state"] == "cancelling" {
            stopped = self.follow(&id);
        }
        let left = (self.isos()).map(|all| all.into_iter().filter(|i| i.name == name).count());
        let partway = fraction.is_some_and(|f| f > 0.0);
        let ok = !asked
            && up["state"] == "running"
            && partway
            && stopped["state"] == "cancelled"
            && left == Ok(0);
        let got = format!(
            "{}; {}; activity_cancel at {:.0}% after {sent:.1} s: {}; it ended {} after {:.1} s",
            if asked { "asked" } else { "no ask" },
            up["state"],
            fraction.unwrap_or(0.0) * 100.0,
            said(&stop),
            stopped["state"],
            start.elapsed().as_secs_f64() - sent,
        );
        let platform = format!("ISOs named {name}: {left:?}");
        self.lab.record(
            [
                "Full access",
                "iso_upload, cancelled",
                "runs; cancelled; nothing left",
                &got,
                &platform,
            ],
            ok,
            start,
        );
    }

    /// Step 4: vm_delete under Full access, then the run's ISOs, through the platform.
    fn deleted(&mut self) {
        let start = Instant::now();
        let Some(vm) = self.made.clone() else {
            let cells = [
                "Full access",
                "vm_delete",
                "runs; gone",
                "not run: no machine",
                "",
            ];
            return self.lab.record(cells, false, start);
        };
        let (result, asked) = self.lab.call("vm_delete", json!({"vm": self.lab.id}));
        let gone = self.gone(&vm);
        if gone {
            self.made = None;
        }
        let removed = self.remove_isos();
        let tag = self.tag.clone();
        let left = self.ours(&tag);
        let ok = !asked
            && result.is_error != Some(true)
            && gone
            && removed.is_ok()
            && left
                .as_ref()
                .is_ok_and(|(v, i)| v.is_empty() && i.is_empty());
        let got = format!(
            "{}; {}",
            if asked { "asked" } else { "no ask" },
            said(&result)
        );
        let platform = format!("gone: {gone}; ISOs removed: {removed:?}; left: {left:?}");
        let cells = [
            "Full access",
            "vm_delete, ISOs removed",
            "runs; gone",
            &got,
            &platform,
        ];
        self.lab.record(cells, ok, start);
    }

    /// Whatever the steps left: the machine, then the run's ISOs. Then the lab's machines and
    /// the place's ISOs named `baud-test-*` or `baud-audit-*`.
    fn clean_up(&mut self) {
        if let Some(vm) = self.made.clone().filter(|_| !self.keep) {
            let tag = self.tag.clone();
            let removed = self
                .lab
                .platform(move |p| async move { super::remove(&*p, &vm, &tag).await });
            eprintln!("cleanup, deleting the machine: {removed:?}");
        }
        if self.at.is_some() {
            eprintln!("cleanup, the run's ISOs: {:?}", self.remove_isos());
        }
        let ours = |n: &String| n.starts_with("baud-test-") || n.starts_with("baud-audit-");
        let vms = self.lab.platform(|p| async move {
            let vms = p.list_vms(true).await?.into_iter().map(|v| v.name);
            Ok(vms.filter(ours).collect::<Vec<_>>())
        });
        eprintln!("listing: the lab's machines named baud-test-* or baud-audit-*: {vms:?}");
        let isos = (self.isos()).map(|all| {
            let left = all.into_iter().filter(|i| ours(&i.name));
            left.map(|i| format!("{:?}: {}", i.catalog, i.name))
                .collect::<Vec<_>>()
        });
        eprintln!("listing: the place's ISOs named baud-test-* or baud-audit-*: {isos:?}");
        let (vms, isos) = (vms.unwrap_or_default(), isos.unwrap_or_default());
        match self.keep {
            true => assert!(
                vms == [self.tag.clone()] && isos.len() == 1,
                "only what's kept"
            ),
            false => assert!(vms.is_empty() && isos.is_empty(), "cleaned up"),
        }
    }

    /// vm_create's arguments for a blank 1 GB machine booting `file` from this computer.
    fn create(&self, name: &str, file: &Path) -> Value {
        json!({
            "connection": self.connection,
            "name": name,
            "place": self.place,
            "cpus": 1,
            "memory_mib": 512,
            "source": {"blank": {"disk_gib": 1, "local_iso_path": file}},
        })
    }

    /// Calls `tool` as the agent, which must ask: then the card must name `file`, which mustn't
    /// exist yet. It's made only now, and the owner answers on the card, Approve or Deny…
    /// then Deny; the agent calls again. Whether `upload_local` asked, whether the card named
    /// the file, what was asked, and the second answer.
    fn ask_then(
        &mut self,
        tool: &'static str,
        args: Value,
        file: &Path,
        yes: bool,
    ) -> Result<((bool, bool, String), CallToolResult), String> {
        let first = said(&self.once(tool, args.clone()));
        if state(&first) != "waiting_for_owner" {
            return Err(format!("didn't ask: {first}"));
        }
        let waiting: Value = serde_json::from_str(&first).unwrap();
        let asks = self.lab.s.rt.state.mcp.asks.list();
        let ask = asks.iter().find(|(a, _)| a.id == waiting["ask"]);
        let keys = ask.map(|(a, _)| a.keys.clone()).unwrap_or_default();
        let path = file.display().to_string();
        let card = self.lab.pump(Duration::from_secs(30), |rt| {
            let agents = rt.with_window(KEY, |w| {
                w.frame(0.0);
                shows(w, &path)
            });
            shows(rt, &path) || agents == Some(true)
        });
        if file.exists() {
            return Err(format!("{path} was there before the answer"));
        }
        crate::testing::iso_file(file.parent().unwrap(), &file_name(file));
        let answered = self.lab.pump(Duration::from_secs(30), |rt| match yes {
            true => approve(rt).is_some(),
            false => deny(rt),
        });
        if !answered {
            return Err("the card couldn't be answered".into());
        }
        let keys: Vec<_> = keys.iter().map(|k| k.name()).collect();
        let what = format!(
            "asked {keys:?}, the card naming the file: {card}; owner: {}",
            if yes { "Approve" } else { "Deny" }
        );
        let local = keys.contains(&Key::UploadLocal.name());
        Ok(((local, card, what), self.once(tool, args)))
    }

    /// One call as the agent, with no one answering what it asks.
    fn once(&mut self, tool: &'static str, args: Value) -> CallToolResult {
        let client = self.lab.client.clone().expect("a client");
        let call = (self.lab.s.tokio).spawn(async move {
            let call = client.call_tool(call_params(tool, args)).await;
            call.expect("answered")
        });
        assert!(
            self.lab.pump(LONG, |_| call.is_finished()),
            "{tool} answers"
        );
        self.lab.s.tokio.block_on(call).unwrap()
    }

    /// Follows the activity `id` with activity_list until it ends, or has stopped once
    /// cancelled; its last entry.
    fn follow(&mut self, id: &str) -> Value {
        let end = Instant::now() + LONG;
        loop {
            let (list, _) = self.lab.call("activity_list", json!({"id": id}));
            let list: Value = serde_json::from_str(&said(&list)).unwrap_or_default();
            let entry = list["activity"][0].clone();
            let on = ["running", "cancelling"].map(Value::from);
            if !on.contains(&entry["state"]) || Instant::now() >= end {
                eprintln!("{id} ended: {entry}");
                return entry;
            }
            self.lab.pump(Duration::from_secs(5), |_| false);
        }
    }

    /// The last call of `tool` as Calls shows it: its status, how it was permitted, and what
    /// it answered.
    fn recorded(&self, tool: &str) -> Option<(Status, String, String)> {
        let calls = self.lab.s.rt.state.mcp.calls.list();
        let call = calls.into_iter().rev().find(|c| c.tool == tool)?;
        let (how, result) = (
            call.permitted.unwrap_or_default(),
            call.result.unwrap_or_default(),
        );
        Some((call.status, how, result))
    }

    /// Whether the platform says `vm` is gone, within 3 minutes.
    fn gone(&mut self, vm: &ObjectRef) -> bool {
        let end = Instant::now() + Duration::from_secs(180);
        loop {
            let vm = vm.clone();
            let read = self.lab.platform(move |p| async move {
                match p.get_vm(&vm).await {
                    Err(Error::NotFound { .. } | Error::NotFoundOrForbidden { .. }) => Ok(true),
                    Ok(_) => Ok(false),
                    Err(e) => Err(e),
                }
            });
            if read == Ok(true) || Instant::now() >= end {
                return read == Ok(true);
            }
            self.lab.pump(Duration::from_secs(5), |_| false);
        }
    }

    /// The ISOs at the place, as the platform lists them for a new machine there.
    fn isos(&mut self) -> Result<Vec<IsoImage>, String> {
        let at = self.at.clone().ok_or("no place")?;
        self.lab
            .platform(move |p| async move { provisioning(&*p)?.isos_at(&at).await })
    }

    /// The lab's machines and the place's ISOs whose names start with `name`.
    fn ours(&mut self, name: &str) -> Result<(Vec<String>, Vec<String>), String> {
        let named = |n: &String| n.starts_with(name);
        let vms = self
            .lab
            .platform(|p| async move { p.list_vms(true).await })?;
        let vms = vms.into_iter().map(|v| v.name).filter(named).collect();
        let isos = self.isos()?.into_iter().map(|i| i.name).filter(named);
        Ok((vms, isos.collect()))
    }

    /// Removes the place's ISOs named for this run, through the platform, but the kept
    /// machine's; their names.
    fn remove_isos(&mut self) -> Result<Vec<String>, String> {
        let (tag, keep) = (self.tag.clone(), self.keep);
        let kept = format!("{tag}.iso");
        let mine = (self.isos()?.into_iter())
            .filter(|i| i.name.starts_with(&tag) && !(keep && i.name == kept));
        let mine: Vec<IsoImage> = mine.collect();
        let names = mine.iter().map(|i| i.name.clone()).collect();
        self.lab.platform(move |p| async move {
            for iso in &mine {
                provisioning(&*p)?.delete_iso(iso).await?;
            }
            Ok(())
        })?;
        Ok(names)
    }
}

/// Clicks Deny… then Deny, with no reason, on the ask waiting for the owner, where it shows:
/// the main window's dialog, or its card in Agents. Whether it was there.
fn deny(rt: &mut rune::Runtime<crate::State>) -> bool {
    fn click(w: &mut rune::Runtime<crate::State>) -> bool {
        w.frame(0.0);
        let shown = w.find("ask-deny-open").is_some();
        if shown {
            w.click("ask-deny-open");
            w.frame(0.0);
            w.click("ask-deny");
            w.frame(0.0);
            eprintln!("the owner denies");
        }
        shown
    }
    if rt.find("ask-deny-open").is_some() {
        return click(rt);
    }
    rt.with_window(KEY, click).unwrap_or(false)
}

fn file_name(file: &Path) -> String {
    file.file_name().unwrap().to_string_lossy().into_owned()
}

/// An ISO of `mib` MiB at `dir/name`: [`crate::testing::iso_file`]'s volume, grown to that.
fn big_iso(dir: &Path, name: &str, mib: u64) -> PathBuf {
    let path = crate::testing::iso_file(dir, name);
    let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    let blocks = u32::try_from((mib << 20) / 2048).unwrap();
    f.seek(SeekFrom::Start(0x8000 + 80)).unwrap();
    f.write_all(&blocks.to_le_bytes()).unwrap();
    f.set_len(mib << 20).unwrap();
    path
}

fn provisioning(p: &dyn Provider) -> baud_core::Result<&dyn baud_core::Provisioning> {
    p.provisioning()
        .ok_or_else(|| Error::Protocol("no provisioning".into()))
}
