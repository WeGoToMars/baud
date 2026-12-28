//! Adding a VM to an existing vApp: `recomposeVApp` with the item a new vApp would get. The
//! vApp keeps its name, lease, networks and other VMs; a failure removes only the VM this call
//! added.

use baud_core::tuning::VCD_CANCEL_SETTLE;
use baud_core::{Error, Phase, Progress, Result};
use serde_json::Value;

use super::bodies::{NewItem, recompose_xml};
use super::{Job, Placement, list, recompose_link};
use crate::facet::text;
use crate::model::TaskJson;
use crate::{VcdProvider, convert, ctx};

const RECOMPOSE_TYPE: &str = "application/vnd.vmware.vcloud.recomposeVAppParams+xml";

/// The vApp a new VM joins, as it was when the call started.
#[derive(Clone)]
pub(super) struct Joining {
    href: String,
    /// Its VMs then, by href: the new one is the one not among them.
    before: Vec<String>,
}

/// A recompose sent: what cleanup needs to find the VM it adds.
pub(super) struct Joined {
    join: Joining,
    name: String,
    task: TaskJson,
}

/// The hrefs of the VMs named `name` in `vapp` (its JSON) that `before` doesn't list.
fn added(vapp: &Value, before: &[String], name: &str) -> Vec<String> {
    list(vapp, "/children/vm")
        .iter()
        .filter(|v| text(v, "name") == Some(name))
        .filter_map(|v| text(v, "href"))
        .filter(|h| !before.iter().any(|b| b == h))
        .map(str::to_owned)
        .collect()
}

impl VcdProvider {
    /// The vApp `group` (a [`baud_core::Place::groups`] id): its recompose link, and its VMs
    /// now. Refused when it doesn't take more VMs.
    pub(super) async fn joining(&self, group: &str) -> Result<(String, Joining)> {
        let op = "create vm";
        let path = convert::vapp_path(group).ok_or_else(|| Error::Invalid {
            message: "Not a Cloud Director vApp.".into(),
            ctx: ctx(op),
        })?;
        let vapp: Value = self.client().get(&path, "get vapp").await?;
        let name = text(&vapp, "name").unwrap_or("this vApp");
        let link = recompose_link(&vapp).ok_or_else(|| Error::Forbidden {
            detail: Some(format!("you can't add VMs to {name}")),
            ctx: ctx(op),
        })?;
        let before = list(&vapp, "/children/vm")
            .iter()
            .filter_map(|v| text(v, "href").map(str::to_owned))
            .collect();
        let href = text(&vapp, "href").map_or(path, str::to_owned);
        Ok((link.to_owned(), Joining { href, before }))
    }

    /// Adds `item`, named `name`, to the vApp `at` joins, its adapter on the vApp's network
    /// for the chosen org network; returns the new VM's href.
    pub(super) async fn recompose(
        &self,
        at: &Placement,
        join: &Joining,
        item: &NewItem<'_>,
        name: &str,
        job: &mut Job<'_>,
    ) -> Result<String> {
        let progress = job.progress;
        let network = match &at.network {
            Some((net, href)) => Some(self.vapp_network(&join.href, net, href).await?),
            None => None,
        };
        progress.check()?;
        let body = recompose_xml(item, network.as_deref());
        let task: TaskJson = self
            .client()
            .post(&at.link, Some((RECOMPOSE_TYPE, body)), "create vm")
            .await?;
        job.made.joined = Some(Joined {
            join: join.clone(),
            name: name.to_owned(),
            task: task.clone(),
        });
        self.wait(&task, Phase::Creating, progress).await?;
        job.made.whole = true;
        let vapp: Value = self.client().get(&join.href, "get vapp").await?;
        added(&vapp, &join.before, name)
            .into_iter()
            .next()
            .ok_or_else(|| Error::Protocol("the vApp has no new VM".into()))
    }

    /// Removes the VM a failed recompose added, once its task has ended (canceled if it still
    /// runs). The vApp and its other VMs stay.
    pub(super) async fn unjoin(&self, joined: Joined, progress: &Progress) -> Result<()> {
        let now = self
            .inner
            .task(&self.inner.reading(&joined.task).r#ref.id)
            .await?;
        if !now.state.is_terminal() {
            let path = format!("{}/action/cancel", joined.task.href);
            let canceled = self.client().post_empty(&path, "cancel task").await;
            baud_net::warn_cleanup(canceled, "cancel Cloud Director recompose");
            // However it ended, the vApp says what's left.
            let _ = self.inner.wait(now, VCD_CANCEL_SETTLE, None).await;
        }
        let vapp: Value = self.client().get(&joined.join.href, "get vapp").await?;
        for vm in added(&vapp, &joined.join.before, &joined.name) {
            self.remove(&vm, progress).await?;
        }
        Ok(())
    }
}
