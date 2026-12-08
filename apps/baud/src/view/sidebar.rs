//! The sidebar: All machines and Favorites, the connections, then the Activity list
//! (`crate::activity`) docked at the bottom.

use baud_engine::{AppState, Command, Transfer, TransferKind, TransferState};
use rune::{El, Icon, ScrollSpec, TextStyle, col, el, row, text};
use rune_kit::shell::{RowStatus, Sidebar, SidebarRow};
use rune_kit::{Collapsible, ControlSize, Divider, IconButton, IconButtonVariant, Kit, glyphs};

use crate::rows::Filter;
use crate::{State, favorites, format};

/// Every machine: four in a grid.
static ALL: Icon = Icon {
    name: "baud-all",
    view: 16.0,
    body: r#"<rect x="2.5" y="2.5" width="4.5" height="4.5" rx="1" stroke="currentColor" stroke-width="1.2" fill="none"/><rect x="9" y="2.5" width="4.5" height="4.5" rx="1" stroke="currentColor" stroke-width="1.2" fill="none"/><rect x="2.5" y="9" width="4.5" height="4.5" rx="1" stroke="currentColor" stroke-width="1.2" fill="none"/><rect x="9" y="9" width="4.5" height="4.5" rx="1" stroke="currentColor" stroke-width="1.2" fill="none"/>"#,
};

pub(super) fn sidebar(app: &AppState, s: &State, k: &Kit, layer: &mut Vec<El>) -> El {
    let all = SidebarRow::new("All machines")
        .icon(&ALL)
        .detail(app.vms().len().to_string())
        .height(32.0)
        .selected(s.ui.filter == Filter::All)
        .on_select(|s: &mut State, _| s.set_filter(Filter::All))
        .build(k)
        .key("conn/all");
    // How many machines the page lists.
    let starred = app.vms().iter().filter(|r| favorites::shows(s, &r.vm));
    let favorites = SidebarRow::new("Favorites")
        .icon(&glyphs::STAR)
        .detail(starred.count().to_string())
        .height(32.0)
        .selected(s.ui.filter == Filter::Favorites)
        .on_select(|s: &mut State, _| s.set_filter(Filter::Favorites))
        .build(k)
        .key("conn/favorites");

    let mut actions = row().key("conn/actions").gap(2.0).center_y();
    if !app.connections.is_empty() || s.ui.conn_edit.is_some() {
        actions = actions.child(crate::connections::edit::toggle(s, k));
    }
    let connections: Vec<El> = match &s.ui.conn_edit {
        Some(e) => vec![crate::connections::edit::list(s, e, k)],
        None => {
            let add = IconButton::new(&glyphs::PLUS)
                .variant(IconButtonVariant::GhostMuted)
                .label("Add connection")
                .on_press(|s: &mut State| s.open_connect())
                .build(k)
                .key("conn/add");
            actions = actions.child(add);
            let rows = app.connections.iter();
            rows.map(|c| crate::connections::sidebar_row(s, c, k, layer))
                .collect()
        }
    };

    let mut sb = Sidebar::new()
        .label("Connections")
        .inset(0.0)
        .header_gap(4.0)
        .header(all)
        .header(favorites)
        .child(sidebar_group(
            "Connections",
            "connections",
            Some(actions),
            connections,
            k,
        ));

    sb = sb.footer(crate::agents::sidebar_row(s, k));
    if let Some(activity) = activity_section(s, k) {
        sb = sb.footer(activity);
    }
    // macOS has About baud in the app menu; Windows and Linux have no menu bar here.
    if !cfg!(target_os = "macos") {
        sb = sb.footer(crate::about_baud::entry(k));
    }
    sb.build(k)
}

