//! A guest's notes are its `description`: read with its config (`get_vm`) and changed with
//! `PUT …/{qemu,lxc}/{vmid}/config`, which needs `VM.Config.Options`. Containers have only the
//! PUT, which answers once the config is written, so both kinds use it. Empty notes delete the
//! key. Proxmox keeps the description as comment lines at the top of the config file; multi-line
//! UTF-8 Markdown, tabs and trailing spaces within it read back as written (`lab::notes`).

use baud_core::{ObjectRef, Result, TaskHandle};

use crate::ProxmoxProvider;
use crate::node::on_node;

/// The form that sets the description to `notes`.
pub(crate) fn form(notes: &str) -> Vec<(&'static str, String)> {
    if notes.is_empty() {
        vec![("delete", "description".into())]
    } else {
        vec![("description", notes.into())]
    }
}

impl ProxmoxProvider {
    pub(crate) async fn put_notes(&self, vm: &ObjectRef, notes: &str) -> Result<TaskHandle> {
        let inner = &self.inner;
        on_node(inner, vm, |at| async move {
            let path = format!("{}/config", at.path());
            let data = inner
                .client
                .call(reqwest::Method::PUT, &path, &form(notes), "edit notes")
                .await?;
            Ok(inner.handle(data, "Edit notes", inner.target(vm)))
        })
        .await
    }
}
