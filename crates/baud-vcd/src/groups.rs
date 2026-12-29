//! vApps as groups ([`Groups`]), checked on a 10.6 site (API 39.1). Each control is one call
//! on the vApp, granted by a link on it:
//!
//! - Power: `POST …/power/action/<op>` (`power:<op>`). Power off is `POST …/action/undeploy`
//!   with `powerOff` (`undeploy`): `power/action/powerOff` leaves the vApp deployed, its
//!   runtime lease running and delete unavailable. An undeploy powers off the running VMs and
//!   leaves suspended ones suspended, so with none running it would only stop the lease: Power
//!   off then waits for Discard suspended state (`discardState`), which also undeploys.
//! - Rename: `PUT` the vApp with its name and description (`edit` on the vApp). The name is
//!   required and holds at most 128 characters, the description 256.
//! - Leases: the section PUT a VM's renewal sends (`edit` on `…/leaseSettingsSection/`). The
//!   server shortens a length over the org's limit without saying so, so baud refuses it first;
//!   the limits are `GET /api/admin/org/{uuid}/settings/vAppLeaseSettings`, which a plain org
//!   user may read.
//! - Snapshot: CloudAPI's `vApp/{urn}/snapshots`, as for a VM's (`snapshot:create`, and
//!   `snapshot:revertToCurrent`/`snapshot:removeAll` while there is one). One per vApp; each VM
//!   gets its own snapshot with it.
//! - Owner: `PUT …/owner` with the user's href (`edit` on `…/owner`) answers 204, no task.
//! - Delete: `DELETE` the vApp (`remove`, offered only once it's undeployed).
//! - Add VM: recompose (`recompose`), done through New VM, which reads the same link.
//!
//! A missing link doesn't say whether the state or the role keeps a control back: the state
//! says why where it explains it, else the account can't. Shut down and Reboot also need
//! VMware Tools in every running VM, as a vSphere VM's do.

use std::time::SystemTime;

use baud_core::tuning::VCD_PAGE;
use baud_core::{
    Action, ActionSet, DenyReason, Error, GROUP_CHANGED, GroupChange, GroupDetail, Groups,
    GuestAgentState, LeaseLimits, ObjectKind, ObjectRef, OrgUser, PowerOp, Principal, Result,
    SNAPSHOT_REPLACED, TaskHandle, TaskInfo, TaskRef, TaskState, Verdict, same_machines,
};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::facet::{self, has_link, section, text};
use crate::model::TaskJson;
use crate::provisioning::{UNDEPLOY_TYPE, UNDEPLOY_XML, list, recompose_link};
use crate::snapshots::{self, VmSnapshotJson, VmSnapshotPage};
use crate::{VcdProvider, convert, ctx};

const EDIT_TYPE: &str = "application/vnd.vmware.vcloud.vApp+json;version=39.1";
const OWNER_TYPE: &str = "application/vnd.vmware.vcloud.owner+json;version=39.1";
/// The longest name and description the server keeps. It counts UTF-16 units, as Java does.
const NAME_MAX: usize = 128;
const DESCRIPTION_MAX: usize = 256;
const DISCARD_FIRST: &str = "Discard the suspended state first";
const NO_SNAPSHOT: &str = "The vApp has no snapshot";

/// A vApp as read: where it is, its JSON and its snapshot.
struct VApp {
    path: String,
    json: Value,
    snapshot: Option<VmSnapshotJson>,
}

/// `GET /api/query?type=user&format=records`: the org's users, without stranded ones.
#[derive(Deserialize)]
struct UserRecords {
    #[serde(default)]
    record: Vec<UserRecord>,
    total: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserRecord {
    name: String,
    full_name: Option<String>,
    /// What the owner PUT takes: `…/api/admin/user/{uuid}`.
    href: String,
    is_enabled: Option<bool>,
}

/// `GET /api/admin/org/{uuid}/settings/vAppLeaseSettings`; 0 sets no limit.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseLimitsJson {
    deployment_lease_seconds: Option<i64>,
    storage_lease_seconds: Option<i64>,
}

/// The vApp's VMs by name, since the server lists them in no fixed order, and their status
/// codes (4 on; 3 and 21 suspended, undeployed or not).
fn members(v: &Value) -> Vec<(&Value, Option<i64>)> {
    let kids = list(v, "/children/vm").iter();
    let mut kids: Vec<_> = kids
        .map(|vm| (vm, vm.get("status").and_then(Value::as_i64)))
        .collect();
    kids.sort_by_key(|(vm, _)| text(vm, "name"));
    kids
}

