//! The provider against a scripted vCenter: sessions, privileges and the change feed.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use baud_core::{
    Change, ChangeHint, ConnectionId, ConsoleEndpoint, Error, ObjectKind, ObjectRef, PowerOp,
    PowerState, Provider, TaskState, Trust, conformance,
};
use baud_net::testing::{CERT_SHA1, CERT_SHA256, Req, Resp, Sessions, tls_server};
use futures::StreamExt;
use secrecy::{ExposeSecret, SecretString};

use crate::vim::{self, MoRef};
use crate::{VsphereConfig, VsphereProvider, connect, console_from_clone_ticket};

/// The SOAP method a request calls.
fn method(req: &Req) -> &str {
    let body = req.body.split("<soapenv:Body><").nth(1).unwrap_or_default();
    body.split([' ', '>', '/']).next().unwrap_or_default()
}

pub(crate) fn soap(status: u16, body: &str) -> Resp {
    Resp::new(status, vim::envelope(body))
}

/// A vCenter whose sessions `sessions` hands out: login `n` sets cookie `s<n>` and session key
/// `key<n>`, and logout ends them. An ended session gets a `NotAuthenticated` fault or, from the
/// property collector, one in `missingSet`. `reply` answers signed-in calls by method;
/// `None` answers with a made-up MoRef. `p` is signed in.
pub(crate) struct Vc {
    pub p: Arc<VsphereProvider>,
    sessions: Arc<Sessions>,
}

pub(crate) async fn vcenter(
    reply: impl Fn(&str, &Req) -> Option<Resp> + Send + Sync + 'static,
) -> Vc {
    let sessions = Arc::new(Sessions::default());
    let s = sessions.clone();
    let server = tls_server(move |req| {
        let m = method(req);
        match m {
            "RetrieveServiceContent" => {
                return Resp::new(200, include_str!("../fixtures/vc_service_content.xml"));
            }
            "Login" => {
                let Some(n) = s.login() else {
                    return Resp::new(500, include_str!("../fixtures/vc_login_bad.xml"));
                };
                let key = "61f7fe78-e2a8-439e-b8dd-e19d0eceb092";
                let login =
                    include_str!("../fixtures/vc_login.xml").replace(key, &format!("key{n}"));
                return Resp::new(200, login)
                    .header("set-cookie", format!("vmware_soap_session=s{n}; Path=/"));
            }
            "Logout" => {
                s.expire(0);
                return soap(200, "<LogoutResponse xmlns=\"urn:vim25\"/>");
            }
            _ => {}
        }
        let cookie = req.headers.get("cookie");
        let cookie = cookie.and_then(|c| c.strip_prefix("vmware_soap_session=s")?.parse().ok());
        match (s.valid(cookie), m) {
            (false, "RetrievePropertiesEx") => {
                Resp::new(200, include_str!("../fixtures/vc_missing_notauth.xml"))
            }
            (false, _) => Resp::new(500, include_str!("../fixtures/vc_notauth.xml")),
            (true, _) => reply(m, req).unwrap_or_else(|| {
                let made = "<returnval type=\"X\">x</returnval>";
                soap(
                    200,
                    &format!("<{m}Response xmlns=\"urn:vim25\">{made}</{m}Response>"),
                )
            }),
        }
    });
    let p = connect(VsphereConfig {
        conn: ConnectionId::new(),
        endpoint: server.url.clone(),
        user: "u".into(),
        password: SecretString::from("p"),
        tls: Trust::PinSha256(CERT_SHA256.into()),
    })
    .await
    .unwrap();
    Vc { p, sessions }
}

fn vm(p: &VsphereProvider) -> ObjectRef {
    ObjectRef::new(p.info().conn, ObjectKind::Vm, "vm-29")
}

/// The session ended on the server and the password no longer works: one refused login, then
/// none, instead of one per call and per feed retry.
#[tokio::test]
async fn a_refused_password_is_not_sent_again() {
    let vc = vcenter(|_, _| None).await;
    vc.sessions.refuse();
    conformance::refused_login_is_final(&*vc.p, &vm(&vc.p), &|| vc.sessions.logins()).await;
}

