//! Boot options: which firmware a VM has, Secure Boot, the pause before it boots, entering the
//! firmware's setup on the next boot, and the boot order. [`BootConfig::check`] holds the rules
//! every platform shares (Secure Boot needs EFI and a VM that's off), so the UI can explain a
//! refusal before anything is sent and providers refuse the same things on their side.
//!
//! Each field is `None` where the platform doesn't have it (Proxmox has no boot delay; Cloud
//! Director doesn't expose the boot order), and the UI leaves it out.

use crate::error::{Error, Result};
use crate::hardware::{Problem, SHUT_DOWN_FIRST};
use crate::ids::ObjectRef;
use crate::task::TaskHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Firmware {
    Bios,
    Efi,
}

impl Firmware {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bios => "BIOS",
            Self::Efi => "EFI",
        }
    }
}

/// One device in the boot order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootDevice {
    /// The provider's id for it (Proxmox `scsi0`, vSphere's device key).
    pub id: String,
    /// What people call it: "Hard disk 1", "CD/DVD drive", "Network adapter 1".
    pub label: String,
}

/// What may change, and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootRules {
    /// The longest boot delay the platform takes.
    pub max_delay_ms: u32,
    /// Changing the delay needs the VM off.
    pub delay_needs_off: bool,
    /// Turning Secure Boot on or off needs the VM off.
    pub secure_boot_needs_off: bool,
    /// Changing the boot order needs the VM off.
    pub order_needs_off: bool,
}

/// A VM's current boot options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootConfig {
    pub firmware: Option<Firmware>,
    /// `None` where the platform doesn't say, or can't change it.
    pub secure_boot: Option<bool>,
    /// The pause before booting, which gives time for "Press any key to boot from CD".
    pub delay_ms: Option<u32>,
    /// The VM stops in its firmware's setup on the next boot (the flag clears itself then).
    pub enter_setup: Option<bool>,
    /// Devices in the order they're tried.
    pub order: Option<Vec<BootDevice>>,
    pub rules: BootRules,
}

/// What to change. `None` keeps the current value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootChange {
    pub delay_ms: Option<u32>,
    pub enter_setup: Option<bool>,
    pub secure_boot: Option<bool>,
    /// Device ids, first tried first. Every device in the current order, rearranged.
    pub order: Option<Vec<String>>,
}

impl BootChange {
    pub fn is_empty(&self) -> bool {
        self.delay_ms.is_none()
            && self.enter_setup.is_none()
            && self.secure_boot.is_none()
            && self.order.is_none()
    }

    /// Only "enter setup on the next boot".
    pub fn enter_setup() -> Self {
        Self {
            enter_setup: Some(true),
            ..Default::default()
        }
    }
}

/// Which option a [`Problem`] is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BootPart {
    Delay,
    EnterSetup,
    SecureBoot,
    Order,
}

/// "No delay", "3 s", "1.5 s".
pub fn delay_label(ms: u32) -> String {
    if ms == 0 {
        return "No delay".into();
    }
    let text = format!("{:.1}", f64::from(ms) / 1000.0);
    format!("{} s", text.trim_end_matches('0').trim_end_matches('.'))
}

impl BootConfig {
    /// Everything wrong with `change` for this VM, given whether it is running. Empty means
    /// the change may be sent.
    pub fn check(&self, change: &BootChange, powered_on: bool) -> Vec<Problem<BootPart>> {
        let change = self.trim(change);
        let mut out = Vec::new();
        let mut problem = |part, message: &str| {
            out.push(Problem {
                part,
                message: message.into(),
            })
        };
        let r = &self.rules;
        if let Some(ms) = change.delay_ms {
            if self.delay_ms.is_none() {
                problem(BootPart::Delay, "There's no boot delay here.");
            } else if ms > r.max_delay_ms {
                problem(
                    BootPart::Delay,
                    &format!("Pick at most {}.", delay_label(r.max_delay_ms)),
                );
            } else if powered_on && r.delay_needs_off {
                problem(BootPart::Delay, SHUT_DOWN_FIRST);
            }
        }
        if change.enter_setup.is_some() && self.enter_setup.is_none() {
            problem(
                BootPart::EnterSetup,
                "This platform can't stop in the firmware's setup.",
            );
        }
        if change.secure_boot.is_some() {
            if self.secure_boot.is_none() {
                problem(BootPart::SecureBoot, "Secure Boot can't be changed here.");
            } else if self.firmware != Some(Firmware::Efi) {
                problem(BootPart::SecureBoot, "Secure Boot needs EFI firmware.");
            } else if powered_on && r.secure_boot_needs_off {
                problem(BootPart::SecureBoot, SHUT_DOWN_FIRST);
            }
        }
        if let Some(order) = &change.order {
            match &self.order {
                None => problem(BootPart::Order, "The boot order can't be changed here."),
                Some(now) => {
                    let mut a: Vec<&str> = order.iter().map(String::as_str).collect();
                    let mut b: Vec<&str> = now.iter().map(|d| d.id.as_str()).collect();
                    a.sort_unstable();
                    b.sort_unstable();
                    if a != b {
                        problem(BootPart::Order, "The devices changed; reopen to try again.");
                    } else if powered_on && r.order_needs_off {
                        problem(BootPart::Order, SHUT_DOWN_FIRST);
                    }
                }
            }
        }
        out
    }

