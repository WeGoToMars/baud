//! The window, built from rune-kit's shell: a sidebar of connections and recent activity, a
//! sortable table of machines in the main pane, and an inspector with the selected machine's
//! details and the actions its platform allows. Everything here reads one `AppState` snapshot;
//! buttons only send engine commands.

mod group;
mod inspector;
pub(crate) mod sidebar;
pub(crate) mod skeleton;
mod table;

use baud_engine::{AppState, Command, NoticeKind};
use rune::{Cx, El, Icon, KeyEvent, ScrollSpec, Tx, col, icon, row, text};
use rune_kit::shell::{self, SidebarToggle, SplitView, Toolbar};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, IconButton, IconButtonVariant, Kit,
    SegmentedControl, Toast, ToastRegion, glyphs,
};

use crate::console::Place;
use crate::{Confirm, Exit, Modal, State};
use inspector::inspector;
use sidebar::sidebar;
use table::machines;

pub use group::vapp_section;
pub use inspector::{Section, fact, facts, is_open, section, with_action};
pub use table::{lease_sort_key, sort_key};

/// A vApp: machines in a box, one behind another.
pub(crate) static VAPP: Icon = Icon {
    name: "baud-vapp",
    view: 16.0,
    body: r#"<rect x="2.5" y="5.5" width="8" height="8" rx="1.5" stroke="currentColor" stroke-width="1.2" fill="none"/><path d="M5.5 5.5V4a1.5 1.5 0 0 1 1.5-1.5h5A1.5 1.5 0 0 1 13.5 4v5a1.5 1.5 0 0 1-1.5 1.5h-1.5" stroke="currentColor" stroke-width="1.2" fill="none"/>"#,
};

pub(crate) static MORE: Icon = Icon {
    name: "baud-more",
    view: 16.0,
    body: r#"<circle cx="3.5" cy="8" r="1.1" fill="currentColor"/><circle cx="8" cy="8" r="1.1" fill="currentColor"/><circle cx="12.5" cy="8" r="1.1" fill="currentColor"/>"#,
};

