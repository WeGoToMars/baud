//! The provider against a fake PVE node: sessions, task watches, secrets and what provisioning
//! refuses.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use baud_core::{
    AuthError, Confirmed, ConnectionId, Error, ImageKind, LocalImage, NewVm, ObjectKind, ObjectRef,
    PowerOp, Progress, Provider, Provisioning, Revision, TaskRef, Trust, VmSource, conformance,
};
use baud_net::testing::{CERT_SHA256, Req, Resp, Sessions, tls_server};
use secrecy::SecretString;
use serde_json::json;
use url::Url;

use crate::{ProxmoxAuth, ProxmoxConfig, ProxmoxProvider, connect};

/// The path below `/api2/json/`, without the query.
pub(crate) fn api(req: &Req) -> &str {
    let p = req.path.strip_prefix("/api2/json/").unwrap_or(&req.path);
    p.split('?').next().unwrap_or(p)
}

pub(crate) fn data(v: serde_json::Value) -> Resp {
    Resp::new(200, json!({ "data": v }).to_string())
}

/// PVE puts its error message in the reason phrase.
pub(crate) fn err(status: u16, reason: &str) -> Resp {
    Resp::new(status, r#"{"data":null}"#).reason(reason)
}

/// What `connect` reads; `None` for anything else.
fn connect_calls(r: &Req) -> Option<Resp> {
    match api(r) {
        "version" => Some(data(json!({"version": "8.2.2"}))),
        _ => None,
    }
}

pub(crate) fn token() -> ProxmoxAuth {
    ProxmoxAuth::ApiToken {
        id: "audit@pve!t".into(),
        secret: SecretString::from("not-a-secret"),
    }
}

pub(crate) async fn provider(url: Url, auth: ProxmoxAuth) -> Arc<ProxmoxProvider> {
    connect(ProxmoxConfig {
        conn: ConnectionId::new(),
        endpoint: url,
        auth,
        tls: Trust::PinSha256(CERT_SHA256.into()),
    })
    .await
    .unwrap()
}

fn vm(p: &ProxmoxProvider) -> ObjectRef {
    ObjectRef::new(p.info().conn, ObjectKind::Vm, "qemu/100")
}

/// A node whose sessions `sessions` hands out: login `n`'s ticket is `PVE:T<n>`. `p` is
/// signed in with a password.
struct Node {
    p: Arc<ProxmoxProvider>,
    sessions: Arc<Sessions>,
}

async fn node() -> Node {
    let sessions = Arc::new(Sessions::default());
    let s = sessions.clone();
    let server = tls_server(move |req| {
        if api(req) == "access/ticket" {
            return match s.login() {
                Some(n) if req.body.contains("password=pw") => {
                    data(json!({"ticket": format!("PVE:T{n}"), "CSRFPreventionToken": "c"}))
                }
                _ => err(401, "authentication failure"),
            };
        }
        let ticket = req
            .headers
            .get("cookie")
            .and_then(|c| c.strip_prefix("PVEAuthCookie=PVE:T")?.parse().ok());
        if !s.valid(ticket) {
            return err(401, "permission denied - invalid PVE ticket");
        }
        match api(req) {
            "cluster/resources" | "cluster/tasks" => data(json!([])),
            _ => connect_calls(req).unwrap_or_else(|| err(404, "no")),
        }
    });
    let auth = ProxmoxAuth::Password {
        user: "audit".into(),
        realm: "pve".into(),
        password: SecretString::from("pw"),
    };
    Node {
        p: provider(server.url.clone(), auth).await,
        sessions,
    }
}

/// An address that answers with a web page, or with nothing at the login path, isn't Proxmox
/// VE, and sign-in says so rather than quoting a JSON parser.
#[tokio::test]
async fn an_address_that_isnt_proxmox_says_so() {
    let page = tls_server(|_| Resp::new(200, "<!DOCTYPE html><title>Router</title>")).url;
    let nothing = tls_server(|_| Resp::new(404, "")).url;
    let password = ProxmoxAuth::Password {
        user: "audit".into(),
        realm: "pve".into(),
        password: SecretString::from("pw"),
    };
    for (endpoint, auth) in [(page, token()), (nothing, password)] {
        let cfg = ProxmoxConfig {
            conn: ConnectionId::new(),
            endpoint,
            auth,
            tls: Trust::PinSha256(CERT_SHA256.into()),
        };
        let refused = connect(cfg).await.map(drop).unwrap_err();
        assert_eq!(
            refused.user_message(),
            "This address doesn't answer as Proxmox VE. Check the address."
        );
    }
}

/// Once the server refuses the password (changed, or the user disabled), it isn't
/// sent again until the user signs in anew.
#[tokio::test]
async fn a_refused_password_is_not_sent_again() {
    let n = node().await;
    n.sessions.refuse();
    conformance::refused_login_is_final(&*n.p, &vm(&n.p), &|| n.sessions.logins()).await;
}

/// An API token the server refuses (revoked, expired) isn't sent again either.
#[tokio::test]
async fn a_refused_token_is_not_sent_again() {
    let server = tls_server(|r| connect_calls(r).unwrap_or_else(|| Resp::new(401, "")));
    let p = provider(server.url.clone(), token()).await;
    let refused = |r: baud_core::Result<_>| {
        matches!(
            r,
            Err(Error::Auth(baud_core::AuthError::InvalidCredentials))
        )
    };
    assert!(refused(p.list_vms(false).await));
    let sent = server.requests();
    assert!(refused(p.list_vms(false).await));
    assert_eq!(server.requests(), sent, "the refused token was sent again");
}

/// A failed tasks read isn't "no tasks", which would make the next poll report every
/// recent task again.
#[tokio::test]
async fn a_failed_tasks_read_doesnt_replay_every_task() {
    let status = Arc::new(AtomicU16::new(500));
    let status_for_server = status.clone();
    let server = tls_server(move |r| match api(r) {
        "cluster/resources" => Resp::new(200, include_str!("../fixtures/cluster_resources.json")),
        "cluster/tasks" => match status_for_server.load(SeqCst) {
            200 => Resp::new(200, include_str!("../fixtures/cluster_tasks.json")),
            code => err(code, "unable to read task list"),
        },
        _ => connect_calls(r).unwrap_or_else(|| err(404, "no")),
    });
    let p = provider(server.url.clone(), token()).await;
    let mut seen = None;
    assert!(p.inner.poll(&mut seen).await.unwrap().is_empty());
    status.store(200, SeqCst);
    assert!(
        p.inner.poll(&mut seen).await.unwrap().is_empty(),
        "the task baseline"
    );
    status.store(500, SeqCst);
    assert!(p.inner.poll(&mut seen).await.unwrap().is_empty());
    status.store(200, SeqCst);
    let again = p.inner.poll(&mut seen).await.unwrap();
    assert!(again.is_empty(), "nothing changed: {again:?}");
    status.store(401, SeqCst);
    assert!(matches!(
        p.inner.poll(&mut seen).await,
        Err(Error::Auth(AuthError::InvalidCredentials))
    ));
}

/// Two calls with the same expired ticket sign in once. Logout closes the renewed session.
#[tokio::test]
async fn concurrent_requests_renew_one_ticket_and_logout_ends_it() {
    let n = node().await;
    n.sessions.expire(2);
    let (a, b) = futures::join!(n.p.list_vms(false), n.p.list_vms(false));
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(n.sessions.logins(), 2);
    conformance::no_login_after_logout(&*n.p, &vm(&n.p), &|| n.sessions.logins()).await;
}

/// Failed status reads (a proxy's 502, pveproxy's 595, a connection that drops mid-reply)
/// don't end the watch of a task that then succeeds. Then the finished task reads the same every way.
#[tokio::test]
async fn a_task_watch_survives_failed_polls() {
    const UPID: &str = "UPID:pve-test:0000175E:000244D5:6B10A388:vzstart:200:baud@pve!baud-tests:";
    let polls = Arc::new(AtomicUsize::new(0));
    let c = polls.clone();
    let url = tls_server(move |req| {
        if api(req).starts_with("nodes/pve-test/tasks/") {
            return match c.fetch_add(1, SeqCst) {
                0 => Resp::new(200, include_str!("../fixtures/task_status_running.json")),
                1 => err(502, "Bad Gateway"),
                2 => err(595, "Connection refused"),
                3 => Resp::new(200, include_str!("../fixtures/task_status_running.json")).cut_short(),
                _ => Resp::new(200, include_str!("../fixtures/task_status_ok.json")),
            };
        }
        if api(req) == "nodes" {
            return data(json!([]));
        }
        if api(req) == "cluster/tasks" {
            let task = |upid: &str, at: i64| {
                json!({"upid": upid, "starttime": at, "endtime": at + 30, "status": "OK"})
            };
            let older = "UPID:pve1:00000900:00001000:6B10A000:qmstop:100:audit@pve!t:";
            return data(json!([
                task(older, 1_796_000_000),
                task(UPID, 1_796_001_000)
            ]));
        }
        connect_calls(req).unwrap_or_else(|| err(404, "no"))
    })
    .url;
    let p = provider(url, token()).await;
    let task = TaskRef {
        conn: p.info().conn,
        id: UPID.into(),
    };
    assert_eq!(conformance::task_watch(&*p, task.clone()).await, 1);
    conformance::task_reads(&*p, &task).await;
    // The status has no end time; the cluster's task list has.
    let finished = p.tasks().get(&task).await.unwrap();
    assert_eq!(finished.target.unwrap().id.as_str(), "lxc/200");
    let end = finished.finished_at;
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_796_001_030);
    assert_eq!(end, Some(at));
}

