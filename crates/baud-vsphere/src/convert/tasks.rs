//! `TaskInfo` data objects → `baud_core::TaskInfo`.

use std::time::SystemTime;

use baud_core::{
    ConnectionId, ObjectKind, ObjectRef, RemoteError, TaskInfo, TaskRef, TaskState, parse_rfc3339,
    spell_out,
};

use super::{fault_message, moref};
use crate::xml::{Node, entity_name};

pub fn object_kind(vim_type: &str) -> ObjectKind {
    match vim_type {
        "VirtualMachine" => ObjectKind::Vm,
        "VirtualApp" => ObjectKind::VmGroup,
        "VirtualMachineSnapshot" => ObjectKind::Snapshot,
        "HostSystem" => ObjectKind::Host,
        "ClusterComputeResource" | "ComputeResource" => ObjectKind::Cluster,
        "Datacenter" => ObjectKind::Datacenter,
        "ResourcePool" => ObjectKind::ResourcePool,
        "Datastore" | "StoragePod" => ObjectKind::Datastore,
        "Network" | "DistributedVirtualPortgroup" | "OpaqueNetwork" => ObjectKind::Network,
        _ => ObjectKind::Folder,
    }
}

/// `descriptionId` → a label; vCenter and ESXi use the same ids. Others are spelled out from
/// the method name, else the id.
pub(super) fn operation_label(description_id: Option<&str>, name: Option<&str>) -> String {
    let label = match description_id.unwrap_or_default() {
        "VirtualMachine.powerOn" => "Power on",
        "VirtualMachine.powerOff" => "Power off",
        "VirtualMachine.reset" => "Reset",
        "VirtualMachine.suspend" => "Suspend",
        "VirtualMachine.shutdownGuest" => "Shut down",
        "VirtualMachine.rebootGuest" => "Reboot",
        "VirtualMachine.createSnapshot" => "Create snapshot",
        "VirtualMachine.revertToSnapshot"
        | "VirtualMachine.revertToCurrentSnapshot"
        | "vm.Snapshot.revert" => "Revert to snapshot",
        "VirtualMachine.Snapshot.remove"
        | "vm.Snapshot.remove"
        | "VirtualMachine.removeAllSnapshots" => "Delete snapshot",
        "VirtualMachine.clone" => "Clone",
        "VirtualMachine.relocate" | "Drm.ExecuteVMotionLRO" => "Migrate",
        "VirtualMachine.reconfigure" => "Reconfigure",
        "VirtualMachine.destroy" | "ManagedEntity.destroy" => "Delete",
        "VirtualMachine.rename" | "ManagedEntity.rename" => "Rename",
        _ => "",
    };
    if !label.is_empty() {
        return label.into();
    }
    // vcsim names guest operations only by method.
    match name {
        Some("ShutdownGuest") => return "Shut down".into(),
        Some("RebootGuest") => return "Reboot".into(),
        _ => {}
    }
    spell_out(name.or(description_id).unwrap_or_default(), &[])
}

/// A `TaskInfo` data object → `baud_core::TaskInfo`. `known_name` (from the VM cache) wins over
/// `entityName`, which vcsim fills with the MoRef.
pub fn task(info: &Node, conn: ConnectionId, known_name: Option<String>) -> Option<TaskInfo> {
    let id = info
        .child("task")
        .and_then(moref)
        .map(|m| m.value)
        .or_else(|| info.text_of("key").map(str::to_owned))?;
    let cancelled = info.bool_of("cancelled") == Some(true);
    let state = match info.text_of("state") {
        Some("queued") => TaskState::Queued,
        Some("running") => TaskState::Running,
        Some("success") => TaskState::Succeeded,
        Some("error") if cancelled => TaskState::Cancelled,
        Some("error") => TaskState::Failed,
        _ => TaskState::Unknown,
    };
    let entity = info.child("entity").and_then(moref);
    let error = info.child("error").map(|e| {
        let fault = e.child("fault");
        let kind = fault.and_then(|f| f.xsi_type()).unwrap_or("Fault");
        RemoteError {
            message: fault_message(
                kind,
                e.text_of("localizedMessage").unwrap_or_default(),
                fault,
            ),
            code: Some(kind.to_owned()),
        }
    });
    Some(TaskInfo {
        r#ref: TaskRef {
            conn,
            id: id.into(),
        },
        operation: operation_label(info.text_of("descriptionId"), info.text_of("name")),
        target: entity
            .as_ref()
            .map(|m| ObjectRef::new(conn, object_kind(&m.kind), m.value.as_str())),
        target_name: known_name.or_else(|| info.text_of("entityName").map(entity_name)),
        state,
        progress: if state == TaskState::Running {
            info.parse_of::<u8>("progress")
        } else {
            None
        },
        started_at: info
            .text_of("startTime")
            .or(info.text_of("queueTime"))
            .and_then(parse_rfc3339),
        finished_at: info.text_of("completeTime").and_then(parse_rfc3339),
        cancellable: info.bool_of("cancelable") == Some(true) && !state.is_terminal(),
        error,
        noise: false,
        // `TaskReasonUser`; the system, alarms and schedules name no user.
        user: info
            .child("reason")
            .and_then(|r| r.text_of("userName"))
            .map(str::to_owned),
    })
}

/// A finished stand-in for calls that aren't tasks (`ShutdownGuest`, `RebootGuest`).
pub fn sync_task(
    conn: ConnectionId,
    id: String,
    operation: &str,
    target: ObjectRef,
    target_name: Option<String>,
) -> TaskInfo {
    let now = SystemTime::now();
    TaskInfo {
        r#ref: TaskRef {
            conn,
            id: id.into(),
        },
        operation: operation.into(),
        target: Some(target),
        target_name,
        state: TaskState::Succeeded,
        progress: None,
        started_at: Some(now),
        finished_at: Some(now),
        cancellable: false,
        error: None,
        noise: false,
        user: None,
    }
}
