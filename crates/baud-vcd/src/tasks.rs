//! The user's own tasks for the Activity list, from the query service.

use std::cmp::Reverse;
use std::time::SystemTime;

use baud_core::tuning::{VCD_FULL_ERRORS, VCD_PAGE};
use baud_core::{Result, TaskInfo, TaskState};
use futures::future::join_all;

use crate::model::TaskRecords;
use crate::{Inner, convert};

impl Inner {
    /// The tasks the user started, from any client, newest first, console tickets left out:
    /// every one not finished, and a page of those that ended at or after `since`. Two reads,
    /// so a long task stays listed on a busy day. A record has no links and only the first
    /// line of a failure, so each unfinished task is read for whether it may be cancelled, and
    /// the newest failed ones for their whole message, kept for the next time.
    pub(crate) async fn own_tasks(&self, since: SystemTime) -> Result<Vec<TaskInfo>> {
        let me = &self.info.principal.name;
        let read = async |ended| {
            let path = convert::own_tasks_path(me, ended, VCD_PAGE);
            self.client.get::<TaskRecords>(&path, "get tasks").await
        };
        // Ended first: a task that ended between the reads keeps its ended record.
        let (ended, unfinished) = futures::join!(read(Some(since)), read(None));
        let (ended, unfinished) = (ended?, unfinished?);
        let conn = self.info.conn;
        let mut tasks: Vec<TaskInfo> = (ended.record.iter().chain(&unfinished.record))
            .map(|r| convert::task_from_record(r, conn))
            .collect();
        tasks.sort_by_key(|t| Reverse(t.started_at));
        tasks.dedup_by(|a, b| a.r#ref == b.r#ref);
        let running = tasks.iter_mut().filter(|t| !t.state.is_terminal());
        join_all(running.map(|t| async move {
            if let Ok(now) = self.task(&t.r#ref.id).await {
                t.cancellable = now.cancellable;
            }
        }))
        .await;
        let mut unread = Vec::new();
        for t in tasks.iter_mut().filter(|t| t.state == TaskState::Failed) {
            match self.errors().get(&*t.r#ref.id) {
                Some(e) => t.error = Some(e.clone()),
                None => unread.push(t),
            }
        }
        let unread = unread.into_iter().take(VCD_FULL_ERRORS);
        join_all(unread.map(|t| async move {
            if let Ok(TaskInfo { error: Some(e), .. }) = self.task(&t.r#ref.id).await {
                self.errors().insert(t.r#ref.id.to_string(), e.clone());
                t.error = Some(e);
            }
        }))
        .await;
        Ok(tasks)
    }

    fn errors(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, baud_core::RemoteError>> {
        self.errors.lock().unwrap_or_else(|e| e.into_inner())
    }
}
