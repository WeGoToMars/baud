//! VM usage metrics (API 39.1, checked against a 10.x site).
//!
//! - Current: `GET /api/vApp/vm-<uuid>/metrics/current` → `{"metric": [{name, unit, value}]}`.
//!   Only for a running VM: the VM offers the `metrics` link then, and a stopped one answers
//!   409 ("invalid state to collect metrics"). Names and units seen: `cpu.usage.average` and
//!   `cpu.usage.maximum` (`PERCENT`), `cpu.usagemhz.average` (`MEGAHERTZ`), `mem.usage.average`
//!   (`PERCENT`), `disk.read.average` / `disk.write.average` (`KILOBYTES_PER_SECOND`), and
//!   `disk.used.latest.N` / `disk.provisioned.latest.N` (`KILOBYTE`). The `.N` entries are
//!   nearly equal readings of the whole VM, not one per disk (two or three of them on VMs with
//!   one disk), so the last one is taken. No network metrics are reported.
//! - History isn't read. `POST …/metrics/historic` needs the site's metrics database, and no
//!   site at hand has one to check the reply against (the lab answers `metricSeries: []`). The
//!   app shows the current values it polls as bars instead.

use baud_core::{Metric, MetricKind, Metrics, ObjectRef, Result};
use serde::Deserialize;

use crate::VcdProvider;

#[derive(Debug, Deserialize)]
struct CurrentUsage {
    #[serde(default)]
    metric: Vec<RawMetric>,
}

#[derive(Debug, Deserialize)]
struct RawMetric {
    name: String,
    #[serde(default)]
    unit: Option<String>,
    value: Option<f64>,
}

/// What a VCD metric name measures; `None` for the ones the app doesn't use.
fn kind(name: &str) -> Option<MetricKind> {
    let base = name
        .trim_end_matches(|c: char| c.is_ascii_digit())
        .trim_end_matches('.');
    Some(match base {
        "cpu.usage.average" => MetricKind::Cpu,
        "mem.usage.average" => MetricKind::Memory,
        "disk.used.latest" => MetricKind::DiskUsed,
        "disk.provisioned.latest" => MetricKind::DiskProvisioned,
        "disk.read.average" => MetricKind::DiskRead,
        "disk.write.average" => MetricKind::DiskWrite,
        _ => return None,
    })
}

/// The factor to the units on [`MetricKind`]: percent, bytes, bytes per second.
fn scale(unit: Option<&str>) -> f64 {
    match unit.unwrap_or("") {
        "KILOBYTE" | "KILOBYTES_PER_SECOND" => 1024.0,
        "MEGABYTE" | "MEGABYTES_PER_SECOND" => 1024.0 * 1024.0,
        "GIGABYTE" => 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    }
}

/// The `.N` index of a `disk.*.latest.N` name; 0 for names without one.
fn index(name: &str) -> u32 {
    name.rsplit_once('.')
        .and_then(|(_, n)| n.parse().ok())
        .unwrap_or(0)
}

fn current_from(reply: CurrentUsage) -> Vec<Metric> {
    // Per kind, the reading with the highest `.N`.
    let mut best: Vec<(MetricKind, u32, f64)> = Vec::new();
    for m in reply.metric {
        let (Some(kind), Some(v)) = (kind(&m.name), m.value) else {
            continue;
        };
        let value = v * scale(m.unit.as_deref());
        let n = index(&m.name);
        match best.iter_mut().find(|b| b.0 == kind) {
            Some(b) if n >= b.1 => *b = (kind, n, value),
            Some(_) => {}
            None => best.push((kind, n, value)),
        }
    }
    best.into_iter()
        .map(|(kind, _, value)| Metric { kind, value })
        .collect()
}

#[async_trait::async_trait]
impl Metrics for VcdProvider {
    async fn current(&self, vm: &ObjectRef) -> Result<Vec<Metric>> {
        let path = format!("{}/metrics/current", self.inner.vm_path(vm)?);
        let reply: CurrentUsage = self.inner.client.get(&path, "get usage").await?;
        Ok(current_from(reply))
    }
}
