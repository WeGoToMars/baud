//! Connection statistics for a status bar: totals, how long the console has been connected,
//! and what kind of link it is. Rates are the status bar's to work out between two samples.

use std::time::{Duration, Instant};

use baud_core::ConsoleEndpoint;

/// What the console has done since connecting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConsoleStats {
    /// Bytes of console protocol received and sent.
    pub received: u64,
    pub sent: u64,
    pub frames: u64,
    /// Time since the server accepted the console, once it has.
    pub connected_for: Option<Duration>,
}

/// The console protocol, fixed when the console opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    VmwareMks,
    Vnc,
}

impl Protocol {
    pub(crate) fn of(endpoint: &ConsoleEndpoint) -> Protocol {
        match endpoint {
            ConsoleEndpoint::VmwareMks { .. } => Protocol::VmwareMks,
            ConsoleEndpoint::Vnc { .. } => Protocol::Vnc,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Protocol::VmwareMks => "VMware WebMKS",
            Protocol::Vnc => "VNC",
        }
    }
}

/// The totals, as the connection's task counts them.
#[derive(Debug, Default)]
pub(crate) struct Meter {
    pub connected_at: Option<Instant>,
    pub totals: ConsoleStats,
}

impl Meter {
    pub fn stats(&self, now: Instant) -> ConsoleStats {
        ConsoleStats {
            connected_for: self
                .connected_at
                .map(|at| now.saturating_duration_since(at)),
            ..self.totals
        }
    }
}
