//! The change feed: `WaitForUpdatesEx` on a private property collector over a view of every
//! VM, and `TaskManager.recentTask`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use baud_core::tuning::{
    VSPHERE_FEED_BACKOFF_MAX, VSPHERE_FEED_BACKOFF_MIN, VSPHERE_FEED_MIN_GAP, VSPHERE_FEED_SLACK,
    VSPHERE_FEED_WAIT,
};
use baud_core::{Change, ChangeHint, Error, ObjectKind, ObjectRef, Result, TaskState};
use futures::stream::BoxStream;

use crate::convert::{ObjectUpdate, UpdateKind, VmRecord};
use crate::vim::{MoRef, ObjSpec, PropSpec};
use crate::{Inner, convert, lock, vim};

/// A private property collector and VM view for one feed; destroyed when the feed is dropped.
struct Collector {
    inner: Arc<Inner>,
    pc: MoRef,
    view: MoRef,
    generation: u64,
}

impl Drop for Collector {
    fn drop(&mut self) {
        let (inner, pc, view) = (self.inner.clone(), self.pc.clone(), self.view.clone());
        if !inner.client.is_closed() {
            match tokio::runtime::Handle::try_current() {
                Ok(rt) => drop(rt.spawn(async move {
                    inner.destroy(vim::destroy_property_collector(&pc)).await;
                    inner.destroy(vim::destroy_view(&view)).await;
                })),
                Err(_) => tracing::warn!("could not schedule vSphere collector cleanup"),
            }
        }
    }
}

async fn create_collector(inner: &Arc<Inner>) -> Result<Collector> {
    let resp = inner
        .client
        .call(
            &vim::create_property_collector(&inner.sc.property_collector),
            "create collector",
        )
        .await?;
    let pc = resp
        .child("returnval")
        .and_then(convert::moref)
        .ok_or_else(|| Error::Protocol("no collector".into()))?;
    let view = match inner.create_view(&["VirtualMachine"]).await {
        Ok(v) => v,
        Err(e) => {
            inner.destroy(vim::destroy_property_collector(&pc)).await;
            return Err(e);
        }
    };
    let collector = Collector {
        inner: inner.clone(),
        pc,
        view,
        generation: inner.client.generation(),
    };
    // Two filters, not one spec with two object sets: vcsim then never reports VMs leaving.
    let vms = vim::filter_spec(
        &[PropSpec {
            kind: "VirtualMachine",
            paths: convert::LIST_PROPS,
        }],
        &[ObjSpec::View(&collector.view)],
    );
    inner
        .client
        .call(&vim::create_filter(&collector.pc, &vms), "create filter")
        .await?;
    if let Some(tm) = &inner.sc.task_manager {
        let tasks = vim::filter_spec(
            &[PropSpec {
                kind: "Task",
                paths: &["info"],
            }],
            &[ObjSpec::RecentTasks(tm)],
        );
        inner
            .client
            .call(&vim::create_filter(&collector.pc, &tasks), "create filter")
            .await?;
    }
    Ok(collector)
}

enum FeedState {
    Down {
        resync: bool,
    },
    // The baseline carries whether to report Resync once all its pages arrive.
    Up {
        collector: Collector,
        baseline: Option<bool>,
    },
}

struct Feed {
    inner: Arc<Inner>,
    state: FeedState,
    version: String,
    backoff: Duration,
    /// What the collector listed, forgotten with it: the next baseline starts from nothing.
    vms: HashMap<String, VmRecord>,
    /// Last reported `(state, progress)` per task, so repeats aren't re-sent.
    tasks: HashMap<String, (TaskState, Option<u8>)>,
}

