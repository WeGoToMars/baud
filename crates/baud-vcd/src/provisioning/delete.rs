//! Deleting a VM, with its vApp when it's the only one.

use baud_core::{
    Confirmed, DELETE_NEEDS_OFF, DenyReason, Error, GROUP_CHANGED, ObjectRef, PowerState, Result,
    TaskHandle, VAPP_GOES_TOO, Verdict,
};
use serde_json::Value;

use super::{action_link, list};
use crate::facet::{parent_vapp, power, text};
use crate::model::{Link, TaskJson};
use crate::{VcdProvider, convert, ctx};

pub(crate) const UNDEPLOY_TYPE: &str = "application/vnd.vmware.vcloud.undeployVAppParams+xml";
/// Undeploys what is already powered off; `powerOff` is what VCD would do to a running one.
pub(crate) const UNDEPLOY_XML: &str = r#"<UndeployVAppParams xmlns="http://www.vmware.com/vcloud/v1.5"><UndeployPowerAction>powerOff</UndeployPowerAction></UndeployVAppParams>"#;

/// [`baud_core::Action::Delete`]'s verdict from a VM's links. VCD offers `remove` only on a
/// powered-off, undeployed VM; one that is off but still deployed offers `undeploy` instead,
/// and [`baud_core::Provisioning::delete_vm`] undeploys it first. Decided on the VM's links
/// alone: the vApp that goes with a lone VM isn't read here.
pub(crate) fn delete_verdict(links: &[Link], state: PowerState, deployed: Option<bool>) -> Verdict {
    let has = |rel: &str| links.iter().any(|l| l.rel == rel);
    if state != PowerState::Off {
        Verdict::Denied(DenyReason::WrongState {
            hint: DELETE_NEEDS_OFF,
        })
    } else if has("remove") || (deployed == Some(true) && has("undeploy")) {
        Verdict::Allowed
    } else {
        Verdict::Denied(DenyReason::NoPermission { detail: None })
    }
}

fn deployed(entity: &Value) -> bool {
    entity.get("deployed").and_then(Value::as_bool) == Some(true)
}

/// What deleting a VM takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Removal {
    /// What gets the `DELETE`: the VM, or its vApp when the VM is the vApp's only one.
    pub href: String,
    /// What to undeploy first, if anything.
    pub undeploy: Option<String>,
}

/// Whether the vApp `v` holds the VM at `vm_href` and no other.
fn lone(v: &Value, vm_href: &str) -> bool {
    let uuid = |h: &str| convert::href_uuid(h, "vm-").map(str::to_ascii_lowercase);
    let (me, kids) = (uuid(vm_href), list(v, "/children/vm"));
    !kids.is_empty() && me.is_some() && kids.iter().all(|c| text(c, "href").and_then(uuid) == me)
}

/// The [`Removal`] for the VM `vm` (its JSON at `vm_href`) in `vapp` (href and JSON), when known.
pub(crate) fn removal(vm: &Value, vm_href: &str, vapp: Option<(&str, &Value)>) -> Removal {
    match vapp {
        // Only a vApp seen to hold this VM and no other goes.
        Some((href, v)) if lone(v, vm_href) => {
            let undeploy = if deployed(v) {
                Some(href.to_owned())
            } else {
                deployed(vm).then(|| vm_href.to_owned())
            };
            Removal {
                href: href.to_owned(),
                undeploy,
            }
        }
        _ => Removal {
            href: vm_href.to_owned(),
            undeploy: deployed(vm).then(|| vm_href.to_owned()),
        },
    }
}

impl VcdProvider {
    /// Undeploys (when `removal` says to) and sends the `DELETE`; see [`removal`]. The vApp
    /// goes only if `was` names it, and after an undeploy only if it still holds no other VM.
    pub(super) async fn delete(
        &self,
        vm: &ObjectRef,
        was: Option<&Confirmed>,
    ) -> Result<TaskHandle> {
        let op = "delete vm";
        let path = self.inner.vm_path(vm)?;
        let json = self.inner.vm_entity(vm, "get vm").await?;
        if power(&json) != PowerState::Off {
            return Err(Error::InvalidState {
                message: DELETE_NEEDS_OFF.into(),
                ctx: ctx(op),
            });
        }
        let vm_href = text(&json, "href").map_or_else(|| path.clone(), str::to_owned);
        let vapp_href = match parent_vapp(&json) {
            Some(h) => Some(h),
            None => self.inner.vapp_path_for(vm).await.ok(),
        };
        let vapp: Option<Value> = match &vapp_href {
            Some(h) => Some(self.client().get(h, "get vapp").await?),
            None => None,
        };
        let plan = removal(&json, &vm_href, vapp_href.as_deref().zip(vapp.as_ref()));
        let takes_vapp = plan.href != vm_href;
        if let Some(was) = was.filter(|_| takes_vapp) {
            let urn = convert::vapp_urn_of(&plan.href);
            let confirmed = was.group.as_ref().map(|g| g.id.as_str());
            if !(urn.as_deref().zip(confirmed)).is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)) {
                return Err(Error::InvalidState {
                    message: VAPP_GOES_TOO.into(),
                    ctx: ctx(op),
                });
            }
        }
        if let Some(target) = &plan.undeploy {
            let entity = if *target == vm_href {
                Some(&json)
            } else {
                vapp.as_ref()
            };
            let link = entity
                .and_then(|e| action_link(e, "undeploy"))
                .unwrap_or_else(|| format!("{target}/action/undeploy"));
            let task: TaskJson = self
                .client()
                .post(&link, Some((UNDEPLOY_TYPE, UNDEPLOY_XML.to_owned())), op)
                .await?;
            self.inner.finish(&task).await?;
            // A VM can join the vApp meanwhile.
            if takes_vapp {
                let now: Value = self.client().get(&plan.href, "get vapp").await?;
                if !lone(&now, &vm_href) {
                    return Err(Error::InvalidState {
                        message: GROUP_CHANGED.into(),
                        ctx: ctx(op),
                    });
                }
            }
        }
        let task: TaskJson = self.client().delete(&plan.href, op).await?;
        Ok(self.inner.handle(&task, vm, None, "Delete VM"))
    }
}
