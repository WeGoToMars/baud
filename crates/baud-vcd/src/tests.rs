//! The provider against a fake Cloud Director on 127.0.0.1, its certificate pinned: sessions,
//! task watches and secrets.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use baud_core::{
    Change, Confirmed, ConnectionId, Error, HardwareChange, ImageKind, IsoImage, LocalImage, NewVm,
    ObjectKind, ObjectRef, OsFamily, Progress, PropertyValues, Provider, Provisioning,
    SnapshotSpec, Trust, VmSource, VmdkVariant, conformance,
};
use baud_net::testing::{CERT_SHA256, Req, Resp, Server, Sessions, tls_server};
use futures::StreamExt;
use secrecy::SecretString;
use serde_json::{Value, json};
use url::Url;

use crate::{VcdConfig, VcdProvider, connect};

mod groups;

fn reply(status: u16, body: Value) -> Resp {
    Resp::new(status, body.to_string())
}

/// A login reply with token `tok<n>`.
fn session(n: usize) -> Resp {
    reply(200, json!({"user": {}, "org": {}})).header(ACCESS_TOKEN, format!("tok{n}"))
}

const ACCESS_TOKEN: &str = "x-vmware-vcloud-access-token";

fn config(url: Url) -> VcdConfig {
    VcdConfig {
        conn: ConnectionId::new(),
        endpoint: url,
        org: "Org".into(),
        user: "u".into(),
        password: SecretString::from("p"),
        vdc: None,
        tls: Trust::PinSha256(CERT_SHA256.into()),
    }
}

async fn provider(url: Url) -> Arc<VcdProvider> {
    connect(config(url)).await.unwrap()
}

fn vm(p: &VcdProvider) -> ObjectRef {
    let id = "urn:vcloud:vm:11111111-2222-4333-8444-555555555555";
    ObjectRef::new(p.info().conn, ObjectKind::Vm, id)
}

/// A site whose sessions `sessions` hands out: login `n`'s token is `tok<n>`, and logout ends
/// them. `p` is signed in.
struct Site {
    p: Arc<VcdProvider>,
    sessions: Arc<Sessions>,
}

async fn site() -> Site {
    let sessions = Arc::new(Sessions::default());
    let s = sessions.clone();
    let server = tls_server(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/cloudapi/1.0.0/sessions") => {
                return s.login().map_or_else(
                    || reply(401, json!({"message": "bad credentials"})),
                    session,
                );
            }
            ("DELETE", "/cloudapi/1.0.0/sessions/current") => {
                s.expire(0);
                return reply(204, json!({}));
            }
            _ => {}
        }
        let token = req.headers.get("authorization");
        let token = token.and_then(|a| a.strip_prefix("Bearer tok")?.parse().ok());
        if !s.valid(token) {
            return reply(401, json!({"message": "expired"}));
        }
        if req.path.starts_with("/api/query?type=vm") {
            return reply(200, json!({"record": [], "total": 0}));
        }
        reply(404, json!({}))
    });
    Site {
        p: provider(server.url.clone()).await,
        sessions,
    }
}

/// Once the server refuses the password (changed, locked or disabled), it isn't sent
/// again until the user signs in anew.
#[tokio::test]
async fn a_refused_password_is_not_sent_again() {
    let s = site().await;
    s.sessions.refuse();
    conformance::refused_login_is_final(&*s.p, &vm(&s.p), &|| s.sessions.logins()).await;
}

#[tokio::test]
async fn a_second_401_ends_the_feed() {
    let sessions = Arc::new(Sessions::default());
    let attempts = sessions.clone();
    let server = tls_server(move |req| {
        if req.path == "/cloudapi/1.0.0/sessions" {
            return session(attempts.login().unwrap());
        }
        reply(401, json!({"message": "expired"}))
    });
    let p = provider(server.url.clone()).await;
    for feed in [p.changes(), p.changes()] {
        let changes = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            feed.take(2).collect::<Vec<_>>(),
        )
        .await
        .expect("the feed ends");
        assert!(matches!(changes[..], [Change::SessionLost { .. }]));
    }
    assert_eq!(sessions.logins(), 2, "a single retry across subscribers");
}

/// A login reply for the user `ME`, with token `tok1`.
fn my_session() -> Resp {
    let user = json!({"id": format!("urn:vcloud:user:{ME}"), "name": "me"});
    reply(200, json!({"user": user, "org": {}})).header(ACCESS_TOKEN, "tok1")
}

const ME: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

/// The Activity list's tasks: two queries by the user's name, one for every unfinished task and
/// one for those that ended since the time given, merged newest first; a task that ended
/// between them is listed once, ended. Each unfinished one is read for its cancel link, and a
/// failure's whole message is read once and kept (a record holds its first line).
#[tokio::test]
async fn recent_lists_own_tasks_with_cancel_verdicts_and_whole_errors() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    let url = tls_server(move |req| {
        let href = |id: &str| format!("https://vcd.example/api/task/{id}");
        let rec = |id: &str, status: &str, start: &str| {
            json!({"href": href(id), "name": "vappDeploy", "status": status,
                "object": "https://vcd.example/api/vApp/vm-11111111-2222-4333-8444-555555555555",
                "objectName": "web", "objectType": "vm", "ownerName": "me",
                "startDate": start, "message": "first line"})
        };
        let task = |id: &str, status: &str, extra: Value| {
            let mut t = json!({"href": href(id), "status": status});
            t.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            reply(200, t)
        };
        let path = req.path.as_str();
        if path.starts_with("/api/") {
            log.lock().unwrap().push(path.to_owned());
        }
        match (req.method.as_str(), path) {
            ("POST", "/cloudapi/1.0.0/sessions") => my_session(),
            (_, p) if p.starts_with("/api/query?type=task") && p.contains("endDate") => reply(
                200,
                json!({"record": [
                    rec("t2", "success", "2026-12-04T10:03:00.000Z"),
                    rec("t3", "error", "2026-12-04T10:02:00.000Z"),
                    rec("t4", "success", "2026-12-04T10:01:00.000Z"),
                ]}),
            ),
            (_, p) if p.starts_with("/api/query?type=task") => reply(
                200,
                json!({"record": [
                    rec("t1", "running", "2026-12-04T10:04:00.000Z"),
                    rec("t2", "running", "2026-12-04T10:03:00.000Z"),
                    rec("t0", "running", "2026-12-01T08:00:00.000Z"),
                ]}),
            ),
            (_, "/api/task/t1") => task("t1", "running", json!({"link": [{"rel": "task:cancel"}]})),
            (_, "/api/task/t0") => task("t0", "running", json!({"link": []})),
            (_, "/api/task/t3") => task(
                "t3",
                "error",
                json!({"error": {"message": "[ 1f2e ] first line\nsecond line"}}),
            ),
            _ => reply(404, json!({})),
        }
    })
    .url;
    let p = provider(url).await;
    let since = std::time::UNIX_EPOCH + Duration::from_secs(1_796_000_000);
    for _ in 0..2 {
        let tasks = p.tasks().recent(since).await.unwrap();
        let got: Vec<_> = (tasks.iter())
            .map(|t| (&*t.r#ref.id, t.state, t.cancellable))
            .collect();
        use baud_core::TaskState::{Failed, Running, Succeeded};
        assert_eq!(
            got,
            [
                ("t1", Running, true),
                ("t2", Succeeded, false),
                ("t3", Failed, false),
                ("t4", Succeeded, false),
                ("t0", Running, false)
            ]
        );
        assert!(tasks.iter().all(|t| t.user.as_deref() == Some("me")));
        let error = tasks[2].error.as_ref().unwrap();
        assert_eq!(error.message, "first line\nsecond line");
        assert_eq!(tasks[0].target_name.as_deref(), Some("web"));
    }
    let asked = asked.lock().unwrap();
    let mut filters: Vec<String> = (asked.iter())
        .filter_map(|p| p.strip_prefix("/api/query?"))
        .filter_map(|q| {
            let mut pairs = url::form_urlencoded::parse(q.as_bytes());
            pairs
                .find(|(k, _)| k == "filter")
                .map(|(_, v)| v.into_owned())
        })
        .collect();
    filters.sort();
    filters.dedup();
    let mine = "ownerName==me;name!=jobAcquireScreenTicket";
    assert_eq!(
        filters,
        [
            format!(
                "{mine};(status==queued,status==preRunning,status==running,status==expectingAction)"
            ),
            format!("{mine};endDate=ge=2026-11-30T00:53:20.000Z"),
        ]
    );
    let reads = |id: &str| asked.iter().filter(|p| p.ends_with(id)).count();
    let reads = (
        reads("/t1"),
        reads("/t0"),
        reads("/t2"),
        reads("/t3"),
        reads("/t4"),
    );
    assert_eq!(reads, (2, 2, 0, 1, 0));
}

/// A VM's actions name the vApp deleting it may take with it.
#[tokio::test]
async fn a_delete_names_the_vapp_it_may_take() {
    let url = tls_server(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/cloudapi/1.0.0/sessions") => session(1),
        (_, p) if p.starts_with("/api/query?type=vm") => {
            let href = "https://vcd.example/api/vApp/vm-11111111-2222-4333-8444-555555555555";
            let rec = json!({"href": href, "name": "web", "status": "POWERED_OFF",
                             "containerName": "lab", "isVAppTemplate": false});
            reply(200, json!({"record": [rec], "total": 1}))
        }
        (_, p) if p.starts_with("/api/vApp/vm-") => reply(200, json!({"link": []})),
        _ => reply(404, json!({})),
    })
    .url;
    let p = provider(url).await;
    // A VM no list has shown yet (one just made) still names it.
    let set = p.allowed_actions(&vm(&p)).await.unwrap();
    assert_eq!(set.deletes_group.as_deref(), Some("lab"));
}

