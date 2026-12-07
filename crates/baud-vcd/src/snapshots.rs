//! VM snapshots through CloudAPI's multi-snapshot API (`/cloudapi/1.0.0/vm/{urn}/snapshots`,
//! 39.0+; reverting to a chosen snapshot is 39.1). Verified on a 39.1 site with throwaway VMs:
//!
//! - List: `GET …/snapshots` (paged). Ids are bare uuids; `parentSnapshotId` is null for a
//!   first snapshot.
//! - Create: `POST …/snapshots` with a `VmSnapshot` (`name`, `memory`, `quiesce`); 202 with
//!   the task in `Location` (operation `vappCreateSnapshot`).
//! - Revert: `POST …/snapshots/{id}/revert`; delete: `DELETE …/snapshots/{id}`
//!   (`vmRemoveSpecificSnapshot`). Both 202 with the task in `Location`.
//! - **The site caps snapshots per VM** (the provider's setting, which tenants can't read). The
//!   lab allows one: a second create answers 400 "vApp/VM reached its snapshot limit of 1", and
//!   the legacy `action/createSnapshot` fails the same way instead of replacing it. Take stays
//!   offered while the VM has the `snapshot:create` link, and the server's message says why.
//! - **The list's `memory` is always `false`**, also for a snapshot that holds memory. Its
//!   `state` tells: a running VM snapshotted with memory is `POWERED_ON` (and as large as its
//!   RAM); without memory it is `POWERED_OFF`, as vSphere records it.
//! - `quiesce: true` is accepted without guest tools running (and not echoed back).
//!
//! Permissions come from the VM's links: `snapshot:create`, and `snapshot:revertToCurrent` /
//! `snapshot:removeAll`, which VCD offers only while the VM has a snapshot.

use baud_core::tuning::VCD_PAGE;
use baud_core::{
    DenyReason, Error, ObjectKind, ObjectRef, PowerState, Result, Snapshot, SnapshotFeatures,
    SnapshotSpec, Snapshots, TaskHandle, Verdict,
};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;

use crate::model::{Link, TaskJson};
use crate::{VcdProvider, convert, ctx};

pub(crate) const CREATE_REL: &str = "snapshot:create";
pub(crate) const REVERT_REL: &str = "snapshot:revertToCurrent";
pub(crate) const REMOVE_REL: &str = "snapshot:removeAll";
/// Between the VM urn and the snapshot id in a snapshot's [`ObjectRef`].
const SEP: char = '@';

