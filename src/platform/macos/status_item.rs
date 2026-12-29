//! Menu bar icon (slice S13). A click opens the settings panel in a popover.
//!
//! Slice S9 creates one [`MenuBar`] on the main thread and calls [`MenuBar::refresh`]
//! when the permission or another part of the status changes.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSImage, NSPopover, NSPopoverBehavior,
    NSPopoverDidCloseNotification, NSRunningApplication, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength, NSViewController, NSWorkspace,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSObject, NSObjectProtocol, NSRectEdge, NSString,
    ns_string,
};

use super::icon;
use super::settings_panel::{PanelModel, SettingsPanel};
use crate::core::key_caps::Caps;
use crate::core::types::Access;
use crate::platform::{AppControl, SettingsStore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconState {
    Normal,
    /// Switched off: the icon is dimmed.
    Off,
    /// Full access is missing, limited, or the event taps could not be created.
    Warning,
}

impl IconState {
    /// The missing permission wins over "off", because the user has to act on it.
    pub fn of(enabled: bool, access: Access) -> Self {
        match (access, enabled) {
            (Access::Granted, true) => Self::Normal,
            (Access::Granted, false) => Self::Off,
            _ => Self::Warning,
        }
    }

    /// The system symbol shown instead of the application's own icon.
    fn symbol(self) -> Option<&'static str> {
        match self {
            Self::Normal | Self::Off => None,
            Self::Warning => Some("exclamationmark.triangle"),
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

/// What the icon shows, so that it is drawn again only when that changes.
#[derive(Clone, Copy, Debug, Default)]
struct Shown {
    /// `None` until the panel has read the status for the first time.
    state: Option<IconState>,
    caps: Caps,
}

impl Shown {
    /// Takes the new letters; the state to draw with, if the picture changes by them.
    fn letters(&mut self, caps: Caps) -> Option<IconState> {
        if std::mem::replace(&mut self.caps, caps) == caps {
            return None;
        }
        // The warning triangle has no letters.
        self.state.filter(|state| state.symbol().is_none())
    }
}

fn show_icon(item: &NSStatusItem, state: IconState, caps: Caps, mtm: MainThreadMarker) {
    let Some(button) = item.button(mtm) else {
        return;
    };
    let description = NSString::from_str(state.description());
    let image = match state.symbol() {
        Some(symbol) => NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(symbol),
            Some(&description),
        ),
        None => Some(icon::key_caps(caps, state.description())),
    };
    match image {
        Some(image) => {
            image.setTemplate(true);
            button.setImage(Some(&image));
            button.setTitle(ns_string!(""));
        }
        None => button.setTitle(ns_string!("T")),
    }
    button.setAppearsDisabled(state == IconState::Off);
    button.setToolTip(Some(&description));
}

/// Name of the notification that asks for the panel to be closed. Posted on the main thread
/// when the event tap saw Esc while the panel was shown: the panel itself gets no keys when
/// the system did not activate the application.
pub const CLOSE_PANEL: &str = "local.transliterust.closePanel";

/// Whether closing the panel must bring the previous application back: not if the user
/// has already gone elsewhere.
fn should_give_back(front: Option<i32>, own: i32) -> bool {
    front == Some(own)
}

fn own_pid() -> i32 {
    NSRunningApplication::currentApplication().processIdentifier()
}

struct ToggleIvars {
    /// The application that was in front when the panel was opened.
    previous: RefCell<Option<Retained<NSRunningApplication>>>,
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

        #[unsafe(method(closePanel:))]
        fn close_panel(&self, _notification: &NSNotification) {
            // SAFETY: the sender argument is nil. Does nothing if the panel is closed.
            unsafe { self.ivars().popover.performClose(None) };
        }

        #[unsafe(method(panelClosed:))]
        fn panel_closed(&self, _notification: &NSNotification) {
            self.give_back();
        }
    }
);

impl ToggleTarget {
    fn toggle(&self) {
        let mtm = self.mtm();
        let ToggleIvars {
            previous,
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
        let front = NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .filter(|app| app.processIdentifier() != own_pid());
        previous.replace(front);
        let application = NSApplication::sharedApplication(mtm);
        // `activate` exists since macOS 14.
        if application.respondsToSelector(sel!(activate)) {
            application.activate();
        } else {
            #[allow(deprecated)]
            application.activateIgnoringOtherApps(true);
        }
        popover.showRelativeToRect_ofView_preferredEdge(button.bounds(), &button, NSRectEdge::MinY);
        // The system may decline the activation; the key window still takes Esc then.
        if let Some(window) = panel.view().window() {
            window.makeKeyWindow();
        }
    }
}

impl ToggleTarget {
    /// Without this the application stays active with no window and typing goes nowhere.
    fn give_back(&self) {
        let Some(previous) = self.ivars().previous.take() else {
            return;
        };
        let front = NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|app| app.processIdentifier());
        if should_give_back(front, own_pid()) {
            let application = NSApplication::sharedApplication(self.mtm());
            // Since macOS 14; before that no yielding is needed.
            if application.respondsToSelector(sel!(yieldActivationToApplication:)) {
                application.yieldActivationToApplication(&previous);
            }
            previous.activateWithOptions(NSApplicationActivationOptions::empty());
        }
    }
}

/// The icon in the menu bar together with its panel. Dropping it removes the icon.
pub struct MenuBar {
    target: Retained<ToggleTarget>,
    shown: Rc<Cell<Shown>>,
}

impl MenuBar {
    pub fn new(
        mtm: MainThreadMarker,
        control: Rc<dyn AppControl>,
        store: Box<dyn SettingsStore>,
    ) -> Self {
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let icon_item = item.clone();
        let shown = Rc::new(Cell::new(Shown::default()));
        let for_panel = shown.clone();
        let panel = SettingsPanel::new(
            mtm,
            PanelModel::new(control, store),
            Box::new(move |state| {
                let mut now = for_panel.get();
                now.state = Some(state);
                for_panel.set(now);
                show_icon(&icon_item, state, now.caps, mtm);
            }),
        );

        let controller = NSViewController::new(mtm);
        controller.setView(panel.view());
        let popover = NSPopover::new(mtm);
        popover.setBehavior(NSPopoverBehavior::Transient);
        popover.setContentViewController(Some(&controller));

        let this = ToggleTarget::alloc(mtm).set_ivars(ToggleIvars {
            previous: RefCell::new(None),
            item,
            popover,
            panel,
        });
        // SAFETY: plain NSObject initialiser.
        let target: Retained<ToggleTarget> = unsafe { msg_send![super(this), init] };

        // SAFETY: the selector takes one NSNotification; `Drop` removes the observer.
        unsafe {
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                &target,
                sel!(panelClosed:),
                Some(NSPopoverDidCloseNotification),
                Some(&target.ivars().popover),
            );
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                &target,
                sel!(closePanel:),
                Some(&NSString::from_str(CLOSE_PANEL)),
                None,
            );
        }

        if let Some(button) = target.ivars().item.button(mtm) {
            // SAFETY: the action has the signature AppKit expects and the target lives as
            // long as `MenuBar`, which removes the item when dropped.
            unsafe {
                button.setTarget(Some(&target));
                button.setAction(Some(sel!(togglePanel:)));
            }
        }
        Self { target, shown }
    }

    /// Puts the letter of the active layout in front.
    pub fn set_caps(&self, caps: Caps) {
        let mut now = self.shown.get();
        let redraw = now.letters(caps);
        self.shown.set(now);
        if let Some(state) = redraw {
            let mtm = self.target.mtm();
            show_icon(&self.target.ivars().item, state, caps, mtm);
        }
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
        // SAFETY: the observer was added in `new`.
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(&self.target) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_states() {
        assert_eq!(IconState::of(true, Access::Granted), IconState::Normal);
        assert_eq!(IconState::of(false, Access::Granted), IconState::Off);
        assert_eq!(IconState::of(true, Access::Missing), IconState::Warning);
        assert_eq!(IconState::of(false, Access::Missing), IconState::Warning);
    }

    #[test]
    fn redrawn_only_when_the_front_letter_changes() {
        let other = Caps {
            front: 'Я',
            back: 'Z',
        };
        let mut shown = Shown::default();
        // Before the first status nothing is drawn, but the letters are kept.
        assert_eq!(shown.letters(other), None);
        assert_eq!(shown.caps, other);
        for state in [IconState::Normal, IconState::Off] {
            shown.state = Some(state);
            assert_eq!(shown.letters(other), None);
            assert_eq!(shown.letters(Caps::default()), Some(state));
            assert_eq!(shown.letters(Caps::default()), None);
            assert_eq!(shown.letters(other), Some(state));
        }
        shown.state = Some(IconState::Warning);
        assert_eq!(shown.letters(Caps::default()), None);
    }

    #[test]
    fn warning_has_its_own_symbol() {
        assert_ne!(IconState::Warning.symbol(), IconState::Normal.symbol());
    }

    #[test]
    fn limited_access_and_a_failed_tap_warn() {
        for access in [Access::Limited, Access::TapFailed] {
            assert_eq!(IconState::of(true, access), IconState::Warning);
        }
    }

    #[test]
    fn the_previous_application_returns_only_if_we_are_still_in_front() {
        assert!(should_give_back(Some(1), 1));
        assert!(!should_give_back(Some(2), 1));
        assert!(!should_give_back(None, 1));
    }
}
