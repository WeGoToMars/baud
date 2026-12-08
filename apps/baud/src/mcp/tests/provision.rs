//! New machines and uploads over loopback, against the demo: what's refused before the owner is
//! asked, what they're asked, that a file on this computer is read only after their answer,
//! and how a long job runs on as an activity.

use std::time::Instant;

use baud_core::mock::Call;
use baud_core::{ObjectKind, ObjectRef, VmGroup};
use baud_engine::{Command, TransferState};
use serde_json::{Value, json};

use super::control::{asked, decide, shows, unasked};
use super::{answer, error};
use crate::mcp::asks::{Answer, AskState};
use crate::mcp::console::tests::lab;
use crate::mcp::policy::{self, Key, Mode, Scope};
use crate::testing::iso_file;

const CONN: &str = "Demo lab";

/// vm_create's arguments: `name` from `source`, with `more` on top.
fn create(name: &str, source: Value, more: Value) -> Value {
    let mut args = json!({"connection": CONN, "name": name, "source": source});
    let more = more.as_object().cloned().unwrap_or_default();
    args.as_object_mut().unwrap().extend(more);
    args
}

/// What doesn't fit where the machine or the ISO would go comes back before the owner is
/// asked, and nothing reaches the platform.
#[test]
fn what_doesnt_fit_comes_back_before_anyone_is_asked() {
    let mut lab = lab(Mode::Ask, (640, 480));
    let blank = |more: Value| {
        let mut source = json!({"disk_gib": 8});
        source
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().cloned().unwrap());
        json!({"blank": source})
    };
    let upload =
        |path: &str, store: &str| json!({"connection": CONN, "path": path, "store": store});
    let calls = [
        (
            "vm_create",
            create(
                "x",
                blank(json!({"iso": "a.iso", "local_iso_path": "/tmp/a.iso"})),
                json!({}),
            ),
            "source.blank: pass iso for an ISO the server has, or local_iso_path for one on this \
             computer, not both.",
        ),
        (
            "vm_create",
            create(
                "x",
                blank(json!({"local_iso_path": "install.iso"})),
                json!({}),
            ),
            "path: \"install.iso\" isn't a full path; pass the file's full path.",
        ),
        (
            "vm_create",
            create("x", blank(json!({})), json!({"group": "nope"})),
            "group: nothing here is \"nope\"; pass one of these: vapp-agent-lab (agent-lab), ",
        ),
        (
            "vm_create",
            create("x", blank(json!({})), json!({"cpus": 64})),
            "cpus: 64 isn't 1 to 32.",
        ),
        (
            "vm_create",
            create("x", blank(json!({"disk_gib": 0})), json!({})),
            "source.blank.disk_gib: 0 isn't 1 to 65536.",
        ),
        (
            "vm_create",
            create(
                "x",
                json!({"disk": {"path": "/tmp/d.img", "grow_to_gib": 1u64 << 40}}),
                json!({}),
            ),
            "source.disk.grow_to_gib: 1099511627776 isn't 1 to 65536.",
        ),
        (
            "vm_create",
            create("x", blank(json!({"iso": "missing.iso"})), json!({})),
            "source.blank.iso: Lab has no ISO \"missing.iso\"; iso_list with connection lists \
             them.",
        ),
        (
            "iso_upload",
            upload("/tmp/a\nb.iso", "Uploads"),
            "path: pass a full path on one line, without direction marks, of at most 1024 \
             characters.",
        ),
        // Shown on the card as /tmp/b.iso.
        (
            "iso_upload",
            upload("/tmp/\u{202e}osi.b", "Uploads"),
            "path: pass a full path on one line, without direction marks",
        ),
        (
            "iso_upload",
            upload("/tmp/a.iso", "Nowhere"),
            "store: nothing here is \"Nowhere\"; pass one of these: catalog-uploads (Uploads), \
             catalog-lab (Lab).",
        ),
    ];
    for (tool, args, why) in calls {
        let got = error(&lab.call(tool, args.clone()));
        assert!(got.starts_with(why), "{tool} {args}: {got}");
        assert!(unasked(&mut lab), "{tool} {args}: asked");
    }
    assert_eq!(
        lab.mock.calls(Call::CreateVm) + lab.mock.calls(Call::Upload),
        0
    );
}

