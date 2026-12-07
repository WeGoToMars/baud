//! Tasks: one task's `info`, polled; the user's own recent tasks and a VM's history, from
//! task collectors.

use std::cmp::Reverse;
use std::time::SystemTime;

use baud_core::tuning::TASK_POLL;
use baud_core::{Error, ObjectRef, Page, PageRequest, Result, TaskInfo, TaskRef, Tasks};
use futures::stream::BoxStream;

use crate::convert::ctx;
use crate::vim::{MoRef, ObjSpec, PropSpec};
use crate::xml::Node;
use crate::{VsphereProvider, convert, first_prop, lock, vim, vm_moref};

/// The most tasks a collector is asked for: a VM's history, the user's last day.
const HISTORY_PAGE: u32 = 100;

/// The `TaskInfo`s in a task collector's `latestPage` (an `ArrayOfTaskInfo`).
fn latest_page(resp: &Node) -> Vec<&Node> {
    first_prop(resp, "latestPage")
        .flatten()
        .map(|page| page.children("TaskInfo").collect())
        .unwrap_or_default()
}

impl VsphereProvider {
    fn task_manager(&self) -> Result<&MoRef> {
        let what = "task history";
        self.inner
            .sc
            .task_manager
            .as_ref()
            .ok_or(Error::Unsupported { what })
    }

    /// Makes a task collector with `create`, reads its newest `size` tasks (newest first) and
    /// destroys it.
    async fn collected(&self, create: &str, size: u32) -> Result<Vec<TaskInfo>> {
        let client = &self.inner.client;
        let resp = client.call(create, "create task collector").await?;
        let collector = resp
            .child("returnval")
            .and_then(convert::moref)
            .ok_or_else(|| Error::Protocol("the task collector reply had no MoRef".into()))?;
        let read = async {
            let body = vim::set_collector_page_size(&collector, size);
            client.call(&body, "size task collector").await?;
            let spec = vim::filter_spec(
                &[PropSpec {
                    kind: "TaskHistoryCollector",
                    paths: &["latestPage"],
                }],
                &[ObjSpec::One(&collector)],
            );
            self.inner.retrieve(&spec, None, "read task history").await
        }
        .await;
        let destroy = vim::simple("DestroyCollector", &collector);
        self.inner.destroy(destroy).await;
        let mut tasks: Vec<TaskInfo> = latest_page(&read?)
            .into_iter()
            .filter_map(|info| self.inner.convert_task(info))
            .collect();
        tasks.sort_by_key(|t| Reverse(t.started_at));
        Ok(tasks)
    }
}

#[async_trait::async_trait]
impl Tasks for VsphereProvider {
    async fn get(&self, task: &TaskRef) -> Result<TaskInfo> {
        self.inner.task_info(&task.id).await
    }

