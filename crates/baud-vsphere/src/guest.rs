//! VMware Tools as vSphere reports them: `guest.toolsRunningStatus`, `guest.toolsVersionStatus2`,
//! `guest.toolsVersion` (VMware's numeric encoding) and the guest's own `guest.hostName` and
//! `guest.guestFullName`, read with one property retrieve.
//!
//! No thumbnails: vCenter's `/screen?id=` and `CreateScreenshot_Task` weren't verified against a
//! real vCenter (the latter also writes a file to the datastore and logs a task).
//!
//! Install Tools: `MountToolsInstaller` (privilege `VirtualMachine.Interact.ToolsInstall`) puts
//! the Tools ISO in the running VM's CD/DVD drive, replacing what's in it, and returns at once
//! rather than as a task, so it gets a finished stand-in task. The user runs the installer
//! inside the guest. Not tried against a real vCenter.

use baud_core::{
    Guest, GuestStatus, GuestToolsKind, ObjectRef, Result, TaskHandle, ToolsState,
    ToolsVersionStatus, vmware_tools_version,
};

use crate::VsphereProvider;
use crate::convert;
use crate::vim::{self, ObjSpec, PropSpec};
use crate::xml::Node;

pub(crate) const INSTALL_TOOLS_OPERATION: &str = "Install VMware Tools";

/// The `MountToolsInstaller` call for `vm`.
pub(crate) fn install_body(vm: &vim::MoRef) -> String {
    vim::simple("MountToolsInstaller", vm)
}

pub(crate) const GUEST_PROPS: &[&str] = &[
    "runtime.powerState",
    "guest.toolsRunningStatus",
    "guest.toolsVersionStatus2",
    "guest.toolsVersion",
    "guest.hostName",
    "guest.guestFullName",
];

/// The status from one VM's retrieved properties.
pub(crate) fn status(props: &[(&str, Option<&Node>)]) -> GuestStatus {
    let get = |name: &str| {
        props
            .iter()
            .find(|(p, _)| *p == name)
            .and_then(|(_, v)| *v)
            .map(|n| n.text.trim())
            .filter(|t| !t.is_empty())
    };
    let version_status = get("guest.toolsVersionStatus2");
    let not_installed = version_status == Some("guestToolsNotInstalled");
    let state = match get("guest.toolsRunningStatus") {
        _ if not_installed => ToolsState::NotInstalled,
        Some("guestToolsRunning" | "guestToolsExecutingScripts") => ToolsState::Running,
        Some("guestToolsNotRunning") => ToolsState::NotRunning,
        _ => ToolsState::Unknown,
    };
    let mut s = GuestStatus::new(GuestToolsKind::VmwareTools, state);
    if !not_installed {
        s.version = get("guest.toolsVersion").and_then(vmware_tools_version);
        s.version_status = version_status.and_then(ToolsVersionStatus::from_vim);
    }
    // The guest fills these in only while Tools run.
    if state == ToolsState::Running {
        s.hostname = get("guest.hostName").map(str::to_owned);
        s.os = get("guest.guestFullName").map(str::to_owned);
    }
    s
}

#[async_trait::async_trait]
impl Guest for VsphereProvider {
    fn kind(&self) -> GuestToolsKind {
        GuestToolsKind::VmwareTools
    }

    async fn status(&self, vm: &ObjectRef) -> Result<GuestStatus> {
        let m = crate::vm_moref(vm)?;
        let spec = vim::filter_spec(
            &[PropSpec {
                kind: "VirtualMachine",
                paths: GUEST_PROPS,
            }],
            &[ObjSpec::One(&m)],
        );
        let resp = self.inner.retrieve(&spec, None, "get guest tools").await?;
        let (objs, _) = convert::retrieve_result(&resp);
        let obj = objs.first().ok_or(baud_core::Error::NotFound {
            ctx: convert::ctx("get guest tools"),
        })?;
        Ok(status(&obj.props))
    }

    async fn install_tools(&self, vm: &ObjectRef) -> Result<TaskHandle> {
        let inner = &self.inner;
        inner.writable("installing VMware Tools")?;
        let m = crate::vm_moref(vm)?;
        inner
            .client
            .call(&install_body(&m), "install vmware tools")
            .await?;
        Ok(inner.sync_handle(INSTALL_TOOLS_OPERATION, vm))
    }
}