/// The kit a window draws with, `dark` or light, with stronger muted text, icons and borders
/// while the system asks for more contrast (macOS Increase Contrast, a Windows contrast theme).
/// Text fields and pickers fill their column unless they're given a width.
pub fn kit(cx: &Cx<State>, dark: bool) -> Kit {
    let k = Kit::neutral(dark).with_fill_fields(true);
    if cx.system_increased_contrast() {
        k.increased_contrast()
    } else {
        k
    }
}

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = kit(cx, cx.system_dark());
    let now = s.ui.now;
    let selected = s.selected();

    let mut layer = Vec::new();
    let mut toolbar = Toolbar::new();
    if let Some(c) = &s.ui.console {
        // As in a pop-out window: keys on the left, the view's controls on the right. The name
        // and the recording clock sit in the middle where the controls leave room. Otherwise
        // they follow the keys. Either way a long name truncates and never runs under a control.
        let tools = crate::console::toolbar(
            s,
            Place::Main,
            cx.shortcuts_inhibit_status(),
            &k,
            &mut layer,
        );
        for tool in tools.keys {
            toolbar = toolbar.leading(tool);
        }
        let name = crate::console_window::title(s, c);
        let title = text(format!("{name} — console"))
            .key("console-title")
            .font(k.ty.ui_medium)
            .color(k.c.text_base)
            .truncate()
            .shrink()
            .min_w(0.0)
            .help(name);
        let rec = crate::console::record::badge_el(c, &k);
        if title_in_middle(cx) {
            toolbar = toolbar.center(row().center_y().child(title).children(rec));
        } else {
            toolbar = toolbar.leading(title.pl(8.0));
            if let Some(rec) = rec {
                toolbar = toolbar.leading(rec);
            }
        }
        for tool in tools.view {
            toolbar = toolbar.trailing(tool);
        }
    } else {
        if !crate::new_vm::connections(s).is_empty() {
            // An icon: the toolbar is narrow while the inspector is open.
            toolbar = toolbar.trailing(
                IconButton::new(&glyphs::PLUS)
                    .variant(IconButtonVariant::GhostMuted)
                    .label("New VM")
                    .shortcut("mod+n")
                    .on_press(crate::new_vm::open)
                    .build(&k)
                    .key("new-vm"),
            );
        }
        if let Some(scope) = scope(s, &k) {
            toolbar = toolbar.leading(scope);
        }
        // After Mine and Everyone's, giving way first. With no room for a few letters it
        // goes, as a sliver of one would read as noise; it keeps its place, so hiding it
        // doesn't move what it gave way to.
        let room = cx.layout_with("machines-title", |r| r[2] >= 40.0);
        toolbar = toolbar.leading(
            text(s.filter_name())
                .key("machines-title")
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .opacity(if room.unwrap_or(true) { 1.0 } else { 0.0 })
                .truncate()
                .shrink()
                .min_w(0.0)
                .pl(8.0),
        );
        if let Some(offline) = crate::online::badge(cx, &k) {
            toolbar = toolbar.trailing(offline);
        }
        toolbar = toolbar.trailing(
            Button::new("Refresh")
                .variant(ButtonVariant::GhostMuted)
                .shortcut("mod+r")
                .on_press(|s: &mut State| crate::connections::refresh(s, None))
                .build(&k)
                .key("refresh"),
        );
    }
    let toolbar = toolbar.trailing(
        IconButton::new(&shell::INSPECTOR)
            .variant(IconButtonVariant::GhostMuted)
            .expanded(s.ui.inspector.is_open())
            .label(if s.ui.inspector.is_open() {
                "Hide details"
            } else {
                "Show details"
            })
            .shortcut("mod+alt+i")
            .on_press(|s: &mut State| s.ui.inspector.toggle())
            .build(&k)
            .key("inspector-toggle"),
    );

    let main = match &s.ui.console {
        Some(c) => {
            let locked = cx.pointer_locked();
            crate::console::pane(c, s.ui.console_stats, s.ui.console_fit, locked, &k)
        }
        None => machines(s, &k, now),
    };
    // A window that has just narrowed or widened shows the sidebar as `fit_sidebar` will leave
    // it, so a narrow window never shows it for a frame.
    let narrow = cx.window_size().0 < SIDEBAR_BELOW;
    let mut pane = s.ui.sidebar;
    if narrow != s.ui.narrow {
        pane.set_open(!narrow && s.ui.wide_open);
    }
    let base = SplitView::new(main)
        .sidebar(
            &pane,
            |s: &mut State| &mut s.ui.sidebar,
            sidebar(&s.app, s, &k, &mut layer),
        )
        .inspector(&s.ui.inspector, |s: &mut State| &mut s.ui.inspector, {
            // The pane has the window's height; its sections can run longer.
            col()
                .key("inspector-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(inspector(selected, s, &k, now, &mut layer))
        })
        .toolbar(toolbar)
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .sidebar_padding(18.0, 10.0)
        .sidebar_toggle(
            SidebarToggle::new()
                .size(ControlSize::Large)
                .past_lights(16.0)
                .edge(18.0)
                .gap(4.0)
                .in_header(),
        )
        .reduced_motion(cx.is_reduced_motion())
        .build(&k);

    match &s.ui.modal {
        Modal::None => {}
        Modal::Confirm(c) => confirm_dialog(c, &s.app, &k, &mut layer),
        Modal::Connect(f) => crate::connect_form::dialog(f, &k, &mut layer),
        Modal::SignIn(f) => crate::sign_in::dialog(s, f, &k, &mut layer),
        Modal::TypeText(_) => crate::console::type_text_dialog(s, Place::Main, &k, &mut layer),
        Modal::Hardware(f) => crate::hardware::dialog(s, f, &k, &mut layer),
        Modal::Media(p) => crate::media::dialog(p, &k, &mut layer),
        Modal::NewVm(f) => crate::new_vm::dialog(s, f, &k, &mut layer),
        Modal::Boot(f) => crate::boot::dialog(s, f, &k, &mut layer),
        Modal::Nic(f) => crate::network::dialog(s, f, &k, &mut layer),
        Modal::TakeSnapshot(f) => crate::snapshots::take_dialog(f, &k, &mut layer),
        Modal::SnapshotConfirm(c) => crate::snapshots::confirm_dialog(c, &k, &mut layer),
        Modal::Vapp(f) => crate::vapp::dialog(f, &k, &mut layer),
        Modal::VideoSize(f) => crate::console::record::custom_dialog(f, &k, &mut layer),
        Modal::LinkHandler(app) => crate::link_handler::dialog(app, &k, &mut layer),
    }
    if let Exit::Asking(running) = s.ui.exit {
        confirm_dialog(&Confirm::Quit { running }, &s.app, &k, &mut layer);
    }
    crate::agents::ask_dialog(s, &k, &mut layer);
    // The main pane's console's capture message, the lease notices and "Back online" go with
    // the notices.
    let note = s.ui.console.as_ref();
    let note = note.and_then(|c| crate::console::note_toast(c, Place::Main, &k));
    let all: Vec<El> = notices(s, &k)
        .chain(note)
        .chain(crate::lease::toasts(s, &k))
        .chain(crate::online::toast(s, &k))
        .collect();
    if !all.is_empty() {
        let region = all.into_iter().fold(ToastRegion::new(), ToastRegion::toast);
        layer.push(region.build(&k));
    }
    rune_kit::root(base.on_layout(fit_sidebar), layer)
}

