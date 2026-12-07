//! The demo provider's usage: smooth made-up CPU and memory curves per VM, a minute apart for
//! the last hour and half an hour apart for the last day, as Proxmox keeps them. Stopped VMs
//! have no current values. Tests can count calls and make every call fail.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use super::MockProvider;
use crate::error::{Error, Result};
use crate::ids::ObjectRef;
use crate::metrics::{Metric, MetricKind, Metrics, Sample, Series, UsageRange};
use crate::vm::{PowerState, VmSummary};

#[derive(Default)]
pub(super) struct Knobs {
    current: AtomicU32,
    history: AtomicU32,
    fail: AtomicBool,
}

impl MockProvider {
    /// How many times [`Metrics::current`] and [`Metrics::history`] were called.
    pub fn metrics_calls(&self) -> (u32, u32) {
        (
            self.metrics.current.load(Ordering::Relaxed),
            self.metrics.history.load(Ordering::Relaxed),
        )
    }

    /// Makes every metrics call fail (`true`) or work again.
    pub fn fail_metrics(&self, fail: bool) {
        self.metrics.fail.store(fail, Ordering::Relaxed);
    }

    fn metrics_vm(&self, vm: &ObjectRef) -> Result<VmSummary> {
        if self.metrics.fail.load(Ordering::Relaxed) {
            return Err(Error::Network("the demo's metrics are switched off".into()));
        }
        self.find(vm)
    }
}

fn seed(vm: &ObjectRef) -> f64 {
    let h = vm
        .id
        .as_str()
        .bytes()
        .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
    f64::from(h % 1000) / 1000.0
}

/// CPU and memory percent at `t`: slow waves plus a faster wobble, different per VM.
fn curve(vm: &ObjectRef, t: SystemTime) -> (f64, f64) {
    let s = seed(vm);
    let x = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let cpu = 18.0
        + 30.0 * s
        + 12.0 * (x / 900.0 + s * 6.0).sin()
        + 5.0 * (x / 97.0 + s * 17.0).sin().powi(3);
    let mem = 35.0 + 25.0 * s + 4.0 * (x / 2400.0 + s * 3.0).sin() + 0.8 * (x / 140.0).sin();
    (cpu.clamp(0.5, 100.0), mem.clamp(1.0, 100.0))
}

#[async_trait::async_trait]
impl Metrics for MockProvider {
    fn history_ranges(&self) -> &'static [UsageRange] {
        &UsageRange::ALL
    }

    async fn current(&self, vm: &ObjectRef) -> Result<Vec<Metric>> {
        self.reply(
            super::Call::MetricsCurrent,
            Some(vm),
            || -> Result<Vec<Metric>> {
                self.metrics.current.fetch_add(1, Ordering::Relaxed);
                let summary = self.metrics_vm(vm)?;
                if summary.power != PowerState::On {
                    return Err(Error::InvalidState {
                        message: "the VM isn't running".into(),
                        ctx: Self::ctx("metrics"),
                    });
                }
                let (cpu, mem) = curve(vm, SystemTime::now());
                let size = summary.storage_bytes.unwrap_or(64 << 30) as f64;
                Ok(vec![
                    Metric {
                        kind: MetricKind::Cpu,
                        value: cpu,
                    },
                    Metric {
                        kind: MetricKind::Memory,
                        value: mem,
                    },
                    Metric {
                        kind: MetricKind::DiskUsed,
                        value: (size * (0.3 + 0.5 * seed(vm))).round(),
                    },
                    Metric {
                        kind: MetricKind::DiskProvisioned,
                        value: size,
                    },
                ])
            },
        )
        .await
    }

    async fn history(&self, vm: &ObjectRef, range: UsageRange) -> Result<Vec<Series>> {
        self.reply(
            super::Call::MetricsHistory,
            Some(vm),
            || -> Result<Vec<Series>> {
                self.metrics.history.fetch_add(1, Ordering::Relaxed);
                if self.metrics_vm(vm)?.power != PowerState::On {
                    return Ok(Vec::new());
                }
                let step = match range {
                    UsageRange::Hour => Duration::from_secs(60),
                    UsageRange::Day => Duration::from_secs(1800),
                };
                let n = (range.span().as_secs() / step.as_secs()) as u32;
                let now = SystemTime::now();
                let times: Vec<SystemTime> = (0..n).rev().map(|i| now - step * (i + 1)).collect();
                let series = |kind, pick: fn((f64, f64)) -> f64| Series {
                    kind,
                    step,
                    samples: times
                        .iter()
                        .map(|&at| Sample {
                            at,
                            value: pick(curve(vm, at)),
                        })
                        .collect(),
                };
                Ok(vec![
                    series(MetricKind::Cpu, |c| c.0),
                    series(MetricKind::Memory, |c| c.1),
                ])
            },
        )
        .await
    }
}
