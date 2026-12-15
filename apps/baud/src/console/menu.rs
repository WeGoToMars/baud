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
    /// The menu is open while `s.ui.popup` is this.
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
        let open = s.ui.popup == self.popup;
        let popup = self.popup;
        let trigger = IconButton::new(self.icon)
            .variant(IconButtonVariant::GhostMuted)
            .label(self.label)
            .help(self.off.unwrap_or(self.label))
            .disabled(self.off.is_some())
            .on_press(move |s: &mut State| s.ui.popup.toggle(popup.clone()))
            .build(k)
            .key(format!("{}-more", self.key))
            .keyboard_focus_only()
            .preserve_focus_on_press(true);
        items(Menu::new(self.key).placement(Placement::BottomEnd))
            .label(self.label)
            .trigger(trigger)
            .open(open)
            .focus_return("console")
            .on_close(done)
            .build(k, layer)
    }
}

/// Selecting an item still has to close the controlled menu.
pub fn done(s: &mut State) {
    s.ui.popup = Popup::None;
}
