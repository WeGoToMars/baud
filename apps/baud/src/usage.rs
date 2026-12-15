//! The inspector's Usage section: CPU and memory over the last hour (or day) where the platform
//! keeps history, else their current values as bars; and disk used of provisioned.
//!
//! While the section is open and on screen the engine keeps its usage fresh
//! (`Command::WatchUsage`): current values every 20 seconds while it runs, plus the platform's
//! history. Closing the section, scrolling it out of view, hiding the inspector, selecting
//! another machine or the window going out of sight (minimized, hidden, covered) moves the watch
//! on or ends it.

use std::time::SystemTime;

use baud_core::{MetricKind, ObjectRef, PowerState, UsageRange, metric};
use baud_engine::{Command, UsageView, VmRow};
use rune::{El, TextStyle, col, row, spacer, text};
use rune_kit::{Kit, LineChart, Progress, ProgressMetrics, SegmentedControl, Skeleton};

use crate::State;
use crate::view::{Section, skeleton};

/// Height of each chart's plot, in points.
const PLOT_HEIGHT: f32 = 56.0;

/// The section's own UI state.
#[derive(Default)]
pub struct UsageUi {
    /// The range the charts cover, where the platform offers more than one.
    pub range: UsageRange,
    /// The machine and chart under the pointer, and its x slot. Another machine's chart shows
    /// no hover until the pointer is over it.
    pub hover: Option<(ObjectRef, MetricKind, usize)>,
    /// Whether the section is on screen, as the last frame drew it: scrolled out of the
    /// inspector, its usage isn't watched.
    pub in_view: bool,
}

/// The inspector's Usage section, or `None` where the platform doesn't report usage.
pub fn section(r: &VmRow, s: &State, k: &Kit) -> Option<El> {
    let vm = &r.vm.r#ref;
    let app = &*s.app;
    if !app.platform(vm.conn).is_some_and(|p| p.metering) {
        return None;
    }
    let view = app.usage(vm);
    // Only offer ranges the platform answered with data for.
    let ranges = view.is_some_and(|v| v.history);
    let range = range(s, vm);
    let trailing = if ranges {
        let i = UsageRange::ALL.iter().position(|x| *x == range);
        let labels: Vec<&str> = UsageRange::ALL.iter().map(|r| r.label()).collect();
        let picker = SegmentedControl::new(&labels, i)
            .label("Usage range")
            .fit()
            .help(0, "Last hour")
            .help(1, "Last 24 hours")
            .on_pick(|s: &mut State, i, _| {
                s.ui.usage.range = UsageRange::ALL[i];
                s.ui.usage.hover = None;
            })
            .build(&compact(k))
            .key("usage-range");
        Some(picker)
    } else {
        None
    };
    let now = s.ui.now;
    let body = move || body(view, r, range, s, k, now);
    let section = crate::view::section(s, k, Section::Usage, trailing, body);
    Some(section.on_visible(|s: &mut State, on, _| s.ui.usage.in_view = on))
}

/// The kit with segmented controls small enough to sit in a section's title row.
fn compact(k: &Kit) -> Kit {
    let mut k = k.clone();
    k.metrics.segmented = Some(rune_kit::SegmentedMetrics {
        height: 22.0,
        padding_x: 8.0,
        ..rune_kit::SegmentedMetrics::kit(&k)
    });
    k
}

/// The range the charts cover: the one picked, where the platform answered with history.
fn range(s: &State, vm: &ObjectRef) -> UsageRange {
    match s.app.usage(vm) {
        Some(v) if v.history => s.ui.usage.range,
        _ => UsageRange::Hour,
    }
}

/// From `poll`: tells the engine which machine to keep fresh, the selected one while its
/// section shows, else none. Asks only when that changes; the engine ignores repeats anyway.
pub fn watch(s: &State) {
    let want = wanted(s);
    let have = s.app.usage_watch.as_ref().map(|w| (w.vm.clone(), w.range));
    if want != have {
        s.dispatch(Command::WatchUsage(want));
    }
}

