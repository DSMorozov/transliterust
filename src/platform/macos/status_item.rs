//! Menu bar icon (slice S13). A click opens the settings panel in a popover.
//!
//! Slice S9 creates one [`MenuBar`] on the main thread and calls [`MenuBar::refresh`]
//! when the permission or another part of the status changes.

use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSImage, NSPopover, NSPopoverBehavior, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength, NSViewController,
};
use objc2_foundation::{NSObject, NSRectEdge, NSString, ns_string};

use super::settings_panel::{PanelModel, SettingsPanel};
use crate::platform::{AppControl, SettingsStore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconState {
    Normal,
    /// Switched off: the icon is dimmed.
    Off,
    /// The Accessibility permission is missing.
    Warning,
}

impl IconState {
    /// The missing permission wins over "off", because the user has to act on it.
    pub fn of(enabled: bool, accessibility: bool) -> Self {
        match (accessibility, enabled) {
            (false, _) => Self::Warning,
            (true, false) => Self::Off,
            (true, true) => Self::Normal,
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Self::Normal | Self::Off => "keyboard",
            Self::Warning => "exclamationmark.triangle",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Normal => "transliterust",
            Self::Off => "transliterust: off",
            Self::Warning => "transliterust: permission missing",
        }
    }
}

fn show_icon(item: &NSStatusItem, state: IconState, mtm: MainThreadMarker) {
    let Some(button) = item.button(mtm) else {
        return;
    };
    let description = NSString::from_str(state.description());
    match NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(state.symbol()),
        Some(&description),
    ) {
        Some(image) => {
            image.setTemplate(true);
            button.setImage(Some(&image));
        }
        None => button.setTitle(ns_string!("T")),
    }
    button.setAppearsDisabled(state == IconState::Off);
    button.setToolTip(Some(&description));
}

struct ToggleIvars {
    item: Retained<NSStatusItem>,
    popover: Retained<NSPopover>,
    panel: SettingsPanel,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Drop is not implemented.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ToggleIvars]
    struct ToggleTarget;

    impl ToggleTarget {
        #[unsafe(method(togglePanel:))]
        fn toggle_panel(&self, _sender: Option<&AnyObject>) {
            self.toggle();
        }
    }
);

impl ToggleTarget {
    fn toggle(&self) {
        let mtm = self.mtm();
        let ToggleIvars {
            item,
            popover,
            panel,
        } = self.ivars();
        if popover.isShown() {
            // SAFETY: the sender argument is nil.
            unsafe { popover.performClose(None) };
            return;
        }
        let Some(button) = item.button(mtm) else {
            return;
        };
        panel.open();
        popover.setContentSize(panel.view().fittingSize());
        // An accessory application must be activated for the popover to get the keyboard
        // (Esc) and to close on a click outside.
        NSApplication::sharedApplication(mtm).activate();
        popover.showRelativeToRect_ofView_preferredEdge(button.bounds(), &button, NSRectEdge::MinY);
    }
}

/// The icon in the menu bar together with its panel. Dropping it removes the icon.
pub struct MenuBar {
    target: Retained<ToggleTarget>,
}

impl MenuBar {
    pub fn new(
        mtm: MainThreadMarker,
        control: Rc<dyn AppControl>,
        store: Box<dyn SettingsStore>,
    ) -> Self {
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let icon_item = item.clone();
        let panel = SettingsPanel::new(
            mtm,
            PanelModel::new(control, store),
            Box::new(move |state| show_icon(&icon_item, state, mtm)),
        );

        let controller = NSViewController::new(mtm);
        controller.setView(panel.view());
        let popover = NSPopover::new(mtm);
        popover.setBehavior(NSPopoverBehavior::Transient);
        popover.setContentViewController(Some(&controller));

        let this = ToggleTarget::alloc(mtm).set_ivars(ToggleIvars {
            item,
            popover,
            panel,
        });
        // SAFETY: plain NSObject initialiser.
        let target: Retained<ToggleTarget> = unsafe { msg_send![super(this), init] };

        if let Some(button) = target.ivars().item.button(mtm) {
            // SAFETY: the action has the signature AppKit expects and the target lives as
            // long as `MenuBar`, which removes the item when dropped.
            unsafe {
                button.setTarget(Some(&target));
                button.setAction(Some(sel!(togglePanel:)));
            }
        }
        Self { target }
    }

    /// Reads the status again and updates the icon and the panel.
    pub fn refresh(&self) {
        let ivars = self.target.ivars();
        ivars.panel.refresh();
        if ivars.popover.isShown() {
            ivars
                .popover
                .setContentSize(ivars.panel.view().fittingSize());
        }
    }

    /// The hot key is ignored while the panel is in front.
    pub fn is_panel_shown(&self) -> bool {
        self.target.ivars().popover.isShown()
    }
}

impl Drop for MenuBar {
    fn drop(&mut self) {
        let ivars = self.target.ivars();
        // SAFETY: the sender argument is nil.
        unsafe { ivars.popover.performClose(None) };
        NSStatusBar::systemStatusBar().removeStatusItem(&ivars.item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_states() {
        assert_eq!(IconState::of(true, true), IconState::Normal);
        assert_eq!(IconState::of(false, true), IconState::Off);
        assert_eq!(IconState::of(true, false), IconState::Warning);
        assert_eq!(IconState::of(false, false), IconState::Warning);
    }

    #[test]
    fn warning_has_its_own_symbol() {
        assert_ne!(IconState::Warning.symbol(), IconState::Normal.symbol());
    }
}
