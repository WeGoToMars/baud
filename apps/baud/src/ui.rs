//! The window's own state, which the engine doesn't hold ([`Ui`]), and the dialogs, menus and
//! confirmations it can show.

use std::collections::HashMap;
use std::time::SystemTime;

use baud_core::tuning::TYPE_INTERVAL;
use baud_core::{ConnectionId, ObjectRef, PowerOp};
use rune::AppHandle;
use rune_kit::shell::PaneState;
use rune_kit::{Menu, MenuState, TableState};

use crate::rows::Filter;
use crate::{
    State, about, about_baud, attention, boot, config, connect_form, connections, console,
    console_window, guest, hardware, lease, link_handler, media, network, new_vm, online, power,
    rows, sign_in, snapshots, usage, vapp, view,
};

/// The window's own state, which the engine's updates leave alone: pane sizes, the table's
/// selection and sort, which connection the list shows, and the open dialog and menu.
pub struct Ui {
    pub table: TableState,
    pub sidebar: PaneState,
    /// The window was narrower than [`view::SIDEBAR_BELOW`] when last laid out.
    pub narrow: bool,
    /// Whether the sidebar was open before the window narrowed, for when it widens again.
    pub wide_open: bool,
    pub inspector: PaneState,
    /// What the table lists: the sidebar row selected.
    pub filter: Filter,
    /// The starred machines and groups (`favorites.rs`).
    pub favorites: config::favorites::Favorites,
    /// The table's rows, filtered, grouped and in its sort order.
    pub rows: Vec<rows::Row>,
    /// Each shown row's index in `rows`, by its table key.
    pub row_at: std::collections::HashMap<String, usize>,
    /// The groups the user closed. They start open, and stay closed until baud quits.
    pub closed: std::collections::HashSet<ObjectRef>,
    /// The engine's last notice before the open dialog: later ones wait for it to close.
    pub notices_seen: u64,
    /// How many machines each connection has, for the sidebar.
    pub counts: std::collections::HashMap<ConnectionId, usize>,
    pub modal: Modal,
    /// Fences what dialogs and consoles ask the engine: each request takes its own attempt, so
    /// an answer for one that closed, moved or asked again changes nothing.
    pub seq: rune::machine::Seq,
    pub menu: Menus,
    /// The console shown in the main pane, if one is open.
    pub console: Option<console::Console>,
    /// Whether the console's status bar (frame rate, resolution, traffic) is shown.
    pub console_stats: bool,
    /// Whether consoles keep the guest's resolution matched to their pane or window (VMware
    /// Tools, or a display the server can resize).
    pub console_fit: bool,
    /// Consoles in pop-out and picture-in-picture windows.
    pub console_windows: console_window::ConsoleWindows,
    /// `vmrc://` links that came before the app was ready (the one it launched with), for
    /// `on_ready` to open (`links.rs`).
    pub launch_links: Vec<Result<baud_core::vmrc::Link, baud_core::vmrc::LinkError>>,
    /// The sidebar's connections in edit mode (`connections/edit.rs`).
    pub conn_edit: Option<connections::edit::Editing>,
    /// Flashing the main window when work ends or an agent asks (`attention.rs`).
    pub attention: attention::Attention,
    /// The "Type text" dialog's delay between keys, in milliseconds, as last used.
    pub type_delay_ms: u32,
    pub console_typing: config::console_typing::Settings,
    /// The screenshot settings, and a screenshot on its way to the clipboard.
    pub capture: console::CaptureUi,
    /// The ISO picker's uploads under way, and the store last used on each connection.
    pub iso_uploads: media::Uploads,
    /// The ffmpeg recordings use, and the recordings finishing their files.
    pub record: console::RecordUi,
    /// Inspector sections the user opened or closed; the rest follow their defaults.
    pub sections: std::collections::HashMap<view::Section, bool>,
    /// Whether the app is asking to quit or signing out to do so.
    pub exit: Exit,
    /// Machines being powered on whose console opens as soon as they run, with their names.
    pub console_when_on: std::collections::HashMap<ObjectRef, String>,
    /// The guest's screen thumbnail and the window's focus (`guest.rs`).
    pub guest: guest::GuestUi,
    /// The Usage section's range and hovered chart.
    pub usage: usage::UsageUi,
    /// The lease notices of this run.
    pub leases: lease::LeaseUi,
    /// The notes being edited in the About section.
    pub notes: HashMap<ObjectRef, about::NotesEdit>,
    /// The About baud window.
    pub about: about_baud::Window,
    /// Whether vmrc:// links open in baud.
    pub links: link_handler::Links,
    /// The "Back online" notice (`online.rs`).
    pub online: online::Online,
    /// Whether the sidebar's Activity list is collapsed. It starts so on every launch and
    /// isn't saved.
    pub activity_collapsed: bool,
    /// The Activity task whose details show.
    pub activity_open: Option<baud_core::TaskRef>,
    /// The time "5 min ago" and lease ends count from. Each engine update and clock change sets
    /// it, and so does `poll` once a minute while one shows.
    pub now: SystemTime,
}