/// One `VmSnapshot` (CloudAPI, 39.0+).
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VmSnapshotJson {
    pub id: String,
    pub name: Option<String>,
    pub is_current: Option<bool>,
    pub storage_consumed_mb: Option<u64>,
    pub date_created: Option<String>,
    /// Always `false` on the wire (see the module docs); [`Self::state`] tells instead.
    pub memory: Option<bool>,
    /// `POWERED_ON`, `POWERED_OFF` or `SUSPENDED`: what reverting leaves the VM in.
    pub state: Option<String>,
    pub parent_snapshot_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VmSnapshotPage {
    #[serde(default)]
    pub values: Vec<VmSnapshotJson>,
    pub result_total: Option<u64>,
}

/// `urn:vcloud:vm:<uuid>@<snapshot id>`.
pub(crate) fn snapshot_id(vm_urn: &str, id: &str) -> String {
    format!("{vm_urn}{SEP}{id}")
}

/// The VM urn and the snapshot id in a snapshot's id.
pub(crate) fn parse_snapshot_id(id: &str) -> Option<(&str, &str)> {
    let (vm, snap) = id.split_once(SEP)?;
    (vm.starts_with("urn:vcloud:vm:") && !snap.is_empty()).then_some((vm, snap))
}

/// The snapshots of a VM or a vApp, by urn. CloudAPI paths take the urn as is; the snapshot id
/// is percent-encoded in case it's a urn too.
pub(crate) fn snapshots_path(urn: &str) -> String {
    let kind = if urn.starts_with("urn:vcloud:vapp:") {
        "vApp"
    } else {
        "vm"
    };
    format!("cloudapi/1.0.0/{kind}/{urn}/snapshots")
}

pub(crate) fn snapshot_path(urn: &str, id: &str) -> String {
    let id: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
    format!("{}/{id}", snapshots_path(urn))
}

/// The page's snapshots, oldest first.
pub(crate) fn snapshots(list: &[VmSnapshotJson], vm: &ObjectRef) -> Vec<Snapshot> {
    let r = |id: &str| {
        ObjectRef::new(
            vm.conn,
            ObjectKind::Snapshot,
            snapshot_id(vm.id.as_str(), id),
        )
    };
    let mut out: Vec<Snapshot> = list
        .iter()
        .map(|s| Snapshot {
            r#ref: r(&s.id),
            name: s.name.clone().unwrap_or_default(),
            description: None,
            parent: s
                .parent_snapshot_id
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(r),
            created_at: s.date_created.as_deref().and_then(convert::parse_time),
            includes_memory: match s.state.as_deref() {
                Some("POWERED_ON" | "SUSPENDED") => Some(true),
                Some(_) => Some(false),
                None => s.memory,
            },
            is_current: s.is_current.unwrap_or(false),
            size_bytes: s.storage_consumed_mb.map(|mb| mb * 1024 * 1024),
        })
        .collect();
    out.sort_by_key(|s| s.created_at);
    out
}

/// The `VmSnapshot` body that takes a snapshot.
pub(crate) fn create_body(spec: &SnapshotSpec) -> serde_json::Value {
    json!({ "name": spec.name, "memory": spec.memory, "quiesce": spec.quiesce })
}

/// Snapshot verdicts from the VM's links. `count` is how many snapshots the VM has, when
/// known.
pub(crate) fn verdicts(
    links: &[Link],
    state: PowerState,
    count: Option<u32>,
    owned_by_me: Option<bool>,
) -> [Verdict; 3] {
    let has = |rel: &str| links.iter().any(|l| l.rel == rel);
    // The links are fresher than a cached count: revert and remove come only with a snapshot,
    // and a VM the user may snapshot without them has none.
    let count = if has(REVERT_REL) || has(REMOVE_REL) {
        Some(count.unwrap_or(1).max(1))
    } else if has(CREATE_REL) {
        Some(0)
    } else {
        count
    };
    let busy = state == PowerState::Transitioning;
    let verdict = |rel: &str, needs_snapshot: bool| {
        if has(rel) {
            Verdict::Allowed
        } else if busy {
            Verdict::Denied(DenyReason::WrongState {
                hint: "The VM is busy",
            })
        } else if needs_snapshot && count == Some(0) {
            Verdict::Denied(DenyReason::WrongState {
                hint: "No snapshots",
            })
        } else if owned_by_me == Some(false) {
            Verdict::Denied(DenyReason::NoPermission {
                detail: Some("owned by someone else".into()),
            })
        } else {
            Verdict::Denied(DenyReason::NoPermission { detail: None })
        }
    };
    [
        verdict(CREATE_REL, false),
        verdict(REVERT_REL, true),
        verdict(REMOVE_REL, true),
    ]
}

impl VcdProvider {
    fn vm_urn_of_snapshot<'a>(
        &self,
        snapshot: &'a ObjectRef,
        op: &'static str,
    ) -> Result<(&'a str, &'a str)> {
        parse_snapshot_id(snapshot.id.as_str()).ok_or_else(|| Error::Invalid {
            message: "not a Cloud Director snapshot".into(),
            ctx: ctx(op),
        })
    }

    /// Reads the task a CloudAPI call named, so the handle starts with its real state.
    async fn snapshot_task(&self, href: &str, vm_urn: &str, operation: &str) -> Result<TaskHandle> {
        let task: TaskJson = self.inner.client.get(href, "get task").await?;
        let vm = ObjectRef::new(self.inner.info.conn, ObjectKind::Vm, vm_urn);
        let mut handle = self.inner.handle(&task, &vm, None, operation);
        handle.info.target.get_or_insert(vm);
        Ok(handle)
    }
}

#[async_trait::async_trait]
impl Snapshots for VcdProvider {
    /// A tree whose snapshots can each be reverted to (39.1); at a cap of one it holds one.
    fn features(&self) -> SnapshotFeatures {
        SnapshotFeatures::FULL
    }

    async fn list(&self, vm: &ObjectRef) -> Result<Vec<Snapshot>> {
        let urn = vm.id.as_str();
        if !urn.starts_with("urn:vcloud:vm:") {
            return Err(Error::Invalid {
                message: "This isn't a Cloud Director VM".into(),
                ctx: ctx("get snapshots"),
            });
        }
        let mut all = Vec::new();
        let mut page = 1;
        loop {
            let path = format!("{}?page={page}&pageSize={VCD_PAGE}", snapshots_path(urn));
            let p: VmSnapshotPage = self.inner.client.get(&path, "get snapshots").await?;
            let got = p.values.len();
            all.extend(p.values);
            if !convert::has_next_page(page, VCD_PAGE, got, p.result_total) {
                break;
            }
            page += 1;
        }
        Ok(snapshots(&all, vm))
    }