    /// Polls the task's `info`. Tasks are short and few, so a private property collector per
    /// watch isn't worth its setup and cleanup.
    fn watch(&self, task: TaskRef) -> BoxStream<'static, Result<TaskInfo>> {
        let inner = self.inner.clone();
        let get = move || {
            let (inner, id) = (inner.clone(), task.id.clone());
            async move { inner.task_info(&id).await }
        };
        baud_core::poll_until_done(get, TASK_POLL)
    }

    /// A `TaskHistoryCollector` filtered to the VM: the newest page only (vCenter keeps a VM's
    /// tasks; ESXi only recent ones).
    async fn for_object(
        &self,
        obj: &ObjectRef,
        parent: Option<&ObjectRef>,
        page: PageRequest,
    ) -> Result<Page<TaskInfo>> {
        let _ = parent;
        let vm = vm_moref(obj)?;
        let tm = self.task_manager()?;
        if page.cursor.is_some() {
            return Ok(Page {
                items: Vec::new(),
                next: None,
                total: None,
            });
        }
        let size = page.size.unwrap_or(HISTORY_PAGE).clamp(1, HISTORY_PAGE);
        let create = vim::create_collector_for_tasks(tm, &vm);
        Ok(Page::last(self.collected(&create, size).await?))
    }

    /// A `TaskHistoryCollector` filtered to the session's user and tasks started since
    /// `since` (where the server keeps a history; ESXi doesn't), and the others the change feed
    /// holds in `recentTask`: running, or ended minutes ago. Tasks are matched to the user once
    /// more here, in case a server ignores the filter.
    async fn recent(&self, since: SystemTime) -> Result<Vec<TaskInfo>> {
        let me = self.inner.user.as_str();
        let create = vim::create_collector_for_user_tasks(
            self.task_manager()?,
            me,
            &baud_core::rfc3339_utc(since),
        );
        let mut tasks = match self.collected(&create, HISTORY_PAGE).await {
            Ok(tasks) => tasks,
            // A standalone ESXi host keeps no task history: the recent ones are all there is.
            Err(Error::Unsupported { .. }) => Vec::new(),
            Err(e) => return Err(e),
        };
        let fed: Vec<TaskInfo> = (lock(&self.inner.feed_tasks).values())
            .filter(|t| tasks.iter().all(|o| o.r#ref != t.r#ref))
            .cloned()
            .collect();
        tasks.extend(fed);
        tasks.retain(|t| {
            t.user
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case(me))
        });
        tasks.sort_by_key(|t| Reverse(t.started_at));
        Ok(tasks)
    }

    async fn cancel(&self, task: &TaskRef) -> Result<()> {
        if task.id.starts_with("sync-") {
            return Err(Error::InvalidState {
                message: "this task has finished".into(),
                ctx: ctx("cancel task"),
            });
        }
        let t = MoRef::new("Task", &task.id);
        self.inner
            .client
            .call(&vim::simple("CancelTask", &t), "cancel task")
            .await
            .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_core::{ConnectionId, TaskState};

    /// A `RetrievePropertiesEx` reply for a collector's `latestPage`, built from the shape of
    /// the recorded `vc_task_error.xml` TaskInfo.
    const LATEST_PAGE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<soapenv:Envelope xmlns:soapenv="http://schemas.xmlsoap.org/soap/envelope/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><soapenv:Body><RetrievePropertiesExResponse xmlns="urn:vim25"><returnval><objects><obj type="TaskHistoryCollector">session[52a1]52b2</obj><propSet><name>latestPage</name><val xsi:type="ArrayOfTaskInfo">
<TaskInfo xsi:type="TaskInfo"><key>task-73</key><task type="Task">task-73</task><name>PowerOn</name><descriptionId>VirtualMachine.powerOn</descriptionId><entity type="VirtualMachine">vm-71</entity><entityName>vm-71</entityName><state>success</state><cancelled>false</cancelled><cancelable>false</cancelable><queueTime>2026-12-02T17:08:00.1-06:00</queueTime><startTime>2026-12-02T17:08:00.2-06:00</startTime><completeTime>2026-12-02T17:08:03.2-06:00</completeTime><eventChainId>0</eventChainId></TaskInfo>
<TaskInfo xsi:type="TaskInfo"><key>task-74</key><task type="Task">task-74</task><name>PowerOff</name><descriptionId>VirtualMachine.powerOff</descriptionId><entity type="VirtualMachine">vm-71</entity><entityName>vm-71</entityName><state>error</state><cancelled>false</cancelled><cancelable>false</cancelable><error><fault xsi:type="InvalidPowerState"><requestedState>poweredOff</requestedState><existingState>poweredOff</existingState></fault><localizedMessage>The attempted operation cannot be performed in the current state (Powered off).</localizedMessage></error><queueTime>2026-12-02T17:08:10.25-06:00</queueTime><startTime>2026-12-02T17:08:10.25-06:00</startTime><completeTime>2026-12-02T17:08:10.26-06:00</completeTime><eventChainId>0</eventChainId></TaskInfo>
</val></propSet></objects></returnval></RetrievePropertiesExResponse></soapenv:Body></soapenv:Envelope>"#;

    #[test]
    fn task_history_reads_the_collectors_latest_page() {
        let doc = crate::xml::parse(LATEST_PAGE).unwrap();
        let resp = doc
            .path(&["Envelope", "Body", "RetrievePropertiesExResponse"])
            .unwrap();
        let infos = latest_page(resp);
        assert_eq!(infos.len(), 2);
        let conn = ConnectionId::new();
        let off = convert::task(infos[1], conn, None).unwrap();
        assert_eq!(off.state, TaskState::Failed);
        assert!(off.error.unwrap().message.contains("current state"));
        assert_eq!(off.target.unwrap().id.as_str(), "vm-71");
        assert_eq!(
            convert::task(infos[0], conn, None).unwrap().state,
            TaskState::Succeeded
        );

        let tm = MoRef::new("TaskManager", "TaskManager");
        let body = vim::create_collector_for_tasks(&tm, &MoRef::new("VirtualMachine", "vm-71"));
        assert_eq!(
            body,
            "<CreateCollectorForTasks xmlns=\"urn:vim25\"><_this type=\"TaskManager\">TaskManager</_this>\
             <filter><entity><entity type=\"VirtualMachine\">vm-71</entity><recursion>self</recursion></entity></filter></CreateCollectorForTasks>"
        );
    }
}
