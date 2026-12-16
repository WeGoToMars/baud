//! The VM console for baud: a [`ConsoleSession`] runs the RFB / VMware MKS protocol
//! (`baud-rfb`) on a tokio runtime and publishes frames into a Rune [`rune::Pixels`];
//! [`ConsoleView`] draws them scaled to fit and turns pointer and keys into guest input.
//!
//! ```no_run
//! # use baud_console::{ConsoleSession, ConsoleView, InputPolicy};
//! # struct State { console: ConsoleSession }
//! # fn demo(rt: tokio::runtime::Handle, endpoint: baud_core::ConsoleEndpoint, app_handle: rune::AppHandle<State>) {
//! // on the UI thread, with the app's tokio runtime handle:
//! let console = ConsoleSession::connect_on(&rt, endpoint, InputPolicy::ViewOnly);
//! let h = app_handle.clone();
//! console.on_change(move || h.update(|_, _| {}));
//! // in the view:
//! # let state = State { console };
//! ConsoleView::new(&state.console).build::<State>()
//! # ;
//! # }
//! ```
//!
//! Input reaches the guest only from a session opened with [`InputPolicy::Full`].
//! [`MonitorView`] draws a session from a [`ConsoleMonitor`] and can't send input at all.

mod session;
mod stats;
mod view;

pub use baud_rfb::{
    DisconnectReason, InputEvent, InputPolicy, KeyCode, KeyInput, MAX_CLIPBOARD_BYTES, UnknownKey,
    buttons, key_for_char, key_for_code, parse_chord, untypable,
};
pub use session::{
    Capture, Changes, ClipboardActivity, ConsoleMonitor, ConsoleSession, ConsoleStatus,
    FitShortfall, TypeTextError, Typing, TypingProgress,
};
pub use stats::{ConsoleStats, Protocol};
pub use view::{ConsoleView, MonitorView, WindowKeys};
