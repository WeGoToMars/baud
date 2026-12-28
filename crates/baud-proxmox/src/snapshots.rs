//! Snapshots of QEMU guests and containers (`…/{qemu,lxc}/<vmid>/snapshot`).

use baud_core::{
    Error, ObjectRef, Result, Snapshot, SnapshotFeatures, SnapshotSpec, Snapshots, TaskHandle,
};

use crate::ProxmoxProvider;
use crate::convert::{self, GuestType, ctx, seg};
use crate::model::SnapshotEntry;
use crate::node::{on_node, on_node_once};

#[async_trait::async_trait]
impl Snapshots for ProxmoxProvider {
    fn features(&self) -> SnapshotFeatures {
        // PVE freezes the filesystem through the guest agent on its own when it's enabled.
        SnapshotFeatures {
            quiesce: false,
            identifier_names: true,
            ..SnapshotFeatures::FULL
        }
    }

    async fn list(&self, vm: &ObjectRef) -> Result<Vec<Snapshot>> {
        on_node(&self.inner, vm, |at| async move {
            let list: Vec<SnapshotEntry> = self
                .inner
                .client
                .get(&format!("{}/snapshot", at.path()), "get snapshots")
                .await?;
            let mut s = convert::snapshots(&list, self.inner.info.conn, vm.id.as_str());
            s.sort_by_key(|x| x.created_at);
            Ok(s)
        })
        .await
    }

    async fn create(&self, vm: &ObjectRef, spec: SnapshotSpec) -> Result<TaskHandle> {
        let spec = &spec;
        on_node(&self.inner, vm, |at| async move {
            let mut form = vec![("snapname", spec.name.clone())];
            if let Some(d) = spec.description.clone().filter(|d| !d.is_empty()) {
                form.push(("description", d));
            }
            if spec.memory {
                if at.t == GuestType::Lxc {
                    return Err(Error::Unsupported {
                        what: "memory snapshots of containers",
                    });
                }
                form.push(("vmstate", "1".into()));
            }
            let data = self
                .inner
                .client
                .call(
                    reqwest::Method::POST,
                    &format!("{}/snapshot", at.path()),
                    &form,
                    "create snapshot",
                )
                .await?;
            Ok(self
                .inner
                .handle(data, "Create snapshot", self.inner.target(vm)))
        })
        .await
    }

    async fn revert(&self, snapshot: &ObjectRef) -> Result<TaskHandle> {
        let (guest, name) = &snapshot_parts(snapshot)?;
        on_node_once(&self.inner, guest, |at| async move {
            let path = format!("{}/snapshot/{}/rollback", at.path(), seg(name));
            let data = self
                .inner
                .client
                .call(reqwest::Method::POST, &path, &[], "revert snapshot")
                .await?;
            Ok(self
                .inner
                .handle(data, "Revert to snapshot", self.inner.target(guest)))
        })
        .await
    }

    /// PVE deletes one snapshot at a time and re-parents its children, so deleting a subtree
    /// would need a chain of tasks; that's refused rather than half done.
    async fn delete(&self, snapshot: &ObjectRef, children: bool) -> Result<TaskHandle> {
        let (guest, name) = &snapshot_parts(snapshot)?;
        on_node_once(&self.inner, guest, |at| async move {
            if children {
                let list: Vec<SnapshotEntry> = self
                    .inner
                    .client
                    .get(&format!("{}/snapshot", at.path()), "get snapshots")
                    .await?;
                if list
                    .iter()
                    .any(|s| s.name != "current" && s.parent.as_deref() == Some(name.as_str()))
                {
                    return Err(Error::Unsupported {
                        what: "deleting a snapshot together with its children",
                    });
                }
            }
            let path = format!("{}/snapshot/{}", at.path(), seg(name));
            let data = self
                .inner
                .client
                .call(reqwest::Method::DELETE, &path, &[], "delete snapshot")
                .await?;
            Ok(self
                .inner
                .handle(data, "Delete snapshot", self.inner.target(guest)))
        })
        .await
    }
}

fn snapshot_parts(snapshot: &ObjectRef) -> Result<(ObjectRef, String)> {
    let (guest, name) =
        convert::parse_snapshot_id(snapshot.id.as_str()).ok_or_else(|| Error::Invalid {
            message: "not a Proxmox snapshot id".into(),
            ctx: ctx("snapshot"),
        })?;
    let (t, _) = convert::parse_guest_id(guest).ok_or_else(|| Error::Invalid {
        message: "not a Proxmox guest id".into(),
        ctx: ctx("snapshot"),
    })?;
    Ok((
        ObjectRef::new(snapshot.conn, t.object_kind(), guest),
        name.to_owned(),
    ))
}
