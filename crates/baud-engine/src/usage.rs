//! Usage metrics for the inspector's Usage section. The UI names one VM to watch
//! (`Command::WatchUsage`) while the section is open; the engine then keeps
//! `AppState::usage(vm)` fresh: the platform's history for the chosen range, when it keeps one,
//! and the current values every [`USAGE_POLL`] while the VM runs, appended to that history so a
//! platform without history still gets a graph. Watching another VM, or nothing, ends the
//! previous watch and stops its task.
//!
//! The task sleeps until its next read is due ([`UsageView::next`]), so each VM has at most one
//! request on its way. Failures back off ([`backoff`]) up to five minutes.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use baud_core::tuning::USAGE_POLL;
use baud_core::{Error, Metric, MetricKind, ObjectRef, PowerState, Sample, Series, UsageRange};

use crate::Shared;
use crate::connection::Session;
use crate::vm::{Facet, Slot, Ticket};

/// The kinds kept over time; the rest are only shown as current values.
const GRAPHED: [MetricKind; 2] = [MetricKind::Cpu, MetricKind::Memory];

/// What the engine knows about one VM's usage.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageView {
    /// The range `series` covers.
    pub range: UsageRange,
    /// The last current values, from while the VM ran.
    pub current: Vec<Metric>,
    pub current_at: Option<SystemTime>,
    /// CPU and memory over `range`, oldest first: the platform's history, then the values
    /// polled since.
    pub series: Vec<Series>,
    /// The platform's history answered with data for this VM, so other ranges are worth
    /// offering.
    pub history: bool,
    /// Why the last request failed, until one succeeds.
    pub error: Option<String>,
    /// While watched, when the watch next reads (or looks at a stopped VM again). Nothing is
    /// asked before then, however often the UI asks.
    pub next: Option<Instant>,
}

impl UsageView {
    /// `kind` over the range, if any samples were kept.
    pub fn series(&self, kind: MetricKind) -> Option<&Series> {
        self.series
            .iter()
            .find(|s| s.kind == kind && !s.samples.is_empty())
    }
}

/// The VM whose usage is kept fresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageWatch {
    pub vm: ObjectRef,
    pub range: UsageRange,
    /// The VM record watched; the watch ends with it.
    pub(crate) record: u64,
}

/// The wait after `failures` failures in a row: 30 s, 1, 2, 4 minutes, then 5.
pub fn backoff(failures: u32) -> Duration {
    Duration::from_secs((15u64 << failures.min(5)).min(300))
}

/// How often the platform's history is reread while watched: about one of its steps.
fn history_refresh(range: UsageRange) -> Duration {
    match range {
        UsageRange::Hour => Duration::from_secs(300),
        UsageRange::Day => Duration::from_secs(1800),
    }
}

/// Starts watching `target` (or stops watching, for `None`). Asking for what's already watched
/// does nothing, so a view may ask on every frame.
pub(crate) fn watch(shared: &Arc<Shared>, target: Option<(ObjectRef, UsageRange)>) {
    let target = target.and_then(|(vm, range)| {
        let session = shared.session(vm.conn).filter(|p| p.metrics().is_some())?;
        Some((vm, range, session))
    });
    let current = shared.state().usage_watch.clone();
    if current.as_ref().map(|w| (&w.vm, w.range)) == target.as_ref().map(|(vm, r, _)| (vm, *r)) {
        return;
    }
    let Some((vm, range, session)) = target else {
        return shared.update(|s| s.usage_watch = None);
    };
    let mut watch = None;
    shared.update_live(&session, |s, live| {
        // A VM the engine doesn't know: nothing to watch.
        s.usage_watch = live.record_mut(&vm).map(|record| {
            let view = record.view_mut().usage.get_or_insert_default();
            if view.range != range {
                // An empty answer isn't kept: the new range's read is still to come.
                let current = std::mem::take(&mut view.current);
                let current_at = view.current_at.filter(|_| !current.is_empty());
                *view = UsageView {
                    range,
                    current,
                    current_at,
                    ..Default::default()
                };
            }
            // A reply to the previous watch changes nothing once it lands.
            record.drop_read(Facet::Usage);
            UsageWatch {
                vm: vm.clone(),
                range,
                record: record.id,
            }
        });
        watch.clone_from(&s.usage_watch);
        true
    });
    let Some(watch) = watch else { return };
    let (sh, s, w) = (shared.clone(), session.clone(), watch.clone());
    let (work, task) = futures::future::abortable(async move { run(&sh, &s, w).await });
    shared.spawn_for(&session, async move { _ = work.await });
    // The publish that set another watch since stopped the task it replaced; this one is
    // stopped the same way, or now if it was replaced already.
    let mut core = shared.core();
    if core.app.usage_watch.as_ref() != Some(&watch) {
        task.abort();
    } else if let Some((_, old)) = core.usage_task.replace((watch, task)) {
        old.abort();
    }
}