/// Activity is docked below the connections, only while it has rows, collapsed or not. Its rows
/// scroll separately from their heading.
fn activity_section(s: &State, k: &Kit) -> Option<El> {
    let rows = crate::activity::list(s, k)?;
    let open = !s.ui.activity_collapsed;
    let heading = sidebar_heading("Activity", k).pl(8.0);
    let mut section = Collapsible::new("Activity", open)
        .ghost()
        .control_size(ControlSize::Large)
        .arrow_always()
        .arrow_end()
        .title_with(move |_, _| heading)
        .on_toggle(|s: &mut State| {
            s.ui.activity_collapsed = !s.ui.activity_collapsed;
            if !s.ui.activity_collapsed {
                crate::activity::reread(s);
            }
        });
    if open {
        section = section.child(
            col()
                .key("dock-list")
                .role("list")
                .label("Activity")
                .focus_group()
                .w_full()
                .max_h(300.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(rows),
        );
    }
    Some(
        col()
            .key("sidebar-dock")
            .w_full()
            .gap(4.0)
            .child(Divider::horizontal().build(k))
            .child(section.build(k).key("activity")),
    )
}

/// A sidebar group under a small caps heading, set apart from the rows' 13 point titles.
/// rune-kit's `SidebarSection` heading is 12 point medium in the rows' colour, too close to them.
fn sidebar_group(title: &str, key: &str, action: Option<El>, rows: Vec<El>, k: &Kit) -> El {
    let mut header = row()
        .key("section-header")
        .role("heading")
        .label(title.to_owned())
        .w_full()
        .h(28.0)
        .pt(6.0)
        .px(8.0)
        .center_y()
        .child(sidebar_heading(title, k))
        .child(el().key("spacer").grow(1.0).a11y_hidden());
    if let Some(a) = action {
        header = header.child(a);
    }
    col()
        .key(key.to_owned())
        .role("group")
        .label(title.to_owned())
        .w_full()
        .gap(2.0)
        .child(header)
        .children(rows)
}

fn sidebar_heading(title: &str, k: &Kit) -> El {
    text(title.to_uppercase())
        .font(TextStyle::new(11.0, 600.0).lh(14.0).tracking(0.6))
        .color(k.c.text_faint)
        .truncate()
        .shrink()
        .a11y_hidden()
}

/// An upload or new VM: what it is doing, with Cancel while it runs and Dismiss after.
pub(crate) fn transfer(app: &AppState, t: &Transfer, k: &Kit) -> El {
    let id = t.id;
    let title = match t.kind {
        TransferKind::UploadIso => format!("Upload {}", t.name),
        TransferKind::CreateVm => format!("Create {}", t.name),
    };
    let conn = app.connection(t.conn).map_or("", |c| c.name.as_str());
    let mut r = SidebarRow::new(title)
        .height(45.0)
        .subtitle(format!("{} · {conn}", format::transfer(t)));
    r = match &t.state {
        TransferState::Running => r.status(transfer_mark(t, k)),
        TransferState::Cancelling => r.status(RowStatus::Busy),
        TransferState::Failed(_) => r.subtitle_color(k.c.danger.fg).status(RowStatus::Attention),
        _ => r,
    };
    let running = t.is_running();
    r = r.on_close(move |s: &mut State, _| {
        s.dispatch(if running {
            Command::CancelTransfer(id)
        } else {
            Command::DismissTransfer(id)
        })
    });
    // The subtitle is cut to one line; hovering shows all of it.
    r.build(k).help(format::transfer(t))
}

/// A running transfer's mark: a ring filling with the step's progress when the step has a
/// total, else a spinner (preparing, creating).
fn transfer_mark(t: &Transfer, k: &Kit) -> RowStatus {
    match t.step {
        Some(step) if step.total.is_some_and(|n| n > 0) => {
            let total = step.total.unwrap_or(1) as f64;
            let done = (step.done as f64 / total).clamp(0.0, 1.0) as f32;
            RowStatus::Other(
                rune_kit::ProgressCircle::new(done)
                    .size(14.0)
                    .label(step.phase.label())
                    .build(k),
            )
        }
        _ => RowStatus::Busy,
    }
}
