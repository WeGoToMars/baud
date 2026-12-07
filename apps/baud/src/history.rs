//! The inspector's History section: the machine's recent tasks, newest first, with the
//! server's own error under each failed one. Read only while the section is open.

use std::time::{Duration, SystemTime};

use baud_core::{TaskInfo, TaskState};
use baud_engine::{Command, Facet, HistoryView, VmRow};
use rune::{El, Icon, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};

use crate::State;
use crate::format::{ago, local};
use crate::view::{Section, skeleton};

/// An open section rereads a list older than this.
pub const STALE: Duration = Duration::from_secs(120);

static CANCELLED_ICON: Icon = Icon {
    name: "baud-task-cancelled",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="6" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M3.8 12.2 12.2 3.8" stroke="currentColor" stroke-width="1.4"/>"#,
};

static QUEUED_ICON: Icon = Icon {
    name: "baud-task-queued",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="6" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M8 4.8V8l2.2 1.6" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
};

/// The inspector's History section, or `None` where the platform keeps no per-VM history.
pub fn section(r: &VmRow, s: &State, k: &Kit) -> Option<El> {
    let vm = &r.vm.r#ref;
    let view = s.app.history(vm);
    if view.is_some_and(|h| h.unsupported) {
        return None;
    }
    let loading = s.app.loading(vm, Facet::History);
    let now = s.ui.now;
    let body = move || body(r, view, loading, k, now);
    Some(crate::view::section(s, k, Section::History, None, body))
}

fn body(r: &VmRow, view: Option<&HistoryView>, loading: bool, k: &Kit, now: SystemTime) -> El {
    let Some(h) = view.filter(|h| h.read_at.is_some() || !h.tasks.is_empty()) else {
        // Three entries: what each did, and when.
        let entry = || {
            let line = row().w_full().center_y().justify_between();
            line.child(skeleton::value(k)).child(skeleton::label(k))
        };
        return skeleton::loading("history-loading", skeleton::rows(3, 10.0, entry));
    };
    let tasks: Vec<&TaskInfo> = h.tasks.iter().filter(|t| !t.noise).collect();
    let mut list = col().key("history").w_full().gap(10.0);
    if tasks.is_empty() && h.error.is_none() {
        list = list.child(text("No tasks").font(k.ty.small).color(k.c.text_muted));
    }
    for t in tasks {
        list = list.child(entry(t, k, now));
    }
    if let Some(why) = &h.error {
        list = list.child(reason(why, k).key("history-error"));
    }
    if h.next.is_some() {
        let vm = r.vm.r#ref.clone();
        let variant = if loading {
            ButtonVariant::Loading
        } else {
            ButtonVariant::GhostMuted
        };
        let more = Button::new("Show more")
            .variant(variant)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut State| s.dispatch(Command::LoadMoreHistory(vm.clone())))
            .build(k)
            .key("history-more");
        list = list.child(more);
    }
    list
}

/// One task: its state, what it did and when, and for a failure the server's reason.
fn entry(t: &TaskInfo, k: &Kit, now: SystemTime) -> El {
    let status = match t.state {
        TaskState::Running => {
            crate::progress::mark(crate::progress::of_task(t), 12.0, &t.operation, k)
        }
        TaskState::Queued => icon(&QUEUED_ICON, 14.0).color(k.c.text_faint),
        TaskState::Succeeded => icon(k.glyph.check, 14.0).color(k.c.success.icon),
        TaskState::Failed => icon(k.glyph.circle_x, 14.0).color(k.c.danger.icon),
        TaskState::Cancelled => icon(&CANCELLED_ICON, 14.0).color(k.c.text_faint),
        TaskState::Unknown => icon(k.glyph.dash, 14.0).color(k.c.text_faint),
    };
    let status = row()
        .w(14.0)
        .h(20.0)
        .center_y()
        .child(status)
        .help(t.state.label());

    let mut when = t.started_at.map(|at| ago(at, now)).unwrap_or_default();
    if let Some(took) = t.duration_label() {
        when = if when.is_empty() {
            took
        } else {
            format!("{when} · {took}")
        };
    }
    let mut when = text(when).font(k.ty.small).color(k.c.text_faint).nowrap();
    if let Some(at) = t.started_at {
        when = when.help(exact(local(at)));
    }
    let head = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            text(t.operation.clone())
                .font(k.ty.ui)
                .color(k.c.text_base)
                .truncate()
                .grow(1.0)
                .shrink(),
        )
        .child(when);

    let mut detail = col().grow(1.0).shrink().gap(2.0).child(head);
    if t.state == TaskState::Failed {
        let why = t
            .error
            .as_ref()
            .map(|e| e.message.trim())
            .filter(|m| !m.is_empty())
            .unwrap_or("The server gave no reason");
        detail = detail.child(reason(why, k));
    }
    row()
        .key(format!("history/{}", t.r#ref.id))
        .w_full()
        .gap(8.0)
        .items_start()
        .child(status)
        .child(detail)
}

/// The server's reason for a failure: quieter than an alert, and selectable for copying.
pub fn reason(msg: &str, k: &Kit) -> El {
    let msg = msg
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    text(msg)
        .font(k.ty.small)
        .color(k.c.danger.fg.mix(k.c.text_muted, 0.35))
        .wrap()
        .selectable(true)
}

/// A local time, to the second.
pub fn exact(t: rune::LocalTime) -> String {
    let (y, mo, d) = (t.year, t.month, t.day);
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02}",
        t.hour, t.minute, t.second
    )
}