fn vm_ref(vm: &Value, group: &ObjectRef) -> Option<ObjectRef> {
    let uuid = convert::href_uuid(text(vm, "href")?, "vm-")?;
    Some(ObjectRef::new(
        group.conn,
        ObjectKind::Vm,
        convert::vm_urn(uuid),
    ))
}

/// What the user may do to the vApp `v` now, from its links and its VMs' states. `snapshot`
/// says whether it has one; `no_tools` names the first running VM without VMware Tools.
fn verdicts(v: &Value, snapshot: bool, no_tools: Option<&str>) -> ActionSet {
    let codes: Vec<Option<i64>> = members(v).into_iter().map(|(_, code)| code).collect();
    let on = codes.contains(&Some(4));
    let all_on = !codes.is_empty() && codes.iter().all(|c| *c == Some(4));
    let suspended = codes.iter().any(|c| matches!(c, Some(3 | 21)));
    // Power off would leave every VM as it is, suspended.
    let discard_first = suspended && !on;
    let deployed = v.get("deployed").and_then(Value::as_bool) == Some(true);
    // The server takes links away while a task runs on the vApp.
    let busy = !list(v, "/tasks/task").is_empty();
    let has = |rel: &str| has_link(v, rel);
    let me = text(v, "href").unwrap_or_default();
    let edits = |part: &str| {
        let want = format!("{me}{part}");
        list(v, "/link")
            .iter()
            .any(|l| text(l, "rel") == Some("edit") && text(l, "href") == Some(&want))
    };
    let wrong = |hint| Verdict::Denied(DenyReason::WrongState { hint });
    let grant = |link: bool, why: Option<&'static str>| match (link, why) {
        (true, _) => Verdict::Allowed,
        (false, _) if busy => wrong("The vApp is busy"),
        (false, Some(hint)) => wrong(hint),
        (false, None) => Verdict::Denied(DenyReason::NoPermission { detail: None }),
    };
    let mut set = ActionSet::default();
    for op in PowerOp::ALL {
        let link = has(convert::rel_for(op));
        let verdict = match op {
            PowerOp::On => grant(link, all_on.then_some("The vApp is already on")),
            PowerOp::Resume if !suspended => wrong("The vApp isn't suspended"),
            PowerOp::Resume => grant(link, None),
            PowerOp::Off if discard_first => wrong(DISCARD_FIRST),
            PowerOp::Off => grant(
                has("undeploy"),
                (!deployed).then_some("The vApp is already off"),
            ),
            _ => match grant(link, (!on).then_some("The vApp must be powered on")) {
                Verdict::Allowed if matches!(op, PowerOp::Shutdown | PowerOp::Reboot) => no_tools
                    .map_or(Verdict::Allowed, |vm| {
                        let why = format!("VMware Tools isn't installed in {vm}");
                        Verdict::Denied(DenyReason::Blocked(why))
                    }),
                verdict => verdict,
            },
        };
        set = set.with(Action::Power(op), verdict);
    }
    let lease = grant(edits("/leaseSettingsSection/"), None);
    let stop_first = deployed.then_some(if discard_first {
        DISCARD_FIRST
    } else {
        "Power off the vApp first"
    });
    let with_snapshot = |rel| match snapshot {
        true => grant(has(rel), None),
        false => wrong(NO_SNAPSHOT),
    };
    set.with(
        Action::DiscardSuspended,
        grant(
            has("discardState"),
            (!suspended).then_some("The vApp isn't suspended"),
        ),
    )
    .with(Action::Rename, grant(edits(""), None))
    .with(Action::RenewLease, lease.clone())
    .with(Action::EditLease, lease)
    .with(Action::ChangeOwner, grant(edits("/owner"), None))
    .with(Action::AddVm, grant(recompose_link(v).is_some(), None))
    .with(Action::Delete, grant(has("remove"), stop_first))
    .with(
        Action::SnapshotCreate,
        match snapshot {
            true => wrong("The vApp has a snapshot already"),
            false => grant(has(snapshots::CREATE_REL), None),
        },
    )
    .with(Action::SnapshotRevert, with_snapshot(snapshots::REVERT_REL))
    .with(Action::SnapshotDelete, with_snapshot(snapshots::REMOVE_REL))
}

impl VcdProvider {
    /// The vApp's JSON and its snapshot, read together.
    async fn read_vapp(&self, group: &ObjectRef) -> Result<VApp> {
        let path = self.inner.vapp_path_for(group).await?;
        let snapshots = snapshots::snapshots_path(group.id.as_str());
        let client = &self.inner.client;
        let (json, page) = futures::join!(
            client.get::<Value>(&path, "get vapp"),
            client.get::<VmSnapshotPage>(&snapshots, "get vapp snapshot"),
        );
        // A site that keeps more than one: the current one.
        let values = page?.values;
        let current = values.iter().find(|s| s.is_current == Some(true));
        let snapshot = current.or(values.last()).cloned();
        Ok(VApp {
            path,
            json: json?,
            snapshot,
        })
    }

