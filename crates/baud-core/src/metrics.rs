//! Usage metrics: how hard a VM is working. Every platform reports in its own units (VCD and
//! vSphere in percent, KB and MHz, Proxmox as fractions and bytes); providers normalize to the
//! units on [`MetricKind`], so the UI draws them all the same way.
//!
//! Current values come from [`Metrics::current`]. Some platforms also keep history
//! ([`Metrics::history`]); where they don't, the engine graphs the current values it polls.

use std::time::{Duration, SystemTime};

use crate::error::{Error, Result};
use crate::ids::ObjectRef;

/// What a [`Metric`] measures, and so its unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MetricKind {
    /// Percent of the VM's CPUs in use, 0–100.
    Cpu,
    /// Percent of the VM's memory in use, 0–100.
    Memory,
    /// Bytes of disk the VM uses.
    DiskUsed,
    /// Bytes of disk provisioned for the VM.
    DiskProvisioned,
    /// Bytes per second read from disk.
    DiskRead,
    /// Bytes per second written to disk.
    DiskWrite,
    /// Bytes per second received.
    NetRx,
    /// Bytes per second sent.
    NetTx,
}

/// One current value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metric {
    pub kind: MetricKind,
    pub value: f64,
}

/// One value at a point in time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub at: SystemTime,
    pub value: f64,
}

/// A metric over time, oldest sample first. Times without data are left out.
#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    pub kind: MetricKind,
    /// The time between samples the platform keeps at this range.
    pub step: Duration,
    pub samples: Vec<Sample>,
}

/// How far back a history reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum UsageRange {
    #[default]
    Hour,
    Day,
}

impl UsageRange {
    pub const ALL: [UsageRange; 2] = [UsageRange::Hour, UsageRange::Day];

    pub fn span(self) -> Duration {
        match self {
            Self::Hour => Duration::from_secs(3600),
            Self::Day => Duration::from_secs(86_400),
        }
    }

    /// For a range picker: "1h", "24h".
    pub fn label(self) -> &'static str {
        match self {
            Self::Hour => "1h",
            Self::Day => "24h",
        }
    }
}

/// Reading a VM's usage.
#[async_trait::async_trait]
pub trait Metrics: Send + Sync {
    /// The ranges [`Metrics::history`] can answer; empty when the platform keeps no history.
    fn history_ranges(&self) -> &'static [UsageRange] {
        &[]
    }
    /// The VM's usage now. Usually only for a running VM; a stopped one may answer
    /// [`Error::InvalidState`] or nothing.
    async fn current(&self, vm: &ObjectRef) -> Result<Vec<Metric>>;
    /// The VM's usage over `range`, one series per metric the platform keeps. Empty when the
    /// platform has none for this VM (never ran, or its metrics store is off).
    async fn history(&self, vm: &ObjectRef, range: UsageRange) -> Result<Vec<Series>> {
        let _ = (vm, range);
        Err(Error::Unsupported {
            what: "usage history",
        })
    }
}

/// `kind`'s value in `metrics`, if there is one.
pub fn metric(metrics: &[Metric], kind: MetricKind) -> Option<f64> {
    metrics.iter().find(|m| m.kind == kind).map(|m| m.value)
}

/// `samples` averaged into `bins` equal slots over the `span` that ends at `end`, oldest
/// first; a slot without samples is `NaN` (a gap in a line chart).
pub fn bin(samples: &[Sample], end: SystemTime, span: Duration, bins: usize) -> Vec<f32> {
    let mut sum = vec![0.0f64; bins];
    let mut count = vec![0u32; bins];
    let width = span.as_secs_f64() / bins.max(1) as f64;
    for s in samples {
        let ago = match end.duration_since(s.at) {
            Ok(ago) => ago,
            // A sample a little in the future (clock skew) counts as now.
            Err(ahead) if ahead.duration() < Duration::from_secs(60) => Duration::ZERO,
            Err(_) => continue,
        };
        let back = (ago.as_secs_f64() / width) as usize;
        if back < bins && s.value.is_finite() {
            let i = bins - 1 - back;
            sum[i] += s.value;
            count[i] += 1;
        }
    }
    sum.iter()
        .zip(&count)
        .map(|(s, &n)| {
            if n == 0 {
                f32::NAN
            } else {
                (s / f64::from(n)) as f32
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(end: SystemTime, ago: u64) -> SystemTime {
        end - Duration::from_secs(ago)
    }

    #[test]
    fn bins_average_and_leave_gaps() {
        let end = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let samples = [
            Sample {
                at: at(end, 3599),
                value: 10.0,
            }, // oldest slot
            Sample {
                at: at(end, 3500),
                value: 20.0,
            }, // same slot
            Sample {
                at: at(end, 5000),
                value: 99.0,
            }, // before the span: dropped
            Sample {
                at: at(end, 10),
                value: 50.0,
            }, // newest slot
            Sample {
                at: end + Duration::from_secs(5),
                value: 70.0,
            }, // skew: counts as now
            Sample {
                at: end + Duration::from_secs(5),
                value: f64::NAN,
            }, // skew, and no value: skipped like any other
        ];
        let b = bin(&samples, end, UsageRange::Hour.span(), 6);
        assert_eq!(b.len(), 6);
        assert_eq!(b[0], 15.0);
        assert!(b[1..5].iter().all(|v| v.is_nan()));
        assert_eq!(b[5], 60.0);
    }
}
