//! Power and permissions: the VIM power methods, the privileges each action needs, and the
//! verdicts from privileges, state and `disabledMethod`.

use std::collections::HashMap;

use baud_core::{
    Action, ActionSet, DELETE_NEEDS_OFF, DenyReason, GuestAgentState, PowerOp, PowerState, Verdict,
};

use super::VmRecord;
use crate::vim::MoRef;
use crate::xml::Node;

/// The VIM method behind each power operation, and whether it returns a task.
pub fn power_method(op: PowerOp) -> (&'static str, bool) {
    match op {
        PowerOp::On | PowerOp::Resume => ("PowerOnVM_Task", true),
        PowerOp::Off => ("PowerOffVM_Task", true),
        PowerOp::Reset => ("ResetVM_Task", true),
        PowerOp::Suspend => ("SuspendVM_Task", true),
        PowerOp::Shutdown => ("ShutdownGuest", false),
        PowerOp::Reboot => ("RebootGuest", false),
    }
}

/// The privilege each power method needs (the guest operations reuse power-off and reset).
fn power_privilege(op: PowerOp) -> &'static str {
    match op {
        PowerOp::On | PowerOp::Resume => "VirtualMachine.Interact.PowerOn",
        PowerOp::Off | PowerOp::Shutdown => "VirtualMachine.Interact.PowerOff",
        PowerOp::Reset | PowerOp::Reboot => "VirtualMachine.Interact.Reset",
        PowerOp::Suspend => "VirtualMachine.Interact.Suspend",
    }
}

pub const PRIV_CONSOLE: &str = "VirtualMachine.Interact.ConsoleInteract";
pub const PRIV_SNAP_CREATE: &str = "VirtualMachine.State.CreateSnapshot";
pub const PRIV_SNAP_REVERT: &str = "VirtualMachine.State.RevertToSnapshot";
pub const PRIV_SNAP_REMOVE: &str = "VirtualMachine.State.RemoveSnapshot";
pub const PRIV_CLONE: &str = "VirtualMachine.Provisioning.Clone";
/// `Destroy_Task` checks it on the VM and on its parent folder or vApp.
pub const PRIV_DELETE: &str = "VirtualMachine.Inventory.Delete";
/// `MountToolsInstaller`.
pub const PRIV_TOOLS_INSTALL: &str = "VirtualMachine.Interact.ToolsInstall";
/// `ReconfigVM_Task` with only `annotation`: the VM's notes.
pub const PRIV_ANNOTATION: &str = "VirtualMachine.Config.Annotation";
/// Covers general VM settings (including guest OS and hardware virtualization). CPU, memory, and
/// disk changes each require their own vSphere privileges.
pub const PRIV_SETTINGS: &str = "VirtualMachine.Config.Settings";

/// Every privilege `actions` looks at, for one `HasPrivilegeOnEntities` call.
pub const CHECKED_PRIVILEGES: &[&str] = &[
    "VirtualMachine.Interact.PowerOn",
    "VirtualMachine.Interact.PowerOff",
    "VirtualMachine.Interact.Reset",
    "VirtualMachine.Interact.Suspend",
    PRIV_CONSOLE,
    PRIV_SNAP_CREATE,
    PRIV_SNAP_REVERT,
    PRIV_SNAP_REMOVE,
    PRIV_CLONE,
    PRIV_DELETE,
    PRIV_TOOLS_INSTALL,
    PRIV_ANNOTATION,
    PRIV_SETTINGS,
];

/// `HasPrivilegeOnEntitiesResponse` → granted privileges of the first entity.
pub fn privileges(resp: &Node) -> HashMap<String, bool> {
    resp.child("returnval")
        .map(|rv| {
            rv.children("privAvailability")
                .filter_map(|p| Some((p.text_of("privId")?.to_owned(), p.bool_of("isGranted")?)))
                .collect()
        })
        .unwrap_or_default()
}

/// What the connected server allows at all, fixed at login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    pub vcenter: bool,
    /// Set when the license makes the API read-only (free ESXi); the reason to show.
    pub read_only: Option<String>,
}

fn hint(op: PowerOp) -> &'static str {
    match op {
        PowerOp::On => "The VM must be powered off",
        PowerOp::Resume => "The VM must be suspended",
        PowerOp::Off => "The VM is already off",
        _ => "The VM must be powered on",
    }
}