    /// The first running VM of `v` whose list record says it has no VMware Tools. One whose
    /// record can't be read is passed over, so the others are still checked.
    async fn without_tools(&self, v: &Value, group: &ObjectRef) -> Option<String> {
        for (vm, code) in members(v) {
            let Some(r) = vm_ref(vm, group).filter(|_| code == Some(4)) else {
                continue;
            };
            let Ok(rec) = self.inner.record(&r).await else {
                continue;
            };
            if convert::agent(rec.vm_tools_status.as_deref()) == GuestAgentState::NotInstalled {
                return Some(text(vm, "name").unwrap_or(&rec.name).to_owned());
            }
        }
        None
    }

    async fn detail(&self, group: &ObjectRef, app: &VApp) -> GroupDetail {
        let v = &app.json;
        let no_tools = self.without_tools(v, group).await;
        let owner = v.pointer("/owner/user/name").and_then(Value::as_str);
        GroupDetail {
            r#ref: group.clone(),
            name: text(v, "name").unwrap_or_default().to_owned(),
            description: text(v, "description")
                .filter(|d| !d.trim().is_empty())
                .map(str::to_owned),
            owner: owner.map(|name| Principal {
                name: name.to_owned(),
                realm: None,
            }),
            snapshot: snapshots::snapshots(app.snapshot.as_slice(), group).pop(),
            machines: (members(v).into_iter())
                .filter_map(|(vm, _)| vm_ref(vm, group))
                .collect(),
            actions: verdicts(v, app.snapshot.is_some(), no_tools.as_deref()),
        }
    }

    /// A finished task for a change the server made without one.
    fn done(&self, group: &ObjectRef, name: &str, operation: &str) -> TaskHandle {
        let now = SystemTime::now();
        let stamp = now.duration_since(SystemTime::UNIX_EPOCH);
        let id = format!("sync:{}", stamp.unwrap_or_default().as_nanos());
        let info = TaskInfo {
            r#ref: TaskRef {
                conn: group.conn,
                id: id.into(),
            },
            operation: operation.into(),
            target: Some(group.clone()),
            target_name: Some(name.into()),
            state: TaskState::Succeeded,
            progress: None,
            started_at: Some(now),
            finished_at: Some(now),
            cancellable: false,
            error: None,
            noise: false,
            user: Some(self.inner.info.principal.name.clone()),
        };
        TaskHandle { info }
    }

    /// A CloudAPI call that answers with its task in `Location`: the task as read.
    async fn cloudapi(
        &self,
        method: Method,
        path: &str,
        body: Option<(&str, String)>,
        op: &'static str,
    ) -> Result<TaskJson> {
        let client = &self.inner.client;
        let href = client.send_for_task(method, path, body, op).await?;
        client.get(&href, "get task").await
    }
}

#[async_trait::async_trait]
impl Groups for VcdProvider {
    async fn get(&self, group: &ObjectRef) -> Result<GroupDetail> {
        let app = self.read_vapp(group).await?;
        Ok(self.detail(group, &app).await)
    }

