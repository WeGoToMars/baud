//! Guest usage (checked on the PVE 8 lab node).
//!
//! - Current: `GET /nodes/{node}/{qemu|lxc}/{vmid}/status/current`: `cpu` is the share of the
//!   guest's CPUs in use (0–1, as the web UI's "CPU usage" shows ×100), `mem` / `maxmem` and
//!   `disk` / `maxdisk` are bytes. QEMU guests always report `disk: 0` (PVE can't see inside
//!   the guest's file systems), so only containers have a used-disk value. `netin`, `netout`,
//!   `diskread` and `diskwrite` there are totals since start, not rates, so they're left out.
//! - History: `GET …/rrddata?timeframe=hour|day&cf=AVERAGE`: 70 points, a minute apart for
//!   the hour and half an hour apart for the day, oldest first. Points before the guest last
//!   ran carry only `time` (and sometimes `maxmem`/`maxdisk`); they're skipped. `netin`,
//!   `netout`, `diskread` and `diskwrite` are bytes per second.

use std::time::{Duration, SystemTime};

use baud_core::{Metric, MetricKind, Metrics, ObjectRef, Result, Sample, Series, UsageRange};
use serde::Deserialize;

use crate::ProxmoxProvider;
use crate::node::on_node;

/// The usage fields of `status/current`.
#[derive(Debug, Deserialize)]
struct StatusUsage {
    cpu: Option<f64>,
    mem: Option<f64>,
    maxmem: Option<f64>,
    disk: Option<f64>,
    maxdisk: Option<f64>,
}

/// One `rrddata` point.
#[derive(Debug, Deserialize)]
struct RrdPoint {
    time: u64,
    cpu: Option<f64>,
    mem: Option<f64>,
    maxmem: Option<f64>,
    netin: Option<f64>,
    netout: Option<f64>,
    diskread: Option<f64>,
    diskwrite: Option<f64>,
}

fn percent(part: Option<f64>, whole: Option<f64>) -> Option<f64> {
    match (part, whole) {
        (Some(p), Some(w)) if w > 0.0 => Some((p / w * 100.0).clamp(0.0, 100.0)),
        _ => None,
    }
}

fn current_from(s: &StatusUsage) -> Vec<Metric> {
    let mut out = Vec::new();
    let mut push = |kind, value: Option<f64>| {
        if let Some(value) = value.filter(|v| v.is_finite()) {
            out.push(Metric { kind, value });
        }
    };
    push(
        MetricKind::Cpu,
        s.cpu.map(|c| (c * 100.0).clamp(0.0, 100.0)),
    );
    push(MetricKind::Memory, percent(s.mem, s.maxmem));
    push(MetricKind::DiskUsed, s.disk.filter(|d| *d > 0.0));
    push(MetricKind::DiskProvisioned, s.maxdisk.filter(|d| *d > 0.0));
    out
}

/// Reads one metric from a point.
type Pick = fn(&RrdPoint) -> Option<f64>;

fn history_from(points: &[RrdPoint], range: UsageRange) -> Vec<Series> {
    let step = match range {
        UsageRange::Hour => Duration::from_secs(60),
        UsageRange::Day => Duration::from_secs(1800),
    };
    let pick: [(MetricKind, Pick); 6] = [
        (MetricKind::Cpu, |p| {
            p.cpu.map(|c| (c * 100.0).clamp(0.0, 100.0))
        }),
        (MetricKind::Memory, |p| percent(p.mem, p.maxmem)),
        (MetricKind::NetRx, |p| p.netin),
        (MetricKind::NetTx, |p| p.netout),
        (MetricKind::DiskRead, |p| p.diskread),
        (MetricKind::DiskWrite, |p| p.diskwrite),
    ];
    pick.iter()
        .map(|(kind, f)| Series {
            kind: *kind,
            step,
            samples: points
                .iter()
                // Points from before the guest ran have no CPU reading.
                .filter(|p| p.cpu.is_some())
                .filter_map(|p| {
                    let value = f(p).filter(|v| v.is_finite())?;
                    Some(Sample {
                        at: SystemTime::UNIX_EPOCH + Duration::from_secs(p.time),
                        value,
                    })
                })
                .collect(),
        })
        .filter(|s| !s.samples.is_empty())
        .collect()
}

#[async_trait::async_trait]
impl Metrics for ProxmoxProvider {
    fn history_ranges(&self) -> &'static [UsageRange] {
        &UsageRange::ALL
    }

    async fn current(&self, vm: &ObjectRef) -> Result<Vec<Metric>> {
        on_node(&self.inner, vm, |at| async move {
            let s: StatusUsage = self
                .inner
                .client
                .get(&format!("{}/status/current", at.path()), "get usage")
                .await?;
            Ok(current_from(&s))
        })
        .await
    }

    async fn history(&self, vm: &ObjectRef, range: UsageRange) -> Result<Vec<Series>> {
        on_node(&self.inner, vm, |at| async move {
            let timeframe = match range {
                UsageRange::Hour => "hour",
                UsageRange::Day => "day",
            };
            let path = format!("{}/rrddata?timeframe={timeframe}&cf=AVERAGE", at.path());
            let points: Vec<RrdPoint> = self.inner.client.get(&path, "get usage history").await?;
            Ok(history_from(&points, range))
        })
        .await
    }
}