/// A power operation returns the task the server named, or the fault it sent.
#[tokio::test]
async fn a_power_operation_preserves_the_server_task_or_fault() {
    const WHY: &str = "A general system error occurred: disk full";
    let vc = vcenter(|method, req| {
        let request = crate::xml::response(&req.body);
        let target = request.text_of("_this");
        match (method, target) {
            ("PowerOffVM_Task", Some("vm-71")) => return Some(Resp::new(200, include_str!("../fixtures/vc_poweroff.xml"))),
            ("RetrievePropertiesEx", _) if req.body.contains(">task-73<") => {
                return Some(Resp::new(200, include_str!("../fixtures/vc_task_info.xml")));
            }
            ("PowerOnVM_Task", Some("vm-71")) => {}
            _ => return None,
        }
        Some(soap(500, &format!(
            "<soapenv:Fault><faultcode>ServerFaultCode</faultcode><faultstring>{WHY}</faultstring>\
             <detail><SystemErrorFault xmlns=\"urn:vim25\" xsi:type=\"SystemError\">\
             <reason>disk full</reason></SystemErrorFault></detail></soapenv:Fault>"
        )))
    })
    .await;
    let target = ObjectRef::new(vc.p.info().conn, ObjectKind::Vm, "vm-71");
    let task = vc.p.power(&target, PowerOp::Off).await.unwrap().info;
    assert_eq!(&*task.r#ref.id, "task-73");
    assert_eq!(task.state, TaskState::Succeeded);
    assert_eq!(task.target.as_ref(), Some(&target));
    match vc.p.power(&target, PowerOp::On).await {
        Err(Error::Server {
            status,
            code,
            message,
            ..
        }) => {
            assert_eq!((status, &*message), (500, WHY));
            assert_eq!(code.as_deref(), Some("SystemError"));
        }
        other => panic!("{:?}", other.map(drop)),
    }
}

/// A privilege check that had to sign in again asks about the new session; the server
/// grants nothing to a session other than the one asking.
#[tokio::test]
async fn privileges_read_after_a_new_login_name_the_new_session() {
    const PRIV: &str = "VirtualMachine.Interact.PowerOn";
    let vc = vcenter(|m, req| {
        if m != "HasPrivilegeOnEntities" {
            return None;
        }
        let asking = req
            .headers
            .get("cookie")?
            .strip_prefix("vmware_soap_session=s")?;
        let named = req.body.split("<sessionId>key").nth(1)?.split('<').next()?;
        Some(soap(
            200,
            &format!(
                "<HasPrivilegeOnEntitiesResponse xmlns=\"urn:vim25\"><returnval>\
             <entity type=\"VirtualMachine\">vm-29</entity><privAvailability>\
             <privId>{PRIV}</privId><isGranted>{}</isGranted></privAvailability>\
             </returnval></HasPrivilegeOnEntitiesResponse>",
                asking == named
            ),
        ))
    })
    .await;
    vc.sessions.expire(1);
    let vm = MoRef::new("VirtualMachine", "vm-29");
    let privs = vc.p.inner.privileges(&vm, &[PRIV]).await;
    assert_eq!(vc.sessions.logins(), 2);
    assert_eq!(privs, Some(HashMap::from([(PRIV.to_owned(), true)])));
}

/// The `WaitForUpdatesEx` replies of a scripted vCenter, recorded from vcsim. Once they run out
/// the session ends and won't come back, which ends the feed.
struct Waits {
    left: Mutex<VecDeque<(u16, &'static str)>>,
    /// Calls that didn't ask the server to cap how many updates it sends in one reply.
    uncapped: AtomicUsize,
}

impl Waits {
    fn new(waits: &[(u16, &'static str)]) -> Arc<Self> {
        Arc::new(Self {
            left: Mutex::new(waits.iter().copied().collect()),
            uncapped: AtomicUsize::new(0),
        })
    }

    fn reply(&self, req: &Req) -> Resp {
        if !req
            .body
            .contains("<maxObjectUpdates>1000</maxObjectUpdates>")
        {
            self.uncapped.fetch_add(1, SeqCst);
        }
        match self.left.lock().unwrap().pop_front() {
            Some((status, xml)) => Resp::new(status, xml),
            None => Resp::new(500, include_str!("../fixtures/vc_notauth.xml")),
        }
    }

    fn unread(&self) -> usize {
        self.left.lock().unwrap().len()
    }
}

/// The whole feed of a vCenter whose `WaitForUpdatesEx` replies are `waits`, each change with
/// how many of them were still unread when it came.
async fn feed(waits: &[(u16, &'static str)]) -> Vec<(Change, usize)> {
    let waits = Waits::new(waits);
    let w = waits.clone();
    let vc = vcenter(move |m, req| (m == "WaitForUpdatesEx").then(|| w.reply(req))).await;
    let feed = vc.p.changes().map(|c| (c, waits.unread()));
    let feed = tokio::time::timeout(Duration::from_secs(30), feed.collect::<Vec<_>>()).await;
    assert_eq!(
        waits.uncapped.load(SeqCst),
        0,
        "a wait without maxObjectUpdates"
    );
    feed.expect("the feed ends")
}

const PAGES: [(u16, &str); 4] = [
    (200, include_str!("../fixtures/vc_wait_baseline1.xml")),
    (200, include_str!("../fixtures/vc_wait_baseline2.xml")),
    (200, include_str!("../fixtures/vc_wait_baseline3.xml")),
    (200, include_str!("../fixtures/vc_wait_baseline_end.xml")),
];

/// A baseline in truncated replies (three VMs, one per reply) produces no change events; the
/// change after it does.
#[tokio::test]
async fn a_baseline_in_pages_then_one_change_is_one_upsert() {
    let change = (200, include_str!("../fixtures/vc_wait_change.xml"));
    let feed = feed(&[PAGES[0], PAGES[1], PAGES[2], PAGES[3], change]).await;
    let [
        (Change::Upsert { obj, hint }, 0),
        (Change::SessionLost { .. }, 0),
    ] = &feed[..]
    else {
        panic!("{feed:?}");
    };
    assert_eq!(obj.id.as_str(), "vm-29");
    let ChangeHint::Summary(s) = hint else {
        panic!("{hint:?}");
    };
    // The change on top of the record the baseline built.
    assert_eq!((&*s.name, s.power), ("DC0_H0_VM0", PowerState::On));
}

/// A lost collector forgets the VMs it listed. `vm-29` isn't in the new baseline, so
/// a change to it afterwards isn't built on what the lost baseline said.
#[tokio::test]
async fn a_lost_collector_forgets_its_vms() {
    let lost = (500, include_str!("../fixtures/vc_wait_lost.xml"));
    let change = (200, include_str!("../fixtures/vc_wait_change.xml"));
    let feed = feed(&[PAGES[0], lost, PAGES[1], PAGES[3], change]).await;
    let [
        (Change::Resync, 1),
        (Change::Upsert { hint, .. }, 0),
        (Change::SessionLost { .. }, 0),
    ] = &feed[..]
    else {
        panic!("{feed:?}");
    };
    let ChangeHint::Summary(s) = hint else {
        panic!("{hint:?}");
    };
    assert_ne!(s.name, "DC0_H0_VM0", "built on the lost baseline's record");
}

/// The session ends between two pages of the VM list, and its paging token with it.
/// The list starts over once under the new login instead of failing.
#[tokio::test]
async fn a_list_survives_a_relogin_between_pages() {
    const STALE: &str = "<soapenv:Fault><faultcode>ServerFaultCode</faultcode><faultstring></faultstring><detail><InvalidArgumentFault xmlns=\"urn:vim25\" xsi:type=\"InvalidArgument\"><invalidProperty>token</invalidProperty></InvalidArgumentFault></detail></soapenv:Fault>";
    const LAST: &str = "<ContinueRetrievePropertiesExResponse xmlns=\"urn:vim25\"><returnval><objects><obj type=\"VirtualMachine\">vm-99</obj><propSet><name>name</name><val>last</val></propSet></objects></returnval></ContinueRetrievePropertiesExResponse>";
    let continues = Arc::new(AtomicUsize::new(0));
    let c = continues.clone();
    let vc = vcenter(move |m, req| match m {
        // The session ends, the token sent again after the login is unknown, then the
        // restarted list's token works.
        "ContinueRetrievePropertiesEx" => Some(match c.fetch_add(1, SeqCst) {
            0 => Resp::new(500, include_str!("../fixtures/vc_notauth.xml")),
            1 => soap(500, STALE),
            _ => soap(200, LAST),
        }),
        "RetrievePropertiesEx" if req.body.contains("<type>VirtualMachine</type>") => {
            Some(Resp::new(200, include_str!("../fixtures/vc_vms_page1.xml")))
        }
        _ => None,
    })
    .await;
    let vms = vc.p.list_vms(false).await.expect("listed again");
    assert!(vms.iter().any(|v| v.name == "last"), "{vms:?}");
    assert_eq!(continues.load(SeqCst), 3);
}

/// Another call signs in again while a wait is pending: the old collector went with the old
/// session, so the wait's reply is dropped, and the rebuilt feed reports a `Resync`.
#[tokio::test]
async fn a_relogin_during_a_wait_rebuilds_the_feed() {
    let held = Arc::new(Mutex::new(None::<(Sender<()>, Receiver<()>)>));
    let (entered_tx, entered) = channel();
    let (release, release_rx) = channel();
    *held.lock().unwrap() = Some((entered_tx, release_rx));
    let change = (200, include_str!("../fixtures/vc_wait_change.xml"));
    let waits = Waits::new(&[PAGES[0], PAGES[1], PAGES[2], PAGES[3], change]);
    waits.left.lock().unwrap().extend(PAGES);
    let (w, h) = (waits.clone(), held.clone());
    let vc = vcenter(move |m, req| {
        if m != "WaitForUpdatesEx" {
            return None;
        }
        // The fifth wait waits until the test has signed in again.
        if w.unread() == 5
            && let Some((entered, release)) = h.lock().unwrap().take()
        {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
        Some(w.reply(req))
    })
    .await;
    let feed = tokio::spawn(vc.p.changes().collect::<Vec<_>>());
    tokio::task::spawn_blocking(move || entered.recv().unwrap())
        .await
        .unwrap();
    vc.sessions.expire(0);
    vc.p.inner
        .client
        .call("<CreateFilter/>", "read")
        .await
        .unwrap();
    assert_eq!(vc.sessions.logins(), 2);
    release.send(()).unwrap();
    let feed = tokio::time::timeout(Duration::from_secs(30), feed).await;
    let feed = feed.expect("the feed ends").unwrap();
    // The change in the held reply isn't reported; the new baseline starts from nothing.
    assert!(
        matches!(feed[..], [Change::Resync, Change::SessionLost { .. }]),
        "{feed:?}"
    );
}

/// Notes are saved as the annotation alone (`ReconfigVM_Task`), escaped, and the change is the
/// task the server started.
#[tokio::test]
async fn notes_are_saved_as_the_annotation() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    let vc = vcenter(move |m, req| {
        (m == "ReconfigVM_Task").then(|| {
            log.lock().unwrap().push(req.body.clone());
            soap(
                200,
                "<ReconfigVM_TaskResponse xmlns=\"urn:vim25\">\
                 <returnval type=\"Task\">task-9</returnval></ReconfigVM_TaskResponse>",
            )
        })
    })
    .await;
    let task =
        vc.p.set_notes(&vm(&vc.p), "a < b & c\n«ü» ✓")
            .await
            .unwrap();
    assert_eq!(&*task.info.r#ref.id, "task-9");
    assert_eq!(task.info.operation, "Edit notes");
    let body = sent.lock().unwrap().pop().expect("a ReconfigVM_Task");
    let spec = "<_this type=\"VirtualMachine\">vm-29</_this>\
                <spec><annotation>a &lt; b &amp; c\n«ü» ✓</annotation></spec>";
    assert!(body.contains(spec), "{body}");
}

/// A collector's `latestPage` of three tasks: the user's running cancelable one, the user's
/// finished one and someone else's.
const USER_PAGE: &str = r#"<RetrievePropertiesExResponse xmlns="urn:vim25" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><returnval><objects><obj type="TaskHistoryCollector">session[1]c1</obj><propSet><name>latestPage</name><val xsi:type="ArrayOfTaskInfo">
<TaskInfo xsi:type="TaskInfo"><key>task-72</key><task type="Task">task-72</task><name>PowerOff</name><descriptionId>VirtualMachine.powerOff</descriptionId><entity type="VirtualMachine">vm-29</entity><entityName>web</entityName><state>success</state><cancelled>false</cancelled><cancelable>false</cancelable><reason xsi:type="TaskReasonUser"><userName>other</userName></reason><queueTime>2026-12-04T10:00:00Z</queueTime><startTime>2026-12-04T10:00:00Z</startTime><completeTime>2026-12-04T10:00:01Z</completeTime><eventChainId>1</eventChainId></TaskInfo>
<TaskInfo xsi:type="TaskInfo"><key>task-73</key><task type="Task">task-73</task><name>PowerOn</name><descriptionId>VirtualMachine.powerOn</descriptionId><entity type="VirtualMachine">vm-29</entity><entityName>web</entityName><state>success</state><cancelled>false</cancelled><cancelable>false</cancelable><reason xsi:type="TaskReasonUser"><userName>user</userName></reason><queueTime>2026-12-04T10:01:00Z</queueTime><startTime>2026-12-04T10:01:00Z</startTime><completeTime>2026-12-04T10:01:03Z</completeTime><eventChainId>2</eventChainId></TaskInfo>
<TaskInfo xsi:type="TaskInfo"><key>task-74</key><task type="Task">task-74</task><name>CreateSnapshot_Task</name><descriptionId>VirtualMachine.createSnapshot</descriptionId><entity type="VirtualMachine">vm-29</entity><entityName>web</entityName><state>running</state><cancelled>false</cancelled><cancelable>true</cancelable><reason xsi:type="TaskReasonUser"><userName>user</userName></reason><queueTime>2026-12-04T10:02:00Z</queueTime><startTime>2026-12-04T10:02:00Z</startTime><eventChainId>3</eventChainId></TaskInfo>
</val></propSet></objects></returnval></RetrievePropertiesExResponse>"#;

/// A task the change feed saw on `vc`, started `at` seconds after the epoch.
fn fed(vc: &Vc, id: &str, user: &str, at: u64, state: baud_core::TaskState) -> baud_core::TaskInfo {
    baud_core::TaskInfo {
        r#ref: baud_core::TaskRef {
            conn: vc.p.info().conn,
            id: id.into(),
        },
        operation: "Clone".into(),
        target: None,
        target_name: None,
        state,
        progress: None,
        started_at: Some(std::time::UNIX_EPOCH + Duration::from_secs(at)),
        finished_at: None,
        cancellable: true,
        error: None,
        noise: false,
        user: Some(user.into()),
    }
}

/// The Activity list's tasks: a collector filtered to the session's user and the tasks started
/// since the time given, read and then destroyed; the user's tasks the change feed holds are
/// added in their place by start, once each; someone else's are left out even when the server
/// sends them.
#[tokio::test]
async fn recent_lists_the_users_tasks_from_a_filtered_collector() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    let vc = vcenter(move |m, req| {
        log.lock().unwrap().push((m.to_owned(), req.body.clone()));
        match m {
            "CreateCollectorForTasks" => Some(soap(
                200,
                "<CreateCollectorForTasksResponse xmlns=\"urn:vim25\"><returnval \
                 type=\"TaskHistoryCollector\">session[1]c1</returnval>\
                 </CreateCollectorForTasksResponse>",
            )),
            "RetrievePropertiesEx" if req.body.contains("TaskHistoryCollector") => {
                Some(soap(200, USER_PAGE))
            }
            _ => None,
        }
    })
    .await;
    let fed = |id, user, at, state| fed(&vc, id, user, at, state);
    use baud_core::TaskState::{Running, Succeeded};
    // Started before `since`, a newer one the collector hadn't seen yet, and one it had.
    let feed = [
        fed("task-5", "user", 1_700_000_000, Running),
        fed("task-4", "user", 1_700_000_000 - 60, Succeeded),
        fed("task-6", "other", 1_700_000_000, Running),
        fed("task-90", "user", 1_900_000_000, Running),
        fed("task-74", "user", 1_900_000_000, Running),
    ];
    crate::lock(&vc.p.inner.feed_tasks).extend(feed.map(|t| (t.r#ref.id.to_string(), t)));
    asked.lock().unwrap().clear();

    let since = std::time::UNIX_EPOCH + Duration::from_secs(1_796_000_000);
    let tasks = vc.p.tasks().recent(since).await.unwrap();
    let got: Vec<_> = (tasks.iter())
        .map(|t| (&*t.r#ref.id, t.cancellable, t.user.as_deref()))
        .collect();
    let user = Some("user");
    assert_eq!(
        got,
        [
            ("task-90", true, user),
            ("task-74", true, user),
            ("task-73", false, user),
            ("task-5", true, user),
            ("task-4", true, user)
        ]
    );
    let asked = asked.lock().unwrap();
    let methods: Vec<&str> = asked.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        methods,
        [
            "CreateCollectorForTasks",
            "SetCollectorPageSize",
            "RetrievePropertiesEx",
            "DestroyCollector"
        ]
    );
    let request = crate::xml::response(&asked[0].1);
    let manager = request.child("_this").expect("task manager reference");
    assert_eq!(crate::xml::moref_type(manager), Some("TaskManager"));
    assert_eq!(manager.text, "TaskManager");
    let filter = request.child("filter").expect("task filter");
    let time = filter.child("time").expect("time filter");
    assert_eq!(time.text_of("timeType"), Some("startedTime"));
    assert_eq!(time.text_of("beginTime"), Some("2026-11-30T00:53:20Z"));
    let user = filter.child("userName").expect("user filter");
    assert_eq!(user.text_of("systemUser"), Some("false"));
    assert_eq!(user.text_of("userList"), Some("user"));
    assert!(asked[3].1.contains(">session[1]c1<"), "{}", asked[3].1);
}

/// A wait that reports two of the user's tasks starting and then one of them leaving the
/// recent list.
const TASK_WAIT: &str = r#"<?xml version="1.0" encoding="UTF-8"?><soapenv:Envelope xmlns:soapenv="http://schemas.xmlsoap.org/soap/envelope/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><soapenv:Body><WaitForUpdatesExResponse xmlns="urn:vim25"><returnval><version>T</version><filterSet><filter type="PropertyFilter">f2</filter>
<objectSet><kind>enter</kind><obj type="Task">task-80</obj><changeSet><name>info</name><op>assign</op><val xsi:type="TaskInfo"><key>task-80</key><task type="Task">task-80</task><name>CreateSnapshot_Task</name><descriptionId>VirtualMachine.createSnapshot</descriptionId><entity type="VirtualMachine">vm-29</entity><entityName>web</entityName><state>running</state><cancelled>false</cancelled><cancelable>true</cancelable><reason xsi:type="TaskReasonUser"><userName>user</userName></reason><queueTime>2026-12-04T10:02:00Z</queueTime><startTime>2026-12-04T10:02:00Z</startTime><eventChainId>3</eventChainId></val></changeSet></objectSet>
<objectSet><kind>enter</kind><obj type="Task">task-81</obj><changeSet><name>info</name><op>assign</op><val xsi:type="TaskInfo"><key>task-81</key><task type="Task">task-81</task><name>PowerOn</name><descriptionId>VirtualMachine.powerOn</descriptionId><entity type="VirtualMachine">vm-29</entity><entityName>web</entityName><state>running</state><cancelled>false</cancelled><cancelable>false</cancelable><reason xsi:type="TaskReasonUser"><userName>user</userName></reason><queueTime>2026-12-04T10:03:00Z</queueTime><startTime>2026-12-04T10:03:00Z</startTime><eventChainId>4</eventChainId></val></changeSet></objectSet>
<objectSet><kind>leave</kind><obj type="Task">task-81</obj></objectSet>
</filterSet></returnval></WaitForUpdatesExResponse></soapenv:Body></soapenv:Envelope>"#;

/// The change feed keeps the recent tasks it sees, so the Activity list can show a running task
/// that started before the history it reads, and forgets each one that leaves.
#[tokio::test]
async fn recent_tasks_fall_back_to_the_public_change_feed_when_the_collector_is_unavailable() {
    let waits = Waits::new(&[PAGES[0], PAGES[1], PAGES[2], PAGES[3], (200, TASK_WAIT)]);
    let w = waits.clone();
    let vc = vcenter(move |m, req| match m {
        "WaitForUpdatesEx" => Some(w.reply(req)),
        "CreateCollectorForTasks" => Some(soap(
            500,
            r#"<soapenv:Fault><faultcode>ServerFaultCode</faultcode><faultstring></faultstring>
            <detail><NotSupportedFault xmlns="urn:vim25" xsi:type="NotSupported"/>
            </detail></soapenv:Fault>"#,
        )),
        _ => None,
    })
    .await;
    let feed =
        vc.p.changes()
            .filter(|event| futures::future::ready(matches!(event, Change::Task(_))))
            .take(2)
            .collect::<Vec<_>>();
    let feed = tokio::time::timeout(Duration::from_secs(30), feed).await;
    let feed = feed.expect("the two tasks arrive");
    let started: Vec<_> = (feed.iter())
        .filter_map(|c| match c {
            Change::Task(t) => Some((&*t.r#ref.id, t.cancellable)),
            _ => None,
        })
        .collect();
    assert_eq!(
        started,
        [("task-80", true), ("task-81", false)],
        "as `cancelable` says"
    );
    let since = std::time::UNIX_EPOCH + Duration::from_secs(1_796_000_000);
    let tasks = vc.p.tasks().recent(since).await.unwrap();
    let kept: Vec<_> = tasks
        .iter()
        .map(|t| (&*t.r#ref.id, t.user.as_deref(), t.state, t.cancellable))
        .collect();
    assert_eq!(
        kept,
        [("task-80", Some("user"), baud_core::TaskState::Running, true)]
    );
}

/// A `vmrc://` link's clone ticket signs in without a password (`CloneSession` on the host's
/// session manager), reads the VM's name, opens its console on the host the link names, pinned
/// to the link's SHA-1 (standalone ESXi sends no thumbprint list), and signs out: also when the
/// console can't be had, when the caller stops waiting, and when the sign-in reply can't be read.
/// The server takes each ticket once, and each is offered once: a session that ends says the link
/// works once instead of signing in again, as a refused ticket does.
#[tokio::test]
async fn a_clone_ticket_opens_one_console_and_signs_out() {
    let tp = CERT_SHA1.replace(':', "-");
    let ticket = |name: &str| format!("cst-{name}--tp-{tp}--");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let offers = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let (release, held) = channel::<()>();
    let held = Mutex::new(held);
    let (seen, offered) = (calls.clone(), offers.clone());
    let server = tls_server(move |req| {
        let (m, body) = (method(req), &req.body);
        seen.lock().unwrap().push(m.to_owned());
        let cookie = req.headers.get("cookie").map(String::as_str);
        let on = |vm: &str| body.contains(&format!(">{vm}</_this><ticketType>webmks<"));
        let cloned = "<CloneSessionResponse xmlns=\"urn:vim25\"><returnval><key>52c1</key>\
                      <userName>root</userName></returnval></CloneSessionResponse>";
        let name = "<RetrievePropertiesExResponse xmlns=\"urn:vim25\"><returnval><objects>\
                    <obj type=\"VirtualMachine\">67</obj><propSet><name>name</name>\
                    <val xsi:type=\"xsd:string\">baud-test-67</val></propSet></objects>\
                    </returnval></RetrievePropertiesExResponse>";
        let ticket = "<AcquireTicketResponse xmlns=\"urn:vim25\"><returnval><ticket>52a1</ticket>\
                      <host>localhost.localdomain</host><port>443</port>\
                      <url>wss://localhost.localdomain:443/ticket/52a1</url></returnval>\
                      </AcquireTicketResponse>";
        let off = "<soapenv:Fault><faultcode>ServerFaultCode</faultcode><faultstring>Powered off\
                   </faultstring><detail><InvalidPowerStateFault xmlns=\"urn:vim25\" \
                   xsi:type=\"InvalidPowerState\"/></detail></soapenv:Fault>";
        let manager = "<_this type=\"SessionManager\">ha-sessionmgr</_this><cloneTicket>";
        let offer = body
            .split_once(manager)
            .and_then(|(_, t)| t.split('<').next());
        match m {
            "RetrieveServiceContent" => {
                Resp::new(200, include_str!("../fixtures/esx_service_content.xml"))
            }
            "CloneSession" => {
                let offer = offer.unwrap_or_default();
                let mut offered = offered.lock().unwrap();
                let times = offered.entry(offer.to_owned()).or_default();
                *times += 1;
                let reply = match offer.starts_with("cst-garbled") {
                    true => "<CloneSessionResponse xmlns=\"urn:vim25\"/>",
                    false => cloned,
                };
                match *times == 1 && offer.contains("--tp-") {
                    true => soap(200, reply).header("set-cookie", "vmware_soap_session=c1; Path=/"),
                    false => Resp::new(500, include_str!("../fixtures/vc_login_bad.xml")),
                }
            }
            _ if cookie != Some("vmware_soap_session=c1") => {
                Resp::new(500, include_str!("../fixtures/vc_notauth.xml"))
            }
            // The session ends on the server while the name is read.
            "RetrievePropertiesEx" if body.contains(">70</obj>") => {
                Resp::new(500, include_str!("../fixtures/vc_notauth.xml"))
            }
            "RetrievePropertiesEx" if body.contains(">69</obj>") => {
                let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(10));
                soap(200, name)
            }
            "RetrievePropertiesEx" => soap(200, name),
            "AcquireTicket" if on("67") => soap(200, ticket),
            "AcquireTicket" => soap(500, off),
            "Logout" => soap(200, "<LogoutResponse xmlns=\"urn:vim25\"/>"),
            _ => Resp::new(404, ""),
        }
    });
    let (host, port) = (server.url.host_str().unwrap(), server.url.port());
    let pin = Trust::PinSha1(CERT_SHA1.into());
    let open = |ticket: &str, moid: &'static str| {
        let (ticket, pin) = (SecretString::from(ticket.to_owned()), pin.clone());
        async move { console_from_clone_ticket(host, port, &ticket, pin, moid).await }
    };
    let taken = |calls: &Mutex<Vec<String>>| std::mem::take(&mut *calls.lock().unwrap());
    let once = "This link works once. Launch it again from the portal.";

    let (console, name) = open(&ticket("opens"), "67").await.unwrap();
    assert_eq!(name, "baud-test-67");
    let ConsoleEndpoint::VmwareMks { url, tls } = console else {
        panic!("not a WebMKS console: {console:?}");
    };
    let want = format!("wss://127.0.0.1:{}/ticket/52a1", port.unwrap());
    assert_eq!((url.expose_secret(), tls), (want.as_str(), pin.clone()));
    let all = [
        "RetrieveServiceContent",
        "CloneSession",
        "RetrievePropertiesEx",
        "AcquireTicket",
        "Logout",
    ];
    assert_eq!(taken(&calls), all);

    assert!(open(&ticket("off"), "68").await.is_err());
    assert_eq!(taken(&calls).last().map(String::as_str), Some("Logout"));

    let expired = open(&ticket("expires"), "70").await.unwrap_err();
    assert_eq!(expired.user_message(), once);
    let read = [
        "RetrieveServiceContent",
        "CloneSession",
        "RetrievePropertiesEx",
        "Logout",
    ];
    assert_eq!(taken(&calls), read, "no second CloneSession");

    let garbled = open(&ticket("garbled"), "67").await;
    assert!(garbled.is_err());
    let cookie_ended = ["RetrieveServiceContent", "CloneSession", "Logout"];
    assert_eq!(taken(&calls), cookie_ended, "the reply's session ends");

    // Given up on while the name is read: the session still ends.
    let gave_up = tokio::time::timeout(Duration::from_millis(500), open(&ticket("held"), "69"));
    assert!(gave_up.await.is_err(), "held at the VM's name");
    release.send(()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while calls.lock().unwrap().last().map(String::as_str) != Some("Logout") {
        assert!(std::time::Instant::now() < deadline, "no Logout");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    taken(&calls);

    let used = open("cst-used", "67").await.unwrap_err();
    assert_eq!(used.user_message(), once);
    assert_eq!(taken(&calls), all[..2]);
    let offered = offers.lock().unwrap();
    assert!(offered.values().all(|&n| n == 1), "a ticket offered twice");
}

/// A create or import waits through a gateway's 502s for the task it started: the server is
/// still working on it. An answer that isn't an outage ends the wait.
#[tokio::test]
async fn a_task_wait_survives_failed_reads() {
    let reads = Arc::new(AtomicUsize::new(0));
    let seen = reads.clone();
    let vc = vcenter(move |method, req| {
        if method != "RetrievePropertiesEx" {
            return None;
        }
        if req.body.contains(">task-1<") {
            return Some(Resp::new(403, ""));
        }
        Some(match seen.fetch_add(1, SeqCst) {
            0 | 1 => Resp::new(502, ""),
            _ => Resp::new(200, include_str!("../fixtures/vc_task_info.xml")),
        })
    })
    .await;
    let wait = async |id: &str| {
        let reply = format!("<R><returnval type=\"Task\">{id}</returnval></R>");
        let reply = crate::xml::response(&vim::envelope(&reply));
        crate::provision::wait_task(&vc.p.inner, &reply, "test").await
    };
    wait("task-73").await.unwrap();
    assert_eq!(reads.load(SeqCst), 3);
    let e = wait("task-1").await.unwrap_err();
    assert!(!e.is_retryable(), "{e:?}");
}