/// Privileges + state + `disabledMethod` → verdicts. `privs` is `None` when the server
/// wouldn't tell us; then state still decides and permission is `Unknown`.
pub fn actions(
    r: &VmRecord,
    privs: Option<&HashMap<String, bool>>,
    platform: &Platform,
) -> ActionSet {
    let mut set = ActionSet::default();
    let state = r.power_state();
    let disabled = |m: &str| {
        r.disabled
            .as_ref()
            .is_some_and(|d| d.iter().any(|x| x == m))
    };
    let read_only = platform.read_only.as_ref().map(|why| {
        Verdict::Denied(DenyReason::NoPermission {
            detail: Some(why.clone()),
        })
    });
    let granted = |p: &str| -> Verdict {
        match privs.and_then(|m| m.get(p)) {
            Some(true) => Verdict::Allowed,
            Some(false) => Verdict::Denied(DenyReason::NoPermission {
                detail: Some(p.into()),
            }),
            None => Verdict::Unknown,
        }
    };
    let disconnected = r.connection.as_deref().is_some_and(|c| c != "connected");

    for op in PowerOp::ALL {
        let (method, _) = power_method(op);
        let state_ok = match op {
            PowerOp::On => state == PowerState::Off,
            PowerOp::Resume => state == PowerState::Suspended,
            PowerOp::Off => matches!(state, PowerState::On | PowerState::Suspended),
            _ => state == PowerState::On,
        };
        let verdict = if r.is_template() {
            Verdict::Denied(DenyReason::WrongState {
                hint: "Templates can't be powered on",
            })
        } else if disconnected {
            Verdict::Denied(DenyReason::WrongState {
                hint: "The VM is disconnected or inaccessible",
            })
        } else if let Some(v) = &read_only {
            v.clone()
        } else if state == PowerState::Unknown {
            Verdict::Unknown
        } else if !state_ok {
            Verdict::Denied(DenyReason::WrongState { hint: hint(op) })
        } else if matches!(op, PowerOp::Shutdown | PowerOp::Reboot)
            && matches!(
                r.agent(),
                GuestAgentState::NotRunning | GuestAgentState::NotInstalled
            )
        {
            Verdict::Denied(DenyReason::WrongState {
                hint: "VMware Tools isn't running in the guest",
            })
        } else if disabled(method) {
            Verdict::Denied(DenyReason::WrongState {
                hint: "The server has disabled this for now",
            })
        } else {
            granted(power_privilege(op))
        };
        set = set.with(Action::Power(op), verdict);
    }

    let console = if r.is_template() {
        Verdict::Denied(DenyReason::WrongState {
            hint: "Templates have no console",
        })
    } else if state != PowerState::On {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The VM must be powered on",
        })
    } else {
        granted(PRIV_CONSOLE)
    };
    set = set.with(Action::OpenConsole, console);

    let snap = |priv_id: &str, method: &str, needs_existing: bool| -> Verdict {
        if r.is_template() {
            Verdict::Denied(DenyReason::NotSupported)
        } else if let Some(v) = &read_only {
            v.clone()
        } else if needs_existing && r.has_snapshots == Some(false) {
            Verdict::Denied(DenyReason::WrongState {
                hint: "The VM has no snapshots",
            })
        } else if disabled(method) {
            Verdict::Denied(DenyReason::WrongState {
                hint: "The server has disabled this for now",
            })
        } else {
            granted(priv_id)
        }
    };
    set = set
        .with(
            Action::SnapshotCreate,
            snap(PRIV_SNAP_CREATE, "CreateSnapshot_Task", false),
        )
        .with(
            Action::SnapshotRevert,
            snap(PRIV_SNAP_REVERT, "RevertToCurrentSnapshot_Task", true),
        )
        .with(
            Action::SnapshotDelete,
            snap(PRIV_SNAP_REMOVE, "RemoveAllSnapshots_Task", true),
        );

    // Cloning, templates and migration need vCenter.
    let clone = if !platform.vcenter {
        Verdict::Denied(DenyReason::NotSupported)
    } else if disabled("CloneVM_Task") {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The server has disabled this for now",
        })
    } else {
        granted(PRIV_CLONE)
    };
    set = set.with(Action::Clone, clone);

    // Mounting the Tools installer needs a running VM.
    let tools = if r.is_template() {
        Verdict::Denied(DenyReason::NotSupported)
    } else if disconnected {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The VM is disconnected or inaccessible",
        })
    } else if let Some(v) = &read_only {
        v.clone()
    } else if state != PowerState::On {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The VM must be powered on",
        })
    } else if disabled("MountToolsInstaller") {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The server has disabled this for now",
        })
    } else {
        granted(PRIV_TOOLS_INSTALL)
    };
    set = set.with(Action::InstallGuestTools, tools);

    // Notes change in any power state.
    let notes = if disconnected {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The VM is disconnected or inaccessible",
        })
    } else if let Some(v) = &read_only {
        v.clone()
    } else if disabled("ReconfigVM_Task") {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The server has disabled this for now",
        })
    } else {
        granted(PRIV_ANNOTATION)
    };
    set = set.with(Action::EditNotes, notes);

    // Hardware changes in any power state; the editor says which parts need the VM off.
    let hardware = if r.is_template() {
        Verdict::Denied(DenyReason::NotSupported)
    } else if disconnected {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The VM is disconnected or inaccessible",
        })
    } else if let Some(v) = &read_only {
        v.clone()
    } else if disabled("ReconfigVM_Task") {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The server has disabled this for now",
        })
    } else {
        granted(PRIV_SETTINGS)
    };
    set = set.with(Action::Reconfigure, hardware);

    // Templates are always off and may be deleted too.
    let delete = if disconnected {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The VM is disconnected or inaccessible",
        })
    } else if let Some(v) = &read_only {
        v.clone()
    } else if r.power.as_deref() != Some("poweredOff") {
        Verdict::Denied(DenyReason::WrongState {
            hint: DELETE_NEEDS_OFF,
        })
    } else if disabled("Destroy_Task") {
        Verdict::Denied(DenyReason::WrongState {
            hint: "The server has disabled this for now",
        })
    } else {
        granted(PRIV_DELETE)
    };
    set.with(Action::Delete, delete)
}

/// [`Action::Delete`] when the user may delete the VM but not from `parent`, its folder or vApp.
pub fn parent_denies_delete(parent: &MoRef) -> Verdict {
    let place = if parent.kind == "VirtualApp" {
        "vApp"
    } else {
        "folder"
    };
    Verdict::Denied(DenyReason::NoPermission {
        detail: Some(format!("{PRIV_DELETE} on the VM's {place}")),
    })
}