/// Below this window width the sidebar hides itself, leaving the table and the inspector room.
pub const SIDEBAR_BELOW: f32 = 1050.0;

/// How far the console's keys and its view controls must each stay from the toolbar's middle
/// for the console's title to sit there: about 180 points for the title between them.
const TITLE_HALF: f32 = 100.0;

/// Whether the console's title can sit in the middle of the toolbar, as last laid out. The
/// controls stay where they are wherever the title goes, so this doesn't flip back and forth.
fn title_in_middle(cx: &Cx<State>) -> bool {
    let Some(mid) = cx.layout_with("toolbar", |[x, _, w, _]| x + w / 2.0) else {
        return false;
    };
    let keys = cx.layout_with("console-keys-more", move |[x, _, w, _]| {
        mid - (x + w) >= TITLE_HALF
    });
    let view = cx.layout_with("console-capture-controls", move |[x, ..]| {
        x - mid >= TITLE_HALF
    });
    keys == Some(true) && view == Some(true)
}

/// Hides the sidebar as the window narrows, and gives it back as it was once the window
/// widens again; its toggle shows it meanwhile.
fn fit_sidebar(s: &mut State, [_, _, width, _]: [f32; 4]) {
    let narrow = width < SIDEBAR_BELOW;
    if narrow == std::mem::replace(&mut s.ui.narrow, narrow) {
        return;
    }
    if narrow {
        s.ui.wide_open = s.ui.sidebar.is_open();
    }
    s.ui.sidebar.set_open(!narrow && s.ui.wide_open);
}

/// Whether a dialog is up. Rune passes keys on meanwhile, and notices that come wait for it
/// to close, so none covers its buttons; the dialog shows its own errors.
pub fn dialog_open(s: &State) -> bool {
    !matches!((&s.ui.modal, s.ui.exit), (Modal::None, Exit::Running)) || crate::agents::asking(s)
}

/// "Mine" or "Everyone's" where the connections shown record owners, "All" for one connection
/// that doesn't (unfiltered, the title says "All machines"), and nothing until one has signed in.
/// Favorites has it too: under Mine the server lists only your machines, starred or not.
fn scope(s: &State, k: &Kit) -> Option<El> {
    if !owners(s)? {
        s.ui.filter.connection()?;
        let why = "This connection has no owners";
        let all = text("All").font(k.ty.ui_medium).color(k.c.text_muted);
        return Some(all.help(why).key("scope-all"));
    }
    // Mine still lists every machine of a connection that keeps no owners.
    let mixed = s.ui.filter.connection().is_none() && s.app.platforms.values().any(|p| !p.owners);
    let mine = if mixed {
        "Yours, plus all on connections without owners"
    } else {
        "Only machines you own"
    };
    let shown = Some(usize::from(s.app.show_all_vms));
    let scope = SegmentedControl::new(&["Mine", "Everyone's"], shown)
        .label("Show machines")
        .fit()
        .help(0, mine)
        .help(1, "Every machine you can see, including other people's")
        .on_pick(|s: &mut State, i, _| s.dispatch(Command::ShowAllVms(i == 1)));
    Some(scope.build(k).key("scope"))
}

