//! The sidebar's Activity list: baud's uploads and new VMs, and the signed-in user's own server
//! tasks on every connection (started from baud or any other client), newest first. A task
//! opens to its details, a way to its VM and, where the server allows it, Cancel.

use std::cmp::Reverse;
use std::time::{Duration, Instant, SystemTime};

use std::rc::Rc;

use baud_core::{ConnectionId, ObjectKind, ObjectRef, TaskInfo, TaskRef, TaskState};
use baud_engine::{AppState, Command, Transfer};
use rune::{El, GrowthSpec, Tx, col, row, text};
use rune_kit::shell::{RowStatus, SidebarRow};
use rune_kit::{Button, ButtonVariant, ControlSize, DescriptionList, Kit};

use crate::format::local;
use crate::history::{exact, reason};
use crate::rows::Filter;
use crate::{Confirm, Modal, State};

/// How often a shown list is read again.
pub const EVERY: Duration = Duration::from_secs(5);

/// Reads each signed-in connection's tasks while the sidebar shows, when the last read is
/// [`EVERY`] old or due for a reread (baud started or cancelled a task). Collapsed Activity
/// reads too: its heading shows only once there are rows, and expanding it shows them at once.
/// Returns when the next read is due. The window's `poll` calls it only while it can be seen.
pub fn sync(s: &State, now: Instant) -> Option<Instant> {
    if !(s.ui.sidebar.is_open() || s.ui.sidebar.is_peeking()) {
        return None;
    }
    let mut next = None::<Instant>;
    for &conn in s.app.platforms.keys() {
        let read = s.app.activity.get(&conn);
        if read.is_some_and(|a| a.loading) {
            continue;
        }
        match read.and_then(|a| a.read_at).map(|at| at + EVERY) {
            Some(due) if due > now => next = Some(next.map_or(due, |n| n.min(due))),
            _ => s.dispatch(Command::LoadActivity(conn)),
        }
    }
    next
}

/// One row of the list. Rows are built only while in view, so each finds its item again by id.
enum Item {
    Transfer(u64),
    Task(TaskRef),
    /// The open task's details, under its row.
    Details(TaskRef),
    /// What a connection's last read failed with.
    Failed(ConnectionId),
}

impl Item {
    fn key(&self) -> String {
        match self {
            Item::Transfer(id) => format!("transfer/{id}"),
            Item::Task(t) => key(t),
            Item::Details(t) => format!("{}/details", key(t)),
            Item::Failed(conn) => format!("activity-error/{}", conn.0.simple()),
        }
    }
}

/// One entry of the list: an upload or new VM of this app, or a server task.
pub enum Entry<'a> {
    Transfer(&'a Transfer),
    Task(&'a TaskInfo),
}

/// This app's transfers and the server's tasks, newest first: what the list shows, and what
/// agents get from `activity_list`.
pub fn entries(app: &AppState) -> Vec<Entry<'_>> {
    // A transfer's start, on the clock tasks report theirs with.
    let wall = SystemTime::now();
    let transfers =
        (app.transfers.iter()).map(|t| (wall - t.started.elapsed(), Entry::Transfer(t)));
    let tasks = app.activity.values().flat_map(|a| &a.tasks).map(|t| {
        let at = t.started_at.unwrap_or(SystemTime::UNIX_EPOCH);
        (at, Entry::Task(t))
    });
    let mut all: Vec<(SystemTime, Entry)> = transfers.chain(tasks).collect();
    all.sort_by_key(|(at, _)| Reverse(*at));
    all.into_iter().map(|(_, e)| e).collect()
}