/// Any guest OS type id reaches the platform, which has the last word on it; hardware
/// virtualization goes to a platform that has it.
#[test]
fn the_platform_checks_the_guest_os_type() {
    let mut lab = lab(Mode::Full, (640, 480));
    let blank = json!({"blank": {"disk_gib": 8}});
    let unknown = json!({"guest_os": "madeUpGuest64"});
    let why = error(&lab.call("vm_create", create("esx-01", blank.clone(), unknown)));
    assert!(
        why.contains("The guest OS type \"madeUpGuest64\" isn't supported."),
        "{why}"
    );
    let esxi = json!({"guest_os": "vmkernel8Guest", "nested_virtualization": true});
    let made = answer(&lab.call("vm_create", create("esx-01", blank, esxi)));
    assert_eq!(made["state"], "done", "{made}");
    let hw = json!({"vm": "esx-01", "include": ["hardware"]});
    let hw = answer(&lab.call("vm_get", hw));
    let got = (
        &hw["hardware"]["guest_os"],
        &hw["hardware"]["nested_virtualization"],
    );
    assert_eq!(got, (&json!("vmkernel8Guest"), &json!(true)), "{hw}");
}

/// A file on this computer is named by its path when the owner is asked, and read only once
/// they allow it: here it doesn't exist until they answer, so a look before that would fail the
/// call. A new machine asks for create_vm, upload_local for the file, and others for someone
/// else's vApp; an upload asks for upload_local.
#[test]
fn a_local_file_is_read_only_once_the_owner_allows_it() {
    let mut lab = lab(Mode::Ask, (640, 480));
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("install-lab.iso");
    let source = json!({"blank": {"disk_gib": 8, "local_iso_path": iso}});
    let args = create("web-01", source, json!({"group": "shared"}));
    let waiting = answer(&lab.call("vm_create", args.clone()));
    let keys = [Key::CreateVm, Key::UploadLocal, Key::Others];
    assert_eq!(asked(&mut lab, &waiting), keys);
    let line = format!(
        "Makes “web-01” at Lab, in the vApp “shared”, from a blank 8 GB disk, booting {} from \
         this computer, uploaded to Uploads first.",
        iso.display()
    );
    lab.rt().wait_for("the file on the card", |ui| {
        shows(ui, &line) && shows(ui, "It goes into someone else's vApp.")
    });
    iso_file(dir.path(), "install-lab.iso");
    decide(&mut lab, &waiting, Answer::Approve);
    let made = answer(&lab.call("vm_create", args));
    assert_eq!(made["state"], "done", "{made}");
    let now = (&made["now"]["name"], &made["now"]["group"]);
    assert_eq!(now, (&json!("web-01"), &json!("shared")), "{made}");
    assert_eq!(made["vm_listed"], true, "{made}");
    assert_eq!(lab.mock.uploaded_files(), std::slice::from_ref(&iso));

    let tools = dir.path().join("tools.iso");
    let args = json!({"connection": CONN, "path": tools, "store": "Lab"});
    let waiting = answer(&lab.call("iso_upload", args.clone()));
    assert_eq!(asked(&mut lab, &waiting), [Key::UploadLocal]);
    let line = format!(
        "Uploads {} from this computer to Lab as “tools.iso”.",
        tools.display()
    );
    // A store isn't a machine: the card names only the connection.
    lab.rt().wait_for("the upload's card", |ui| {
        shows(ui, &line) && shows(ui, "On Demo lab")
    });
    iso_file(dir.path(), "tools.iso");
    decide(&mut lab, &waiting, Answer::Approve);
    let up = answer(&lab.call("iso_upload", args));
    assert_eq!(up["state"], "done", "{up}");
    assert_eq!(up["iso"]["store"], "Lab", "{up}");
    assert_eq!(lab.mock.uploaded_files(), [iso, tools]);
}

