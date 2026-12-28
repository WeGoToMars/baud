//! vApp controls against a fake site holding one vApp of two VMs, `web` (with VMware Tools)
//! and `db` (without): what each control sends, and what is refused before anything is.

use std::time::Duration;

use baud_core::{
    Action, DenyReason, GroupChange, Groups, LeaseRenewal, PowerOp, SNAPSHOT_REPLACED,
    SnapshotSpec, TaskState, Verdict,
};

use super::*;

const DB: &str = "99999999-2222-4333-8444-555555555555";
const ORG: &str = "cccccccc-0000-4000-8000-000000000003";
const SNAPSHOT: &str = "dddddddd-0000-4000-8000-000000000004";
const DAY: Duration = Duration::from_secs(86_400);

/// What the fake vApp is like now: its VMs' status codes, whether it's deployed, the links it
/// offers (`rel`, or `rel /part` for one to `…/part`), whether it has a snapshot, and whether
/// a task runs on it.
struct State {
    codes: [i64; 2],
    deployed: bool,
    rels: Vec<&'static str>,
    snapshot: bool,
    busy: bool,
    /// Whether the site refuses to say the org's lease limits.
    limits_refused: bool,
}

/// Every link a vApp that is on offers our own user.
const ON: &[&str] = &[
    "power:powerOff",
    "power:shutdown",
    "power:reboot",
    "power:reset",
    "power:suspend",
    "undeploy",
    "edit",
    "edit /leaseSettingsSection/",
    "edit /owner",
    "recompose",
    "snapshot:create",
];