/// Whether any connection shown records who owns each machine; `None` before one signed in.
fn owners(s: &State) -> Option<bool> {
    let shown = s.app.platforms.iter();
    let shown = shown.filter(|(id, _)| s.ui.filter.covers(**id));
    shown.map(|(_, p)| p.owners).reduce(|a, b| a || b)
}

pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // The window's shortcuts wait for the dialog.
    if dialog_open(s) {
        return false;
    }
    if shell::is_sidebar_toggle(ev) {
        s.ui.sidebar.toggle();
        return true;
    }
    if ev.is_command('i') && ev.mods.alt {
        s.ui.inspector.toggle();
        return true;
    }
    // A held ⌘R refreshes once, not on every repeat: each one could sign in again.
    if ev.is_command('r') {
        if !tx.key_repeat() {
            crate::connections::refresh(s, None);
        }
        return true;
    }
    if ev.is_command('n') {
        crate::new_vm::open(s);
        return matches!(s.ui.modal, Modal::NewVm(_));
    }
    false
}

// ── Overlays ────────────────────────────────────────────────────────────────────────────

fn confirm_dialog(c: &Confirm, app: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let (title, what, label): (String, std::borrow::Cow<'static, str>, &str) = match c {
        Confirm::Delete { target, vapp } => (
            format!("Delete {}?", target.name),
            crate::power::delete_text(vapp.as_deref()).into(),
            "Delete",
        ),
        Confirm::Power { op, target } => (
            format!("{} {}?", op.label(), target.name),
            "Unsaved work in it is lost.".into(),
            op.label(),
        ),
        Confirm::Remove { conn, name } => match app.transfers.iter().filter(|t| t.conn == *conn && t.is_running()).count() {
            0 => (
                format!("Remove {name}?"),
                "Your machines aren't touched.".into(),
                "Remove",
            ),
            n => (
                if n == 1 { format!("Remove {name} while a transfer runs?") } else { format!("Remove {name} while {n} transfers run?") },
                "Cancels them and deletes what they made so far.".into(),
                "Remove",
            ),
        },
        Confirm::Quit { running } => (
            if *running == 1 { "Quit while a transfer runs?".into() } else { format!("Quit while {running} transfers run?") },
            "Cancels them and deletes what they made so far. Cleanup can take a minute after the window closes.".into(),
            "Quit",
        ),
        Confirm::InstallTools { name, replaces, .. } => (
            format!("Install VMware Tools on {name}?"),
            tools_text(replaces.as_deref()).into(),
            "Install",
        ),
        Confirm::CancelTask { what, .. } => (
            format!("Cancel {what}?"),
            "What it has already done may stay done.".into(),
            "Cancel task",
        ),
        Confirm::Group { title, about, change, .. } => (title.clone(), about.clone().into(), change.label()),
    };
    let ok: Box<dyn Fn(&mut State)> = match c {
        Confirm::Power { target, op } => {
            let (vm, op, seen) = (target.vm.clone(), *op, target.seen);
            Box::new(move |s: &mut State| s.dispatch(Command::Power(vm.clone(), op, seen)))
        }
        Confirm::Delete { target, .. } => {
            let (vm, seen) = (target.vm.clone(), target.seen);
            Box::new(move |s: &mut State| {
                if let Some(e) = &s.engine {
                    e.delete_vm(vm.clone(), seen, |_| {});
                }
            })
        }
        Confirm::Remove { conn, .. } => {
            let conn = *conn;
            Box::new(move |s: &mut State| crate::connections::remove(s, conn))
        }
        Confirm::InstallTools { vm, seen, .. } => {
            let (vm, seen) = (vm.clone(), *seen);
            Box::new(move |s: &mut State| {
                if let Some(e) = &s.engine {
                    e.install_guest_tools(vm.clone(), seen, |_| {});
                }
            })
        }
        Confirm::Quit { .. } => Box::new(|s: &mut State| {
            if let Some(app) = &s.ui.console_windows.app {
                app.quit();
            }
        }),
        Confirm::CancelTask { task, .. } => {
            let task = task.clone();
            Box::new(move |s: &mut State| s.dispatch(Command::CancelTask(task.clone())))
        }
        Confirm::Group {
            group,
            change,
            seen,
            ..
        } => {
            let (group, change, seen) = (group.clone(), change.clone(), *seen);
            Box::new(move |s: &mut State| {
                s.dispatch(Command::ChangeGroup(group.clone(), change.clone(), seen))
            })
        }
    };
    // "Cancel" would read as the answer to "Cancel this task?".
    let dismiss = match c {
        Confirm::CancelTask { .. } => "Keep running",
        _ => "Cancel",
    };
    // The quit question can be up over another confirmation: it has its own key.
    let (key, close): (_, fn(&mut State)) = match c {
        Confirm::Quit { .. } => ("quit", |s| s.ui.exit = Exit::Running),
        _ => ("confirm", |s| s.ui.modal = Modal::None),
    };
    let buttons = row()
        .key("confirm-buttons")
        .gap(8.0)
        .child(
            Button::new(dismiss)
                .variant(ButtonVariant::Ghost)
                .on_press(close)
                .build(k)
                .key("confirm-cancel"),
        )
        .child(
            Button::new(label)
                .variant(
                    if matches!(c, Confirm::InstallTools { replaces: None, .. }) {
                        ButtonVariant::Submit
                    } else {
                        ButtonVariant::Danger
                    },
                )
                .on_press(move |s: &mut State| {
                    close(s);
                    ok(s);
                })
                .build(k)
                .key("confirm-ok"),
        );
    let mut dialog = Dialog::alert(key, title);
    // Removing a vApp snapshot loses nothing to warn of.
    if !what.is_empty() {
        dialog = dialog.description(what.into_owned());
    }
    let owner = match c {
        Confirm::Delete { target, .. } | Confirm::Power { target, .. } => target.owner.as_ref(),
        Confirm::Group { owner, .. } => owner.as_ref(),
        _ => None,
    };
    if let Some(owner) = owner {
        dialog = dialog.body_padded(true).child(owner.callout(k));
    }
    dialog
        .open(true)
        .fit()
        .width(400.0)
        .on_close(close)
        .footer(buttons)
        .build(k, layer);
}

