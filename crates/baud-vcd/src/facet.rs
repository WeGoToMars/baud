//! What the facet modules share: the VM's JSON and its parts, the verdict for an action the VM
//! offers a link for, the refusal before sending one it doesn't, and the started task's handle.

use baud_core::{DenyReason, Error, ObjectRef, PowerState, Result, TaskHandle, Verdict};
use serde_json::Value;

use crate::model::TaskJson;
use crate::{Inner, convert, ctx};

/// The VM section with CPUs, memory, disks, drives and firmware.
pub(crate) const SPEC_TYPE: &str = "VmSpecSectionType";

/// `entity`'s section of type `ty`.
pub(crate) fn section<'a>(entity: &'a Value, ty: &str) -> Option<&'a Value> {
    entity
        .get("section")?
        .as_array()?
        .iter()
        .find(|s| s.get("_type").and_then(Value::as_str) == Some(ty))
}

/// A number, which VCD also writes as a string.
pub(crate) fn uint(v: &Value, key: &str) -> Option<u64> {
    v.get(key)
        .and_then(|x| x.as_u64().or_else(|| x.as_str()?.parse().ok()))
}

/// A string that isn't empty.
pub(crate) fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Whether `entity` carries a link with the relation `rel`.
pub(crate) fn has_link(entity: &Value, rel: &str) -> bool {
    entity
        .get("link")
        .and_then(Value::as_array)
        .is_some_and(|l| l.iter().any(|l| text(l, "rel") == Some(rel)))
}

/// The href of the vApp a VM's JSON names as its parent.
pub(crate) fn parent_vapp(vm: &Value) -> Option<String> {
    vm.get("link")?
        .as_array()?
        .iter()
        .filter(|l| text(l, "rel") == Some("up"))
        .filter_map(|l| text(l, "href"))
        .find(|h| convert::href_uuid(h, "vapp-").is_some())
        .map(str::to_owned)
}

/// The VM's power state from its numeric `status` (4 = on).
pub(crate) fn power(vm: &Value) -> PowerState {
    vm.get("status")
        .and_then(Value::as_i64)
        .and_then(|c| i32::try_from(c).ok())
        .map_or(PowerState::Unknown, convert::power_from_code)
}

/// Whether the user may do what a VM link offers: the link decides, and without it the state
/// or the owner says why when they can. `needs_on` for what VCD offers only on a running VM.
pub(crate) fn verdict(
    has_link: bool,
    state: PowerState,
    owned_by_me: Option<bool>,
    needs_on: bool,
) -> Verdict {
    let wrong = |hint| Verdict::Denied(DenyReason::WrongState { hint });
    match state {
        _ if has_link => return Verdict::Allowed,
        PowerState::On => {}
        _ if needs_on => return wrong("The VM must be powered on"),
        PowerState::Suspended => return wrong("Resume or power off the VM first"),
        PowerState::Transitioning => return wrong("The VM is busy"),
        _ => {}
    }
    let detail = (owned_by_me == Some(false)).then(|| "owned by someone else".to_owned());
    Verdict::Denied(DenyReason::NoPermission { detail })
}

/// Refuses before sending what the VM offers no link for: the state says why when it can,
/// else the user can't `what`.
pub(crate) fn require(
    has_link: bool,
    state: PowerState,
    needs_on: bool,
    op: &'static str,
    what: &str,
) -> Result<()> {
    refuse(verdict(has_link, state, None, needs_on), op, what)
}

/// A denied `verdict` as the error a call returns before sending anything: the state's reason
/// as it reads, else the user can't `what`.
pub(crate) fn refuse(verdict: Verdict, op: &'static str, what: &str) -> Result<()> {
    match verdict {
        Verdict::Denied(DenyReason::NoPermission { .. }) => Err(Error::Forbidden {
            detail: Some(format!("you can't {what}")),
            ctx: ctx(op),
        }),
        Verdict::Denied(reason) => Err(Error::InvalidState {
            message: reason.message(),
            ctx: ctx(op),
        }),
        _ => Ok(()),
    }
}

impl Inner {
    /// The VM's JSON.
    pub(crate) async fn vm_entity(&self, vm: &ObjectRef, op: &'static str) -> Result<Value> {
        self.client.get(&self.vm_path(vm)?, op).await
    }

    /// The handle of `task`, started on `vm` as `operation`; `name` is the VM's when the list
    /// hasn't shown it.
    pub(crate) fn handle(
        &self,
        task: &TaskJson,
        vm: &ObjectRef,
        name: Option<&str>,
        operation: &str,
    ) -> TaskHandle {
        let target = self
            .target(vm)
            .or_else(|| Some((vm.clone(), name?.to_owned())));
        let mut info = convert::task(task, self.info.conn, target);
        info.operation = operation.into();
        TaskHandle { info }
    }
}