fn state(codes: [i64; 2], deployed: bool, rels: &[&'static str]) -> State {
    State {
        codes,
        deployed,
        rels: rels.to_vec(),
        snapshot: false,
        busy: false,
        limits_refused: false,
    }
}

/// One request: `METHOD path`, its content type and body.
type Sent = (String, String, String);

struct Fake {
    p: Arc<VcdProvider>,
    state: Arc<Mutex<State>>,
    sent: Arc<Mutex<Vec<Sent>>>,
}

impl Fake {
    fn group(&self) -> ObjectRef {
        let urn = format!("urn:vcloud:vapp:{VAPP}");
        ObjectRef::new(self.p.info().conn, ObjectKind::VmGroup, urn)
    }

    fn set(&self, s: State) {
        *self.state.lock().unwrap() = s;
    }

    /// The requests since the last call, without the session's.
    fn take(&self) -> Vec<Sent> {
        std::mem::take(&mut self.sent.lock().unwrap())
    }

    /// The writes since the last call, as `METHOD path`.
    fn writes(&self) -> Vec<String> {
        (self.take().into_iter())
            .map(|(line, ..)| line)
            .filter(|l| !l.starts_with("GET "))
            .collect()
    }

    async fn verdict(&self, action: Action) -> Verdict {
        let detail = Groups::get(&*self.p, &self.group()).await.unwrap();
        detail.actions.verdict(action)
    }

    async fn apply(&self, change: GroupChange) -> baud_core::Result<baud_core::TaskHandle> {
        Groups::apply(&*self.p, &self.group(), &change, None).await
    }
}

fn vapp_json(s: &State, at: &dyn Fn(&str) -> String) -> Value {
    let me = at(&format!("api/vApp/vapp-{VAPP}"));
    let links: Vec<Value> = (s.rels.iter())
        .map(|r| {
            let (rel, part) = r.split_once(' ').unwrap_or((r, ""));
            json!({"rel": rel, "href": format!("{me}{part}")})
        })
        .collect();
    let vm = |uuid: &str, name: &str, code: i64| json!({"href": at(&format!("api/vApp/vm-{uuid}")), "name": name, "status": code});
    let lease = json!({"_type": "LeaseSettingsSectionType", "deploymentLeaseInSeconds": 1_209_600,
                       "storageLeaseInSeconds": 0,
                       "deploymentLeaseExpiration": "2026-12-19T01:27:20.740-0600"});
    let tasks: &[Value] = if s.busy {
        &[json!({"status": "running"})]
    } else {
        &[]
    };
    json!({"href": me, "name": "lab", "description": "Course lab", "status": 4,
           "tasks": {"task": tasks},
           "deployed": s.deployed, "link": links, "section": [lease],
           "owner": {"user": {"name": "me", "href": at(&format!("api/admin/user/{ME}"))}},
           "children": {"vm": [vm(VM, "web", s.codes[0]), vm(DB, "db", s.codes[1])]}})
}

async fn fake() -> Fake {
    let state = Arc::new(Mutex::new(state([8, 8], false, &[])));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let (s, log) = (state.clone(), sent.clone());
    let server = Log::default().serve(move |req, base| {
        let at = |p: &str| base.join(p).unwrap().to_string();
        let s = s.lock().unwrap();
        let (vapp, p) = (format!("/api/vApp/vapp-{VAPP}"), req.path.as_str());
        let snapshots = format!("/cloudapi/1.0.0/vApp/urn:vcloud:vapp:{VAPP}/snapshots");
        if p != "/cloudapi/1.0.0/sessions" {
            let kind = req.headers.get("content-type").cloned().unwrap_or_default();
            let line = format!("{} {p}", req.method);
            log.lock().unwrap().push((line, kind, req.body.clone()));
        }
        match (req.method.as_str(), p) {
            ("POST", "/cloudapi/1.0.0/sessions") => {
                let user = json!({"id": format!("urn:vcloud:user:{ME}"), "name": "me"});
                let org = json!({"id": format!("urn:vcloud:org:{ORG}")});
                reply(200, json!({"user": user, "org": org})).header(ACCESS_TOKEN, "tok1")
            }
            ("GET", _) if p == vapp => reply(200, vapp_json(&s, &at)),
            ("GET", _) if p == snapshots => {
                let one = json!({"id": SNAPSHOT, "name": "before", "isCurrent": true,
                                 "state": "POWERED_OFF", "dateCreated": "2026-12-05T01:25:52.464-0600"});
                let values = if s.snapshot { vec![one] } else { vec![] };
                reply(200, json!({"resultTotal": values.len(), "values": values}))
            }
            ("GET", _) if p.starts_with("/api/query?type=vm") => {
                let rec = |uuid: &str, name: &str, tools: &str| {
                    json!({"href": at(&format!("api/vApp/vm-{uuid}")), "name": name,
                           "status": "POWERED_ON", "vmToolsStatus": tools,
                           "container": at(&vapp[1..]), "containerName": "lab"})
                };
                let recs = [
                    rec(VM, "web", "guestToolsCurrent"),
                    rec(DB, "db", "guestToolsNotInstalled"),
                ];
                reply(200, json!({"record": recs, "total": 2}))
            }
            ("GET", _) if p == format!("/api/admin/org/{ORG}/settings/vAppLeaseSettings") => {
                if s.limits_refused {
                    return reply(403, json!({"message": "Forbidden"}));
                }
                let limits = json!({"deploymentLeaseSeconds": 1_209_600, "storageLeaseSeconds": 0});
                reply(200, limits)
            }
            ("GET", _) if p == format!("{vapp}/leaseSettingsSection/") => {
                reply(200, vapp_json(&s, &at)["section"][0].clone())
            }
            ("GET", _) if p.starts_with("/api/query?type=user") => {
                let user = |name: &str, enabled: Value| {
                    json!({"name": name, "fullName": "", "isEnabled": enabled,
                           "href": at(&format!("api/admin/user/{name}"))})
                };
                let recs = [
                    user("ada", json!(true)),
                    user("bo", json!(false)),
                    user("cy", Value::Null),
                ];
                reply(200, json!({"record": recs, "total": 3}))
            }
            ("GET", _) if p.starts_with("/api/task/") => {
                reply(200, json!({"href": at(&p[1..]), "status": "running"}))
            }
            ("PUT", _) if p == format!("{vapp}/owner") => Resp::new(204, ""),
            (_, _) if p.starts_with(&snapshots) => {
                Resp::new(202, "").header("location", at("api/task/t"))
            }
            ("POST" | "PUT" | "DELETE", _) if p.starts_with(&vapp) => {
                reply(202, json!({"href": at("api/task/t"), "status": "running"}))
            }
            _ => reply(404, json!({})),
        }
    });
    Fake {
        p: provider(server.url.clone()).await,
        state,
        sent,
    }
}

fn wrong(hint: &'static str) -> Verdict {
    Verdict::Denied(DenyReason::WrongState { hint })
}

/// The vApp's details, and a verdict per control from the links it offers: without a link,
/// the state says why where it explains it (a running task among it), else the account
/// can't. Power off is refused while the vApp is suspended and nothing in it runs, even though
/// `undeploy` is offered (an undeploy would leave it suspended); with a VM running it undeploys.
/// Shut down needs VMware Tools in every running VM.
#[tokio::test]
async fn a_vapps_verdicts_follow_its_links_and_state() {
    let f = fake().await;
    f.set(state([4, 4], true, ON));
    let d = Groups::get(&*f.p, &f.group()).await.unwrap();
    assert_eq!(
        (d.name.as_str(), d.description.as_deref()),
        ("lab", Some("Course lab"))
    );
    assert_eq!(d.owner.map(|o| o.name).as_deref(), Some("me"));
    // By name: the server lists them in no fixed order.
    let ids: Vec<&str> = d.machines.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        [format!("urn:vcloud:vm:{DB}"), format!("urn:vcloud:vm:{VM}")]
    );
    let v = |a| d.actions.verdict(a);
    let db_without_tools = Verdict::Denied(DenyReason::Blocked(
        "VMware Tools isn't installed in db".into(),
    ));
    assert_eq!(v(Action::Power(PowerOp::Shutdown)), db_without_tools);
    assert_eq!(v(Action::Power(PowerOp::Reboot)), db_without_tools);
    for allowed in [
        Action::Power(PowerOp::Off),
        Action::Power(PowerOp::Reset),
        Action::Rename,
        Action::EditLease,
        Action::ChangeOwner,
        Action::AddVm,
        Action::SnapshotCreate,
    ] {
        assert_eq!(v(allowed), Verdict::Allowed, "{allowed:?}");
    }
    assert_eq!(
        v(Action::Power(PowerOp::On)),
        wrong("The vApp is already on")
    );
    assert_eq!(v(Action::Delete), wrong("Power off the vApp first"));
    assert_eq!(v(Action::SnapshotRevert), wrong("The vApp has no snapshot"));
    let not_suspended = wrong("The vApp isn't suspended");
    assert_eq!(v(Action::Power(PowerOp::Resume)), not_suspended);
    assert_eq!(v(Action::DiscardSuspended), not_suspended);
    // Tools matter only in the VMs that run.
    f.set(state([4, 8], true, ON));
    let shutdown = f.verdict(Action::Power(PowerOp::Shutdown)).await;
    assert_eq!(shutdown, Verdict::Allowed);

    let suspended = [
        "power:powerOn",
        "power:powerOff",
        "discardState",
        "undeploy",
    ];
    f.set(state([21, 21], true, &suspended));
    let discard = wrong("Discard the suspended state first");
    assert_eq!(f.verdict(Action::Power(PowerOp::Off)).await, discard);
    assert_eq!(f.verdict(Action::Delete).await, discard);
    assert_eq!(f.verdict(Action::DiscardSuspended).await, Verdict::Allowed);
    assert_eq!(
        f.verdict(Action::Power(PowerOp::Resume)).await,
        Verdict::Allowed
    );
    // One VM running, one suspended: Power off stops the running one, so it comes first.
    f.set(state([4, 21], true, &suspended));
    assert_eq!(
        f.verdict(Action::Power(PowerOp::Off)).await,
        Verdict::Allowed
    );
    assert_eq!(
        f.verdict(Action::Delete).await,
        wrong("Power off the vApp first")
    );

    // A running task takes the links away for its length.
    f.set(State {
        busy: true,
        ..state([8, 8], false, &["power:powerOn"])
    });
    assert_eq!(f.verdict(Action::Rename).await, wrong("The vApp is busy"));

    // Off and undeployed, with a snapshot, for a role that may give it away but not edit it:
    // each edit link grants only its own control.
    let rels = [
        "power:powerOn",
        "remove",
        "snapshot:revertToCurrent",
        "edit /owner",
    ];
    f.set(State {
        snapshot: true,
        ..state([8, 8], false, &rels)
    });
    let d = Groups::get(&*f.p, &f.group()).await.unwrap();
    assert_eq!(d.snapshot.map(|s| s.name).as_deref(), Some("before"));
    let v = |a| d.actions.verdict(a);
    let not_allowed = Verdict::Denied(DenyReason::NoPermission { detail: None });
    assert_eq!(v(Action::Delete), Verdict::Allowed);
    assert_eq!(v(Action::SnapshotRevert), Verdict::Allowed);
    assert_eq!(v(Action::SnapshotDelete), not_allowed);
    assert_eq!(v(Action::Rename), not_allowed);
    assert_eq!(v(Action::EditLease), not_allowed);
    assert_eq!(v(Action::AddVm), not_allowed);
    assert_eq!(v(Action::ChangeOwner), Verdict::Allowed);
    assert_eq!(
        v(Action::SnapshotCreate),
        wrong("The vApp has a snapshot already")
    );
    assert_eq!(
        v(Action::Power(PowerOp::Off)),
        wrong("The vApp is already off")
    );
    let off = wrong("The vApp must be powered on");
    assert_eq!(v(Action::Power(PowerOp::Shutdown)), off);
    // Its author, without the right to give it away.
    f.set(state(
        [8, 8],
        false,
        &["edit", "edit /leaseSettingsSection/"],
    ));
    assert_eq!(f.verdict(Action::ChangeOwner).await, not_allowed);
}