/// The machine and range to watch: the selected machine's, while its section is open and on
/// screen.
fn wanted(s: &State) -> Option<(ObjectRef, UsageRange)> {
    let shown = |r: &&VmRow| {
        s.ui.inspector.is_open()
            && crate::view::is_open(s, Section::Usage)
            && s.ui.usage.in_view
            && s.app.platform(r.vm.r#ref.conn).is_some_and(|p| p.metering)
    };
    s.selected()
        .filter(shown)
        .map(|r| (r.vm.r#ref.clone(), range(s, &r.vm.r#ref)))
}

/// From `poll` while the window can't be seen: ends the watch, so the engine stops reading for
/// no one. `watch` starts it again once the window shows.
pub fn stop(s: &State) {
    if s.app.usage_watch.is_some() {
        s.dispatch(Command::WatchUsage(None));
    }
}

fn body(
    view: Option<&UsageView>,
    r: &VmRow,
    range: UsageRange,
    s: &State,
    k: &Kit,
    now: SystemTime,
) -> El {
    let (c, vm, on) = (&k.c, &r.vm.r#ref, r.vm.power == PowerState::On);
    let empty =
        view.is_none_or(|v| v.series.iter().all(|x| x.samples.is_empty()) && v.current.is_empty());
    // Without the platform's history there's nothing to draw a line through, and a stopped
    // machine has no current values either.
    if !on && (empty || view.is_some_and(|v| !v.history)) {
        return muted(k, "Off").key("usage-off");
    }
    // A placeholder until the first answer: a read that came back empty says so instead.
    let Some(v) = view.filter(|v| !empty || v.error.is_some() || v.current_at.is_some()) else {
        // CPU and Memory: a name over each chart, whose plot has the line its hover readout
        // takes above it and the times below. Then Disk's meter, which every platform that
        // meters reports: its name over the bar.
        let chart = || {
            let head = row().h(big().line_height).items_end();
            let plot = col().w_full().pt(22.0).pb(20.0);
            let plot = plot.child(skeleton::block(PLOT_HEIGHT, k));
            col()
                .w_full()
                .child(head.child(skeleton::label(k)))
                .child(plot)
        };
        let bar = Skeleton::new()
            .height(ProgressMetrics::kit(k).height)
            .radius(999.0);
        let disk = col()
            .w_full()
            .gap(6.0)
            .child(skeleton::label(k))
            .child(bar.build(k));
        let shape = col()
            .w_full()
            .gap(14.0)
            .child(chart())
            .child(chart())
            .child(disk);
        return skeleton::loading("usage-loading", shape);
    };
    if empty {
        return match v.error.clone() {
            Some(why) => muted(k, "Couldn't read usage").help(why).key("usage-error"),
            None => muted(k, "No data yet").key("usage-empty"),
        };
    }
    // Current values only while running: a stopped machine's last reading isn't "now".
    let current = |kind| if on { metric(&v.current, kind) } else { None };
    let mut out = col().key("usage").w_full().gap(14.0);
    for (kind, name) in [(MetricKind::Cpu, "CPU"), (MetricKind::Memory, "Memory")] {
        if v.history {
            out = out.child(chart(v, vm, kind, name, current(kind), range, s, k, now));
        } else if let Some(now) = current(kind) {
            // Current values only: a bar, as disk shows.
            let key = format!("usage-{}", name.to_lowercase());
            out = out.child(meter(k, &key, name, percent(now), Some(now / 100.0)));
        }
    }
    if let Some(disk) = disk(v, k) {
        out = out.child(disk);
    }
    if let Some(why) = &v.error {
        // Stale but still shown: say so quietly, with the reason on hover.
        out = out.child(
            muted(k, "Not updating")
                .help(why.clone())
                .color(c.text_faint)
                .key("usage-stale"),
        );
    }
    out
}

fn muted(k: &Kit, words: &str) -> El {
    text(words.to_owned())
        .font(k.ty.small)
        .color(k.c.text_muted)
}

/// The big current value in a chart's header.
fn big() -> TextStyle {
    TextStyle::new(18.0, 500.0).lh(22.0).features("'tnum' 1")
}

fn percent(v: f64) -> String {
    if v > 0.0 && v < 1.0 {
        "<1%".into()
    } else {
        format!("{v:.0}%")
    }
}

/// One metric: its name and current value, over a line of the range.
#[allow(clippy::too_many_arguments)]
fn chart(
    v: &UsageView,
    vm: &ObjectRef,
    kind: MetricKind,
    name: &str,
    current: Option<f64>,
    range: UsageRange,
    s: &State,
    k: &Kit,
    now: SystemTime,
) -> El {
    let c = &k.c;
    let key = format!("usage-{}", name.to_lowercase());
    let head = row()
        .key(format!("{key}-head"))
        .w_full()
        .items_end()
        .gap(8.0)
        .child(text(name.to_owned()).font(k.ty.small).color(c.text_muted))
        .child(spacer())
        .child(
            text(current.map(percent).unwrap_or_default())
                .key(format!("{key}-now"))
                .font(big())
                .color(c.text_base)
                .single_line(),
        );
    let bins = match range {
        UsageRange::Hour => 60,
        UsageRange::Day => 48,
    };
    let values = v
        .series(kind)
        .map(|x| baud_core::bin(&x.samples, now, range.span(), bins))
        .unwrap_or_else(|| vec![f32::NAN; bins]);
    // Each slot's start on the user's clock: under the plot, in the hover readout and in each
    // slot's accessible name.
    let (start, width) = (now - range.span(), range.span() / bins as u32);
    let times = (0..bins as u32).map(|i| {
        let at = crate::format::local(start + width * i);
        format!("{:02}:{:02}", at.hour, at.minute)
    });
    let hovered = match &s.ui.usage.hover {
        Some((at, h, i)) if at == vm && *h == kind => Some(*i),
        _ => None,
    };
    let vm = vm.clone();
    let plot = LineChart::new(key.clone())
        .label(format!("{name} usage, {}", range.label()))
        .labels(times)
        .series_colored(name, values, c.icon_accent)
        .range(0.0, 100.0)
        .height(PLOT_HEIGHT)
        .line_width(1.5)
        .format(|v| format!("{v:.0}%"))
        .hovered(hovered)
        .on_hover(move |s: &mut State, i| s.ui.usage.hover = i.map(|i| (vm.clone(), kind, i)))
        .build(k);
    col().key(key).w_full().child(head).child(plot)
}

/// "38 GB of 64 GB" over a bar, where the platform reports both.
fn disk(v: &UsageView, k: &Kit) -> Option<El> {
    let provisioned = metric(&v.current, MetricKind::DiskProvisioned)?;
    let used = metric(&v.current, MetricKind::DiskUsed);
    let fraction = used.filter(|_| provisioned > 0.0).map(|u| u / provisioned);
    let total = baud_core::size_label(provisioned.round() as u64);
    let words = match used {
        Some(u) => format!("{} of {total}", baud_core::size_label(u.round() as u64)),
        None => total,
    };
    Some(meter(k, "usage-disk", "Disk", words, fraction))
}

/// A name and value over a bar, for a reading without history. The bar is a meter that reads
/// out the value as shown.
fn meter(k: &Kit, key: &str, name: &str, words: String, fraction: Option<f64>) -> El {
    let c = &k.c;
    let bar = fraction.map(|f| {
        Progress::new(Some(f.clamp(0.0, 1.0) as f32))
            .value_text(words.clone())
            .build(k)
            .role("meter")
            .label(format!("{name} used"))
    });
    let head = row()
        .w_full()
        .gap(8.0)
        .child(text(name.to_owned()).font(k.ty.small).color(c.text_muted))
        .child(spacer())
        .child(
            text(words)
                .key(format!("{key}-value"))
                .font(k.ty.small)
                .color(c.text_base)
                .single_line(),
        );
    col()
        .key(key.to_owned())
        .w_full()
        .gap(6.0)
        .child(head)
        .children(bar)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::SystemTime;

    use crate::testing::{SIZE, rt};

    /// The selected machine's usage is watched only while its section is on screen: a window too
    /// short to show it, past the sections above, asks the engine for nothing.
    #[test]
    fn watched_only_while_on_screen() {
        let watched = |size| {
            let mut rt = rt(None, size);
            crate::scenes::fill_usage(&mut rt.state);
            rt.state
                .ui
                .sections
                .insert(crate::view::Section::Details, true);
            rt.invalidate();
            for _ in 0..3 {
                rt.frame(1.0);
            }
            super::wanted(&rt.state).is_some()
        };
        assert!(watched((SIZE.0, 2000.0)), "on screen: watched");
        assert!(!watched((SIZE.0, 320.0)), "below the fold: not watched");
    }

    /// The disk reading shows its words over a bar, a meter named for what it measures.
    #[test]
    fn the_disk_reading_is_a_meter() {
        let mut rt = rt(None, (SIZE.0, 2000.0));
        crate::scenes::fill_usage(&mut rt.state);
        rt.state
            .ui
            .sections
            .insert(crate::view::Section::Details, true);
        rt.invalidate();
        for _ in 0..3 {
            rt.frame(1.0);
        }
        let words = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("usage-disk-value"));
        assert!(
            words
                .and_then(|e| e.text)
                .is_some_and(|w| w.contains(" of ")),
            "38 GB of 64 GB"
        );
        let meter = rt.find_all_by_role_in("usage-disk", "meter", "Disk used");
        assert_eq!(meter.len(), 1);
    }

    /// A running machine whose usage read came back with nothing says so, and the window comes
    /// to rest: a placeholder would pulse for as long as the section stays open.
    #[test]
    fn an_empty_answer_comes_to_rest() {
        let mut rt = rt(None, SIZE);
        crate::scenes::fill_usage(&mut rt.state);
        let vm = rt.state.selected().unwrap().vm.r#ref.clone();
        let answered = |rt: &mut crate::testing::Rt, at: Option<SystemTime>| {
            let mut app = (*rt.state.app).clone();
            app.vm_mut(&vm).usage = Some(baud_engine::UsageView {
                current_at: at,
                ..Default::default()
            });
            rt.state.set_app(Arc::new(app));
            rt.invalidate();
            for _ in 0..3 {
                rt.frame(1.0);
            }
        };
        answered(&mut rt, None);
        assert!(
            rt.find("usage-empty").is_none(),
            "before the first answer: the placeholder"
        );
        answered(&mut rt, Some(SystemTime::now()));
        assert!(rt.find("usage-empty").is_some(), "says No data yet");
        assert!(!rt.frame(1.0 / 60.0), "nothing moves: the window can sleep");
    }
}
