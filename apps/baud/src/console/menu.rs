//! Console toolbar dropdowns that give keyboard focus back to the guest when they close.

use rune::{El, Icon, Tx};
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
    /// Builds the button and adds the open menu to `layer`. With no guest screen, Rune returns
    /// focus to the button when the menu closes.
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
        items(Menu::new(self.key))
            .label(self.label)
            .trigger(trigger)
            .open(open)
            .placement(Placement::BottomEnd)
            // The menu would hand focus back to its button; the keyboard belongs to the guest.
            .on_close_tx(|s: &mut State, tx: &mut Tx| {
                s.ui.popup = Popup::None;
                tx.focus_when_shown("console", false);
            })
            .build(k, layer)
    }
}

/// Closes the open menu and gives the keyboard back to the guest, for a menu item that's done.
pub fn done(s: &mut State, tx: &mut Tx) {
    s.ui.popup = Popup::None;
    tx.focus_when_shown("console", false);
}