/// Power off undeploys the vApp (`power/action/powerOff` would leave its runtime lease
/// running and delete unavailable), the other operations go to the vApp's power actions, and
/// once it's off Delete deletes the vApp. Refused before anything is sent: Power off on a
/// suspended vApp, and Shut down while a running VM has no VMware Tools.
#[tokio::test]
async fn a_group_power_off_is_an_undeploy() {
    let f = fake().await;
    let vapp = format!("/api/vApp/vapp-{VAPP}");
    f.set(state([4, 4], true, ON));
    let off = f.apply(GroupChange::Power(PowerOp::Off)).await.unwrap();
    assert_eq!(off.info.target, Some(f.group()));
    assert_eq!(off.info.target_name.as_deref(), Some("lab"));
    let (line, kind, body) = f.take().pop().unwrap();
    assert_eq!(line, format!("POST {vapp}/action/undeploy"));
    assert_eq!(kind, "application/vnd.vmware.vcloud.undeployVAppParams+xml");
    assert!(
        body.contains("<UndeployPowerAction>powerOff</UndeployPowerAction>"),
        "{body}"
    );
    f.apply(GroupChange::Power(PowerOp::Reset)).await.unwrap();
    assert_eq!(f.writes(), [format!("POST {vapp}/power/action/reset")]);
    let refused = f.apply(GroupChange::Power(PowerOp::Shutdown)).await;
    assert!(
        matches!(refused, Err(Error::InvalidState { .. })),
        "{refused:?}"
    );

    f.set(state(
        [21, 21],
        true,
        &["power:powerOff", "discardState", "undeploy"],
    ));
    let refused = f.apply(GroupChange::Power(PowerOp::Off)).await;
    assert!(
        matches!(&refused, Err(Error::InvalidState { message, .. })
            if message == "Discard the suspended state first"),
        "{refused:?}"
    );
    assert_eq!(f.writes(), Vec::<String>::new(), "nothing sent");
    f.apply(GroupChange::DiscardSuspended).await.unwrap();
    assert_eq!(
        f.writes(),
        [format!("POST {vapp}/action/discardSuspendedState")]
    );

    f.set(state([8, 8], false, &["power:powerOn", "remove"]));
    // Confirmed for one machine, while the vApp's last read lists two.
    let mut machines = Groups::get(&*f.p, &f.group()).await.unwrap().machines;
    let one = &machines[..1];
    let refused = Groups::apply(&*f.p, &f.group(), &GroupChange::Delete, Some(one)).await;
    assert_eq!(
        refused.unwrap_err().user_message(),
        baud_core::GROUP_CHANGED
    );
    assert_eq!(f.writes(), Vec::<String>::new(), "nothing sent");
    machines.reverse();
    Groups::apply(&*f.p, &f.group(), &GroupChange::Delete, Some(&machines))
        .await
        .unwrap();
    assert_eq!(f.writes(), [format!("DELETE {vapp}")]);
    let deleted = f.apply(GroupChange::Delete).await.unwrap();
    assert_eq!(deleted.info.state, TaskState::Running);
    assert_eq!(f.writes(), [format!("DELETE {vapp}")]);
}