/// A guest that migrated is found on its new node. The old one no longer has its
/// configuration, and the resource list, read again, names the new one.
#[tokio::test]
async fn a_migrated_guest_is_found_on_its_new_node() {
    let node = Arc::new(Mutex::new("pve1"));
    let n = node.clone();
    let url = tls_server(move |req| {
        let here = *n.lock().unwrap();
        let path = api(req);
        if path == "cluster/resources" {
            let guest = json!({"id": "qemu/100", "type": "qemu", "vmid": 100, "node": here});
            return data(json!([guest]));
        }
        let Some((asked, rest)) = path.strip_prefix("nodes/").and_then(|p| p.split_once('/'))
        else {
            return connect_calls(req).unwrap_or_else(|| err(404, "no"));
        };
        if asked != here {
            let gone =
                format!("Configuration file 'nodes/{asked}/qemu-server/100.conf' does not exist");
            return err(500, &gone);
        }
        match rest {
            "qemu/100/status/current" => data(json!({"status": "running", "qmpstatus": "running"})),
            "qemu/100/status/shutdown" => data(json!(format!(
                "UPID:{here}:00001000:00002000:6B10A3A5:qmshutdown:100:audit@pve!t:"
            ))),
            _ => err(404, "no"),
        }
    })
    .url;
    let p = provider(url, token()).await;
    p.list_vms(false).await.unwrap();
    *node.lock().unwrap() = "pve2";
    let power = p.power(&vm(&p), PowerOp::Shutdown).await;
    let detail = p.get_vm(&vm(&p)).await;
    assert!(
        power.is_ok() && detail.is_ok(),
        "power: {:?}; get_vm: {:?}",
        power.map(|h| h.info.r#ref.id),
        detail.map(|d| d.summary.name)
    );
}

/// The Activity list's tasks: each online node's log asked for the user's tasks of the last
/// day, then only the user's own kept (the server's filter matches any name containing
/// theirs), console sessions left out, and running ones started earlier taken from the
/// feed's cluster list, each once, newest first. A token may stop only its own; a password
/// login its tokens' too (PVE asks Sys.Modify for anyone else's). A type with no label is a
/// "Task" on its guest, never the type's code. An HA task's guest is found by its id alone.
#[tokio::test]
async fn recent_lists_the_users_own_tasks_on_every_online_node() {
    let upid = |at: &str, kind: &str, user: &str| format!("UPID:pve1:1:2:{at}:{kind}:100:{user}:");
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    let url = tls_server(move |req| {
        let task = |at, kind, user, status: Option<&str>| {
            json!({"upid": upid(at, kind, user), "status": status, "user": "x"})
        };
        match api(req) {
            "access/ticket" => data(json!({"ticket": "PVE:T1", "CSRFPreventionToken": "c"})),
            "cluster/resources" => data(json!([
                {"id": "qemu/100", "type": "qemu", "vmid": 100, "node": "pve1", "name": "web"},
                {"id": "lxc/200", "type": "lxc", "vmid": 200, "node": "pve2", "name": "ct"},
            ])),
            "cluster/tasks" => data(json!([
                task("6B000001", "qmstart", "audit@pve!t", None),
                task("6B10A3A9", "qmreboot", "audit@pve!t", None),
                task("6B000002", "qmstop", "other@pve", None),
                task("6B000003", "qmstop", "audit@pve!t", Some("OK")),
            ])),
            "nodes" => data(json!([
                {"node": "pve1", "status": "online"},
                {"node": "pve2", "status": "online"},
                {"node": "pve3", "status": "offline"},
            ])),
            "nodes/pve1/tasks" => {
                log.lock().unwrap().push(req.path.clone());
                data(json!([
                    task("6B10A3A8", "qmshutdown", "audit@pve", None),
                    task("6B10A3A9", "qmreboot", "audit@pve!t", None),
                    task("6B10A3A7", "qmstart", "maudit@pve", Some("OK")),
                    task("6B10A3AA", "qmstart", "audit@pvenew", Some("OK")),
                    task("6B10A3A6", "vncproxy", "audit@pve!t", Some("OK")),
                    task("6B10A3A5", "qmsnapshot", "audit@pve!t", Some("snapshot failed")),
                    task("6B10A3A3", "qmnewtype", "audit@pve!t", Some("OK")),
                ]))
            }
            "nodes/pve2/tasks" => {
                log.lock().unwrap().push(req.path.clone());
                data(json!([
                    {"upid": "UPID:pve2:1:2:6B10A3A4:vzdump:200:audit@pve!t:", "status": "OK"},
                    {"upid": "UPID:pve2:1:2:6B10A3A2:hastop:200:audit@pve!t:", "status": "OK"},
                ]))
            }
            "nodes/pve3/tasks" => panic!("an offline node was queried"),
            _ => connect_calls(req).unwrap_or_else(|| err(500, "not asked for")),
        }
    })
    .url;
    let p = provider(url.clone(), token()).await;
    // One poll of the change feed reads the cluster's running tasks.
    p.inner.poll(&mut None).await.unwrap();
    let since = std::time::UNIX_EPOCH + Duration::from_secs(1_796_000_000);
    let tasks = p.tasks().recent(since).await.unwrap();
    let got: Vec<_> = (tasks.iter())
        .map(|t| {
            (
                t.operation.as_str(),
                t.user.as_deref().unwrap(),
                t.cancellable,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("Reboot", "audit@pve!t", true),
            ("Shut down", "audit@pve", false),
            ("Create snapshot", "audit@pve!t", false),
            ("Backup", "audit@pve!t", false),
            ("Task", "audit@pve!t", false),
            ("Stop", "audit@pve!t", false),
            ("Power on", "audit@pve!t", true),
        ]
    );
    assert_eq!(tasks[4].named(), "Task on web");
    assert_eq!(tasks[2].error.as_ref().unwrap().message, "snapshot failed");
    assert_eq!(tasks[0].target_name.as_deref(), Some("web"));
    for ct in [&tasks[3], &tasks[5]] {
        assert_eq!(ct.target_name.as_deref(), Some("ct"));
        assert_eq!(
            ct.target.as_ref().map(|r| (r.kind, r.id.as_str())),
            Some((ObjectKind::Container, "lxc/200"))
        );
    }
    let mut paths = asked.lock().unwrap().clone();
    paths.sort();
    assert_eq!(
        paths,
        [
            "/api2/json/nodes/pve1/tasks?source=all&userfilter=audit%40pve&since=1796000000&limit=500",
            "/api2/json/nodes/pve2/tasks?source=all&userfilter=audit%40pve&since=1796000000&limit=500",
        ]
    );

    let password = ProxmoxAuth::Password {
        user: "audit".into(),
        realm: "pve".into(),
        password: SecretString::from("pw"),
    };
    let p = provider(url, password).await;
    p.inner.poll(&mut None).await.unwrap();
    let tasks = p.tasks().recent(since).await.unwrap();
    let stoppable: Vec<_> = tasks.iter().map(|t| t.cancellable).collect();
    assert_eq!(stoppable, [true, true, false, false, false, false, true]);
}

/// A node `pve1` on PVE `version` with an ISO storage, a disk storage and, with `import`, an
/// import storage. Uploads and creates fail; the returned list records every request, and the
/// file an upload sends and the form a create sends.
async fn provisioning_node(
    version: &'static str,
    import: bool,
) -> (Arc<ProxmoxProvider>, Arc<Mutex<Vec<String>>>) {
    let mut storages = vec![
        json!({"storage": "local", "type": "dir", "content": "iso,vztmpl", "active": 1}),
        json!({"storage": "local-lvm", "type": "lvmthin", "content": "images", "active": 1}),
    ];
    if import {
        storages.push(json!({"storage": "imp", "type": "dir", "content": "import", "active": 1}));
    }
    let paths = Arc::new(Mutex::new(Vec::new()));
    let log = paths.clone();
    let url = tls_server(move |req| {
        let mut log = log.lock().unwrap();
        log.push(api(req).to_owned());
        // An upload's file name and first bytes.
        if let Some((_, file)) = req.body.split_once("filename=\"")
            && let Some((name, rest)) = file.split_once('"')
            && let Some((_, data)) = rest.split_once("\r\n\r\n")
        {
            log.push(format!("file {name} {}", data.get(..4).unwrap_or_default()));
        }
        if api(req).ends_with("/qemu") {
            log.push(format!("create {}", req.body));
        }
        match api(req) {
            "version" => data(json!({"version": version})),
            "nodes" => data(json!([{"node": "pve1", "status": "online"}])),
            "cluster/nextid" => data(json!("100")),
            "access/permissions" => data(json!({})),
            "nodes/pve1/storage" => data(json!(storages)),
            a if a.ends_with("/content") => data(json!([])),
            _ => err(500, "the test stops here"),
        }
    })
    .url;
    (provider(url, token()).await, paths)
}

/// New VM shows the name the options say PVE will use, and the VM is created with it.
#[tokio::test]
async fn a_new_vm_gets_the_name_its_options_promise() {
    let (p, log) = provisioning_node("8.2.2", false).await;
    let rule = p
        .options()
        .await
        .unwrap()
        .vm_name
        .expect("PVE changes names");
    let shown = rule("Web Server_1").unwrap();
    assert_eq!(shown, "Web-Server-1");
    let blank = VmSource::Blank {
        disk_gib: 1,
        iso: None,
    };
    let spec = NewVm {
        name: "Web Server_1".into(),
        ..new_vm(&p, blank)
    };
    let e = p.create_vm(spec, Progress::ignore()).await.unwrap_err();
    assert!(e.to_string().contains("The test stops here"), "{e}");
    let log = log.lock().unwrap();
    let create = log.iter().find_map(|l| l.strip_prefix("create ")).unwrap();
    assert!(
        create.split('&').any(|kv| kv == format!("name={shown}")),
        "{create}"
    );
}

/// Hardware virtualization isn't a switch on Proxmox VE (it comes with the CPU type): a new VM
/// asking for it is refused with why, before anything is made.
#[tokio::test]
async fn a_new_vm_with_hardware_virtualization_is_refused_before_anything_is_made() {
    let (p, log) = provisioning_node("8.4.1", true).await;
    let blank = VmSource::Blank {
        disk_gib: 1,
        iso: None,
    };
    let spec = NewVm {
        nested_virtualization: true,
        ..new_vm(&p, blank)
    };
    let e = p.create_vm(spec, Progress::ignore()).await.unwrap_err();
    assert!(e.user_message().contains("CPU type"), "{e}");
    let log = log.lock().unwrap();
    assert!(!log.iter().any(|l| l.starts_with("create ")), "{log:?}");
}

fn new_vm(p: &ProxmoxProvider, source: VmSource) -> NewVm {
    NewVm {
        name: "from-image".into(),
        place: ObjectRef::new(p.info().conn, ObjectKind::Node, "pve1"),
        storage: Some("local-lvm".into()),
        network: None,
        cpus: Some(1),
        memory_mib: Some(512),
        guest_os: None,
        firmware: None,
        nested_virtualization: false,
        source,
        power_on: false,
        group: None,
    }
}

/// Below PVE 8.4, or without an import storage, a VM from a disk image or an
/// appliance is refused before anything is uploaded or made, and so is a loose OVF, and an OVA
/// with no file storage with `images` content to unpack it on. On 8.4+ the disk goes up to the
/// import storage, a raw one as a stream-optimized VMDK.
#[tokio::test]
async fn disk_images_need_8_4_and_an_import_storage() {
    let dir = baud_image::scratch_dir("baud-pve-test-").unwrap();
    let path = dir.path().join("disk.img");
    let mut mbr = vec![0u8; 1 << 20];
    mbr[510..512].copy_from_slice(&[0x55, 0xaa]);
    std::fs::write(&path, mbr).unwrap();
    let disk = baud_image::probe(&path).unwrap();
    let as_disk = |image: &LocalImage| VmSource::Disk {
        image: image.clone(),
        grow_to_gib: None,
        store: None,
    };
    let ovf = VmSource::Appliance {
        image: LocalImage {
            kind: ImageKind::Ovf,
            ..disk.clone()
        },
        store: None,
        size: None,
        properties: Default::default(),
    };
    let ova = |gzip| VmSource::Appliance {
        image: test_ova(dir.path(), gzip),
        store: None,
        size: None,
        properties: Default::default(),
    };
    for (version, import, source, want) in [
        (
            "8.2.2",
            true,
            as_disk(&disk),
            "8.4+ with an import storage. This server runs 8.2.2",
        ),
        (
            "8.4.1",
            false,
            as_disk(&disk),
            "8.4+ with an import storage. Add 'Import' content to a file storage on pve1",
        ),
        (
            "9.0.3",
            true,
            ovf.clone(),
            "imports appliances as OVA files",
        ),
        // Below 8.4 an OVF hears about the version, not a repack that wouldn't help.
        ("8.2.2", true, ovf, "This server runs 8.2.2"),
        (
            "8.4.1",
            true,
            ova(false),
            "Add 'Disk image' content to 'imp' on pve1",
        ),
        // Live on 8.4.21 PVE unpacked the gzip member as it was and failed after the upload.
        (
            "8.4.1",
            true,
            ova(true),
            "can't import an OVA with compressed disks. Export app-gz.ova again without compression.",
        ),
    ] {
        let (p, paths) = provisioning_node(version, import).await;
        let made = p.create_vm(new_vm(&p, source), Progress::ignore()).await;
        let e = made.unwrap_err().to_string();
        assert!(e.contains(want), "{version}: {e}");
        let paths = paths.lock().unwrap();
        assert!(
            !paths
                .iter()
                .any(|a| a.ends_with("/upload") || a.ends_with("/qemu")),
            "{version}: {paths:?}"
        );
    }
    let (p, paths) = provisioning_node("8.4.1", true).await;
    let made = p
        .create_vm(new_vm(&p, as_disk(&disk)), Progress::ignore())
        .await;
    let e = made.unwrap_err().to_string();
    assert!(e.contains("The test stops here"), "{e}");
    let paths = paths.lock().unwrap();
    assert!(
        paths.iter().any(|a| a == "nodes/pve1/storage/imp/upload"),
        "{paths:?}"
    );
    let vmdk = |a: &String| a.starts_with("file from-image-import-") && a.ends_with(".vmdk KDMV");
    assert!(paths.iter().any(vmdk), "{paths:?}");
}

/// A small real OVA in `dir`: a descriptor and one disk member of zeros, which the descriptor
/// says is gzip-compressed when `gzip`.
fn test_ova(dir: &std::path::Path, gzip: bool) -> LocalImage {
    let ovf = baud_image::ovf::single_disk(&baud_image::ovf::SingleDisk {
        vm_name: "app",
        cpus: 1,
        memory_mib: 256,
        os_type: "otherLinux64Guest",
        firmware: baud_core::Firmware::Bios,
        disk_href: "app-disk1.vmdk",
        disk_file_bytes: 1024,
        capacity_bytes: 1 << 20,
        network: None,
    });
    let ovf = match gzip {
        true => ovf.replace(
            "ovf:id=\"file1\"",
            "ovf:compression=\"gzip\" ovf:id=\"file1\"",
        ),
        false => ovf,
    };
    let mut tar = Vec::new();
    for (name, data) in [
        ("app.ovf", ovf.as_bytes()),
        ("app-disk1.vmdk", &[0u8; 1024][..]),
    ] {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000644\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar.extend_from_slice(&h);
        tar.extend_from_slice(data);
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.resize(tar.len() + 1024, 0);
    let path = dir.join(if gzip { "app-gz.ova" } else { "app.ova" });
    std::fs::write(&path, tar).unwrap();
    baud_image::probe(&path).unwrap()
}

/// What creating a VM on `target` from an OVA on a PVE 8.4 node with `storages` sent: every
/// request's path, `file <name>` for the upload and `query <query>` for `import-metadata`; and
/// the create form, and the notes. The OVA goes to `imp`, `import-metadata` gives what 8.4.21
/// gave for the lab's OVA (with an EFI disk when `efi`), and the create fails unless `creates`.
async fn create_from_ova(
    storages: serde_json::Value,
    target: &str,
    efi: bool,
    creates: bool,
) -> (Vec<String>, HashMap<String, String>, Vec<String>) {
    const UPID: &str = "UPID:pve1:00001000:00002000:6B10A3A5:imgcopy::audit@pve!t:";
    let dir = baud_image::scratch_dir("baud-pve-test-").unwrap();
    let ova = test_ova(dir.path(), false);
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = log.clone();
    let url = tls_server(move |req| {
        let mut log = seen.lock().unwrap();
        log.push(api(req).to_owned());
        let uploaded = log
            .iter()
            .find_map(|l| l.strip_prefix("file ").map(str::to_owned));
        match api(req) {
            "version" => data(json!({"version": "8.4.1"})),
            "nodes/pve1/storage" => data(storages.clone()),
            "cluster/nextid" => data(json!("100")),
            "nodes/pve1/storage/imp/upload" => {
                let file = req
                    .body
                    .split_once("filename=\"")
                    .and_then(|(_, f)| f.split_once('"'));
                log.push(format!("file {}", file.map_or("", |(f, _)| f)));
                data(json!(UPID))
            }
            t if t.starts_with("nodes/pve1/tasks/") => {
                data(json!({"upid": UPID, "status": "stopped", "exitstatus": "OK"}))
            }
            "nodes/pve1/storage/imp/content" => {
                let listed =
                    uploaded.map(|f| json!({"volid": format!("imp:import/{f}"), "size": 1}));
                data(json!(Vec::from_iter(listed)))
            }
            "nodes/pve1/storage/imp/import-metadata" => {
                log.push(format!(
                    "query {}",
                    req.path.split_once('?').map_or("", |(_, q)| q)
                ));
                let meta = include_str!("../fixtures/import_metadata.json");
                let efi_disk = r#""disks":{"efidisk0":1,"#;
                Resp::new(
                    200,
                    if efi {
                        meta.replace(r#""disks":{"#, efi_disk)
                    } else {
                        meta.to_owned()
                    },
                )
            }
            "nodes/pve1/qemu" => {
                log.push(format!("create {}", req.body));
                if creates {
                    data(json!(UPID))
                } else {
                    err(500, "the test stops here")
                }
            }
            _ => err(500, "the test stops here"),
        }
    })
    .url;
    let p = provider(url, token()).await;
    let source = VmSource::Appliance {
        image: ova,
        store: None,
        size: None,
        properties: Default::default(),
    };
    let spec = NewVm {
        storage: Some(target.into()),
        ..new_vm(&p, source)
    };
    let progress = Progress::ignore();
    let made = p.create_vm(spec, progress.clone()).await;
    if creates {
        made.unwrap();
    } else {
        let e = made.unwrap_err().to_string();
        assert!(e.contains("The test stops here"), "{e}");
    }
    let log = log.lock().unwrap().clone();
    let form = log
        .iter()
        .find_map(|l| l.strip_prefix("create "))
        .map(|f| {
            url::form_urlencoded::parse(f.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    (log, form, progress.take_notes())
}

/// Found live on 8.4.21: `import-metadata` puts `{storage}:` in front of `volume` itself, so an
/// OVA is read by its name on the import storage, not by its volid. Its reply names each disk
/// as `{volid, size}`, not as the volid the API schema shows, and the VM imports that volid.
#[tokio::test]
async fn an_ova_is_read_by_its_name_on_the_import_storage() {
    let (log, form, notes) = create_from_ova(
        json!([
            {"storage": "local-lvm", "type": "lvmthin", "content": "images", "active": 1},
            {"storage": "imp", "type": "dir", "content": "import,images", "active": 1},
        ]),
        "local-lvm",
        false,
        false,
    )
    .await;
    let name = log
        .iter()
        .find_map(|l| l.strip_prefix("file "))
        .expect("the OVA was uploaded");
    assert!(name.ends_with(".ova"), "{name}");
    let want = format!("volume=import%2F{name}");
    let query = log.iter().find_map(|l| l.strip_prefix("query "));
    assert_eq!(query, Some(want.as_str()));
    let disk = "local-lvm:0,import-from=local:import/baud-test-probe.ova/baud-test-probe-ova-disk1.vmdk,iothread=1";
    assert_eq!(
        form.get("scsi0").map(String::as_str),
        Some(disk),
        "{form:?}"
    );
    assert_eq!(form.get("import-working-storage"), None, "{form:?}");
    assert!(
        notes.is_empty(),
        "a BIOS appliance needs no warning: {notes:?}"
    );
}

/// An OVA that won't fit on the import storage is refused before it's uploaded, as a disk
/// image and an ISO are, and so is one at a size or with properties set, which PVE ignores.
#[tokio::test]
async fn an_ova_too_big_or_at_a_size_is_refused_before_the_upload() {
    let dir = baud_image::scratch_dir("baud-pve-test-").unwrap();
    let ova = test_ova(dir.path(), false);
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = paths.clone();
    let url = tls_server(move |req| {
        log.lock().unwrap().push(api(req).to_owned());
        match api(req) {
            "version" => data(json!({"version": "8.4.1"})),
            "nodes/pve1/storage" => data(json!([
                {"storage": "local-lvm", "type": "lvmthin", "content": "images", "active": 1},
                {"storage": "imp", "type": "dir", "content": "import,images", "active": 1, "avail": 100},
            ])),
            _ => err(500, "the test stops here"),
        }
    })
    .url;
    let p = provider(url, token()).await;
    let refused = async |image, size: Option<&str>, properties| {
        let source = VmSource::Appliance {
            image,
            store: None,
            size: size.map(Into::into),
            properties,
        };
        let spec = new_vm(&p, source);
        p.create_vm(spec, Progress::ignore())
            .await
            .unwrap_err()
            .to_string()
    };
    let e = refused(ova, None, Default::default()).await;
    assert!(
        e.contains("The OVA needs") && e.contains("on storage 'imp', which has 100 B free"),
        "{e}"
    );
    let ovf = dir.path().join("appliance.ovf");
    let fixture = include_str!("../../baud-image/tests/fixtures/appliance.ovf");
    std::fs::write(&ovf, fixture).unwrap();
    std::fs::write(dir.path().join("disk1.vmdk"), [0u8; 512]).unwrap();
    let sized = baud_image::probe(&ovf).unwrap();
    let set = baud_core::PropertyValues([("workers".into(), "8".into())].into());
    for e in [
        refused(sized.clone(), Some("large"), Default::default()).await,
        refused(sized, None, set).await,
    ] {
        assert!(
            e.starts_with("Proxmox VE imports an appliance as its OVF"),
            "{e}"
        );
    }
    let paths = paths.lock().unwrap();
    assert!(!paths.iter().any(|a| a.ends_with("/upload")), "{paths:?}");
}

/// Found live on 8.4.21: PVE unpacks an OVA's disks on a file storage with `images` content,
/// the import storage unless `import-working-storage` names another (here the active one with
/// the most room). Onto a directory storage the disk is made qcow2: an imported one would keep the
/// VMDK's format, which PVE can't grow.
#[tokio::test]
async fn an_ova_is_unpacked_on_a_file_storage_with_disk_images() {
    let (_, form, _) = create_from_ova(
        json!([
            {"storage": "local-lvm", "type": "lvmthin", "content": "images", "active": 1},
            {"storage": "imp", "type": "dir", "content": "import", "active": 1},
            {"storage": "tank", "type": "zfspool", "content": "images", "active": 1, "avail": 9},
            {"storage": "small", "type": "nfs", "content": "images", "active": 1, "avail": 1},
            {"storage": "gone", "type": "cifs", "content": "images", "active": 0, "avail": 9},
            {"storage": "local", "type": "dir", "content": "iso,images", "active": 1, "avail": 2},
        ]),
        "local",
        false,
        false,
    )
    .await;
    let working = form.get("import-working-storage").map(String::as_str);
    assert_eq!(working, Some("local"), "{form:?}");
    let disk = "local:0,import-from=local:import/baud-test-probe.ova/baud-test-probe-ova-disk1.vmdk,iothread=1,format=qcow2";
    assert_eq!(
        form.get("scsi0").map(String::as_str),
        Some(disk),
        "{form:?}"
    );
}

/// Removing the staged upload needs `Datastore.Allocate`, which PVE's `PVEDatastoreUser` role
/// lacks: the VM is made, and the user is told the file is still there.
#[tokio::test]
async fn an_upload_left_after_create_is_noted() {
    const UPID: &str = "UPID:pve1:00001000:00002000:6B10A3A5:qmcreate::audit@pve!t:";
    let dir = baud_image::scratch_dir("baud-pve-test-").unwrap();
    let ova = test_ova(dir.path(), false);
    let uploaded = Mutex::new(String::new());
    let url = tls_server(move |req| match (req.method.as_str(), api(req)) {
        (_, "version") => data(json!({"version": "8.4.1"})),
        (_, "nodes/pve1/storage") => data(json!([
            {"storage": "local-lvm", "type": "lvmthin", "content": "images", "active": 1},
            {"storage": "imp", "type": "dir", "content": "import,images", "active": 1},
        ])),
        (_, "cluster/nextid") => data(json!("100")),
        (_, "cluster/resources") => data(json!([])),
        ("DELETE", _) => err(403, "Permission check failed"),
        (_, "nodes/pve1/storage/imp/content") => {
            data(json!([{"volid": *uploaded.lock().unwrap(), "size": 1}]))
        }
        (_, "nodes/pve1/storage/imp/import-metadata") => {
            Resp::new(200, include_str!("../fixtures/import_metadata.json"))
        }
        (_, t) if t.starts_with("nodes/pve1/tasks/") => {
            data(json!({"upid": UPID, "status": "stopped", "exitstatus": "OK"}))
        }
        (_, "nodes/pve1/storage/imp/upload") => {
            let name = req
                .body
                .split_once("filename=\"")
                .and_then(|(_, f)| f.split_once('"'));
            *uploaded.lock().unwrap() = format!("imp:import/{}", name.map_or("", |(f, _)| f));
            data(json!(UPID))
        }
        (_, "nodes/pve1/qemu") => data(json!(UPID)),
        _ => err(500, "unexpected"),
    })
    .url;
    let p = provider(url, token()).await;
    let source = VmSource::Appliance {
        image: ova,
        store: None,
        size: None,
        properties: Default::default(),
    };
    let progress = Progress::ignore();
    p.create_vm(new_vm(&p, source), progress.clone())
        .await
        .unwrap();
    let notes = progress.take_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with("Couldn't clean up imp:import/from-image-import-")
            && notes[0].contains(".ova (Permission check failed)"),
        "{notes:?}"
    );
}

/// A raw disk on 8.4+ goes up as a VMDK, the VM imports it with `import-from`, the staged file is
/// removed once the VM exists and the disk is grown after that, in that order.
#[tokio::test]
async fn a_disk_is_imported_then_its_upload_removed_and_the_disk_grown() {
    let (made, calls) = import_and_grow(true, false).await;
    made.unwrap();
    let form = |l: &str| -> HashMap<String, String> {
        url::form_urlencoded::parse(l.as_bytes())
            .into_owned()
            .collect()
    };
    let [create, delete, resize] = &calls[..] else {
        panic!("{calls:?}");
    };
    let create = form(create.strip_prefix("create ").unwrap());
    let scsi0 = &create["scsi0"];
    assert!(
        scsi0.starts_with("local-lvm:0,import-from=imp:import/from-image-import-")
            && scsi0.ends_with(".vmdk,iothread=1"),
        "{scsi0}"
    );
    assert_eq!(create["boot"], "order=scsi0");
    assert!(delete.starts_with("delete "), "{calls:?}");
    assert_eq!(form(resize.strip_prefix("resize ").unwrap())["size"], "2G");
}

/// A VM whose disk is imported but can't be grown is kept, unless the user cancels.
#[tokio::test]
async fn an_imported_vm_whose_disk_doesnt_grow_is_kept() {
    let (made, calls) = import_and_grow(false, false).await;
    assert_eq!(
        made.unwrap_err().user_message(),
        "The VM was created, but its disk couldn't be grown. Out of space"
    );
    let kinds: Vec<&str> = calls.iter().filter_map(|c| c.split(' ').next()).collect();
    assert_eq!(kinds, ["create", "delete", "resize"]);

    let (made, calls) = import_and_grow(false, true).await;
    assert!(matches!(made, Err(Error::Canceled)), "{made:?}");
    assert!(calls.last().unwrap().starts_with("destroy"), "{calls:?}");
}

/// Makes a VM from a 1 MiB disk image and grows its disk to 2 GiB, which fails unless `grows`.
/// With `cancel_on_grow`, the user cancels as the growing starts. Returns the calls that change something.
async fn import_and_grow(
    grows: bool,
    cancel_on_grow: bool,
) -> (Result<ObjectRef, Error>, Vec<String>) {
    let progress = Progress::ignore();
    let canceling = progress.clone();
    const UPID: &str = "UPID:pve1:00001000:00002000:6B10A3A5:qmcreate:100:audit@pve!t:";
    let dir = baud_image::scratch_dir("baud-pve-test-").unwrap();
    let path = dir.path().join("disk.img");
    let mut mbr = vec![0u8; 1 << 20];
    mbr[510..512].copy_from_slice(&[0x55, 0xaa]);
    std::fs::write(&path, mbr).unwrap();
    let image = baud_image::probe(&path).unwrap();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = calls.clone();
    let uploaded = Mutex::new(String::new());
    let smbios = Mutex::new(String::new());
    let url = tls_server(move |req| {
        let call = |what: &str| seen.lock().unwrap().push(format!("{what} {}", req.body));
        match (req.method.as_str(), api(req)) {
            (_, "version") => data(json!({"version": "8.4.1"})),
            (_, "nodes/pve1/storage") => data(json!([
                {"storage": "local-lvm", "type": "lvmthin", "content": "images", "active": 1},
                {"storage": "imp", "type": "dir", "content": "import", "active": 1},
            ])),
            (_, "cluster/nextid") => data(json!("100")),
            (_, "cluster/resources") => data(json!([])),
            (_, t) if t.starts_with("nodes/pve1/tasks/") => {
                data(json!({"upid": UPID, "status": "stopped", "exitstatus": "OK"}))
            }
            (_, "nodes/pve1/storage/imp/upload") => {
                let name = req
                    .body
                    .split_once("filename=\"")
                    .and_then(|(_, f)| f.split_once('"'));
                *uploaded.lock().unwrap() = format!("imp:import/{}", name.map_or("", |(f, _)| f));
                data(json!(UPID))
            }
            ("GET", "nodes/pve1/storage/imp/content") => {
                let volid = uploaded.lock().unwrap().clone();
                data(json!(Vec::from_iter(
                    Some(volid)
                        .filter(|v| !v.is_empty())
                        .map(|v| json!({"volid": v, "size": 1}))
                )))
            }
            ("POST", "nodes/pve1/qemu") => {
                *smbios.lock().unwrap() = url::form_urlencoded::parse(req.body.as_bytes())
                    .find(|(k, _)| k == "smbios1")
                    .map_or(String::new(), |(_, v)| v.into_owned());
                call("create");
                data(json!(UPID))
            }
            ("DELETE", t) if t.starts_with("nodes/pve1/storage/imp/content/") => {
                call("delete");
                data(json!(null))
            }
            ("GET", "nodes/pve1/qemu/100/config") => {
                let smbios = smbios.lock().unwrap().clone();
                data(json!({"scsi0": "local-lvm:vm-100-disk-0,iothread=1,size=1M", "smbios1": smbios}))
            }
            ("PUT", "nodes/pve1/qemu/100/resize") => {
                call("resize");
                if cancel_on_grow {
                    canceling.cancel();
                }
                if grows {
                    data(json!(UPID))
                } else {
                    err(500, "out of space")
                }
            }
            ("GET", "nodes/pve1/qemu/100/status/current") => data(json!({"status": "stopped"})),
            ("DELETE", "nodes/pve1/qemu/100") => {
                call("destroy");
                data(json!(UPID))
            }
            _ => err(500, "unexpected"),
        }
    })
    .url;
    let p = provider(url, token()).await;
    let source = VmSource::Disk {
        image,
        grow_to_gib: Some(2),
        store: None,
    };
    let made = p.create_vm(new_vm(&p, source), progress).await;
    let calls = calls.lock().unwrap().clone();
    (made, calls)
}

/// A network error isn't retried on another node: a power request that may have arrived is
/// sent once.
#[tokio::test]
async fn a_request_that_may_have_arrived_is_not_sent_to_another_node() {
    let node = Arc::new(Mutex::new("pve1"));
    let posts = Arc::new(AtomicUsize::new(0));
    let (n, c) = (node.clone(), posts.clone());
    let url = tls_server(move |req| match api(req) {
        "cluster/resources" => {
            let here = *n.lock().unwrap();
            data(json!([{"id": "qemu/100", "type": "qemu", "vmid": 100, "node": here}]))
        }
        p if p.ends_with("/status/shutdown") => {
            c.fetch_add(1, SeqCst);
            err(596, "Connection timed out")
        }
        _ => connect_calls(req).unwrap_or_else(|| err(404, "no")),
    })
    .url;
    let p = provider(url, token()).await;
    p.list_vms(false).await.unwrap();
    *node.lock().unwrap() = "pve2";
    let r = p.power(&vm(&p), PowerOp::Shutdown).await;
    assert!(matches!(r, Err(Error::Network(_))), "{r:?}");
    assert_eq!(posts.load(SeqCst), 1);
}

/// Notes are the guest's `description`: `get_vm` reads it from the config, and `set_notes`
/// PUTs it to the config of a VM or a container alike (containers have no POST); empty notes
/// delete the key. A PUT answers once written, so the change is a finished task.
#[tokio::test]
async fn notes_are_the_guests_description() {
    const NOTES: &str = "# Lab box\nnaïve ✓ **bold**";
    let puts = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let log = puts.clone();
    let url = tls_server(move |req| match (req.method.as_str(), api(req)) {
        (_, "cluster/resources") => data(json!([
            {"id": "qemu/101", "type": "qemu", "vmid": 101, "node": "pve1", "name": "web",
             "status": "running"},
            {"id": "lxc/102", "type": "lxc", "vmid": 102, "node": "pve1", "name": "ct",
             "status": "stopped"},
        ])),
        ("GET", "nodes/pve1/qemu/101/status/current") => data(json!({"status": "running"})),
        ("GET", "nodes/pve1/qemu/101/config") => data(json!({"name": "web", "description": NOTES})),
        ("GET", "nodes/pve1/qemu/101/snapshot") => data(json!([{"name": "current"}])),
        ("PUT", path) if path.ends_with("/config") => {
            let form: HashMap<String, String> = url::form_urlencoded::parse(req.body.as_bytes())
                .into_owned()
                .collect();
            let (key, value) = form.into_iter().next().expect("one field");
            log.lock()
                .unwrap()
                .push((path.to_owned(), format!("{key}={value}")));
            data(json!(null))
        }
        _ => connect_calls(req).unwrap_or_else(|| err(404, "no")),
    })
    .url;
    let p = provider(url, token()).await;
    let (qemu, lxc) = (
        ObjectRef::new(p.info().conn, ObjectKind::Vm, "qemu/101"),
        ObjectRef::new(p.info().conn, ObjectKind::Vm, "lxc/102"),
    );
    assert_eq!(p.get_vm(&qemu).await.unwrap().notes.as_deref(), Some(NOTES));

    let task = p.set_notes(&qemu, "Zeile 1\n«ünï» 🚀").await.unwrap();
    assert_eq!(task.info.state, baud_core::TaskState::Succeeded);
    assert_eq!(task.info.operation, "Edit notes");
    p.set_notes(&lxc, "").await.unwrap();
    let sent = std::mem::take(&mut *puts.lock().unwrap());
    assert_eq!(
        sent,
        [
            (
                "nodes/pve1/qemu/101/config".into(),
                "description=Zeile 1\n«ünï» 🚀".into()
            ),
            (
                "nodes/pve1/lxc/102/config".into(),
                "delete=description".into()
            ),
        ]
    );
}

/// Who holds VM 100 once this call's own create has failed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Holder {
    /// The VM this call made, left behind.
    Ours,
    /// It, until it's stopped; then someone else's.
    OursUntilStopped,
    /// Someone else's: PVE frees the id when a create fails, and the next VM gets it.
    Other,
    Nobody,
    /// Being made, by this call or another: PVE writes the config's values at the end.
    Unfinished,
    Unreadable,
}

/// `pve1`, where VM 100's create task ends in `create`, its start task in `start`, and `holder`
/// has the id afterwards. Returns the calls that change something.
async fn failing_node(
    create: &'static str,
    start: &'static str,
    holder: Holder,
) -> (Arc<ProxmoxProvider>, Arc<Mutex<Vec<String>>>) {
    const NODE: &str = "UPID:pve1:00001000:00002000:6B10A3A5";
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = calls.clone();
    let smbios = Mutex::new(String::new());
    let stopped = AtomicBool::new(false);
    let url = tls_server(move |req| {
        let path = api(req).to_owned();
        if req.method != "GET" {
            seen.lock().unwrap().push(format!("{} {path}", req.method));
        }
        match (req.method.as_str(), path.as_str()) {
            (_, "version") => data(json!({"version": "8.4.1"})),
            (_, "nodes/pve1/storage") => data(json!([
                {"storage": "local-lvm", "type": "lvmthin", "content": "images", "active": 1},
            ])),
            (_, "cluster/nextid") => data(json!("100")),
            (_, "cluster/resources") => data(json!([])),
            (_, t) if t.starts_with("nodes/pve1/tasks/") => {
                let end = match t {
                    t if t.contains("qmcreate") => create,
                    t if t.contains("qmstart") => start,
                    _ => "OK",
                };
                data(json!({"upid": NODE, "status": "stopped", "exitstatus": end}))
            }
            ("POST", "nodes/pve1/qemu") => {
                *smbios.lock().unwrap() = url::form_urlencoded::parse(req.body.as_bytes())
                    .find(|(k, _)| k == "smbios1")
                    .map_or(String::new(), |(_, v)| v.into_owned());
                data(json!(format!("{NODE}:qmcreate:100:audit@pve!t:")))
            }
            ("GET", "nodes/pve1/qemu/100/config") => match holder {
                Holder::OursUntilStopped if !stopped.load(SeqCst) => {
                    data(json!({"smbios1": *smbios.lock().unwrap()}))
                }
                Holder::Ours => data(json!({"smbios1": *smbios.lock().unwrap()})),
                Holder::Other | Holder::OursUntilStopped => {
                    data(json!({"smbios1": "uuid=0b6fd2a5-5d0c-4a4e-9c1c-111111111111"}))
                }
                Holder::Unfinished => data(json!({"lock": "create"})),
                Holder::Nobody => err(
                    500,
                    "Configuration file 'nodes/pve1/qemu-server/100.conf' does not exist",
                ),
                Holder::Unreadable => err(403, "Permission check failed"),
            },
            ("GET", "nodes/pve1/qemu/100/status/current") if holder != Holder::Nobody => {
                data(json!({"status": "running", "vmid": 100}))
            }
            ("POST", "nodes/pve1/qemu/100/status/start") => {
                data(json!(format!("{NODE}:qmstart:100:audit@pve!t:")))
            }
            ("POST", "nodes/pve1/qemu/100/status/stop") => {
                stopped.store(true, SeqCst);
                data(json!(format!("{NODE}:qmstop:100:audit@pve!t:")))
            }
            ("DELETE", "nodes/pve1/qemu/100") => {
                data(json!(format!("{NODE}:qmdestroy:100:audit@pve!t:")))
            }
            _ => err(500, "unexpected"),
        }
    })
    .url;
    (provider(url, token()).await, calls)
}

/// A failed create removes the VM it made and nothing else: whoever got the id since keeps
/// their VM, and one that can't be told apart is left and named.
#[tokio::test]
async fn a_failed_create_only_removes_the_vm_it_made() {
    const STOP: &str = "POST nodes/pve1/qemu/100/status/stop";
    const DELETE: &str = "DELETE nodes/pve1/qemu/100";
    let cases: [(Holder, &[&str], bool); 6] = [
        (Holder::Ours, &[STOP, DELETE], false),
        (Holder::OursUntilStopped, &[STOP], false),
        (Holder::Other, &[], false),
        (Holder::Nobody, &[], false),
        (Holder::Unfinished, &[], true),
        (Holder::Unreadable, &[], true),
    ];
    for (holder, want, noted) in cases {
        let (p, calls) = failing_node("no space left", "OK", holder).await;
        let blank = VmSource::Blank {
            disk_gib: 1,
            iso: None,
        };
        let e = p
            .create_vm(new_vm(&p, blank), Progress::ignore())
            .await
            .unwrap_err()
            .user_message();
        let calls = calls.lock().unwrap();
        let after: Vec<&str> = calls.iter().skip(1).map(String::as_str).collect();
        assert_eq!(after, want, "{holder:?}");
        assert!(
            e.to_lowercase().contains("no space left"),
            "{holder:?}: {e}"
        );
        assert_eq!(e.contains("VM 100"), noted, "{holder:?}: {e}");
    }
}

/// A new VM whose id another VM has by the time it's powered on: that one isn't started.
#[tokio::test]
async fn only_the_vm_it_made_is_powered_on() {
    let (p, calls) = failing_node("OK", "OK", Holder::Other).await;
    let blank = VmSource::Blank {
        disk_gib: 1,
        iso: None,
    };
    let spec = NewVm {
        power_on: true,
        ..new_vm(&p, blank)
    };
    let e = p.create_vm(spec, Progress::ignore()).await.unwrap_err();
    assert!(e.user_message().contains("isn't the one baud made"), "{e}");
    assert_eq!(*calls.lock().unwrap(), ["POST nodes/pve1/qemu"]);
}

/// A delete goes out only while the guest's config is the one confirmed, a container's too,
/// and with nothing but `purge=1`: disks PVE doesn't list for the guest stay.
#[tokio::test]
async fn a_delete_checks_the_guest_again_last() {
    const NOW: &str = "0123456789abcdef0123456789abcdef01234567";
    let deletes = Arc::new(Mutex::new(Vec::<String>::new()));
    let sent = deletes.clone();
    let url = tls_server(move |req| {
        if let Some(r) = connect_calls(req) {
            return r;
        }
        let path = api(req);
        if req.method == "DELETE" {
            sent.lock().unwrap().push(req.path.clone());
            return data(json!("UPID:pve1:00001000:00002000:6B10A3A5:x:1:audit@pve!t:"));
        }
        match path {
            "cluster/resources" => data(json!([
                {"id": "qemu/101", "type": "qemu", "vmid": 101, "node": "pve1", "status": "stopped"},
                {"id": "lxc/102", "type": "lxc", "vmid": 102, "node": "pve1", "status": "stopped"},
            ])),
            p if p.ends_with("/status/current") => data(json!({"status": "stopped"})),
            p if p.ends_with("/config") => data(json!({"digest": NOW})),
            _ => err(500, "unexpected"),
        }
    })
    .url;
    let p = provider(url, token()).await;
    let was = |start: u64| Confirmed {
        revision: Revision::At(start),
        group: None,
    };
    for (kind, id) in [
        (ObjectKind::Vm, "qemu/101"),
        (ObjectKind::Container, "lxc/102"),
    ] {
        let vm = ObjectRef::new(p.info().conn, kind, id);
        let e = p.delete_vm(&vm, Some(&was(7))).await.unwrap_err();
        assert_eq!(e.user_message(), baud_core::VM_CHANGED);
        assert!(deletes.lock().unwrap().is_empty(), "{id}");
        p.delete_vm(&vm, Some(&was(0x0123_4567_89ab_cdef)))
            .await
            .unwrap();
        let sent = std::mem::take(&mut *deletes.lock().unwrap());
        assert_eq!(sent, [format!("/api2/json/nodes/pve1/{id}?purge=1")]);
    }
}

/// A finished VM that doesn't start is kept, and the error says it's there.
#[tokio::test]
async fn a_new_vm_that_doesnt_start_is_kept() {
    let (p, calls) = failing_node("OK", "no KVM on this host", Holder::Ours).await;
    let spec = NewVm {
        power_on: true,
        ..new_vm(
            &p,
            VmSource::Blank {
                disk_gib: 1,
                iso: None,
            },
        )
    };
    let e = p
        .create_vm(spec, Progress::ignore())
        .await
        .unwrap_err()
        .user_message();
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "POST nodes/pve1/qemu",
            "POST nodes/pve1/qemu/100/status/start"
        ]
    );
    assert!(
        e.contains("from-image was created but didn't power on") && e.contains("No KVM"),
        "{e}"
    );
}
