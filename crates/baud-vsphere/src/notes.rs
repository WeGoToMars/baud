//! A VM's notes are its annotation: read with its details (`config.annotation`) and changed
//! with `ReconfigVM_Task` holding only `annotation`, which needs the privilege
//! `VirtualMachine.Config.Annotation`.

use baud_core::{ObjectRef, Result, TaskHandle};

use crate::xml::esc;
use crate::{Inner, vim, vm_moref};

impl Inner {
    pub(crate) async fn set_notes(&self, vm: &ObjectRef, notes: &str) -> Result<TaskHandle> {
        self.writable("editing notes")?;
        let spec = format!("<annotation>{}</annotation>", esc(notes));
        let call = vim::reconfig_vm(&vm_moref(vm)?, &spec);
        let resp = self.client.call(&call, "edit notes").await?;
        self.task_handle(&resp, "Edit notes", Some(vm)).await
    }
}