/// A create past the site's snapshot cap shows the server's sentence once, with its
/// request id once, and the provider's snapshot features don't change after it.
#[tokio::test]
async fn a_refused_snapshot_shows_the_servers_message() {
    const ID: &str = "42216ba4-6c1e-4f3a-9b7d-0e8f1a2b3c4d";
    let url = tls_server(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/cloudapi/1.0.0/sessions") => session(1),
        (
            "POST",
            "/cloudapi/1.0.0/vm/urn:vcloud:vm:11111111-2222-4333-8444-555555555555/snapshots",
        ) => {
            assert_eq!(
                serde_json::from_str::<Value>(&req.body).unwrap(),
                json!({"name": "second", "memory": true, "quiesce": false})
            );
            reply(
                400,
                json!({"minorErrorCode": "BAD_REQUEST",
                   "message": format!("[ {ID} ] vApp/VM reached its snapshot limit of 1")}),
            )
            .header("x-vmware-vcloud-request-id", ID)
        }
        _ => reply(404, json!({})),
    })
    .url;
    let p = provider(url).await;
    let snaps = p.snapshots().unwrap();
    let before = snaps.features();
    let spec = SnapshotSpec {
        name: "second".into(),
        description: None,
        memory: true,
        quiesce: false,
    };
    let refused = snaps.create(&vm(&p), spec).await.unwrap_err();
    assert!(matches!(refused, Error::Invalid { .. }));
    assert_eq!(
        refused.user_message(),
        format!("vApp/VM reached its snapshot limit of 1 (request {ID})")
    );
    assert_eq!(snaps.features(), before);
}

/// Once a VM made from a disk image is complete, failing to delete its staging
/// template leaves the template, keeps the VM, and tells the user.
#[tokio::test]
async fn a_failed_staging_template_delete_keeps_the_new_vm() {
    const VDC: &str = "aaaaaaaa-0000-4000-8000-000000000009";
    const CATALOG: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const NEW_VM: &str = "bbbbbbbb-0000-4000-8000-000000000001";
    let base = Arc::new(OnceLock::<Url>::new());
    let deleted = Arc::new(AtomicUsize::new(0));
    let (b, d) = (base.clone(), deleted.clone());
    let url = tls_server(move |req| {
        let at = |p: &str| b.get().unwrap().join(p).unwrap().to_string();
        let ok = |v| reply(200, v);
        let p = req.path.as_str();
        match (req.method.as_str(), p) {
            ("POST", "/cloudapi/1.0.0/sessions") => session(1),
            ("GET", _) if p == format!("/api/vdc/{VDC}") => ok(json!({
                "name": "VDC", "href": at(&format!("api/vdc/{VDC}")),
                "link": [{"rel": "add",
                          "href": at(&format!("api/vdc/{VDC}/action/instantiateVAppTemplate"))}],
                "capabilities": {"supportedHardwareVersions": {"supportedHardwareVersion":
                    [{"name": "vmx-21", "isDefault": true}]}},
            })),
            ("GET", _) if p == format!("/api/catalog/{CATALOG}") => ok(json!({
                "name": "Cat", "href": at(&format!("api/catalog/{CATALOG}")),
                "link": [{"rel": "add", "href": at(&format!("api/catalog/{CATALOG}/action/upload"))}],
            })),
            ("POST", _) if p.ends_with("/action/upload") => {
                ok(json!({"entity": {"href": at("api/vAppTemplate/vappTemplate-t")}}))
            }
            ("GET", "/api/vAppTemplate/vappTemplate-t") => ok(json!({
                "name": "staging", "tasks": {"task": []},
                "files": {"file": [
                    {"name": "descriptor.ovf", "size": -1,
                     "link": [{"rel": "upload:default", "href": at("transfer/x/descriptor.ovf")}]},
                    {"name": "disk1.vmdk", "size": 1024,
                     "link": [{"rel": "upload:default", "href": at("transfer/x/disk1.vmdk")}]}]},
                "children": {"vm": [{"href": at("api/vAppTemplate/vm-tv"), "name": "tv"}]},
            })),
            ("PUT", _) if p.starts_with("/transfer/") => ok(json!({})),
            ("POST", _) if p.ends_with("/action/instantiateVAppTemplate") => reply(
                201,
                json!({"href": at("api/vApp/vapp-a"),
                       "tasks": {"task": [{"href": at("api/task/inst"), "status": "success"}]}}),
            ),
            ("GET", "/api/vApp/vapp-a") => ok(json!({
                "href": at("api/vApp/vapp-a"), "tasks": {"task": []},
                "children": {"vm": [{"href": at(&format!("api/vApp/vm-{NEW_VM}")), "name": "new"}]},
            })),
            ("GET", _) if p == format!("/api/vApp/vm-{NEW_VM}") => ok(json!({
                "name": "new", "status": 8,
                "section": [{"_type": "VmSpecSectionType", "numCpus": 1, "numCoresPerSocket": 1,
                             "memoryResourceMb": {"configured": 512}}],
            })),
            // The one thing that fails.
            ("DELETE", "/api/vAppTemplate/vappTemplate-t") => {
                reply(500, json!({"message": "Contact your cloud administrator."}))
            }
            ("DELETE", _) => {
                d.fetch_add(1, SeqCst);
                reply(202, json!({"href": at("api/task/del"), "status": "success"}))
            }
            _ => reply(404, json!({})),
        }
    })
    .url;
    base.set(url.clone()).unwrap();
    let p = provider(url).await;
    let conn = p.info().conn;
    let dir = baud_image::scratch_dir("baud-vcd-test-").unwrap();
    let disk = dir.path().join("disk.vmdk");
    std::fs::write(&disk, vec![7u8; 1024]).unwrap();
    let spec = NewVm {
        name: "new".into(),
        place: ObjectRef::new(conn, ObjectKind::Vdc, format!("urn:vcloud:vdc:{VDC}")),
        storage: None,
        network: None,
        cpus: Some(1),
        memory_mib: Some(512),
        guest_os: None,
        firmware: None,
        nested_virtualization: false,
        source: VmSource::Disk {
            image: LocalImage {
                path: disk,
                kind: ImageKind::Vmdk(VmdkVariant::StreamOptimized),
                compression: None,
                file_bytes: 1024,
                virtual_bytes: Some(1 << 20),
                appliance: None,
                unconvertible: None,
                warnings: Vec::new(),
            },
            grow_to_gib: None,
            store: Some(ObjectRef::new(
                conn,
                ObjectKind::Catalog,
                format!("urn:vcloud:catalog:{CATALOG}"),
            )),
        },
        power_on: false,
        group: None,
    };
    let progress = Progress::ignore();
    let made = p.create_vm(spec, progress.clone()).await;
    assert_eq!(
        made.map_err(|e| e.user_message()).unwrap().id.as_str(),
        format!("urn:vcloud:vm:{NEW_VM}")
    );
    assert_eq!(
        deleted.load(SeqCst),
        0,
        "nothing but the template was deleted"
    );
    let notes = progress.take_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with("Couldn't clean up the template uploaded for new"),
        "{notes:?}"
    );
}