    /// `change` without the parts that wouldn't change anything.
    pub fn trim(&self, change: &BootChange) -> BootChange {
        let order_now = self
            .order
            .as_ref()
            .map(|o| o.iter().map(|d| d.id.clone()).collect::<Vec<_>>());
        BootChange {
            delay_ms: change.delay_ms.filter(|&d| Some(d) != self.delay_ms),
            enter_setup: change.enter_setup.filter(|&e| Some(e) != self.enter_setup),
            secure_boot: change.secure_boot.filter(|&s| Some(s) != self.secure_boot),
            order: change
                .order
                .clone()
                .filter(|o| Some(o) != order_now.as_ref()),
        }
    }

    /// One line per change, e.g. "Boot delay 0 s to 5 s", for a summary before applying.
    pub fn describe(&self, change: &BootChange) -> Vec<String> {
        let change = self.trim(change);
        let on_off = |b: bool| if b { "on" } else { "off" };
        let delay = |ms: u32| {
            if ms == 0 {
                "0 s".into()
            } else {
                delay_label(ms)
            }
        };
        let mut out = Vec::new();
        if let Some(ms) = change.delay_ms {
            out.push(format!(
                "Boot delay {} to {}",
                delay(self.delay_ms.unwrap_or(0)),
                delay(ms)
            ));
        }
        if let Some(e) = change.enter_setup {
            out.push(if e {
                "Enter firmware setup on next boot".into()
            } else {
                "Boot normally next time".into()
            });
        }
        if let Some(s) = change.secure_boot {
            out.push(format!("Secure Boot {}", on_off(s)));
        }
        if let Some(order) = &change.order {
            let names: Vec<&str> = order
                .iter()
                .filter_map(|id| {
                    self.order
                        .as_ref()?
                        .iter()
                        .find(|d| &d.id == id)
                        .map(|d| d.label.as_str())
                })
                .collect();
            out.push(format!("Boot order {}", names.join(", ")));
        }
        out
    }
}

/// Reading and changing a VM's boot options.
#[async_trait::async_trait]
pub trait Boot: Send + Sync {
    async fn get(&self, vm: &ObjectRef) -> Result<BootConfig>;
    /// Applies `change`, refusing what [`BootConfig::check`] refuses for the VM's current state
    /// before asking the server.
    async fn apply(&self, vm: &ObjectRef, change: &BootChange) -> Result<TaskHandle> {
        let _ = (vm, change);
        Err(Error::Unsupported {
            what: "changing boot options",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> BootConfig {
        BootConfig {
            firmware: Some(Firmware::Efi),
            secure_boot: Some(true),
            delay_ms: Some(0),
            enter_setup: Some(false),
            order: Some(vec![
                BootDevice {
                    id: "disk".into(),
                    label: "Hard disk 1".into(),
                },
                BootDevice {
                    id: "cd".into(),
                    label: "CD/DVD drive".into(),
                },
            ]),
            rules: BootRules {
                max_delay_ms: 10_000,
                delay_needs_off: false,
                secure_boot_needs_off: true,
                order_needs_off: false,
            },
        }
    }

    /// Each problem's part, and whether it asks for the VM to be shut down.
    fn parts(p: &[Problem<BootPart>]) -> Vec<(BootPart, bool)> {
        p.iter()
            .map(|p| (p.part, p.message == SHUT_DOWN_FIRST))
            .collect()
    }

    #[test]
    fn delay_and_setup_change_while_running_secure_boot_does_not() {
        let c = config();
        let change = BootChange {
            delay_ms: Some(5000),
            enter_setup: Some(true),
            secure_boot: Some(false),
            order: None,
        };
        assert!(c.check(&change, false).is_empty());
        assert_eq!(
            parts(&c.check(&change, true)),
            [(BootPart::SecureBoot, true)]
        );
        assert_eq!(c.check(&change, true)[0].message, SHUT_DOWN_FIRST);
    }
}
