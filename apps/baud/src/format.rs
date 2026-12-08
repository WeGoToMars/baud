//! Plain-text formatting for the views.

use std::time::{SystemTime, UNIX_EPOCH};

use baud_core::tuning::LEASE_NOTICE;
use baud_core::{VmSummary, gib_label, size_label, span_label};
use rune::LocalTime;
use rune_kit::DateValue;

/// CPUs and memory: one machine's, or the sum of several machines' (of those they report).
pub fn hardware<'a>(vms: impl IntoIterator<Item = &'a VmSummary>) -> String {
    let (mut cpus, mut mem) = (None::<u32>, None::<u64>);
    for vm in vms {
        if let Some(c) = vm.cpus {
            *cpus.get_or_insert(0) += c;
        }
        if let Some(m) = vm.memory_mib {
            *mem.get_or_insert(0) += m;
        }
    }
    let cpus = cpus.map(|c| format!("{c} vCPU"));
    let mem = mem.map(gib_label);
    [cpus, mem]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

pub fn ips(vm: &VmSummary) -> String {
    match vm.ips.as_slice() {
        [] => "—".into(),
        [one] => one.to_string(),
        [first, rest @ ..] => format!("{first} +{}", rest.len()),
    }
}

pub fn until(at: SystemTime, now: SystemTime) -> String {
    at.duration_since(now)
        .map_or_else(|_| "expired".into(), span_label)
}

/// "Just now", "12 min ago", "5 h ago", "3 d ago", then the date.
pub fn ago(at: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(at).map_or(0, |d| d.as_secs());
    match secs {
        0..60 => "Just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        86_400..2_592_000 => format!("{} d ago", secs / 86_400),
        _ => date(local(at), local(now)),
    }
}

/// `at` on the user's clock.
pub fn local(at: SystemTime) -> LocalTime {
    let ms = match at.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    };
    LocalTime::at(ms)
}

/// "Dec 2", with the year when it isn't `now`'s: "Dec 2, 2025".
fn date(at: LocalTime, now: LocalTime) -> String {
    let month = DateValue::month_short_name(at.month as u8);
    if at.year == now.year {
        format!("{month} {}", at.day)
    } else {
        format!("{month} {}, {:04}", at.day, at.year)
    }
}

/// A transfer's line under its name: "Uploading 42% · 31 MB/s · 2 min left", "Done", the
/// reason it failed.
pub fn transfer(t: &baud_engine::Transfer) -> String {
    use baud_engine::TransferState;
    match &t.state {
        TransferState::Cancelling => "Cancelling…".into(),
        TransferState::Cancelled => "Cancelled".into(),
        TransferState::Done(_) => "Done".into(),
        TransferState::Failed(why) => why.clone(),
        TransferState::Running => {
            let Some(step) = t.step else {
                return "Starting…".into();
            };
            let mut parts = vec![step.phase.label().to_owned()];
            if let Some(f) = t.fraction() {
                parts[0] = format!("{} {}%", parts[0], (f * 100.0).floor() as u32);
            }
            if let Some(rate) = t.rate.filter(|r| *r >= 1.0) {
                parts.push(format!("{}/s", size_label(rate as u64)));
            }
            if let Some(eta) = t.eta() {
                parts.push(format!("{} left", span_label(eta)));
            }
            parts.join(" · ")
        }
    }
}

/// How near a lease's end is: under a day left warns, and run out is an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Urgency {
    Later,
    Soon,
    Over,
}

pub fn urgency(at: SystemTime, now: SystemTime) -> Urgency {
    match at.duration_since(now) {
        Ok(left) if left.is_zero() => Urgency::Over,
        Ok(left) if left < LEASE_NOTICE => Urgency::Soon,
        Ok(_) => Urgency::Later,
        Err(_) => Urgency::Over,
    }
}

/// A lease's end on the user's clock, and how far off: "12 Dec 14:00 (in 3 days)"; under a
/// day, "(in 5 h 20 min)"; once past, "(2 days ago)".
pub fn lease_end(at: SystemTime, now: SystemTime) -> String {
    format!(
        "{} ({})",
        day_time(local(at), local(now)),
        relative(at, now)
    )
}

/// "12 Dec 14:00", with the year when it isn't `now`'s: "12 Dec 2027 14:00".
pub fn day_time(at: LocalTime, now: LocalTime) -> String {
    let month = DateValue::month_short_name(at.month as u8);
    let year = if at.year == now.year {
        String::new()
    } else {
        format!(" {}", at.year)
    };
    format!("{} {month}{year} {:02}:{:02}", at.day, at.hour, at.minute)
}

/// "in 3 days", "in 5 h 20 min", "2 days ago". At its end a lease has run out: "0 s ago".
pub fn relative(at: SystemTime, now: SystemTime) -> String {
    let (span, past) = match now.duration_since(at) {
        Ok(ago) => (ago, true),
        Err(e) => (e.duration(), false),
    };
    let words = match span.as_secs() / 86_400 {
        0 => span_label(span),
        1 => "1 day".into(),
        days => format!("{days} days"),
    };
    if past {
        format!("{words} ago")
    } else {
        format!("in {words}")
    }
}