/// An appliance at a size, with a property set: its descriptor goes up at that size, without
/// the disk file only another size uses, and the value goes into the new VM's product sections
/// before it first starts.
#[tokio::test]
async fn an_appliance_goes_up_at_its_size_with_its_values_set_before_it_starts() {
    const VDC: &str = "aaaaaaaa-0000-4000-8000-000000000009";
    const CATALOG: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const VM: &str = "/api/vApp/vm-bbbbbbbb-0000-4000-8000-000000000001";
    const SECTIONS: &str = r#"<ProductSectionList xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1"><ovf:ProductSection><ovf:Property ovf:key="workers" ovf:type="uint16" ovf:value="4"/></ovf:ProductSection></ProductSectionList>"#;
    let (log, puts) = (Log::default(), Arc::new(Mutex::new(Vec::new())));
    let put = puts.clone();
    let server = log.serve(move |req, base| {
        let at = |p: &str| base.join(p).unwrap().to_string();
        let ok = |v| reply(200, v);
        let task = |id: &str| json!({"href": at(&format!("api/task/{id}")), "status": "success"});
        let p = req.path.as_str();
        if req.method == "PUT" {
            put.lock().unwrap().push((p.to_owned(), req.body.clone()));
        }
        match (req.method.as_str(), p) {
            ("POST", "/cloudapi/1.0.0/sessions") => session(1),
            ("GET", _) if p == format!("/api/vdc/{VDC}") => ok(json!({
                "name": "VDC", "href": at(&format!("api/vdc/{VDC}")),
                "link": [{"rel": "add",
                          "href": at(&format!("api/vdc/{VDC}/action/instantiateVAppTemplate"))}],
                "capabilities": {"supportedHardwareVersions": {"supportedHardwareVersion":
                    [{"name": "vmx-21", "isDefault": true}]}},
            })),
            ("GET", _) if p == format!("/api/catalog/{CATALOG}") => ok(json!({
                "name": "Cat", "href": at(&format!("api/catalog/{CATALOG}")),
                "link": [{"rel": "add", "href": at(&format!("api/catalog/{CATALOG}/action/upload"))}],
            })),
            ("POST", _) if p.ends_with("/action/upload") => {
                ok(json!({"entity": {"href": at("api/vAppTemplate/vappTemplate-t")}}))
            }
            ("GET", "/api/vAppTemplate/vappTemplate-t") => ok(json!({
                "name": "staging", "tasks": {"task": []},
                "files": {"file": [
                    {"name": "descriptor.ovf", "size": -1,
                     "link": [{"rel": "upload:default", "href": at("transfer/x/descriptor.ovf")}]},
                    {"name": "disk1.vmdk", "size": 512,
                     "link": [{"rel": "upload:default", "href": at("transfer/x/disk1.vmdk")}]},
                    {"name": "data.vmdk", "size": 512,
                     "link": [{"rel": "upload:default", "href": at("transfer/x/data.vmdk")}]}]},
                "children": {"vm": [{"href": at("api/vAppTemplate/vm-tv"), "name": "tv"}]},
            })),
            ("PUT", _) if p.starts_with("/transfer/") => ok(json!({})),
            ("POST", _) if p.ends_with("/action/instantiateVAppTemplate") => reply(
                201,
                json!({"href": at("api/vApp/vapp-a"), "tasks": {"task": [task("inst")]}}),
            ),
            ("GET", "/api/vApp/vapp-a") => ok(json!({
                "href": at("api/vApp/vapp-a"), "tasks": {"task": []},
                "children": {"vm": [{"href": at(&VM[1..]), "name": "new"}]},
            })),
            ("GET", VM) => ok(json!({
                "name": "new", "status": 8,
                "section": [{"_type": "VmSpecSectionType", "numCpus": 2, "numCoresPerSocket": 1,
                             "memoryResourceMb": {"configured": 512}}],
            })),
            ("GET", _) if p == format!("{VM}/productSections/") => Resp::new(200, SECTIONS),
            ("PUT", _) if p == format!("{VM}/productSections/") => reply(202, task("props")),
            ("POST", _) if p == format!("{VM}/power/action/powerOn") => reply(202, task("on")),
            ("DELETE", _) => reply(202, task("del")),
            _ => reply(404, json!({})),
        }
    });
    let p = provider(server.url.clone()).await;
    let conn = p.info().conn;
    let dir = baud_image::scratch_dir("baud-vcd-test-").unwrap();
    let ovf = dir.path().join("appliance.ovf");
    // Its large size's data disk with a file of its own.
    let fixture = include_str!("../../baud-image/tests/fixtures/appliance.ovf")
        .replace(
            r#"ovf:diskId="data""#,
            r#"ovf:diskId="data" ovf:fileRef="file2""#,
        )
        .replace(
            "<References>",
            r#"<References><File ovf:href="data.vmdk" ovf:id="file2"/>"#,
        );
    std::fs::write(&ovf, fixture).unwrap();
    for disk in ["disk1.vmdk", "data.vmdk"] {
        std::fs::write(dir.path().join(disk), [0u8; 512]).unwrap();
    }
    let catalog = format!("urn:vcloud:catalog:{CATALOG}");
    let spec = NewVm {
        name: "new".into(),
        place: ObjectRef::new(conn, ObjectKind::Vdc, format!("urn:vcloud:vdc:{VDC}")),
        storage: None,
        network: None,
        cpus: None,
        memory_mib: None,
        guest_os: None,
        firmware: None,
        nested_virtualization: false,
        source: VmSource::Appliance {
            image: baud_image::probe(&ovf).unwrap(),
            store: Some(ObjectRef::new(conn, ObjectKind::Catalog, catalog)),
            size: Some("tiny".into()),
            properties: PropertyValues([("workers".into(), "8".into())].into()),
        },
        power_on: true,
        group: None,
    };
    let made = p.create_vm(spec, Progress::ignore()).await;
    made.map_err(|e| e.user_message()).unwrap();
    let puts = puts.lock().unwrap().clone();
    let body = |path: &str| (puts.iter()).find_map(|(p, b)| (p == path).then_some(b.as_str()));
    let descriptor = body("/transfer/x/descriptor.ovf").expect("the descriptor went up");
    // Resolved at the tiny size, not the default: no sizes left, its memory, no data disk.
    let tiny = !descriptor.contains("DeploymentOptionSection")
        && descriptor.contains("<rasd:VirtualQuantity>128<")
        && !descriptor.contains("data.vmdk");
    assert!(tiny, "{descriptor}");
    assert!(body("/transfer/x/disk1.vmdk").is_some());
    assert!(
        body("/transfer/x/data.vmdk").is_none(),
        "only the large size uses it"
    );
    let sections = body(&format!("{VM}/productSections/")).expect("the values went in");
    assert!(
        sections.contains(r#"<ovf:Value ovf:value="8"/>"#),
        "{sections}"
    );
    let order = log.take();
    let step = |s: &str| order.iter().position(|r| r.ends_with(s)).unwrap();
    assert!(
        step("/productSections/") < step("/power/action/powerOn"),
        "{order:?}"
    );
}

/// Every request a fake site answered, as `METHOD path`.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    /// A site that answers with `answer(req, its own URL)`.
    fn serve(&self, answer: impl Fn(&Req, &Url) -> Resp + Send + Sync + 'static) -> Server {
        let (log, base) = (self.clone(), Arc::new(OnceLock::<Url>::new()));
        let at = base.clone();
        let server = tls_server(move |req| {
            log.0
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            answer(req, at.get().unwrap())
        });
        base.set(server.url.clone()).unwrap();
        server
    }

    /// The requests since the last call.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

/// A history page reads only its newest failed tasks again for their whole message,
/// not every failed task at once (40 reads for this page before).
#[tokio::test]
async fn a_history_page_reads_only_its_newest_failures_again() {
    let log = Log::default();
    let server = log.serve(|req, _| match req.path.as_str() {
        "/cloudapi/1.0.0/sessions" => session(1),
        p if p.starts_with("/api/query?type=task") => {
            let rec = |i| {
                let href = format!("https://vcd.example/api/task/t{i}");
                json!({"href": href, "status": "error", "message": "Unable"})
            };
            let recs: Vec<Value> = (0..40).map(rec).collect();
            reply(200, json!({"record": recs, "total": 40}))
        }
        p if p.starts_with("/api/task/") => reply(
            200,
            json!({"href": "https://vcd.example/api/task/t", "status": "error",
                   "error": {"message": "Unable to perform this action. The VM is busy."}}),
        ),
        _ => reply(404, json!({})),
    });
    let p = provider(server.url.clone()).await;
    let page = p
        .tasks()
        .for_object(&vm(&p), None, Default::default())
        .await;
    let full: Vec<bool> = (page.unwrap().items.iter())
        .map(|t| t.error.as_ref().unwrap().message.ends_with("busy."))
        .collect();
    assert_eq!(full, [[true; 4].as_slice(), &[false; 36]].concat());
    let reads = log
        .take()
        .iter()
        .filter(|r| r.starts_with("GET /api/task/"))
        .count();
    assert_eq!(reads, 4);
}

const VM: &str = "11111111-2222-4333-8444-555555555555";
const VAPP: &str = "66666666-7777-4888-8999-000000000000";
const VDC: &str = "aaaaaaaa-0000-4000-8000-000000000009";

/// The VM of [`one_vm`]: off and deployed, its first CD drive holding `old.iso`, one adapter
/// on "VM Network".
fn vm_json(at: &dyn Fn(&str) -> String) -> Value {
    let vm = format!("api/vApp/vm-{VM}");
    let iso =
        json!({"name": "old.iso", "id": "urn:vcloud:media:aaaaaaaa-0000-4000-8000-000000000001"});
    let drive = json!({"deviceId": "3002", "mediaType": "ISO", "mediaImage": iso,
                       "busNumber": 1, "unitNumber": 0});
    let spec = json!({"_type": "VmSpecSectionType", "mediaSection": {"mediaSettings": [drive]}});
    let nic = json!({"networkConnectionIndex": 0, "network": "VM Network", "isConnected": true,
                     "ipAddressAllocationMode": "DHCP"});
    let nics = json!({"_type": "NetworkConnectionSectionType", "primaryNetworkConnectionIndex": 0,
                      "networkConnection": [nic], "link": [{"rel": "edit"}]});
    let links: Vec<Value> = ["media:insertMedia", "media:ejectMedia", "undeploy"]
        .iter()
        .map(|rel| json!({"rel": rel, "href": at(&format!("{vm}/action/{rel}"))}))
        .chain([json!({"rel": "up", "href": at(&format!("api/vApp/vapp-{VAPP}"))})])
        .collect();
    json!({"name": "web", "status": 8, "deployed": true, "href": at(&vm), "link": links,
           "section": [spec, nics]})
}

/// A site with one VM ([`vm_json`]) in a vApp with two VMs and the network "VM Network". Every
/// task it starts is running, and each task's first status read fails (503).
fn one_vm(log: &Log) -> Server {
    one_vm_until(log, 0)
}

/// [`one_vm`], alone in its vApp for the first `alone` reads of the vApp.
fn one_vm_until(log: &Log, alone: usize) -> Server {
    let read_once = Mutex::new(HashSet::new());
    let reads = AtomicUsize::new(0);
    log.serve(move |req, base| {
        let at = |p: &str| base.join(p).unwrap().to_string();
        let running = |id: &str| {
            let task = json!({"href": at(&format!("api/task/{id}")), "status": "running"});
            reply(202, task)
        };
        let (vm, vapp) = (
            format!("/api/vApp/vm-{VM}"),
            format!("/api/vApp/vapp-{VAPP}"),
        );
        let p = req.path.as_str();
        match (req.method.as_str(), p) {
            ("POST", "/cloudapi/1.0.0/sessions") => session(1),
            (_, _) if p.starts_with("/api/query?type=vm") => {
                let rec = json!({"href": at(&vm[1..]), "name": "web", "status": "POWERED_OFF",
                                 "container": at(&vapp[1..]), "containerName": "lab",
                                 "vdc": at(&format!("api/vdc/{VDC}")), "isVAppTemplate": false});
                reply(200, json!({"record": [rec], "total": 1}))
            }
            ("GET", _) if p == vm => reply(200, vm_json(&at)),
            ("GET", _) if p == format!("{vm}/networkConnectionSection/") => {
                reply(200, vm_json(&at)["section"][1].clone())
            }
            ("GET", _) if p == format!("{vapp}/networkConfigSection/") => {
                let bridged = json!({"fenceMode": "bridged",
                                     "parentNetwork": {"name": "vCloud_Internet"}});
                let net = json!({"networkName": "VM Network", "configuration": bridged});
                reply(200, json!({"networkConfig": [net]}))
            }
            ("GET", _) if p == vapp => {
                let other = at("api/vApp/vm-99999999-2222-4333-8444-555555555555");
                let mut kids = vec![json!({"href": at(&vm[1..])})];
                if reads.fetch_add(1, SeqCst) >= alone {
                    kids.push(json!({"href": other}));
                }
                reply(
                    200,
                    json!({"href": at(&vapp[1..]), "children": {"vm": kids}}),
                )
            }
            ("GET", _) if p == format!("/api/vdc/{VDC}") => {
                let org = json!({"name": "vCloud_Internet", "href": at("api/network/i")});
                reply(200, json!({"availableNetworks": {"network": [org]}}))
            }
            ("GET", _) if p.ends_with("/question") => reply(404, json!({})),
            ("GET", _) if p.starts_with("/api/task/") => {
                if read_once.lock().unwrap().insert(p.to_owned()) {
                    return reply(503, json!({"message": "Service Unavailable"}));
                }
                reply(200, json!({"href": at(&p[1..]), "status": "success"}))
            }
            ("POST", _) if p == format!("{vm}/media/action/ejectMedia") => running("eject"),
            ("POST", _) if p == format!("{vm}/media/action/insertMedia") => {
                let media: serde_json::Value = serde_json::from_str(&req.body).unwrap();
                if media["media"]["id"] != "urn:vcloud:media:bbbbbbbb-0000-4000-8000-000000000002" {
                    return reply(400, json!({"message": "wrong media"}));
                }
                running("change")
            }
            ("POST", _) if p == format!("{vm}/action/undeploy") => running("undeploy"),
            ("PUT", _) if p == format!("{vm}/networkConnectionSection/") => running("change"),
            ("DELETE", _) if p == vm || p == vapp => running("change"),
            _ => reply(404, json!({})),
        }
    })
}

/// A VDC's reply for hardware version vmx-21, recorded on VCD 10.6 and trimmed to a few guest
/// OS types per family.
fn hwv() -> Value {
    serde_json::from_str(include_str!("../fixtures/provisioning/hwv-vmx-21.json")).unwrap()
}

/// Edit hardware offers the guest OS types of the VM's own VDC at the VM's hardware version,
/// sends a type in `reconfigureVm` and switches hardware virtualization by its own link only
/// after that: a type the site refuses leaves the switch as it was.
#[tokio::test]
async fn hardware_virtualization_switches_only_after_the_site_takes_the_rest() {
    let (log, refuse) = (Log::default(), Arc::new(AtomicBool::new(true)));
    let no = refuse.clone();
    let server = log.serve(move |req, base| {
        let at = |p: &str| base.join(p).unwrap().to_string();
        let vm = format!("/api/vApp/vm-{VM}");
        let p = req.path.as_str();
        match (req.method.as_str(), p) {
            ("POST", "/cloudapi/1.0.0/sessions") => session(1),
            ("GET", _) if p.starts_with("/api/query?type=vm") => {
                let rec = json!({"href": at(&vm[1..]), "name": "esx", "hardwareVersion": 19,
                                 "vdc": at(&format!("api/vdc/{VDC}"))});
                reply(200, json!({"record": [rec], "total": 1}))
            }
            ("GET", _) if p == format!("/api/vdc/{VDC}/hwv/vmx-19") => reply(200, hwv()),
            ("GET", _) if p == vm => {
                let actions = [
                    "reconfigureVm",
                    "enableNestedHypervisor",
                    "disableNestedHypervisor",
                ];
                let links: Vec<Value> = (actions.iter())
                    .map(|a| json!({"rel": a, "href": at(&format!("{vm}/action/{a}"))}))
                    .collect();
                let spec = json!({"_type": "VmSpecSectionType", "osType": "vmkernel8Guest",
                                  "numCpus": 2, "memoryResourceMb": {"configured": 1024}});
                reply(
                    200,
                    json!({"name": "esx", "status": 8, "nestedHypervisorEnabled": true,
                                  "link": links, "section": [spec]}),
                )
            }
            ("POST", _) if p.ends_with("/reconfigureVm") && no.load(SeqCst) => reply(
                400,
                json!({"message": "Guest OS 'madeUpGuest64' is not supported"}),
            ),
            ("POST", _) => reply(202, json!({"href": at("api/task/t1"), "status": "running"})),
            ("GET", "/api/task/t1") => {
                reply(200, json!({"href": at("api/task/t1"), "status": "success"}))
            }
            _ => reply(404, json!({})),
        }
    });
    let p = provider(server.url.clone()).await;
    let (vm, hw) = (vm(&p), p.hardware().unwrap());
    let listed = hw.get(&vm).await.unwrap().limits.guest_os;
    assert!(
        listed.iter().any(|g| g.id == "vmkernel8Guest"),
        "{listed:?}"
    );
    let actions = || {
        let log = log.0.lock().unwrap();
        let posts = log.iter().filter_map(|l| l.strip_prefix("POST /api/vApp/"));
        posts
            .map(|l| l.rsplit('/').next().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let change = |os: &str| HardwareChange {
        guest_os: Some(os.into()),
        nested_virtualization: Some(false),
        ..Default::default()
    };
    let refused = hw.apply(&vm, &change("madeUpGuest64")).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(actions(), ["reconfigureVm"], "the switch stays as it was");

    refuse.store(false, SeqCst);
    hw.apply(&vm, &change("vmkernel7Guest")).await.unwrap();
    assert_eq!(
        actions(),
        ["reconfigureVm", "reconfigureVm", "disableNestedHypervisor"]
    );
}

/// The eject before an insert is watched on the shared task poller, so a failed status
/// read is retried instead of ending the insert.
#[tokio::test]
async fn an_insert_survives_a_failed_read_of_its_eject() {
    let log = Log::default();
    let p = provider(one_vm(&log).url.clone()).await;
    let media = ObjectRef::new(
        p.info().conn,
        ObjectKind::Media,
        "urn:vcloud:media:bbbbbbbb-0000-4000-8000-000000000002",
    );
    let iso = IsoImage {
        r#ref: media,
        name: "new.iso".into(),
        catalog: None,
        size_bytes: None,
    };
    let handle = p.media().unwrap().insert(&vm(&p), "3002", &iso).await;
    assert_eq!(
        handle.map_err(|e| e.user_message()).unwrap().info.operation,
        "Insert ISO"
    );
    let reads = log
        .take()
        .into_iter()
        .filter(|r| r == "GET /api/task/eject")
        .count();
    assert_eq!(reads, 2, "the failed read and the one after it");
}

/// The undeploy before a delete waits on the shared task poller too.
#[tokio::test]
async fn a_delete_survives_a_failed_read_of_its_undeploy() {
    let log = Log::default();
    let p = provider(one_vm(&log).url.clone()).await;
    let handle = p.provisioning().unwrap().delete_vm(&vm(&p), None).await;
    assert_eq!(
        handle.map_err(|e| e.user_message()).unwrap().info.operation,
        "Delete VM"
    );
    let reads = log
        .take()
        .into_iter()
        .filter(|r| r == "GET /api/task/undeploy")
        .count();
    assert_eq!(reads, 2, "the failed read and the one after it");
}

/// Deleting a VM takes its vApp only when that's what was confirmed, and only while the vApp
/// holds no other VM, also once the undeploy before it is through.
#[tokio::test]
async fn a_delete_takes_the_vapp_only_as_confirmed() {
    let vapp = |p: &VcdProvider, uuid: &str| Confirmed {
        group: Some(ObjectRef::new(
            p.info().conn,
            ObjectKind::VmGroup,
            format!("urn:vcloud:vapp:{uuid}"),
        )),
        ..Confirmed::default()
    };
    let other = "99999999-0000-4000-8000-000000000000";
    // The reads that find it alone, the vApp confirmed, and what's deleted or why not.
    for (alone, confirmed, expected) in [
        (9, Some(VAPP), Ok(format!("vapp-{VAPP}"))),
        (9, None, Err(baud_core::VAPP_GOES_TOO)),
        (9, Some(other), Err(baud_core::VAPP_GOES_TOO)),
        (1, Some(VAPP), Err(baud_core::GROUP_CHANGED)),
        (0, Some(VAPP), Ok(format!("vm-{VM}"))),
    ] {
        let log = Log::default();
        let p = provider(one_vm_until(&log, alone).url.clone()).await;
        let was = confirmed.map_or_else(Confirmed::default, |uuid| vapp(&p, uuid));
        let done = p
            .provisioning()
            .unwrap()
            .delete_vm(&vm(&p), Some(&was))
            .await;
        let deleted: Vec<String> = (log.take().into_iter())
            .filter(|r| r.starts_with("DELETE /api/vApp/"))
            .collect();
        match expected {
            Ok(what) => {
                done.unwrap();
                assert_eq!(deleted, [format!("DELETE /api/vApp/{what}")]);
            }
            Err(why) => {
                assert_eq!(done.unwrap_err().user_message(), why);
                assert!(deleted.is_empty(), "{deleted:?}");
            }
        }
    }
}

/// Notes are the VM's description: `get_vm` reads them from the VM itself (the query record
/// has none), and `set_notes` sends `reconfigureVm` with only the name and the new description.
/// Edit follows the `reconfigureVm` link: without it, it's grayed out and a save is refused
/// before anything is sent.
#[tokio::test]
async fn notes_are_the_vms_description() {
    const NOTES: &str = "# Lab box\nnaïve ✓ **bold**\n\n- [ ] one";
    let sent = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let may = Arc::new(AtomicUsize::new(1));
    let (log, m) = (sent.clone(), may.clone());
    let url = tls_server(move |req| {
        let vm = format!("/api/vApp/vm-{VM}");
        let at = format!("https://vcd.example{vm}");
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/cloudapi/1.0.0/sessions") => session(1),
            (_, p) if p.starts_with("/api/query?type=vm") => {
                let rec = json!({"href": at, "name": "web", "status": "POWERED_ON",
                                 "isVAppTemplate": false, "isExpired": true});
                reply(200, json!({"record": [rec], "total": 1}))
            }
            ("GET", p) if p == vm => {
                let edit =
                    json!({"rel": "reconfigureVm", "href": format!("{at}/action/reconfigureVm")});
                let links = if m.load(SeqCst) == 1 {
                    vec![edit]
                } else {
                    vec![]
                };
                reply(
                    200,
                    json!({"name": "web", "status": 4, "description": NOTES, "link": links}),
                )
            }
            ("POST", p) if p == format!("{vm}/action/reconfigureVm") => {
                let kind = req.headers.get("content-type").cloned().unwrap_or_default();
                log.lock()
                    .unwrap()
                    .push((kind, serde_json::from_str(&req.body).unwrap()));
                reply(
                    202,
                    json!({"href": "https://vcd.example/api/task/t1", "status": "running"}),
                )
            }
            _ => reply(404, json!({})),
        }
    })
    .url;
    let p = provider(url).await;
    let vm = vm(&p);
    let detail = p.get_vm(&vm).await.unwrap();
    assert_eq!(detail.notes.as_deref(), Some(NOTES));
    // The lease shows in Details, so not again among About's facts.
    assert!(!detail.facts.iter().any(|(k, _)| k == "Lease"));
    let edit = async || {
        let set = p.allowed_actions(&vm).await.unwrap();
        set.verdict(baud_core::Action::EditNotes)
    };
    assert_eq!(edit().await, baud_core::Verdict::Allowed);

    let task = p
        .set_notes(&vm, "Zweite Zeile\n«ünïcode» 🚀")
        .await
        .unwrap();
    assert_eq!(task.info.operation, "Edit notes");
    let (kind, body) = sent.lock().unwrap().pop().expect("a reconfigureVm");
    assert!(
        kind.starts_with("application/vnd.vmware.vcloud.vm+json"),
        "{kind}"
    );
    assert_eq!(
        body,
        json!({"name": "web", "description": "Zweite Zeile\n«ünïcode» 🚀"})
    );

    may.store(0, SeqCst);
    assert!(
        matches!(edit().await, baud_core::Verdict::Denied(_)),
        "Edit grayed out without the link"
    );
    let refused = p.set_notes(&vm, "x").await;
    assert!(
        matches!(refused, Err(Error::Forbidden { .. })),
        "{refused:?}"
    );
    assert!(
        sent.lock().unwrap().is_empty(),
        "nothing sent without the link"
    );
}

/// New VM offers the VDC's vApps that take more VMs (their `recompose` link) and no others,
/// from one query whose records carry their links; no vApp is read for it. The user's own come
/// first; another user's names its owner. The guest OS types are the ones the VDC's default
/// hardware version takes for new VMs, in the site's order and families, read once.
#[tokio::test]
async fn places_offer_only_the_vapps_that_take_more_vms() {
    let log = Log::default();
    let server = log.serve(|req, base| {
        let at = |p: &str| base.join(p).unwrap().to_string();
        let vdc = at(&format!("api/vdc/{VDC}"));
        let p = req.path.as_str();
        let q: HashMap<String, String> = Url::parse(&at(&p[1..]))
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        match (req.method.as_str(), p) {
            ("POST", "/cloudapi/1.0.0/sessions") => my_session(),
            (_, _) if p.starts_with("/api/query?type=orgVdc&") => {
                reply(200, json!({"record": [{"href": vdc}], "total": 1}))
            }
            (_, _) if p.starts_with("/api/query?type=catalog&") => {
                reply(200, json!({"record": [], "total": 0}))
            }
            ("GET", _) if p == format!("/api/vdc/{VDC}") => {
                let compose = at(&format!("api/vdc/{VDC}/action/composeVApp"));
                let link = [json!({"rel": "add", "href": compose})];
                let versions = [
                    json!({"name": "vmx-21", "default": true}),
                    json!({"name": "vmx-22", "default": null}),
                ];
                let caps =
                    json!({"supportedHardwareVersions": {"supportedHardwareVersion": versions}});
                reply(
                    200,
                    json!({"name": "VDC", "href": vdc, "link": link, "capabilities": caps}),
                )
            }
            ("GET", _) if p == format!("/api/vdc/{VDC}/hwv/vmx-21") => reply(200, hwv()),
            // Like the site: links only when asked for, and only this VDC's vApps.
            (_, _) if p.starts_with("/api/query?type=vApp&") => {
                let links = q.get("links").map(String::as_str) == Some("true");
                let here = q.get("filter") == Some(&format!("vdc=={vdc}"));
                let rec = |id: &str, name: &str, owner: &str, rels: &[&str], vms| {
                    let href = at(&format!("api/vApp/vapp-{id}"));
                    let link: Vec<Value> = (rels.iter().filter(|_| links))
                        .map(|r| json!({"rel": r, "href": format!("{href}/x")}))
                        .collect();
                    json!({"href": href, "name": name, "vdc": vdc, "link": link,
                           "ownerName": owner, "otherAttributes": {"numberOfVMs": vms}})
                };
                let recs = [
                    rec(VAPP, "lab", "me", &["recompose", "down"], "2"),
                    rec(
                        "88888888-0000-4000-8000-000000000001",
                        "Kim's",
                        "kim",
                        &["down"],
                        "1",
                    ),
                    rec(
                        "88888888-0000-4000-8000-000000000002",
                        "class",
                        "kim",
                        &["recompose"],
                        "1",
                    ),
                ];
                let recs: Vec<Value> = recs.into_iter().filter(|_| here).collect();
                reply(200, json!({"record": recs, "total": recs.len()}))
            }
            _ => reply(404, json!({})),
        }
    });
    let p = provider(server.url.clone()).await;
    log.take();
    let options = p.provisioning().unwrap().options().await.unwrap();
    let types: Vec<(&str, OsFamily)> = (options.guest_os.iter())
        .map(|g| (g.id.as_str(), g.family))
        .collect();
    use OsFamily::{Linux, Other, Windows};
    let site = [
        ("windows2022srvNext_64Guest", Windows),
        ("windows11_64Guest", Windows),
        ("ubuntu64Guest", Linux),
        ("otherLinux64Guest", Linux),
        ("vmkernel8Guest", Other),
        ("vmkernel6Guest", Other),
        ("otherGuest64", Other),
    ];
    assert_eq!(types, site, "only those it takes for new VMs");
    let places = options.places;
    let groups: Vec<(&str, &str, Option<&str>)> = (places[0].groups.iter())
        .map(|g| (g.id.as_str(), g.name.as_str(), g.detail.as_deref()))
        .collect();
    let (id, shared) = (
        format!("urn:vcloud:vapp:{VAPP}"),
        "urn:vcloud:vapp:88888888-0000-4000-8000-000000000002",
    );
    assert_eq!(
        groups,
        [
            (id.as_str(), "lab", Some("2 VMs")),
            (shared, "class", Some("Owned by kim · 1 VM")),
        ]
    );
    let reads = log.take();
    let vapps = |r: &&String| r.contains("type=vApp&") || r.contains("/api/vApp/");
    assert_eq!(reads.iter().filter(vapps).count(), 1, "{reads:?}");
    let types = |r: &&String| r.contains("/hwv/");
    assert_eq!(reads.iter().filter(types).count(), 1, "{reads:?}");
}

/// The vApp New VM adds a VM to, "lab": one VM, the `recompose` link, and "VM Network" on the
/// org network "Blue_Team". A recompose adds the VM "web" (2 CPUs, 2 GB); the site keeps its
/// body, refuses to reconfigure the VM, and with `stall` runs the recompose until canceled.
/// Uploads go to one catalog as the template `vappTemplate-t`.
#[derive(Default)]
struct JoinSite {
    body: Mutex<String>,
    added: AtomicBool,
    stall: Option<Progress>,
    canceled: AtomicBool,
}

const ADDED: &str = "77777777-0000-4000-8000-000000000003";
const CATALOG: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

fn join_site(log: &Log, site: Arc<JoinSite>) -> Server {
    log.serve(move |req, base| {
        let at = |p: &str| base.join(p).unwrap().to_string();
        let ok = |v| reply(200, v);
        let task = |id: &str, status: &str| json!({"href": at(&format!("api/task/{id}")), "status": status});
        let (vapp, vm) = (format!("api/vApp/vapp-{VAPP}"), format!("api/vApp/vm-{ADDED}"));
        let p = &req.path[1..];
        match (req.method.as_str(), p) {
            ("POST", "cloudapi/1.0.0/sessions") => session(1),
            ("GET", _) if p == format!("api/vdc/{VDC}") => ok(json!({
                "name": "VDC", "href": at(p),
                "availableNetworks": {"network": [{"name": "Blue_Team", "href": at("api/network/b")}]},
                "capabilities": {"supportedHardwareVersions": {"supportedHardwareVersion":
                    [{"name": "vmx-21", "isDefault": true}]}},
            })),
            ("GET", _) if p == format!("api/vdc/{VDC}/hwv/vmx-21") => ok(hwv()),
            ("GET", _) if p == vapp => {
                let mut kids = vec![json!({"href": at(&format!("api/vApp/vm-{VM}")), "name": "db"})];
                if site.added.load(SeqCst) {
                    kids.push(json!({"href": at(&vm), "name": "web"}));
                }
                let links = [
                    json!({"rel": "up", "href": at(&format!("api/vdc/{VDC}"))}),
                    json!({"rel": "recompose", "href": at(&format!("{vapp}/action/recomposeVApp"))}),
                ];
                ok(json!({"name": "lab", "href": at(&vapp), "link": links, "children": {"vm": kids}}))
            }
            ("GET", _) if p == format!("{vapp}/networkConfigSection/") => {
                let on = json!({"fenceMode": "bridged", "parentNetwork": {"name": "Blue_Team"}});
                ok(json!({"networkConfig": [{"networkName": "VM Network", "configuration": on}]}))
            }
            ("POST", _) if p == format!("{vapp}/action/recomposeVApp") => {
                *site.body.lock().unwrap() = req.body.clone();
                site.added.store(true, SeqCst);
                if let Some(progress) = &site.stall {
                    progress.cancel();
                }
                reply(202, task("recompose", "running"))
            }
            ("POST", "api/task/recompose/action/cancel") => {
                site.canceled.store(true, SeqCst);
                reply(204, json!({}))
            }
            ("GET", "api/task/recompose") if site.stall.is_some() => {
                let ended = site.canceled.load(SeqCst);
                ok(task("recompose", if ended { "canceled" } else { "running" }))
            }
            ("GET", _) if p.starts_with("api/task/") => ok(task("t", "success")),
            ("GET", _) if p == vm => ok(json!({
                "name": "web", "status": 8, "href": at(&vm),
                "section": [{"_type": "VmSpecSectionType", "numCpus": 2, "numCoresPerSocket": 1,
                             "memoryResourceMb": {"configured": 2048}, "osType": "otherLinux64Guest"}],
            })),
            ("POST", _) if p == format!("{vm}/action/reconfigureVm") => {
                reply(400, json!({"message": "The VM can't take that."}))
            }
            ("GET", _) if p == format!("api/catalog/{CATALOG}") => ok(json!({
                "name": "Cat", "href": at(p),
                "link": [{"rel": "add", "href": at(&format!("{p}/action/upload"))}],
            })),
            ("POST", _) if p.ends_with("/action/upload") => {
                ok(json!({"entity": {"href": at("api/vAppTemplate/vappTemplate-t")}}))
            }
            ("GET", "api/vAppTemplate/vappTemplate-t") => ok(json!({
                "name": "staging", "tasks": {"task": []},
                "files": {"file": [
                    {"name": "descriptor.ovf", "size": -1,
                     "link": [{"rel": "upload:default", "href": at("transfer/x/descriptor.ovf")}]},
                    {"name": "disk1.vmdk", "size": 1024,
                     "link": [{"rel": "upload:default", "href": at("transfer/x/disk1.vmdk")}]}]},
                "children": {"vm": [{"href": at("api/vAppTemplate/vm-tv"), "name": "tv"}]},
            })),
            ("PUT", _) if p.starts_with("transfer/") => ok(json!({})),
            ("DELETE", _) => reply(202, task("delete", "success")),
            _ => reply(404, json!({})),
        }
    })
}

/// A blank VM joining "lab", 2 CPUs and 2 GB, on Blue_Team, as "Other Linux (64-bit)".
fn joining(p: &VcdProvider) -> NewVm {
    let conn = p.info().conn;
    NewVm {
        name: "web".into(),
        place: ObjectRef::new(conn, ObjectKind::Vdc, format!("urn:vcloud:vdc:{VDC}")),
        storage: None,
        network: Some("urn:vcloud:network:b".into()),
        cpus: Some(2),
        memory_mib: Some(2048),
        guest_os: Some("otherLinux64Guest".into()),
        firmware: None,
        nested_virtualization: false,
        source: VmSource::Blank {
            disk_gib: 4,
            iso: None,
        },
        power_on: false,
        group: Some(format!("urn:vcloud:vapp:{VAPP}")),
    }
}

/// A New VM with a group is recomposed into that vApp. The body carries the VM's spec, with its
/// disk on the site's controller for its guest OS type (LSI Logic for "Other Linux"). It puts
/// the VM's adapter on the vApp's network for the chosen org network. It carries nothing that
/// would change the vApp itself (name, description, networks, lease). The VDC offers no
/// `composeVApp`.
#[tokio::test]
async fn a_new_vm_with_a_group_joins_that_vapp() {
    let (log, site) = (Log::default(), Arc::new(JoinSite::default()));
    let p = provider(join_site(&log, site.clone()).url.clone()).await;
    let made = p.create_vm(joining(&p), Progress::ignore()).await;
    let made = made.map_err(|e| e.user_message()).unwrap();
    assert_eq!(made.id.as_str(), format!("urn:vcloud:vm:{ADDED}"));
    let body = site.body.lock().unwrap().clone();
    for part in [
        r#"<CreateItem name="web">"#,
        "<NumCpus>2</NumCpus>",
        "<Configured>2048</Configured>",
        "<SizeMb>4096</SizeMb>",
        "<OsType>otherLinux64Guest</OsType>",
        "<AdapterType>3</AdapterType>",
        r#"<NetworkConnection network="VM Network">"#,
    ] {
        assert!(body.contains(part), "{part} missing from {body}");
    }
    // Nothing of the vApp's own (name, description, networks, lease): the root holds the VM.
    let at = body.find("<RecomposeVAppParams").unwrap();
    let (root, inner) = body[at..].split_once('>').unwrap();
    let inner = inner
        .trim()
        .trim_end_matches("</RecomposeVAppParams>")
        .trim();
    assert!(!root.contains(" name="), "{body}");
    let one_item = inner.starts_with("<CreateItem ") && inner.matches("<CreateItem").count() == 1;
    assert!(one_item && inner.ends_with("</CreateItem>"), "{body}");
    let changes: Vec<String> = (log.take().into_iter())
        .filter(|r| !r.starts_with("GET ") && !r.contains("/sessions"))
        .collect();
    assert_eq!(
        changes,
        [format!("POST /api/vApp/vapp-{VAPP}/action/recomposeVApp")]
    );
}

/// A VM from a disk image joins "lab" from the uploaded template's VM; when setting its
/// hardware then fails, cleanup deletes that VM and the staging template, never the vApp or
/// its other VM.
#[tokio::test]
async fn a_failure_after_the_recompose_removes_only_the_new_vm() {
    let (log, site) = (Log::default(), Arc::new(JoinSite::default()));
    let p = provider(join_site(&log, site.clone()).url.clone()).await;
    let conn = p.info().conn;
    let dir = baud_image::scratch_dir("baud-vcd-test-").unwrap();
    let disk = dir.path().join("disk.vmdk");
    std::fs::write(&disk, vec![7u8; 1024]).unwrap();
    let spec = NewVm {
        cpus: Some(4),
        guest_os: None,
        source: VmSource::Disk {
            image: LocalImage {
                path: disk,
                kind: ImageKind::Vmdk(VmdkVariant::StreamOptimized),
                compression: None,
                file_bytes: 1024,
                virtual_bytes: Some(1 << 20),
                appliance: None,
                unconvertible: None,
                warnings: Vec::new(),
            },
            grow_to_gib: None,
            store: Some(ObjectRef::new(
                conn,
                ObjectKind::Catalog,
                format!("urn:vcloud:catalog:{CATALOG}"),
            )),
        },
        ..joining(&p)
    };
    let err = p.create_vm(spec, Progress::ignore()).await.unwrap_err();
    assert!(err.user_message().contains("can't take that"), "{err:?}");
    let body = site.body.lock().unwrap().clone();
    assert!(body.contains(&format!(
        r#"<Source href="{}api/vAppTemplate/vm-tv"/>"#,
        p.inner.client.base
    )));
    let deletes: Vec<String> = (log.take().into_iter())
        .filter(|r| r.starts_with("DELETE ") && !r.contains("/sessions"))
        .collect();
    let template = "DELETE /api/vAppTemplate/vappTemplate-t";
    assert_eq!(
        deletes,
        [format!("DELETE /api/vApp/vm-{ADDED}"), template.into()]
    );
}

/// A cancel while the recompose runs cancels that task, then removes the VM it added and
/// nothing else in the vApp.
#[tokio::test]
async fn a_cancel_during_the_recompose_removes_only_its_vm() {
    let progress = Progress::ignore();
    let site = Arc::new(JoinSite {
        stall: Some(progress.clone()),
        ..JoinSite::default()
    });
    let log = Log::default();
    let p = provider(join_site(&log, site.clone()).url.clone()).await;
    let made = p.create_vm(joining(&p), progress).await;
    assert!(matches!(made, Err(Error::Canceled)), "{made:?}");
    let sent: Vec<String> = (log.take().into_iter())
        .filter(|r| !r.starts_with("GET ") && !r.contains("/sessions"))
        .collect();
    let recompose = format!("POST /api/vApp/vapp-{VAPP}/action/recomposeVApp");
    let cancel = "POST /api/task/recompose/action/cancel".to_owned();
    assert_eq!(
        sent,
        [recompose, cancel, format!("DELETE /api/vApp/vm-{ADDED}")]
    );
}