/// A new machine whose upload outlasts `wait_s` sends the upload's progress, then answers that
/// it runs, with its activity id. activity_cancel stops it as the Activity list does, and its
/// ISO isn't left in the store. Going into the agent's own vApp under Full access, it asks
/// nothing: baud reads the vApp's owner before deciding (nothing has shown desktop-lab yet, and
/// an owner it doesn't know counts as someone else).
#[test]
fn a_long_create_runs_on_as_an_activity_until_cancelled() {
    let mut lab = lab(Mode::Full, (640, 480));
    let dir = tempfile::tempdir().unwrap();
    let iso = iso_file(dir.path(), "install-lab.iso");
    let gate = lab.mock.hold(Call::Upload, None);
    let source = json!({"blank": {"disk_gib": 8, "local_iso_path": iso}});
    let args = create(
        "slow-01",
        source,
        json!({"group": "desktop-lab", "wait_s": 1}),
    );
    let running = answer(&lab.call("vm_create", args));
    assert_eq!(running["state"], "running", "{running}");
    assert!(unasked(&mut lab), "its own vApp asked nothing");
    let id = running["id"].as_str().unwrap().to_owned();
    let hint = running["hint"].as_str().unwrap();
    assert!(
        hint.contains(&format!("activity_list with id \"{id}\"")),
        "{hint}"
    );
    let sent = lab.progress.0.lock().unwrap().clone();
    let uploading = |m: &str| m.starts_with("Creating slow-01: Uploading");
    assert!(
        sent.iter()
            .any(|p| p.message.as_deref().is_some_and(uploading)),
        "{sent:?}"
    );

    // The held upload goes on once the job is told to stop, and cleans up.
    let n: u64 = id.trim_start_matches("transfer/").parse().unwrap();
    let call = lab.start("activity_cancel", json!({"id": id}));
    let mut gate = Some(gate);
    let cancelled = lab.finish(call, |lab| {
        let state = lab.rt().state.app.transfer(n).map(|t| t.state.clone());
        if state == Some(TransferState::Cancelling)
            && let Some(gate) = gate.take()
        {
            gate.open();
        }
    });
    assert_eq!(answer(&cancelled)["state"], "cancelled");
    let isos = json!({"connection": CONN, "query": "install-lab"});
    assert_eq!(answer(&lab.call("iso_list", isos))["total"], 0);
    assert_eq!(lab.mock.calls(Call::CreateVm), 0);
}

/// When the VM step fails after a local ISO went up, the error names that ISO, so the next try
/// takes it from the store instead of uploading it again.
#[test]
fn an_iso_that_went_up_before_a_failed_create_is_named_for_the_next_try() {
    let mut lab = lab(Mode::Full, (640, 480));
    let dir = tempfile::tempdir().unwrap();
    let iso = iso_file(dir.path(), "install-lab.iso");
    // The demo has a VM of that name, which only the VM step finds.
    let source = json!({"blank": {"disk_gib": 8, "local_iso_path": iso}});
    let why = error(&lab.call("vm_create", create("agentbox", source, json!({}))));
    let id = "media-catalog-uploads/install-lab.iso";
    assert!(why.starts_with("Creating agentbox failed: "), "{why}");
    let kept = format!(
        " Uploads has install-lab.iso (id {id}): pass it as source.blank.iso to try again \
         without uploading it."
    );
    assert!(why.ends_with(&kept), "{why}");

    let source = json!({"blank": {"disk_gib": 8, "iso": id}});
    let made = answer(&lab.call("vm_create", create("web-02", source, json!({}))));
    assert_eq!(made["state"], "done", "{made}");
    assert_eq!(lab.mock.uploaded_files(), [iso], "not uploaded again");

    // Another file of that name isn't taken for one it uploaded: the store refuses it, and
    // the error offers nothing to try again with.
    let other = tempfile::tempdir().unwrap();
    let iso = iso_file(other.path(), "install-lab.iso");
    let source = json!({"blank": {"disk_gib": 8, "local_iso_path": iso}});
    let why = error(&lab.call("vm_create", create("web-04", source, json!({}))));
    let refused = "Creating web-04 failed: Uploads already has an image named install-lab.iso.";
    assert_eq!(why, refused);
}