    async fn create(&self, vm: &ObjectRef, spec: SnapshotSpec) -> Result<TaskHandle> {
        let urn = vm.id.as_str();
        let body = create_body(&spec).to_string();
        let href = self
            .inner
            .client
            .send_for_task(
                Method::POST,
                &snapshots_path(urn),
                Some(("application/json", body)),
                "create snapshot",
            )
            .await?;
        self.snapshot_task(&href, urn, "Create snapshot").await
    }

    async fn revert(&self, snapshot: &ObjectRef) -> Result<TaskHandle> {
        let (vm, id) = self.vm_urn_of_snapshot(snapshot, "revert snapshot")?;
        let path = format!("{}/revert", snapshot_path(vm, id));
        let href = self
            .inner
            .client
            .send_for_task(Method::POST, &path, None, "revert snapshot")
            .await?;
        self.snapshot_task(&href, vm, "Revert to snapshot").await
    }

    /// One snapshot; VCD consolidates its disks into the child, so children stay.
    async fn delete(&self, snapshot: &ObjectRef, children: bool) -> Result<TaskHandle> {
        let (vm, id) = self.vm_urn_of_snapshot(snapshot, "delete snapshot")?;
        if children {
            return Err(Error::Unsupported {
                what: "deleting a snapshot together with its children",
            });
        }
        let href = self
            .inner
            .client
            .send_for_task(
                Method::DELETE,
                &snapshot_path(vm, id),
                None,
                "delete snapshot",
            )
            .await?;
        self.snapshot_task(&href, vm, "Delete snapshot").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_core::ConnectionId;

    /// `GET /cloudapi/1.0.0/vm/{urn}/snapshots` on a 39.1 site: a running VM snapshotted with
    /// memory (ids scrubbed).
    const WITH_MEMORY: &str = r#"{"associations":null,"page":1,"pageCount":1,"pageSize":25,"resultTotal":1,"values":[{"dateCreated":"2026-12-02T18:16:03.650-0600","id":"d45f3728-0000-4000-8000-000000000001","isCurrent":true,"memory":false,"name":"on-mem","parentSnapshotId":null,"quiesce":false,"state":"POWERED_ON","storageConsumedMb":515,"type":"User","vappSnapshotId":null,"vm":{"id":"urn:vcloud:vm:e48c1dcf-0000-4000-8000-000000000002","name":"baud-test"}}]}"#;
    /// The same VM off, without memory.
    const WITHOUT_MEMORY: &str = r#"{"associations":null,"page":1,"pageCount":1,"pageSize":25,"resultTotal":1,"values":[{"dateCreated":"2026-12-02T18:15:23.379-0600","id":"b7f1e361-0000-4000-8000-000000000003","isCurrent":true,"memory":false,"name":"off-1","parentSnapshotId":null,"quiesce":false,"state":"POWERED_OFF","storageConsumedMb":2,"type":"User","vappSnapshotId":null,"vm":{"id":"urn:vcloud:vm:e48c1dcf-0000-4000-8000-000000000002","name":"baud-test"}}]}"#;
    const EMPTY: &str =
        r#"{"associations":null,"page":1,"pageCount":0,"pageSize":25,"resultTotal":0,"values":[]}"#;
    const VM: &str = "urn:vcloud:vm:e48c1dcf-0000-4000-8000-000000000002";

    fn vm() -> ObjectRef {
        ObjectRef::new(ConnectionId::new(), ObjectKind::Vm, VM)
    }

    fn parse(json: &str) -> VmSnapshotPage {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn reads_snapshots_and_memory_from_the_state() {
        let vm = vm();
        let on = snapshots(&parse(WITH_MEMORY).values, &vm);
        assert_eq!(on.len(), 1);
        let s = &on[0];
        assert_eq!(
            (s.name.as_str(), s.is_current, s.parent.is_none()),
            ("on-mem", true, true)
        );
        // `memory` says false; the state and size say otherwise.
        assert_eq!(s.includes_memory, Some(true));
        assert_eq!(s.size_bytes, Some(515 * 1024 * 1024));
        assert!(s.created_at.is_some());
        assert_eq!(s.r#ref.kind, ObjectKind::Snapshot);
        assert_eq!(
            parse_snapshot_id(s.r#ref.id.as_str()),
            Some((VM, "d45f3728-0000-4000-8000-000000000001"))
        );

        let off = snapshots(&parse(WITHOUT_MEMORY).values, &vm);
        assert_eq!(off[0].includes_memory, Some(false));
        let empty = parse(EMPTY);
        assert!(empty.values.is_empty());
        assert_eq!(empty.result_total, Some(0));
    }
}
