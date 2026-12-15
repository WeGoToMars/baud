//! Headless scenes (`--list-scenes`, `--scene NAME`): the window in a known state, filled
//! synchronously from the demo provider so `--snap` shows it without waiting on the engine.
//! Only tests and `--features tooling` builds have them.

mod agents;

use std::sync::Arc;
use std::time::{Instant, SystemTime};

use baud_core::mock::MockProvider;
use baud_core::{ConnectionId, ObjectKind, ObjectRef, PowerOp, PowerState, Provider, UsageRange};
use baud_engine::{AppState, Cached, ConnStatus, ConnectionView, VmRow};
use futures::executor::block_on;
use rune::TextEdit;

use crate::State;
use crate::dialog::Load;

#[allow(clippy::type_complexity)] // `AppSpec::scenes`' own type
pub const ALL: &[(&str, fn(&mut State))] = &[
    ("demo", fill),
    ("empty", |_| {}),
    ("details", fill_details),
    ("console", fill_console),
    ("console-popout", fill_popout),
    ("console-clipboard", fill_clipboard),
    ("new-vm", fill_new_vm),
    ("new-vm-vapp", fill_new_vm_vapp),
    ("delete-confirm", fill_delete_confirm),
    ("delete-confirm-other", fill_delete_confirm_other),
    ("sign-in", fill_sign_in),
    ("usage", fill_usage),
    ("transfers", fill_transfers),
    ("activity", fill_activity),
    ("group", fill_group),
    ("group-loading", fill_group_loading),
    ("vapp-menu", fill_vapp_menu),
    ("vapp-rename", fill_vapp_rename),
    ("vapp-leases", fill_vapp_leases),
    ("vapp-owner", fill_vapp_owner),
    ("vapp-snapshot", fill_vapp_snapshot),
    ("vapp-delete", fill_vapp_delete),
    ("vapp-section", fill_vapp_section),
    ("loading", fill_loading),
    ("favorites", fill_favorites),
    ("connections-edit", fill_connections_edit),
    ("agent-ask", agents::fill_agent_ask),
    ("agents-calls", agents::fill_agents_calls),
    ("agents-calls-allow", agents::fill_agents_calls_allow),
    ("agents-calls-none", agents::fill_agents_calls_none),
    ("agents-permissions", agents::fill_agents_permissions),
    ("agents-permissions-vm", agents::fill_agents_permissions_vm),
    (
        "agents-permissions-yolo",
        agents::fill_agents_permissions_yolo,
    ),
    ("agents-setup", agents::fill_agents_setup),
    ("agents-inspector", agents::fill_agents_inspector),
    ("connection-menu", agents::fill_connection_menu),
    ("about", crate::about_baud::scene),
    ("links-question", |s| {
        fill(s);
        s.ui.modal = crate::Modal::LinkHandler("VMware Remote Console".into());
    }),
];