/// A disk image, too, is read only once the owner allows it; one that names other files beside
/// it, such as a VMDK descriptor, is refused then: the owner was asked about it alone. Nothing
/// reaches the platform.
#[test]
fn a_disk_that_names_files_beside_it_is_refused_once_read() {
    let mut lab = lab(Mode::Ask, (640, 480));
    let dir = tempfile::tempdir().unwrap();
    let vmdk = dir.path().join("web.vmdk");
    let args = create("web-05", json!({"disk": {"path": vmdk}}), json!({}));
    let waiting = answer(&lab.call("vm_create", args.clone()));
    assert_eq!(asked(&mut lab, &waiting), [Key::CreateVm, Key::UploadLocal]);
    std::fs::write(dir.path().join("web-flat.vmdk"), vec![0; 1 << 20]).unwrap();
    let descriptor = "# Disk DescriptorFile\nversion=1\nCID=fffffffe\nparentCID=ffffffff\n\
                      createType=\"monolithicFlat\"\nRW 2048 FLAT \"web-flat.vmdk\" 0\n";
    std::fs::write(&vmdk, descriptor).unwrap();
    decide(&mut lab, &waiting, Answer::Approve);
    let why = error(&lab.call("vm_create", args));
    let refused = "web.vmdk is a VMDK descriptor, which names other files beside it; pass one \
                   file that holds it all, such as an OVA.";
    assert_eq!(why, refused);
    let platform = lab.mock.calls(Call::CreateVm) + lab.mock.calls(Call::Upload);
    assert_eq!(platform, 0);
}

/// A machine joining the vApp while the owner decides doesn't undo their answer: it's about the
/// new machine going there, and the vApp is decided again as baud last read it.
#[test]
fn an_answer_for_a_new_machine_holds_while_its_vapp_changes() {
    let mut lab = lab(Mode::Full, (640, 480));
    let pfsense = ObjectRef::new(lab.vm.conn, ObjectKind::Vm, "vm-pfsense");
    let shared = ObjectRef::new(lab.vm.conn, ObjectKind::VmGroup, "vapp-shared");
    let asks = lab.rt().state.mcp.asks.clone();
    let blank = json!({"blank": {"disk_gib": 8}});
    let call = lab.start(
        "vm_create",
        create("web-03", blank, json!({"group": "shared"})),
    );
    let mut before = None;
    let made = lab.finish(call, |lab| {
        let pending = (asks.list().into_iter()).find(|(_, s)| *s == AskState::Pending);
        let Some((ask, _)) = pending else { return };
        let seen = lab.rt().state.app.seen(&shared).record;
        match before {
            // pfsense-edge joins the vApp.
            None => {
                let mut vm = lab.mock.take_vm(&pfsense).unwrap();
                let name = "shared".into();
                vm.group = Some(VmGroup {
                    r#ref: shared.clone(),
                    name,
                });
                lab.mock.put_vm(vm);
                before = Some(seen);
            }
            Some(was) if was != seen => {
                let policy = &mut lab.rt().state.mcp.settings.policy;
                asks.answer(&ask.id, Answer::Approve, policy, Instant::now())
                    .unwrap();
            }
            // baud reads the vApp again once its list shows the new machine there.
            Some(_) => lab.rt().state.dispatch(Command::LoadGroup(shared.clone())),
        }
    });
    let made = answer(&made);
    assert_eq!(made["state"], "done", "{made}");
    assert_eq!(made["now"]["group"], "shared", "{made}");
}

/// The rules on the vApp a new machine goes into hold for it, and beat YOLO: an `others` Deny on
/// someone else's vApp blocks a create there, and an Ask asks.
#[test]
fn a_vapps_rules_hold_for_a_new_machine_in_it() {
    let mut lab = lab(Mode::Full, (640, 480));
    let shared = Scope::Machine {
        vm: ObjectRef::new(lab.vm.conn, ObjectKind::VmGroup, "vapp-shared"),
        identity: None,
        name: "shared".into(),
    };
    let blank = json!({"blank": {"disk_gib": 8}});
    let args = create("web-04", blank, json!({"group": "shared"}));
    let p = &mut lab.rt().state.mcp.settings.policy;
    p.yolo = true;
    _ = p.set_rule(Key::Others, shared.clone(), Some(policy::Value::Deny));
    assert_eq!(
        error(&lab.call("vm_create", args.clone())),
        "Blocked by the owner's setting for \"Act on someone else's machine\" on shared (a rule \
         on shared blocks it). Ask them to allow it under Agents in baud."
    );
    let p = &mut lab.rt().state.mcp.settings.policy;
    _ = p.set_rule(Key::Others, shared, Some(policy::Value::Ask));
    let waiting = answer(&lab.call("vm_create", args));
    assert_eq!(asked(&mut lab, &waiting), [Key::Others]);
    assert_eq!(lab.mock.calls(Call::CreateVm), 0);
}