    /// Refuses what the server would refuse or quietly change before asking anything, then
    /// what the vApp's verdicts deny, as read now.
    async fn apply(
        &self,
        group: &ObjectRef,
        change: &GroupChange,
        was: Option<&[ObjectRef]>,
    ) -> Result<TaskHandle> {
        const OP: &str = "change vapp";
        let refused = |message: String| {
            Err(Error::Invalid {
                message,
                ctx: ctx(OP),
            })
        };
        match change {
            GroupChange::Edit { name, .. } if name.trim().is_empty() => {
                return refused("Give the vApp a name.".into());
            }
            GroupChange::Edit { name, description } => {
                let long = |text: &str, max: usize, what: &str| {
                    let over = text.encode_utf16().count() > max;
                    over.then(|| format!("The {what} can be at most {max} characters."))
                };
                let over = long(name, NAME_MAX, "name")
                    .or_else(|| long(description, DESCRIPTION_MAX, "description"));
                if let Some(why) = over {
                    return refused(why);
                }
            }
            // A site that won't tell its limits decides alone.
            GroupChange::Leases(r) if r.runtime_lease.is_some() || r.storage_lease.is_some() => {
                if let Some(why) = self
                    .lease_limits(group)
                    .await
                    .ok()
                    .and_then(|l| l.refuses(r))
                {
                    return refused(why);
                }
            }
            _ => {}
        }
        let app = self.read_vapp(group).await?;
        let detail = self.detail(group, &app).await;
        if was.is_some_and(|was| !same_machines(was, &detail.machines)) {
            return refused(GROUP_CHANGED.into());
        }
        facet::refuse(
            detail.actions.verdict(change.action()),
            OP,
            "change this vApp",
        )?;
        let (client, path) = (&self.inner.client, app.path.as_str());
        let post = |action: String, body: Option<(&'static str, String)>| async move {
            client
                .post::<TaskJson>(&format!("{path}/{action}"), body, OP)
                .await
        };
        let urn = group.id.as_str();
        // The verdicts allow revert and remove only while there is one.
        let shown = snapshots::snapshots(app.snapshot.as_slice(), group).pop();
        let snapshot = |at: &ObjectRef| match (&app.snapshot, &shown) {
            (Some(s), Some(now)) if now.r#ref == *at => Ok(snapshots::snapshot_path(urn, &s.id)),
            _ => Err(Error::Invalid {
                message: SNAPSHOT_REPLACED.into(),
                ctx: ctx(OP),
            }),
        };
        let task = match change {
            GroupChange::Power(PowerOp::Off) => {
                let body = (UNDEPLOY_TYPE, UNDEPLOY_XML.to_owned());
                post("action/undeploy".into(), Some(body)).await?
            }
            GroupChange::Power(op) => post(convert::action_path(*op).into(), None).await?,
            GroupChange::DiscardSuspended => {
                post("action/discardSuspendedState".into(), None).await?
            }
            GroupChange::Edit { name, description } => {
                let body = json!({ "name": name, "description": description }).to_string();
                client.put(path, (EDIT_TYPE, body), OP).await?
            }
            GroupChange::Leases(renewal) => {
                let read = section(&app.json, "LeaseSettingsSectionType").cloned();
                self.inner.put_lease(path, read, renewal).await?
            }
            GroupChange::TakeSnapshot(spec) => {
                let body = snapshots::create_body(spec).to_string();
                let at = snapshots::snapshots_path(urn);
                let body = Some(("application/json", body));
                self.cloudapi(Method::POST, &at, body, OP).await?
            }
            GroupChange::RevertSnapshot(at) => {
                let at = format!("{}/revert", snapshot(at)?);
                self.cloudapi(Method::POST, &at, None, OP).await?
            }
            GroupChange::RemoveSnapshot(at) => {
                self.cloudapi(Method::DELETE, &snapshot(at)?, None, OP)
                    .await?
            }
            GroupChange::Owner(user) => {
                let body = json!({ "user": { "href": user } }).to_string();
                let at = format!("{path}/owner");
                let body = (OWNER_TYPE, body);
                client
                    .send_ignoring_reply(Method::PUT, &at, body, OP)
                    .await?;
                return Ok(self.done(group, &detail.name, change.label()));
            }
            GroupChange::Delete => client.delete(path, OP).await?,
        };
        Ok(self
            .inner
            .handle(&task, group, Some(&detail.name), change.label()))
    }

    /// The legacy query, which leaves out stranded users and carries no email or phone.
    async fn users(&self, _group: &ObjectRef) -> Result<Vec<OrgUser>> {
        let mut users = Vec::new();
        let mut page = 1;
        loop {
            let path = format!(
                "api/query?type=user&format=records&sortAsc=name&page={page}&pageSize={VCD_PAGE}"
            );
            let recs: UserRecords = self.inner.client.get(&path, "get users").await?;
            let got = recs.record.len();
            // The query refuses a filter on `isEnabled`.
            let enabled = recs
                .record
                .into_iter()
                .filter(|u| u.is_enabled != Some(false));
            users.extend(enabled.map(|u| OrgUser {
                id: u.href,
                name: u.name,
                full_name: u.full_name.filter(|n| !n.is_empty()),
            }));
            if !convert::has_next_page(page, VCD_PAGE, got, recs.total) {
                return Ok(users);
            }
            page += 1;
        }
    }

    async fn lease_limits(&self, _group: &ObjectRef) -> Result<LeaseLimits> {
        let org = self.inner.org.as_deref().ok_or(Error::Unsupported {
            what: "reading the org's lease limits without its id",
        })?;
        let path = format!("api/admin/org/{org}/settings/vAppLeaseSettings");
        let limits: LeaseLimitsJson = self.inner.client.get(&path, "get lease limits").await?;
        Ok(LeaseLimits {
            runtime: convert::lease_secs(limits.deployment_lease_seconds),
            storage: convert::lease_secs(limits.storage_lease_seconds),
        })
    }
}