/// Keeps the watched VM's usage fresh: reads what's due, shows when it reads next and sleeps
/// until then. The watch ending stops it.
async fn run(shared: &Arc<Shared>, session: &Session, watch: UsageWatch) {
    let Some(metrics) = session.metrics() else {
        return;
    };
    let (vm, range) = (&watch.vm, watch.range);
    let now = Instant::now();
    let mut next_history = metrics.history_ranges().contains(&range).then_some(now);
    let mut next_current = now;
    let mut failures = 0u32;
    loop {
        // Gone with its record: the publish that dropped it ended the watch.
        let Some(power) = shared.power_of(vm) else {
            return;
        };
        if next_history.is_some_and(|t| Instant::now() >= t) {
            let Some(ticket) = begin(shared, session, &watch) else {
                return;
            };
            let result = crate::caught(metrics.history(vm, range))
                .await
                .and_then(|r| r);
            next_history = match &result {
                // None kept for this VM (or the site keeps none): don't ask again this watch.
                Ok(series) if series.iter().all(|s| s.samples.is_empty()) => None,
                Ok(_) => Some(Instant::now() + history_refresh(range)),
                Err(Error::Unsupported { .. }) => None,
                Err(_) => {
                    failures += 1;
                    Some(Instant::now() + backoff(failures))
                }
            };
            apply(ticket, |v| match result {
                Ok(series) => {
                    v.history |= series.iter().any(|s| !s.samples.is_empty());
                    merge_history(v, series);
                    v.error = None;
                }
                Err(Error::Unsupported { .. }) => {}
                Err(e) => v.error = Some(e.user_message()),
            });
        }
        // A stopped VM has no current values; it's looked at again a poll later.
        if Instant::now() >= next_current && power != PowerState::On {
            next_current = Instant::now() + USAGE_POLL;
        } else if Instant::now() >= next_current {
            let Some(ticket) = begin(shared, session, &watch) else {
                return;
            };
            let result = crate::caught(metrics.current(vm)).await.and_then(|r| r);
            failures = if result.is_ok() { 0 } else { failures + 1 };
            next_current = Instant::now()
                + if failures == 0 {
                    USAGE_POLL
                } else {
                    backoff(failures)
                };
            apply(ticket, |v| match result {
                Ok(m) => {
                    let at = SystemTime::now();
                    append(v, &m, at);
                    v.current = m;
                    v.current_at = Some(at);
                    v.error = None;
                }
                Err(e) => v.error = Some(e.user_message()),
            });
        }
        let next = next_history.map_or(next_current, |t| t.min(next_current));
        let shown = shared.update_live(session, |s, live| {
            let ours = s.usage_watch.as_ref() == Some(&watch);
            let view = live.record_mut(vm).filter(|_| ours);
            view.map(|r| r.view_mut().usage.get_or_insert_default().next = Some(next))
                .is_some()
        });
        if !shown {
            return;
        }
        tokio::time::sleep_until(next.into()).await;
    }
}

/// Starts a usage request for the watched VM while `watch` is still the watch (checked in the
/// same transition), superseding one made for an earlier watch.
fn begin(shared: &Arc<Shared>, session: &Session, watch: &UsageWatch) -> Option<Ticket> {
    let mut id = None;
    shared.update_live(session, |s, live| {
        let ours = s.usage_watch.as_ref() == Some(watch);
        id = live.start_read(&watch.vm, Facet::Usage, |_| ours);
        id.is_some()
    });
    let slot = Slot::Read(Facet::Usage);
    Some(Ticket::new(shared, session, &watch.vm, slot, id?))
}

