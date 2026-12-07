//! The user's own tasks for the Activity list: each online node's task log filtered to the
//! user and the last day, plus the change feed's running tasks.

use std::cmp::Reverse;
use std::time::{SystemTime, UNIX_EPOCH};

use baud_core::{Result, TaskInfo};

use crate::Inner;
use crate::convert;
use crate::model::{ClusterTask, NodeEntry};

impl Inner {
    /// The user's own tasks, newest first: those each online node logged since `since`
    /// (started then or later), and any older one the change feed last saw running. A task is
    /// the user's own under their password or any of their tokens. A token may stop only the
    /// tasks it started, a password login its tokens' too: PVE asks Sys.Modify on the node for
    /// anyone else's.
    pub(crate) async fn own_tasks(&self, since: SystemTime) -> Result<Vec<TaskInfo>> {
        let user = self.me.split('!').next().unwrap_or(&self.me);
        let since = since.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let nodes: Vec<NodeEntry> = self.client.get("nodes", "list nodes").await?;
        let online = nodes
            .iter()
            .filter(|n| n.status.as_deref() == Some("online"));
        let reads = online.map(|n| {
            let path = convert::own_tasks_path(&n.node, user, since);
            async move {
                self.client
                    .get::<Vec<ClusterTask>>(&path, "get tasks")
                    .await
            }
        });
        let mut found = Vec::new();
        for read in futures::future::join_all(reads).await {
            found.extend(read?);
        }
        let feed = self.feed_tasks.lock().unwrap_or_else(|e| e.into_inner());
        let running = feed.iter().filter(|t| t.status.is_none());
        let older: Vec<ClusterTask> = running
            .filter(|t| found.iter().all(|f| f.upid != t.upid))
            .cloned()
            .collect();
        drop(feed);
        let mine = |u: &str| u == user || u.strip_prefix(user).is_some_and(|t| t.starts_with('!'));
        let password = user == self.me;
        let mut tasks: Vec<TaskInfo> = (found.iter().chain(&older))
            .map(|t| self.name_task(convert::task_from_cluster(t, self.info.conn)))
            .filter(|t| !t.noise && t.user.as_deref().is_some_and(mine))
            .map(|mut t| {
                t.cancellable &= password || t.user.as_deref() == Some(self.me.as_str());
                t
            })
            .collect();
        tasks.sort_by_key(|t| Reverse(t.started_at));
        Ok(tasks)
    }
}