/// The dialog up over the window, if any. There's one at a time ([`Ui::open`]).
#[allow(clippy::large_enum_variant)] // one, held in `State`
pub enum Modal {
    None,
    Confirm(Confirm),
    /// "Add connection".
    Connect(connect_form::ConnectForm),
    /// Typing the credentials for a connection whose stored ones didn't work.
    SignIn(sign_in::SignIn),
    /// "Type text", in the window of the console it types into.
    TypeText(console::TypeText),
    Hardware(hardware::HardwareForm),
    /// "Insert ISO".
    Media(media::IsoPicker),
    NewVm(new_vm::NewVmForm),
    Boot(boot::BootForm),
    /// Editing, adding or removing a network adapter.
    Nic(network::NicForm),
    TakeSnapshot(snapshots::TakeForm),
    /// Reverting to or deleting a snapshot, waiting for the user to confirm it.
    SnapshotConfirm(snapshots::SnapConfirm),
    /// A recording's custom video size.
    VideoSize(console::CustomSize),
    /// Renaming a vApp, its lease lengths or its owner.
    Vapp(vapp::Form),
    /// Whether vmrc:// links should open in baud instead of the app named.
    LinkHandler(String),
}

/// A menu of the main window or a console's toolbar. A machine's menus show only while that
/// machine is selected, so one opened on a machine never acts on another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Popup {
    /// The inspector's "More" menu of a machine, or of a vApp.
    PowerMore(ObjectRef),
    /// The menu beside Power on.
    Start(ObjectRef),
    /// A snapshot's ⋯ menu.
    Snapshot(ObjectRef),
    /// A toolbar menu of the console there.
    ConsoleMenu(console::Place, console::ToolMenu),
}

impl Ui {
    /// Opens `m` unless a dialog is up already, and says whether it did. Only another window can
    /// ask while one is up (a window's controls are behind its own dialog), so the window
    /// showing that dialog comes to the front instead.
    pub fn open(&mut self, m: Modal) -> bool {
        let w = &self.console_windows;
        match &self.modal {
            Modal::None => {
                self.modal = m;
                return true;
            }
            Modal::TypeText(t) if let console::Place::Slot(i) = t.place => {
                console_window::focus(w, i)
            }
            _ => w.app.iter().for_each(AppHandle::focus),
        }
        false
    }
}

/// The menus of the main window and the consoles' toolbars.
pub type Menus = OpenMenu<Popup>;

/// Which menu of a group is open, as a `T` names it, and Rune's state for it: one menu of the
/// group is open at a time.
#[derive(Clone, Debug)]
pub struct OpenMenu<T> {
    which: Option<T>,
    state: MenuState,
}

impl<T> Default for OpenMenu<T> {
    fn default() -> Self {
        Self {
            which: None,
            state: MenuState::new(),
        }
    }
}