/// What installing VMware Tools does, and what it takes out of the drive.
fn tools_text(replaces: Option<&str>) -> String {
    let what =
        "Inserts the installer in the CD/DVD drive. On Windows, press ⌘R and run D:\\setup64.exe.";
    match replaces {
        Some(iso) => format!(
            "{what} It takes the place of {iso}. Don't do this while an installer is still reading from that disc."
        ),
        None => what.into(),
    }
}

/// The padding the kit's `Dialog` gives its header, for a body that lines up with its title
/// but isn't padded all around as `Dialog::body_padded` pads it.
pub fn dialog_padding(k: &Kit) -> f32 {
    k.metrics
        .dialog
        .unwrap_or_else(|| rune_kit::DialogMetrics::kit(k))
        .padding
}

/// The engine's notices, but for those that came while the open dialog is up.
fn notices<'a>(s: &'a State, k: &'a Kit) -> impl Iterator<Item = El> + 'a {
    let held = |id| dialog_open(s) && id > s.ui.notices_seen;
    s.app.notices.iter().filter(move |n| !held(n.id)).map(|n| {
        let id = n.id;
        // An error interrupts a screen reader; a note waits its turn.
        let (lead, role) = match n.kind {
            NoticeKind::Error => (icon(k.glyph.circle_x, 16.0).color(k.c.danger.icon), "alert"),
            NoticeKind::Info => (icon(&glyphs::INFO, 16.0).color(k.c.info.icon), "status"),
        };
        // The headline is the title; the reason goes on the muted line under it.
        let (title, why) = n.text.split_once('\n').unwrap_or((&n.text, ""));
        let mut toast = Toast::new(format!("notice/{id}"), title).wrap_title(true);
        if !why.is_empty() {
            toast = toast.description(why);
        }
        toast
            .lead(lead)
            .role(role)
            .on_close(move |s: &mut State| s.dispatch(Command::DismissNotice(id)))
            .build(k)
    })
}
