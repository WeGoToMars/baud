//! A VM's notes are its description: read with the VM (`GET /api/vApp/vm-<uuid>`, in
//! `get_vm`) and written with `POST …/action/reconfigureVm` holding only the VM's name and the
//! new description. VCD changes only what it's sent (see `hardware.rs`), so nothing else moves.
//! The same link as editing hardware says whether the user may.

use baud_core::{Error, ObjectRef, Result, TaskHandle};
use serde_json::json;

use crate::Inner;
use crate::facet::{self, has_link, power, text};
use crate::hardware::{RECONFIGURE_REL, VM_CONTENT_TYPE};
use crate::model::TaskJson;

impl Inner {
    pub(crate) async fn set_notes(&self, vm: &ObjectRef, notes: &str) -> Result<TaskHandle> {
        const OP: &str = "edit notes";
        let entity = self.vm_entity(vm, OP).await?;
        let may = has_link(&entity, RECONFIGURE_REL);
        facet::require(may, power(&entity), false, OP, "edit this VM's notes")?;
        // VCD wants the name in every `reconfigureVm`; it goes back unchanged.
        let name =
            text(&entity, "name").ok_or_else(|| Error::Protocol("The VM has no name".into()))?;
        let body = json!({ "name": name, "description": notes }).to_string();
        let path = format!("{}/action/reconfigureVm", self.vm_path(vm)?);
        let task: TaskJson = self
            .client
            .post(&path, Some((VM_CONTENT_TYPE, body)), OP)
            .await?;
        Ok(self.handle(&task, vm, Some(name), "Edit notes"))
    }
}