impl<T: Clone + PartialEq + 'static> OpenMenu<T> {
    /// The open menu, if one is.
    pub fn which(&self) -> Option<&T> {
        self.which.as_ref().filter(|_| self.state.is_open())
    }

    /// Whether menu `t` is open.
    pub fn is(&self, t: &T) -> bool {
        self.which() == Some(t)
    }

    pub fn open(&mut self, t: T) {
        self.which = Some(t);
        self.state.open();
    }

    pub fn close(&mut self) {
        self.state.close();
    }

    /// Binds `menu` as menu `t` of the `OpenMenu` that `at` reaches. Its trigger toggles it, and
    /// Escape, a press outside or picking an item closes it.
    pub fn bind(&self, menu: Menu, t: T, at: fn(&mut State) -> &mut Self) -> Menu {
        static CLOSED: MenuState = MenuState::new();
        let state = match self.which.as_ref() == Some(&t) {
            true => &self.state,
            false => &CLOSED,
        };
        // The trigger toggles the one state all the menus share: another menu's trigger
        // takes it over instead.
        menu.open_state(state, move |s: &mut State| &mut at(s).state)
            .on_toggle(move |s: &mut State| {
                let m = at(s);
                if m.which.as_ref() != Some(&t) {
                    m.open(t.clone());
                }
            })
    }
}

/// Whether the app is on its way out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Running,
    /// Asking whether to quit while this many uploads and new VMs run, over any open dialog.
    Asking(usize),
}

/// Something destructive waiting for the user to confirm it.
pub enum Confirm {
    Power {
        target: power::Target,
        op: PowerOp,
    },
    /// Delete a machine and its disks, and `vapp`, the vApp that goes with its last machine.
    Delete {
        target: power::Target,
        vapp: Option<String>,
    },
    /// Forget a connection: log out, and drop it from the file and the keychain.
    Remove {
        conn: ConnectionId,
        name: String,
    },
    /// Quit while uploads or new VMs are on their way ([`Exit::Asking`]).
    Quit {
        running: usize,
    },
    /// Put the VMware Tools installer in the VM's CD/DVD drive, taking the place of `replaces`.
    InstallTools {
        vm: ObjectRef,
        /// The machine as it was when the dialog opened.
        seen: baud_engine::Seen,
        name: String,
        replaces: Option<String>,
    },
    /// Ask the server to stop a task of the user's; `what` is "Clone on web".
    CancelTask {
        task: baud_core::TaskRef,
        what: String,
    },
    /// A change to a whole vApp that loses work or can't be undone, as `about` says.
    Group {
        group: ObjectRef,
        change: baud_core::GroupChange,
        /// The machines it had when the dialog opened.
        seen: baud_engine::Seen,
        title: String,
        about: String,
        owner: Option<power::Owner>,
    },
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            table: TableState::new(),
            sidebar: PaneState::new(232.0).range(180.0, 420.0),
            narrow: false,
            wide_open: true,
            inspector: PaneState::new(300.0).range(260.0, 460.0),
            filter: Filter::All,
            favorites: Default::default(),
            rows: Vec::new(),
            row_at: std::collections::HashMap::new(),
            closed: Default::default(),
            notices_seen: 0,
            counts: std::collections::HashMap::new(),
            modal: Modal::None,
            seq: Default::default(),
            menu: OpenMenu::default(),
            console: None,
            console_stats: true,
            console_fit: true,
            console_windows: Default::default(),
            launch_links: Vec::new(),
            conn_edit: None,
            attention: Default::default(),
            type_delay_ms: TYPE_INTERVAL.as_millis() as u32,
            console_typing: Default::default(),
            capture: Default::default(),
            iso_uploads: Default::default(),
            record: Default::default(),
            sections: std::collections::HashMap::new(),
            exit: Exit::Running,
            console_when_on: std::collections::HashMap::new(),
            guest: guest::GuestUi::default(),
            usage: Default::default(),
            leases: Default::default(),
            notes: HashMap::new(),
            about: Default::default(),
            links: Default::default(),
            online: Default::default(),
            activity_collapsed: true,
            activity_open: None,
            now: SystemTime::now(),
        }
    }
}