/// The org's limits come from its vApp lease settings (0 sets none). Cloud Director shortens
/// a length over them without saying so, so such a change is refused with nothing sent but
/// the read of the limits; one within them puts the new lengths in the lease section. Where
/// the site won't tell its limits, the server decides.
#[tokio::test]
async fn lease_lengths_over_the_orgs_limits_are_refused_before_sending() {
    let f = fake().await;
    f.set(state([8, 8], false, &["edit /leaseSettingsSection/"]));
    let limits = Groups::lease_limits(&*f.p, &f.group()).await.unwrap();
    assert_eq!((limits.runtime, limits.storage), (Some(DAY * 14), None));
    f.take();
    let lengths = |runtime, storage| {
        GroupChange::Leases(LeaseRenewal {
            runtime_lease: Some(runtime),
            storage_lease: storage,
        })
    };
    let refused = f.apply(lengths(DAY * 15, None)).await;
    assert!(
        matches!(&refused, Err(Error::Invalid { message, .. })
            if message == "The runtime lease can be at most 14 d."),
        "{refused:?}"
    );
    let limits = format!("GET /api/admin/org/{ORG}/settings/vAppLeaseSettings");
    let lines: Vec<String> = f.take().into_iter().map(|(l, ..)| l).collect();
    assert_eq!(lines, [limits]);

    f.apply(lengths(DAY * 7, Some(DAY * 400))).await.unwrap();
    let (line, _, body) = f.take().pop().unwrap();
    assert_eq!(
        line,
        format!("PUT /api/vApp/vapp-{VAPP}/leaseSettingsSection/")
    );
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["deploymentLeaseInSeconds"], 7 * 86_400);
    assert_eq!(body["storageLeaseInSeconds"], 400 * 86_400);

    f.set(State {
        limits_refused: true,
        ..state([8, 8], false, &["edit /leaseSettingsSection/"])
    });
    f.apply(lengths(DAY * 15, None)).await.unwrap();
    assert_eq!(
        f.writes(),
        [format!("PUT /api/vApp/vapp-{VAPP}/leaseSettingsSection/")]
    );
}