fn demo_state() -> AppState {
    let conn = ConnectionId::new();
    let provider = MockProvider::demo(conn);
    // A little history for the Activity list.
    let pve = ObjectRef::new(conn, ObjectKind::Vm, "vm-pfsense");
    let task = block_on(provider.power(&pve, PowerOp::On)).ok();
    // The default scope (Mine), as the engine would list it: others' VMs aren't in it.
    let vms = block_on(provider.list_vms(true)).unwrap_or_default();
    let rows: Vec<VmRow> = vms.into_iter().map(|vm| VmRow { vm }).collect();

    let mut state = AppState::default();
    for r in &rows {
        let result = block_on(provider.allowed_actions(&r.vm.r#ref)).map_err(|e| e.user_message());
        let (at, power) = (Instant::now(), r.vm.power);
        state.vm_mut(&r.vm.r#ref).permissions = Some(Cached { result, at, power });
    }
    state.platform_mut(conn).provisioning = true;
    state.platform_mut(conn).owners = provider.info().owners;
    state.platform_mut(conn).leases = true;
    state.connections = vec![
        ConnectionView {
            id: conn,
            name: provider.info().display_name.clone(),
            kind: provider.info().kind,
            user: provider.info().principal.name.clone(),
            status: ConnStatus::Ready,
        },
        ConnectionView {
            id: ConnectionId::new(),
            name: "pve-test".into(),
            kind: baud_core::PlatformKind::Proxmox,
            user: "baud@pve".into(),
            status: ConnStatus::Failed("Can't reach 192.0.2.50:8006".into()),
        },
    ];
    // Boot options and leases, as the open Details section would have read them.
    for r in &rows {
        let (vm, at, power) = (&r.vm.r#ref, Instant::now(), r.vm.power);
        if let Ok(c) = block_on(baud_core::Boot::get(&*provider, vm)) {
            let result = Ok(c);
            state.vm_mut(vm).boot = Some(Cached { result, at, power });
        }
        let result = block_on(baud_core::Leases::get(&*provider, vm));
        let result = result.map_err(|e| e.user_message());
        state.vm_mut(vm).leases = Some(Cached { result, at, power });
    }
    // Each vApp's details and verdicts, as its view or a machine's vApp section would read them.
    state.platform_mut(conn).groups = true;
    let groups = Arc::make_mut(&mut state.groups);
    for g in rows.iter().filter_map(|r| r.vm.group.as_ref()) {
        let result = block_on(baud_core::Groups::get(&*provider, &g.r#ref));
        let mut view = baud_engine::GroupView::default();
        let (at, power) = (Instant::now(), PowerState::Unknown);
        let result = result.map_err(|e| e.user_message());
        view.detail = Some(Cached { result, at, power });
        groups.insert(g.r#ref.clone(), Arc::new(view));
    }
    // Sorted by name, as the engine lists them.
    state.set_vms(rows);
    state.tasks = task.map(|t| vec![t.info]).unwrap_or_default();
    let activity = state.activity.entry(conn).or_default();
    activity.tasks = state.tasks.clone();
    activity.read_at = Some(Instant::now());
    state
}

/// `demo`: the main window with pfsense-edge selected.
pub fn fill(s: &mut State) {
    s.set_app(Arc::new(demo_state()));
    select(s, "pfsense-edge");
}

/// `connections-edit`: the demo with the sidebar's connections in edit mode.
fn fill_connections_edit(s: &mut State) {
    fill(s);
    crate::connections::edit::start(s);
}

/// Selects the named demo machine so the inspector shows it.
pub fn select(s: &mut State, name: &str) -> ObjectRef {
    let Some(r) = s.app.vms().iter().find(|r| r.vm.name == name) else {
        panic!("no {name} in the demo");
    };
    let vm = r.vm.r#ref.clone();
    s.ui.table.select(crate::row_key(&vm));
    vm
}

/// `group`: the demo with the row of its two-VM vApp, desktop-lab, selected.
pub fn fill_group(s: &mut State) {
    fill(s);
    let vms = s.app.vms().iter();
    let vapp = vms
        .filter_map(|r| r.vm.group.as_ref())
        .find(|g| g.name == "desktop-lab");
    let key = crate::row_key(&vapp.expect("the demo's two-VM vApp").r#ref);
    s.ui.table.select(key);
}

/// `group-loading`: desktop-lab's view while its details and its lease are read.
pub fn fill_group_loading(s: &mut State) {
    let group = desktop_lab(s);
    let mut app = (*s.app).clone();
    Arc::make_mut(&mut app.groups).remove(&group);
    for vm in app
        .vms()
        .iter()
        .map(|r| r.vm.r#ref.clone())
        .collect::<Vec<_>>()
    {
        app.vm_mut(&vm).leases = None;
    }
    s.set_app(Arc::new(app));
}

/// The `group` scene, and its vApp.
fn desktop_lab(s: &mut State) -> ObjectRef {
    fill_group(s);
    s.selected_group().expect("desktop-lab").group.r#ref.clone()
}

/// The open vApp dialog's form.
fn vapp_form(s: &mut State) -> &mut crate::vapp::forms::Kind {
    match &mut s.ui.modal {
        crate::Modal::Vapp(f) => &mut f.kind,
        _ => panic!("a vApp dialog"),
    }
}

/// `vapp-rename`: desktop-lab's Rename, with a description typed.
pub fn fill_vapp_rename(s: &mut State) {
    let group = desktop_lab(s);
    crate::vapp::forms::open_rename(s, &group);
    if let crate::vapp::forms::Kind::Rename { description, .. } = vapp_form(s) {
        *description = TextEdit::new("The course's desktops: Ubuntu, and Windows for the builds.");
    }
}

/// `vapp-leases`: desktop-lab's Lease lengths, with a runtime lease over the org's limit.
pub fn fill_vapp_leases(s: &mut State) {
    let group = desktop_lab(s);
    crate::vapp::forms::open_leases(s, &group);
    if let crate::vapp::forms::Kind::Leases {
        limits, runtime, ..
    } = vapp_form(s)
    {
        *limits = Load::Ready(baud_core::mock::DEMO_LEASE_LIMITS);
        runtime.set_value(Some(30.0));
    }
}

/// `vapp-owner`: desktop-lab's Change owner, with the org's users listed.
pub fn fill_vapp_owner(s: &mut State) {
    let group = desktop_lab(s);
    crate::vapp::forms::open_owner(s, &group);
    let provider = MockProvider::demo(group.conn);
    let users = block_on(baud_core::Groups::users(&*provider, &group));
    if let crate::vapp::forms::Kind::Owner {
        users: list,
        picker,
        ..
    } = vapp_form(s)
    {
        *list = users.map_or_else(|e| Load::Failed(e.user_message()), Load::Ready);
        picker.step(rune_kit::ComboboxEvent::Toggle { current: None });
    }
}

/// `vapp-menu`: desktop-lab's ⋯ menu open.
pub fn fill_vapp_menu(s: &mut State) {
    let group = desktop_lab(s);
    s.ui.menu.open(crate::Popup::PowerMore(group));
}

/// `vapp-snapshot`: Take snapshot of desktop-lab, from its Snapshot row: the dialog a
/// machine's snapshot uses, with its memory offered while ubuntu-26 runs.
pub fn fill_vapp_snapshot(s: &mut State) {
    let group = desktop_lab(s);
    let mut app = (*s.app).clone();
    let features = MockProvider::demo(group.conn)
        .snapshots()
        .map(|p| p.features());
    app.platform_mut(group.conn).snapshots = features;
    s.set_app(Arc::new(app));
    crate::snapshots::open_take(s, &group, "desktop-lab", true, false);
}

/// `vapp-delete`: deleting the off one-VM vApp pve-lab, from pve-test's vApp section.
pub fn fill_vapp_delete(s: &mut State) {
    fill_off(s);
    let group = s
        .selected()
        .and_then(|r| r.vm.group.clone())
        .expect("pve-lab");
    crate::vapp::confirm(s, &group.r#ref, baud_core::GroupChange::Delete);
}

/// `vapp-section`: the section where pve-test's one-VM vApp keeps its controls, with Details
/// closed so it shows.
pub fn fill_vapp_section(s: &mut State) {
    fill_off(s);
    s.ui.sections.insert(crate::view::Section::Details, false);
}

/// The demo with pve-test, which is off, selected.
pub fn fill_off(s: &mut State) {
    fill(s);
    select(s, "pve-test");
}

/// `details`: agentbox's Details section read in full: its screen, its Tools and its drives.
pub fn fill_details(s: &mut State) {
    use baud_core::Media as _;
    fill(s);
    let vm = select(s, "agentbox");
    let provider = MockProvider::demo(vm.conn);
    let guest = provider.guest().expect("the demo has a guest facet");
    let now = Instant::now();
    let status = block_on(guest.status(&vm)).map_err(|e| e.user_message());
    let image = block_on(guest.thumbnail(&vm)).ok().flatten();
    let mut app = (*s.app).clone();
    app.platform_mut(vm.conn).guest = Some(baud_engine::GuestSupport {
        kind: guest.kind(),
        thumbnails: true,
    });
    app.vm_mut(&vm).guest = Some(baud_engine::Cached {
        result: status,
        at: now,
        power: PowerState::On,
    });
    app.vm_mut(&vm).thumbnail = Some(baud_engine::ThumbnailView {
        image,
        error: None,
        failures: 0,
        retry_at: now,
    });
    if let Ok(drives) = block_on(provider.drives(&vm)) {
        app.vm_mut(&vm).media = Some(baud_engine::Cached {
            result: Ok(drives),
            at: now,
            power: PowerState::On,
        });
    }
    s.set_app(Arc::new(app));
    crate::guest::sync(s);
}

/// `favorites`: the Favorites page with pfsense-edge and the vApp desktop-lab starred, and
/// the vApp selected.
fn fill_favorites(s: &mut State) {
    let lab = desktop_lab(s);
    let pfsense = s.app.vms().iter().find(|r| r.vm.name == "pfsense-edge");
    let pfsense = pfsense.expect("pfsense-edge").vm.r#ref.clone();
    s.ui.favorites.stars.extend([lab, pfsense]);
    s.set_filter(crate::rows::Filter::Favorites);
}

/// `loading`: agentbox's inspector, with every section open, and its Edit hardware dialog,
/// while they're read: placeholders where their content will be.
pub fn fill_loading(s: &mut State) {
    fill(s);
    let vm = select(s, "agentbox");
    let provider = MockProvider::demo(vm.conn);
    let mut app = (*s.app).clone();
    let platform = app.platform_mut(vm.conn);
    platform.networking = true;
    platform.metering = true;
    platform.snapshots = provider.snapshots().map(|p| p.features());
    let guest = provider.guest().map(|g| g.kind());
    platform.guest = guest.map(|kind| baud_engine::GuestSupport {
        kind,
        thumbnails: true,
    });
    // Nothing read but the list.
    *app.vm_mut(&vm) = Default::default();
    s.set_app(Arc::new(app));
    for open in [crate::view::Section::About, crate::view::Section::History] {
        s.ui.sections.insert(open, true);
    }
    let (seen, attempt) = (Default::default(), s.ui.seq.next());
    let form = crate::hardware::HardwareForm::new(vm, "agentbox".into(), seen, attempt);
    s.ui.modal = crate::Modal::Hardware(form);
}

/// `console`: a console open on pfsense-edge, served by a local test server, with its status
/// bar showing a second's worth of numbers.
pub fn fill_console(s: &mut State) {
    demo_console(s, None);
}

fn demo_console(s: &mut State, clipboard: Option<&str>) {
    use std::sync::OnceLock;
    use std::time::Duration;

    fill(s);
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = RT
        .get_or_init(|| tokio::runtime::Runtime::new().expect("tokio runtime"))
        .handle();
    let (endpoint, guest) = crate::fake_console::serve_recorded(rt, 1280, 800);
    if let Some(text) = clipboard {
        guest.send_clipboard(text);
    }
    let session =
        baud_console::ConsoleSession::connect_on(rt, endpoint, baud_console::InputPolicy::Full);
    let start = Instant::now();
    while session.frames() < 30 && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let vm = s
        .selected()
        .map(|r| r.vm.r#ref.clone())
        .expect("pfsense-edge is selected");
    s.ui.console = Some(crate::console::Console::preview(
        vm,
        "pfsense-edge".into(),
        session,
    ));
}

/// `console-popout`: pfsense-edge's console popped out (snap it with
/// `--window console-popout-0`).
pub fn fill_popout(s: &mut State) {
    use crate::console_window::{popout_size, popout_spec};
    fill_console(s);
    // A scene has no `Tx` to open the window with, so the run opens it.
    crate::console_window::pop_out(s, &mut rune::Tx::default(), crate::console::Place::Main);
    let size = popout_size(Some((1280, 800)), s.ui.console_stats);
    let key = "console-popout-0".to_owned();
    rune::scene_window(popout_spec(key, "pfsense-edge".into(), size));
}

fn fill_clipboard(s: &mut State) {
    demo_console(s, Some("Text from the demo guest"));
    s.ui.menu.open(crate::Popup::ConsoleMenu(
        crate::console::Place::Main,
        crate::console::ToolMenu::Clipboard,
    ));
}

/// The demo window with the New VM dialog's form on the demo provider's options.
pub fn new_vm_form(s: &mut State) -> Option<crate::new_vm::NewVmForm> {
    use baud_core::Provisioning as _;
    fill(s);
    let conn = s.app.vms().first()?.vm.r#ref.conn;
    let provider = MockProvider::demo(conn);
    let options = block_on(provider.options()).ok()?;
    let mut f = crate::new_vm::NewVmForm::new(conn, s.ui.seq.next());
    f.guest_os = options.guest_os.first().map(|g| g.id.clone());
    f.options = Load::Ready(options.clone());
    f.pick_place(options.places.first().map(|p| p.r#ref.clone()));
    Some(f)
}

/// `new-vm`: a blank VM booting a catalog ISO.
pub fn fill_new_vm(s: &mut State) {
    use baud_core::Provisioning as _;
    let Some(mut f) = new_vm_form(s) else { return };
    let provider = MockProvider::demo(f.conn);
    f.name = TextEdit::new("ubuntu-lab");
    f.source = crate::new_vm::Source::CatalogIso;
    f.isos = f.place.as_ref().map(|p| {
        let isos = block_on(provider.isos_at(p));
        isos.map_or_else(|e| Load::Failed(e.user_message()), Load::Ready)
    });
    f.iso = f
        .isos
        .as_ref()
        .and_then(Load::ready)
        .and_then(|l| l.iter().find(|i| i.name.starts_with("ubuntu-24")))
        .map(|i| i.r#ref.clone());
    s.ui.modal = crate::Modal::NewVm(f);
}

/// `new-vm-vapp`: New VM with its vApp choices open: the user's own, then the instructor's.
pub fn fill_new_vm_vapp(s: &mut State) {
    fill_new_vm(s);
    if let crate::Modal::NewVm(f) = &mut s.ui.modal {
        f.lists.entry("newvm-vapp").or_default().open();
    }
}

/// `delete-confirm`: deleting pve-test waits for the user to confirm.
pub fn fill_delete_confirm(s: &mut State) {
    fill_off(s);
    if let Some(r) = s.selected().cloned() {
        crate::power::confirm_delete(s, &r);
    }
}

/// `delete-confirm-other`: deleting the instructor's ctf-scoreboard, as an org admin may.
pub fn fill_delete_confirm_other(s: &mut State) {
    fill(s);
    let provider = MockProvider::demo(s.app.connections[0].id);
    let vms = block_on(provider.list_vms(false)).unwrap_or_default();
    if let Some(vm) = vms.into_iter().find(|vm| vm.name == "ctf-scoreboard") {
        crate::power::confirm_delete(s, &VmRow { vm });
    }
}

/// `sign-in`: the demo with pve-test's saved password refused, and its dialog open.
pub fn fill_sign_in(s: &mut State) {
    fill(s);
    let mut app = (*s.app).clone();
    let Some(c) = app.connections.iter_mut().find(|c| c.name == "pve-test") else {
        return;
    };
    c.status = ConnStatus::NeedsSignIn("Invalid username or password".into());
    let endpoint = crate::config::endpoint("https://192.0.2.50:8006").expect("demo address");
    let mut p = crate::config::proxmox_profile(
        "pve-test".into(),
        endpoint,
        crate::config::Login::Password,
        "baud@pve".into(),
    );
    p.id = c.id;
    let conn = p.id;
    s.profiles.push(p);
    s.set_app(Arc::new(app));
    crate::sign_in::open(s, conn);
}

/// `usage`: a running machine with an hour of history and the range picker, the Details
/// section closed so Usage shows at the top.
pub fn fill_usage(s: &mut State) {
    use baud_core::Metrics as _;
    fill(s);
    let vm = select(s, "agentbox");
    s.ui.sections.insert(crate::view::Section::Details, false);
    let provider = MockProvider::demo(vm.conn);
    let mut view = baud_engine::UsageView::default();
    if let Ok(current) = block_on(provider.current(&vm)) {
        view.current = current;
        view.current_at = Some(SystemTime::now());
    }
    if let Ok(series) = block_on(provider.history(&vm, UsageRange::Hour)) {
        view.history = !series.is_empty();
        view.series = series;
    }
    let mut app = (*s.app).clone();
    app.platform_mut(vm.conn).metering = true;
    app.vm_mut(&vm).usage = Some(view);
    s.set_app(Arc::new(app));
}

/// `transfers`: an upload under way, a conversion, a finished VM and a failure.
pub fn fill_transfers(s: &mut State) {
    use baud_engine::{Made, Transfer, TransferKind, TransferState};
    fill(s);
    let Some(conn) = s.app.vms().first().map(|r| r.vm.r#ref.conn) else {
        return;
    };
    let mut app = (*s.app).clone();
    let now = Instant::now();
    let step = |phase, done: u64, total: u64| {
        Some(baud_core::Step {
            phase,
            done,
            total: Some(total),
        })
    };
    let t = |id, kind, name: &str, step, rate, state| Transfer {
        id,
        conn,
        kind,
        name: name.into(),
        step,
        rate,
        state,
        started: now,
    };
    let vm = ObjectRef::new(conn, ObjectKind::Vm, "vm-agentbox");
    app.transfers = vec![
        t(
            4,
            TransferKind::UploadIso,
            "ubuntu-26.04-live-server-amd64.iso",
            step(baud_core::Phase::Uploading, 1_250 << 20, 2_900 << 20),
            Some(38.0 * 1048576.0),
            TransferState::Running,
        ),
        t(
            3,
            TransferKind::CreateVm,
            "win-build-2",
            step(baud_core::Phase::Converting, 6 << 30, 21 << 30),
            Some(180.0 * 1048576.0),
            TransferState::Running,
        ),
        t(
            2,
            TransferKind::CreateVm,
            "kali-2",
            None,
            None,
            TransferState::Done(Made::Vm(vm)),
        ),
        t(
            1,
            TransferKind::CreateVm,
            "router",
            None,
            None,
            TransferState::Failed("The catalog is full".into()),
        ),
    ];
    s.set_app(Arc::new(app));
    s.ui.activity_collapsed = false;
}

/// `activity`: the user's tasks on the server: a clone running, a snapshot that failed (its
/// details open) and a finished power-on.
pub fn fill_activity(s: &mut State) {
    use baud_core::{RemoteError, TaskInfo, TaskRef, TaskState};
    use std::time::Duration;
    fill(s);
    let Some(conn) = s.app.vms().first().map(|r| r.vm.r#ref.conn) else {
        return;
    };
    let now = SystemTime::now();
    let min = |n: u64| Duration::from_secs(n * 60);
    let task = |id: &str, op: &str, vm: &str, state, ago: u64, took: Option<u64>| TaskInfo {
        r#ref: TaskRef {
            conn,
            id: id.into(),
        },
        operation: op.into(),
        target: Some(ObjectRef::new(conn, ObjectKind::Vm, format!("vm-{vm}"))),
        target_name: Some(vm.into()),
        state,
        progress: (state == TaskState::Running).then_some(40),
        started_at: Some(now - min(ago)),
        finished_at: took.map(|t| now - min(ago) + min(t)),
        cancellable: state == TaskState::Running,
        error: None,
        noise: false,
        user: Some(baud_core::mock::DEMO_USER.into()),
    };
    let mut failed = task(
        "t2",
        "Create snapshot",
        "agentbox",
        TaskState::Failed,
        30,
        Some(1),
    );
    failed.error = Some(RemoteError {
        message: "Unable to create a snapshot.\nThe datastore datastore1 is full.".into(),
        code: None,
    });
    let mut app = (*s.app).clone();
    let activity = app.activity.entry(conn).or_default();
    activity.tasks = vec![
        task("t3", "Clone", "pve-test", TaskState::Running, 2, None),
        failed.clone(),
        task(
            "t1",
            "Power on",
            "pfsense-edge",
            TaskState::Succeeded,
            180,
            Some(1),
        ),
    ];
    s.set_app(Arc::new(app));
    s.ui.activity_collapsed = false;
    s.ui.activity_open = Some(failed.r#ref);
}

#[cfg(test)]
mod tests {

    /// The pop-out scene opens its window for `--window` to capture.
    #[test]
    fn the_popout_scene_opens_its_window() {
        let dir = tempfile::tempdir().expect("a temp folder");
        let tree = dir.path().join("tree.json");
        let args = [
            "--scene",
            "console-popout",
            "--window",
            "console-popout-0",
            "--tree",
            tree.to_str().unwrap(),
        ];
        crate::app(|| None, Default::default)
            .args(args.map(str::to_owned))
            .try_run()
            .expect("the headless run");
        let text = std::fs::read_to_string(&tree).expect("the tree");
        assert!(text.contains("console-toolbar"), "the pop-out's toolbar");
    }
}
