//! VM usage from `summary.quickStats`, current values only.
//!
//! One `RetrievePropertiesEx` of the VM: `summary.quickStats.overallCpuUsage` (MHz) over
//! `runtime.maxCpuUsage` (MHz, the VM's CPUs at the host's clock) for CPU,
//! `summary.quickStats.guestMemoryUsage` (MB the guest is actively using) over
//! `summary.config.memorySizeMB` for memory, and `summary.storage.committed` /
//! `committed + uncommitted` (bytes) for disk. quickStats are what the vSphere Client's summary
//! tab shows, refreshed by the host about every 20 seconds.
//!
//! History would need the PerformanceManager (`QueryPerf` on counter ids looked up per server,
//! 20-second realtime samples for the last hour). That's left out to keep this simple: the
//! engine graphs the quickStats it polls. The fixture is shaped after vcsim's replies; no
//! vSphere lab was at hand to capture one.

use baud_core::{Metric, MetricKind, Metrics, ObjectRef, Result};

use crate::VsphereProvider;
use crate::convert;
use crate::vim::{self, ObjSpec, PropSpec};
use crate::xml::Node;

const PROPS: &[&str] = &[
    "summary.quickStats.overallCpuUsage",
    "runtime.maxCpuUsage",
    "summary.quickStats.guestMemoryUsage",
    "summary.config.memorySizeMB",
    "summary.storage.committed",
    "summary.storage.uncommitted",
];

fn usage_from(resp: &Node) -> Vec<Metric> {
    let (objs, _) = convert::retrieve_result(resp);
    let Some(o) = objs.first() else {
        return Vec::new();
    };
    let num = |name: &str| -> Option<f64> {
        o.props
            .iter()
            .find(|(p, _)| *p == name)
            .and_then(|(_, v)| v.as_ref()?.text.trim().parse().ok())
    };
    let ratio = |part: Option<f64>, whole: Option<f64>| match (part, whole) {
        (Some(p), Some(w)) if w > 0.0 => Some((p / w * 100.0).clamp(0.0, 100.0)),
        _ => None,
    };
    let committed = num("summary.storage.committed");
    let provisioned = committed.map(|c| c + num("summary.storage.uncommitted").unwrap_or(0.0));
    [
        (
            MetricKind::Cpu,
            ratio(
                num("summary.quickStats.overallCpuUsage"),
                num("runtime.maxCpuUsage"),
            ),
        ),
        (
            MetricKind::Memory,
            ratio(
                num("summary.quickStats.guestMemoryUsage"),
                num("summary.config.memorySizeMB"),
            ),
        ),
        (MetricKind::DiskUsed, committed),
        (
            MetricKind::DiskProvisioned,
            provisioned.filter(|p| *p > 0.0),
        ),
    ]
    .into_iter()
    .filter_map(|(kind, value)| {
        Some(Metric {
            kind,
            value: value?,
        })
    })
    .collect()
}

#[async_trait::async_trait]
impl Metrics for VsphereProvider {
    async fn current(&self, vm: &ObjectRef) -> Result<Vec<Metric>> {
        let m = crate::vm_moref(vm)?;
        let spec = vim::filter_spec(
            &[PropSpec {
                kind: "VirtualMachine",
                paths: PROPS,
            }],
            &[ObjSpec::One(&m)],
        );
        let resp = self.inner.retrieve(&spec, None, "get usage").await?;
        Ok(usage_from(&resp))
    }
}