/// Rename sends the name with the description, which the server requires; an empty name, a
/// name over 128 UTF-16 units and a description over 256 (what the server counts) are refused
/// with nothing sent, and the longest it keeps go.
#[tokio::test]
async fn an_edit_sends_the_name_and_description() {
    let f = fake().await;
    f.set(state([8, 8], false, &["edit"]));
    let edit = |name: &str, description: &str| GroupChange::Edit {
        name: name.into(),
        description: description.into(),
    };
    let emoji = format!("{}😀", "a".repeat(255));
    for (name, description) in [(" ", ""), (&"x".repeat(129), ""), ("lab", &emoji)] {
        let refused = f.apply(edit(name, description)).await;
        assert!(matches!(refused, Err(Error::Invalid { .. })), "{refused:?}");
    }
    assert!(f.take().is_empty(), "nothing sent");
    // The longest name and description the server keeps.
    f.apply(edit(&"é".repeat(128), &"é".repeat(256)))
        .await
        .unwrap();
    f.apply(edit("lab 2", "line\n«ünï» ✓ & <b>")).await.unwrap();
    let (line, kind, body) = f.take().pop().unwrap();
    assert_eq!(line, format!("PUT /api/vApp/vapp-{VAPP}"));
    assert!(
        kind.starts_with("application/vnd.vmware.vcloud.vApp+json"),
        "{kind}"
    );
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body,
        json!({"name": "lab 2", "description": "line\n«ünï» ✓ & <b>"})
    );
}