/// Ends the request and applies `f`. Nothing is written unless the session, the VM's record
/// and the request are all still the ones it was made for.
fn apply(ticket: Ticket, f: impl FnOnce(&mut UsageView)) {
    ticket.finish(|_, r| f(r.view_mut().usage.get_or_insert_default()));
}

/// Takes the platform's history for the graphed kinds, keeping values polled since its last
/// sample.
fn merge_history(v: &mut UsageView, history: Vec<Series>) {
    for kind in GRAPHED {
        let Some(new) = history
            .iter()
            .find(|s| s.kind == kind && !s.samples.is_empty())
        else {
            continue;
        };
        let last = new.samples.last().map(|s| s.at);
        let mut samples = new.samples.clone();
        if let Some(old) = v.series.iter().find(|s| s.kind == kind) {
            samples.extend(old.samples.iter().filter(|s| Some(s.at) > last).copied());
        }
        let series = Series {
            kind,
            step: new.step,
            samples,
        };
        match v.series.iter_mut().find(|s| s.kind == kind) {
            Some(s) => *s = series,
            None => v.series.push(series),
        }
    }
    trim(v, SystemTime::now());
}

/// Adds polled values to the graphed series. Within one step of the last sample the newest
/// value replaces it, so a 30-minute day series doesn't fill with 20-second points.
fn append(v: &mut UsageView, metrics: &[Metric], at: SystemTime) {
    for kind in GRAPHED {
        let Some(value) = baud_core::metric(metrics, kind) else {
            continue;
        };
        let sample = Sample { at, value };
        match v.series.iter_mut().find(|s| s.kind == kind) {
            Some(s) => {
                let close = s.samples.last().is_some_and(|l| {
                    at.duration_since(l.at)
                        .is_ok_and(|d| d < s.step.mul_f32(0.9))
                });
                // A replaced sample keeps its slot's time when it came from the platform.
                if close && s.step > USAGE_POLL {
                    if let Some(l) = s.samples.last_mut() {
                        l.value = value;
                    }
                } else {
                    s.samples.push(sample);
                }
            }
            None => v.series.push(Series {
                kind,
                step: USAGE_POLL,
                samples: vec![sample],
            }),
        }
    }
    trim(v, at);
}

/// Drops samples older than the range.
fn trim(v: &mut UsageView, now: SystemTime) {
    let span = v.range.span();
    for s in &mut v.series {
        s.samples
            .retain(|x| now.duration_since(x.at).map_or(true, |d| d <= span));
    }
}

#[cfg(test)]
mod tests {

    use baud_core::UsageRange;

    use super::*;

    #[test]
    fn polled_values_follow_the_history() {
        let now = SystemTime::now();
        let mut v = UsageView {
            range: UsageRange::Day,
            ..Default::default()
        };
        let step = Duration::from_secs(1800);
        let old = |ago: u64, value| Sample {
            at: now - Duration::from_secs(ago),
            value,
        };
        merge_history(
            &mut v,
            vec![Series {
                kind: MetricKind::Cpu,
                step,
                samples: vec![old(90_000, 1.0), old(3600, 2.0), old(600, 3.0)],
            }],
        );
        assert_eq!(
            v.series(MetricKind::Cpu).unwrap().samples.len(),
            2,
            "older than a day is dropped"
        );
        // Within a step of the last sample, the polled value replaces it.
        append(
            &mut v,
            &[Metric {
                kind: MetricKind::Cpu,
                value: 9.0,
            }],
            now,
        );
        let cpu = v.series(MetricKind::Cpu).unwrap();
        assert_eq!(
            cpu.samples.iter().map(|s| s.value).collect::<Vec<_>>(),
            [2.0, 9.0]
        );
        // A fresh history keeps polled values newer than its own.
        append(
            &mut v,
            &[Metric {
                kind: MetricKind::Cpu,
                value: 4.0,
            }],
            now + step,
        );
        merge_history(
            &mut v,
            vec![Series {
                kind: MetricKind::Cpu,
                step,
                samples: vec![old(600, 3.5)],
            }],
        );
        assert_eq!(
            v.series(MetricKind::Cpu)
                .unwrap()
                .samples
                .iter()
                .map(|s| s.value)
                .collect::<Vec<_>>(),
            [3.5, 4.0]
        );
    }
}
