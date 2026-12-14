//! Console protocol client for baud: RFB 3.3–3.8 (VNC) with the VMware MKS dialect used by
//! Cloud Director's console proxy and vSphere's WebMKS, and the QEMU dialect behind Proxmox
//! VE's `vncwebsocket`.
//!
//! Two layers:
//! - [`RfbClient`]: a sans-IO state machine. Bytes in, messages out, a decoded
//!   [`Framebuffer`], and [`RfbEvent`]s. Deterministic and tested with
//!   synthetic server streams.
//! - [`Connection`]: runs an [`RfbClient`] over a WebSocket (rustls) on a tokio runtime for a
//!   [`baud_core::ConsoleEndpoint`], handing frames and events to a [`FrameSink`].
//!
//! Input goes through an [`InputPolicy`] enforced inside the core, view-only by default.
//!
//! The VMware dialect was worked out by examining VMware's own clients, the WebMKS viewer
//! (`wmks.js`) and VMware Remote Console (VMRC), alongside the public RFB specs, and checked
//! against wire captures of our own sessions with Cloud Director's console proxy and ESXi.
//! Comments say "VMRC" where a detail came from it.

mod client;
mod cursor;
mod framebuffer;
mod input;
mod limits;
mod reader;
mod tight;
mod transport;
mod vmware;
mod vncauth;

/// Maximum clipboard message size in bytes.
pub const MAX_CLIPBOARD_BYTES: usize = limits::TEXT_BYTES;

pub use client::{CutText, Dialect, RfbClient, RfbConfig, RfbEvent};
pub use cursor::CursorShape;
pub use framebuffer::{Framebuffer, Rect};
pub use input::{
    CharKey, InputEvent, InputPolicy, KeyCode, KeyInput, SHIFT, UnknownKey, buttons, key_for_char,
    key_for_code, key_for_name, parse_chord, untypable,
};
pub use transport::{Connection, DisconnectReason, FrameSink};

/// Errors from the protocol core.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RfbError {
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("not supported: {0}")]
    Unsupported(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("decode error: {0}")]
    Decode(String),
    #[error("{resource} exceeds limit of {limit}")]
    Limit {
        resource: &'static str,
        limit: usize,
    },
}

/// RFB encoding numbers (RFC 6143 and the community registry).
pub mod enc {
    pub const RAW: i32 = 0;
    pub const COPY_RECT: i32 = 1;
    pub const TIGHT: i32 = 7;
    pub const TIGHT_PNG: i32 = -260;
    pub const DESKTOP_SIZE: i32 = -223;
    pub const EXT_DESKTOP_SIZE: i32 = -308;
    pub const LAST_RECT: i32 = -224;
    pub const CURSOR: i32 = -239;
    pub const QEMU_EXT_KEY: i32 = -258;
    pub const QEMU_LED_STATE: i32 = -261;
    /// Tight JPEG quality levels are -32 (0) … -23 (9).
    pub const JPEG_QUALITY_8: i32 = -24;
    pub const JPEG_QUALITY_9: i32 = -23;
    /// Tight compression levels are -256 (0) … -247 (9).
    pub const COMPRESS_LEVEL_6: i32 = -250;
}
