//! Console toolbar dropdowns that give keyboard focus back to the guest when they close.

use rune::{El, Icon};
use rune_kit::{IconButton, IconButtonVariant, Kit, Menu, Placement};

use crate::{Popup, State};

/// A Tab-accessible button and the menu it opens.
pub struct MenuButton {
    /// The menu's key: the button is keyed `{key}-more`.
    pub key: &'static str,
    pub icon: &'static Icon,
    /// The menu's and the button's name, such as "Capture options".
    pub label: &'static str,
    /// The menu, as `s.ui.menu` names it.
    pub popup: Popup,
    /// Why the button is off, if it is.
    pub off: Option<&'static str>,
}

impl MenuButton {
    /// Builds the button and returns focus to the guest when its menu closes.
    pub fn build(
        self,
        s: &State,
        items: impl FnOnce(Menu) -> Menu,
        k: &Kit,
        layer: &mut Vec<El>,
    ) -> El {
        let trigger = IconButton::new(self.icon)
            .variant(IconButtonVariant::GhostMuted)
            .label(self.label)
            .help(self.off.unwrap_or(self.label))
            .disabled(self.off.is_some())
            .build(k)
            .key(format!("{}-more", self.key))
            .keyboard_focus_only()
            .preserve_focus_on_press(true);
        let menu = Menu::new(self.key).placement(Placement::BottomEnd);
        let menu = s.ui.menu.bind(menu, self.popup, |s| &mut s.ui.menu);
        items(menu)
            .label(self.label)
            .trigger(trigger)
            .focus_return("console")
            .build(k, layer)
    }
}
