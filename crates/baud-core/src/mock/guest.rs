//! The demo provider's guest: VMware Tools as each VM's `agent` says, and a made-up screen
//! (a terminal on a dark desktop) for running VMs. Tests can count calls and make every call
//! fail.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::MockProvider;
use crate::error::{Error, Result};
use crate::guest::{Guest, GuestStatus, GuestToolsKind, Thumbnail, ToolsState, ToolsVersionStatus};
use crate::ids::ObjectRef;
use crate::task::TaskHandle;
use crate::vm::{GuestAgentState, PowerState};

/// The demo screen's size: 4:3, like a VCD thumbnail.
pub const DEMO_SCREEN: (u32, u32) = (160, 120);

/// The drive's name while the mock's Tools installer is mounted.
pub const TOOLS_INSTALLER: &str = "VMware Tools installer";

#[derive(Default)]
pub(super) struct Knobs {
    status: AtomicU32,
    thumbnails: AtomicU32,
    fail: AtomicBool,
}

impl MockProvider {
    /// How many times [`Guest::status`] and [`Guest::thumbnail`] were called.
    pub fn guest_calls(&self) -> (u32, u32) {
        (
            self.guest.status.load(Ordering::Relaxed),
            self.guest.thumbnails.load(Ordering::Relaxed),
        )
    }

    /// Makes every guest call fail (`true`) or work again.
    pub fn fail_guest(&self, fail: bool) {
        self.guest.fail.store(fail, Ordering::Relaxed);
    }

    fn guest_check(&self) -> Result<()> {
        if self.guest.fail.load(Ordering::Relaxed) {
            return Err(Error::Network("the demo's guest is switched off".into()));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Guest for MockProvider {
    fn kind(&self) -> GuestToolsKind {
        GuestToolsKind::VmwareTools
    }

    fn has_thumbnails(&self) -> bool {
        true
    }

    async fn status(&self, vm: &ObjectRef) -> Result<GuestStatus> {
        self.reply(
            super::Call::GuestStatus,
            Some(vm),
            || -> Result<GuestStatus> {
                self.guest.status.fetch_add(1, Ordering::Relaxed);
                self.guest_check()?;
                let v = self.find(vm)?;
                let on = v.power == PowerState::On;
                let state = match v.agent {
                    GuestAgentState::NotInstalled => ToolsState::NotInstalled,
                    GuestAgentState::Running if on => ToolsState::Running,
                    GuestAgentState::Running | GuestAgentState::NotRunning => {
                        ToolsState::NotRunning
                    }
                    GuestAgentState::Unknown => ToolsState::Unknown,
                };
                let mut s = GuestStatus::new(GuestToolsKind::VmwareTools, state);
                if state != ToolsState::NotInstalled {
                    // The Windows-ish names get an old Tools; the rest the distribution's open-vm-tools.
                    let old = v
                        .guest_os
                        .as_deref()
                        .is_some_and(|os| os.contains("FreeBSD"));
                    s.version = Some(if old { "11.3.5" } else { "12.3.0" }.into());
                    s.version_status = Some(if old {
                        ToolsVersionStatus::UpgradeAvailable
                    } else {
                        ToolsVersionStatus::Unmanaged
                    });
                }
                if state == ToolsState::Running {
                    s.hostname = Some(v.name.clone());
                    s.os = v.guest_os.clone();
                }
                Ok(s)
            },
        )
        .await
    }

    async fn thumbnail(&self, vm: &ObjectRef) -> Result<Option<Thumbnail>> {
        self.guest.thumbnails.fetch_add(1, Ordering::Relaxed);
        self.guest_check()?;
        let v = self.find(vm)?;
        if v.power != PowerState::On {
            return Ok(None);
        }
        let (w, h) = DEMO_SCREEN;
        Ok(Thumbnail::rgba(w, h, demo_screen(w, h, &v.name)))
    }

    /// Replaces the first drive's content with the installer and finishes at once.
    async fn install_tools(&self, vm: &ObjectRef) -> Result<TaskHandle> {
        self.reply(super::Call::InstallTools, Some(vm), || self.mount_tools(vm))
            .await
    }
}

/// A dark desktop with a terminal window whose lines depend on `seed`, so each VM looks its
/// own.
fn demo_screen(w: u32, h: u32, seed: &str) -> Vec<u8> {
    let hash = seed.bytes().fold(2166136261u32, |a, b| {
        (a ^ u32::from(b)).wrapping_mul(16777619)
    });
    let mut px = vec![0u8; (w * h * 4) as usize];
    let (tx0, ty0, tx1, ty1) = (w / 10, h / 8, w - w / 10, h - h / 6);
    for y in 0..h {
        for x in 0..w {
            // Desktop: a soft vertical gradient.
            let t = y as f32 / h as f32;
            let mut c = [
                (28.0 + 20.0 * t) as u8,
                (34.0 + 26.0 * t) as u8,
                (52.0 + 40.0 * t) as u8,
            ];
            if y >= h - 8 {
                c = [18, 20, 26]; // Taskbar.
            }
            if (tx0..tx1).contains(&x) && (ty0..ty1).contains(&y) {
                c = if y < ty0 + 7 {
                    [58, 60, 68]
                } else {
                    [12, 13, 16]
                };
                // Text lines: one every 5 rows, a seeded length each.
                let row = (y.saturating_sub(ty0 + 10)) / 5;
                let len = (hash.rotate_left(row * 5) % (tx1 - tx0 - 12)) + 6;
                if y >= ty0 + 10
                    && (y - ty0 - 10) % 5 < 2
                    && x >= tx0 + 4
                    && x < tx0 + 4 + len
                    && y < ty1 - 4
                {
                    c = if row == 0 {
                        [120, 220, 140]
                    } else {
                        [190, 196, 204]
                    };
                }
            }
            let i = ((y * w + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
    px
}