/// The rows: [`entries`], each open task with its details under it, then each connection's
/// failed read.
fn items(s: &State) -> Vec<Item> {
    let app = &*s.app;
    let open = s.ui.activity_open.as_ref();
    let mut items = Vec::new();
    for entry in entries(app) {
        let (item, details) = match entry {
            Entry::Transfer(t) => (Item::Transfer(t.id), None),
            Entry::Task(t) => {
                let details = (Some(&t.r#ref) == open).then(|| Item::Details(t.r#ref.clone()));
                (Item::Task(t.r#ref.clone()), details)
            }
        };
        items.extend(std::iter::once(item).chain(details));
    }
    let failed = app.activity.iter().filter(|(_, a)| a.error.is_some());
    items.extend(failed.map(|(conn, _)| Item::Failed(*conn)));
    items
}

/// The list, `None` while it has no rows. A busy account runs hundreds of tasks a day: only
/// the rows in view are built.
pub fn list(s: &State, k: &Kit) -> Option<El> {
    let items = Rc::new(items(s));
    if items.is_empty() {
        return None;
    }
    let (keys, k) = (items.clone(), k.clone());
    let rows = col()
        .key("dock-rows")
        .w_full()
        .gap(2.0)
        .growth(GrowthSpec::default())
        .virtual_rows(
            items.len(),
            45.0,
            move |_: &State, i| keys[i].key().into(),
            move |s: &State, i| build(s, &items[i], &k),
        );
    Some(rows)
}

/// `item`'s row; empty if it is gone since the list was made.
fn build(s: &State, item: &Item, k: &Kit) -> El {
    let app = &*s.app;
    let find = |r: &TaskRef| {
        app.activity
            .get(&r.conn)?
            .tasks
            .iter()
            .find(|t| t.r#ref == *r)
    };
    let built = match item {
        Item::Transfer(id) => (app.transfers.iter().find(|t| t.id == *id))
            .map(|t| crate::view::sidebar::transfer(app, t, k)),
        Item::Task(r) => find(r).map(|t| task(s, t, k)),
        Item::Details(r) => find(r).map(|t| details(app, t, k)),
        Item::Failed(conn) => {
            let why = app.activity.get(conn).and_then(|a| a.error.as_ref());
            why.zip(app.connection(*conn)).map(|(why, c)| {
                let line = format!("Couldn't read the tasks on {}. {why}", c.name);
                let line = text(line).font(k.ty.small).color(k.c.danger.fg).wrap();
                row().w_full().px(8.0).child(line)
            })
        }
    };
    built.unwrap_or_else(col)
}

/// A task's row, labelled with its connection.
fn task(s: &State, t: &TaskInfo, k: &Kit) -> El {
    let conn = s
        .app
        .connection(t.r#ref.conn)
        .map_or("", |c| c.name.as_str());
    let title = match &t.target_name {
        Some(on) => format!("{} {on}", t.operation),
        None => t.operation.clone(),
    };
    let mut r = SidebarRow::new(title)
        .height(45.0)
        .subtitle(format!("{} · {conn}", t.state.label()))
        .selected(s.ui.activity_open.as_ref() == Some(&t.r#ref));
    r = match t.state {
        TaskState::Queued | TaskState::Running => r.status(match crate::progress::of_task(t) {
            Some(f) => RowStatus::Other(crate::progress::mark(Some(f), 14.0, &t.operation, k)),
            None => RowStatus::Busy,
        }),
        TaskState::Failed => r.subtitle_color(k.c.danger.fg).status(RowStatus::Attention),
        _ => r,
    };
    let id = t.r#ref.clone();
    r = r.on_select(move |s: &mut State, _| {
        let open = &mut s.ui.activity_open;
        *open = (open.as_ref() != Some(&id)).then(|| id.clone());
    });
    r.build(k)
}

/// The row key of a task: unique across connections.
pub fn key(task: &TaskRef) -> String {
    format!("task/{}/{}", task.conn.0.simple(), task.id)
}

/// When it ran and who started it, the server's whole error for a failure, Show VM and Cancel.
fn details(app: &AppState, t: &TaskInfo, k: &Kit) -> El {
    let when = |at: Option<SystemTime>| at.map(|at| exact(local(at)));
    let lines = [
        ("Started", when(t.started_at)),
        ("Ended", when(t.finished_at)),
        ("By", t.user.clone()),
    ];
    let lines = lines.into_iter().filter_map(|(label, v)| Some((label, v?)));
    let lines = DescriptionList::new()
        .control_size(ControlSize::Mini)
        .label_width(48.0)
        .column_gap(6.0)
        .items(lines);
    let d = col().w_full().px(12.0).pb(6.0).gap(4.0);
    let mut d = d.child(lines.build(k));
    if t.state == TaskState::Failed {
        let why = t
            .error
            .as_ref()
            .map(|e| e.message.trim())
            .filter(|m| !m.is_empty());
        d = d.child(reason(why.unwrap_or("The server gave no reason"), k).key("task-error"));
    }
    let mut actions = row().key("task-actions").gap(6.0);
    if let Some(obj) = shown_of(app, t) {
        let what = match obj.kind {
            ObjectKind::VmGroup => "Show vApp",
            _ => "Show VM",
        };
        let show = Button::new(what)
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .on_press_tx(move |s: &mut State, tx| show(s, &obj, tx));
        actions = actions.child(show.build(k).key("task-show-vm"));
    }
    if t.cancellable && !t.state.is_terminal() {
        let (task, what) = (t.r#ref.clone(), t.named());
        let cancel = Button::new("Cancel task")
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut State| {
                let (task, what) = (task.clone(), what.clone());
                s.ui.open(Modal::Confirm(Confirm::CancelTask { task, what }));
            });
        actions = actions.child(cancel.build(k).key("task-cancel"));
    }
    d.child(actions)
}

/// What a task's Show selects: the listed VM it acted on, or for a vApp's task the vApp's row,
/// or its one listed VM where it has no row.
fn shown_of(app: &AppState, t: &TaskInfo) -> Option<ObjectRef> {
    let target = t.target.as_ref()?;
    if app.row(target).is_some() {
        return Some(target.clone());
    }
    let mut members = crate::vapp::members(app, target);
    let first = members.next()?;
    // Two or more listed machines give a vApp its row.
    match members.next() {
        Some(_) => Some(target.clone()),
        None => Some(first.vm.r#ref.clone()),
    }
}

/// Selects `vm`, a machine or a group, in the table and scrolls to it, opening its group if
/// it's closed, and showing its connection's machines if the table shows another connection's
/// or the favorites without it.
fn show(s: &mut State, vm: &ObjectRef, tx: &mut Tx) {
    s.open_group_of(vm);
    let key = crate::row_key(vm);
    if s.ui.filter != Filter::All && !s.ui.row_at.contains_key(&key) {
        s.set_filter(Filter::Connection(vm.conn));
    }
    s.ui.table.reveal(key, tx);
}