impl Feed {
    /// `more`: the server truncated this reply, and the next one continues it.
    fn apply(&mut self, updates: Vec<ObjectUpdate<'_>>, more: bool) -> Vec<Change> {
        let conn = self.inner.conn();
        let mut out = Vec::new();
        for u in updates {
            let id = u.props.obj.value.clone();
            match (u.props.obj.kind.as_str(), u.kind) {
                ("VirtualMachine", UpdateKind::Leave) => {
                    self.vms.remove(&id);
                    lock(&self.inner.cache).remove(&id);
                    out.push(Change::Removed(ObjectRef::new(
                        conn,
                        ObjectKind::Vm,
                        id.as_str(),
                    )));
                }
                ("VirtualMachine", _) => {
                    let rec = self
                        .vms
                        .entry(id.clone())
                        .or_insert_with(|| VmRecord::new(&id));
                    let before = rec.clone();
                    rec.apply(&u.props.props);
                    if *rec != before {
                        let rec = rec.clone();
                        let s = self.inner.summary(&rec);
                        lock(&self.inner.cache).insert(id, rec);
                        out.push(Change::Upsert {
                            obj: s.r#ref.clone(),
                            hint: ChangeHint::Summary(Box::new(s)),
                        });
                    }
                }
                ("Task", UpdateKind::Leave) => {
                    self.tasks.remove(&id);
                    lock(&self.inner.feed_tasks).remove(&id);
                }
                ("Task", _) => {
                    let info = u
                        .props
                        .props
                        .iter()
                        .find(|(k, _)| *k == "info")
                        .and_then(|(_, v)| *v);
                    let Some(info) = info.and_then(|i| self.inner.convert_task(i)) else {
                        continue;
                    };
                    lock(&self.inner.feed_tasks).insert(id.clone(), info.clone());
                    let key = (info.state, info.progress);
                    if self.tasks.insert(id, key) != Some(key) {
                        out.push(Change::Task(info));
                    }
                }
                _ => {}
            }
        }
        if let FeedState::Up { baseline, .. } = &mut self.state
            && let Some(resync) = *baseline
        {
            // Everything "entered": not news. Say so only if events may have been missed.
            out.clear();
            // A large inventory's baseline comes in several replies (keeping each under the cap).
            if !more {
                *baseline = None;
                out.extend(resync.then_some(Change::Resync));
            }
        }
        out
    }

    async fn step(&mut self) -> Result<Vec<Change>> {
        if let FeedState::Down { resync } = self.state {
            match create_collector(&self.inner).await {
                Ok(c) => {
                    self.state = FeedState::Up {
                        collector: c,
                        baseline: Some(resync),
                    }
                }
                Err(e) => return self.failed(e).await,
            }
            self.version.clear();
        }
        let FeedState::Up { collector, .. } = &self.state else {
            unreachable!("made above");
        };
        if collector.generation != self.inner.client.generation() {
            // A re-login dropped it with the old session.
            self.lose();
            return Ok(Vec::new());
        }
        let wait = VSPHERE_FEED_WAIT.as_secs() as u32;
        let body = vim::wait_for_updates(&collector.pc, &self.version, wait);
        let timeout = VSPHERE_FEED_WAIT + VSPHERE_FEED_SLACK;
        let next_wait = tokio::time::Instant::now() + VSPHERE_FEED_MIN_GAP;
        let generation = collector.generation;
        match self
            .inner
            .client
            .call_with_timeout(&body, Some(timeout), "wait for updates")
            .await
        {
            Ok(_) if generation != self.inner.client.generation() => {
                self.lose();
                Ok(Vec::new())
            }
            Ok(resp) => {
                self.backoff = Duration::ZERO;
                match convert::update_set(&resp) {
                    Some((version, more, updates)) => {
                        self.version = version;
                        Ok(self.apply(updates, more))
                    }
                    // An empty wait normally takes VSPHERE_FEED_WAIT. Pace an early reply.
                    None => {
                        tokio::time::sleep_until(next_wait).await;
                        Ok(self.apply(Vec::new(), false))
                    }
                }
            }
            Err(e) => self.failed(e).await,
        }
    }

    fn lose(&mut self) {
        self.state = FeedState::Down { resync: true };
        self.vms.clear();
        lock(&self.inner.feed_tasks).clear();
    }

    async fn failed(&mut self, e: Error) -> Result<Vec<Change>> {
        if matches!(e, Error::Auth(_)) {
            return Err(e);
        }
        self.lose();
        self.backoff = (self.backoff * 2).clamp(VSPHERE_FEED_BACKOFF_MIN, VSPHERE_FEED_BACKOFF_MAX);
        tokio::time::sleep(self.backoff).await;
        Ok(Vec::new())
    }
}

/// Waits on a private collector. Rebuilding it reports `Resync` after the new baseline.
pub(super) fn feed(inner: Arc<Inner>) -> BoxStream<'static, Change> {
    let state = Feed {
        inner,
        state: FeedState::Down { resync: false },
        version: String::new(),
        backoff: Duration::ZERO,
        vms: HashMap::new(),
        tasks: HashMap::new(),
    };
    baud_core::polling_feed(
        Duration::ZERO,
        state,
        |feed| feed.inner.client.is_closed(),
        |feed| Box::pin(feed.step()),
    )
}