/// The owner picker lists the org's users but the disabled ones (the query can't filter on
/// it), and the change puts the chosen user's href, which the server answers with 204 and no
/// task: the handle has ended.
#[tokio::test]
async fn the_owner_goes_to_an_org_user_without_a_task() {
    let f = fake().await;
    f.set(state([4, 4], true, ON));
    let users = Groups::users(&*f.p, &f.group()).await.unwrap();
    let names: Vec<&str> = users.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(names, ["ada", "cy"]);
    let (line, ..) = f.take().pop().unwrap();
    assert!(line.contains("sortAsc=name"), "{line}");

    let handle = f
        .apply(GroupChange::Owner(users[1].id.clone()))
        .await
        .unwrap();
    assert_eq!(handle.info.state, TaskState::Succeeded);
    let sent = f.take();
    let (line, kind, body) = sent.iter().find(|(l, ..)| l.starts_with("PUT")).unwrap();
    assert_eq!(line, &format!("PUT /api/vApp/vapp-{VAPP}/owner"));
    assert!(
        kind.starts_with("application/vnd.vmware.vcloud.owner+json"),
        "{kind}"
    );
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body, json!({"user": {"href": users[1].id}}));
    assert!(!sent.iter().any(|(l, ..)| l.starts_with("GET /api/task")));
}

/// The vApp's snapshot goes through its CloudAPI collection, as a VM's does: taken with the
/// name, memory and quiesce asked, reverted to and removed by the id the list gave.
#[tokio::test]
async fn a_vapp_snapshot_goes_through_its_cloudapi_collection() {
    let f = fake().await;
    let at = format!("/cloudapi/1.0.0/vApp/urn:vcloud:vapp:{VAPP}/snapshots");
    f.set(state([8, 8], false, &["snapshot:create"]));
    let spec = SnapshotSpec {
        name: "before".into(),
        description: None,
        memory: false,
        quiesce: false,
    };
    f.apply(GroupChange::TakeSnapshot(spec)).await.unwrap();
    let sent = f.take();
    let (_, kind, body) = sent
        .iter()
        .find(|(l, ..)| *l == format!("POST {at}"))
        .unwrap();
    assert_eq!(kind, "application/json");
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        body,
        json!({"name": "before", "memory": false, "quiesce": false})
    );

    let rels = ["snapshot:revertToCurrent", "snapshot:removeAll"];
    f.set(State {
        snapshot: true,
        ..state([8, 8], false, &rels)
    });
    let now = Groups::get(&*f.p, &f.group())
        .await
        .unwrap()
        .snapshot
        .unwrap()
        .r#ref;
    // Confirmed for a snapshot since replaced: nothing is sent.
    let old = ObjectRef::new(now.conn, ObjectKind::Snapshot, "an-older-one");
    for change in [
        GroupChange::RevertSnapshot(old.clone()),
        GroupChange::RemoveSnapshot(old.clone()),
    ] {
        let why = f.apply(change).await.unwrap_err();
        assert_eq!(why.user_message(), SNAPSHOT_REPLACED);
    }
    assert_eq!(f.writes(), Vec::<String>::new());
    let revert = GroupChange::RevertSnapshot(now.clone());
    f.apply(revert).await.unwrap();
    f.apply(GroupChange::RemoveSnapshot(now)).await.unwrap();
    let one = format!("{at}/{SNAPSHOT}");
    assert_eq!(
        f.writes(),
        [format!("POST {one}/revert"), format!("DELETE {one}")]
    );
}
