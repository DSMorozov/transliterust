//! Drop-down settings panel (slice S13).
//!
//! [`PanelModel`] holds the behaviour and has no user interface, so it is tested against
//! a fake `AppControl`. [`SettingsPanel`] is the thin AppKit layer over it.

use std::cell::{OnceCell, RefCell};
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSButton, NSColor, NSControlStateValueOff, NSControlStateValueOn, NSFont, NSLayoutAttribute,
    NSSlider, NSStackView, NSSwitch, NSTextField, NSUserInterfaceLayoutOrientation, NSView,
};
use objc2_foundation::{NSArray, NSBundle, NSEdgeInsets, NSObject, NSString, ns_string};

use super::permissions;
use super::status_item::IconState;
use crate::core::settings::{GAP_STEP_MS, MAX_GAP_MS, MIN_GAP_MS, Settings};
use crate::core::types::{Access, Status};
use crate::platform::{AppControl, SettingsStore};

const PANEL_WIDTH: f64 = 280.0;
const MARGIN: f64 = 16.0;
const TITLE_SIZE: f64 = 15.0;
/// Shown where there is no bundle to take the name from.
const NAME: &str = "Transliterust";

/// Everything the panel and the icon show at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewState {
    pub enabled: bool,
    pub gap_ms: u16,
    pub login_item: bool,
    pub status_text: String,
    pub show_settings_button: bool,
    pub icon: IconState,
}

/// The name and the line under it, from the values of the bundle where there are any.
fn header_texts(name: Option<String>, version: Option<String>) -> (String, String) {
    let version = version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
    (
        name.unwrap_or_else(|| NAME.to_owned()),
        format!("Version {version}, build {}", crate::BUILD_COMMIT),
    )
}

fn bundle_string(key: &str) -> Option<String> {
    NSBundle::mainBundle()
        .objectForInfoDictionaryKey(&NSString::from_str(key))?
        .downcast::<NSString>()
        .ok()
        .map(|value| value.to_string())
}

/// The name of the program with its version and build below it. Nothing here takes the keyboard.
fn header(mtm: MainThreadMarker) -> Retained<NSStackView> {
    let (name, version) = header_texts(
        bundle_string("CFBundleName"),
        bundle_string("CFBundleShortVersionString"),
    );
    let name = NSTextField::labelWithString(&NSString::from_str(&name), mtm);
    name.setFont(Some(&NSFont::boldSystemFontOfSize(TITLE_SIZE)));
    let version = NSTextField::labelWithString(&NSString::from_str(&version), mtm);
    version.setFont(Some(&NSFont::systemFontOfSize(
        NSFont::smallSystemFontSize(),
    )));
    version.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let views: [&NSView; 2] = [&name, &version];
    let header = NSStackView::stackViewWithViews(&NSArray::from_slice(&views), mtm);
    header.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    header.setAlignment(NSLayoutAttribute::Leading);
    header.setSpacing(2.0);
    header
}

/// Nearest slider step inside the allowed range.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the value is clamped to the slider range first, so the step count is tiny"
)]
fn snap_gap(value: f64) -> u16 {
    let value = value.clamp(f64::from(MIN_GAP_MS), f64::from(MAX_GAP_MS));
    let step = f64::from(GAP_STEP_MS);
    MIN_GAP_MS + ((value - f64::from(MIN_GAP_MS)) / step).round() as u16 * GAP_STEP_MS
}

/// `section` is the part of Privacy & Security that holds the permission.
fn status_text(status: &Status, section: &str) -> String {
    let access = match status.access {
        Access::Granted => "full access granted".to_owned(),
        Access::Limited => "limited access. Full access is required: turn on \"Control Your \
                            Entire Mac and All Apps\" for transliterust. Conversion is off."
            .to_owned(),
        Access::Missing => "not granted. Add transliterust and allow full access.".to_owned(),
        Access::TapFailed => "not granted: the keyboard cannot be watched. Allow full access, \
                              then quit and open transliterust again."
            .to_owned(),
    };
    let mut lines = vec![format!("{section}: {access}")];
    if status.secure_input {
        lines.push("Paused: secure input".into());
    }
    lines.push(match &status.pair {
        Some((first, second)) => format!("Layouts: {first} - {second}"),
        None => "Layouts: no suitable pair".into(),
    });
    if !status.ignored.is_empty() {
        lines.push(format!("Not converted: {}", status.ignored.join(", ")));
    }
    lines.join("\n")
}

/// Behaviour of the panel. A change is saved and then applied at once.
///
/// No internal borrow is held while `AppControl` is called, so it may refresh the panel
/// from inside a call.
pub struct PanelModel {
    control: Rc<dyn AppControl>,
    store: Box<dyn SettingsStore>,
    settings: RefCell<Settings>,
    login_error: RefCell<Option<String>>,
}

impl PanelModel {
    pub fn new(control: Rc<dyn AppControl>, store: Box<dyn SettingsStore>) -> Self {
        let settings = RefCell::new(store.load());
        Self {
            control,
            store,
            settings,
            login_error: RefCell::new(None),
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings.borrow().clone()
    }

    fn change(&self, edit: impl FnOnce(&mut Settings)) {
        let mut new = self.settings();
        edit(&mut new);
        if new == *self.settings.borrow() {
            return;
        }
        *self.settings.borrow_mut() = new.clone();
        self.store.save(&new);
        self.control.apply(new);
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.change(|s| s.enabled = enabled);
    }

    /// `value` is the raw position of the slider.
    pub fn set_gap(&self, value: f64) {
        self.change(|s| s.gap_ms = snap_gap(value));
    }

    pub fn set_login_item(&self, on: bool) {
        let result = self.control.set_login_item(on);
        *self.login_error.borrow_mut() = result.err();
    }

    pub fn open_accessibility_settings(&self) {
        self.control.open_accessibility_settings();
    }

    pub fn quit(&self) {
        self.control.quit();
    }

    /// Forgets an old error; called when the panel is opened.
    pub fn clear_error(&self) {
        *self.login_error.borrow_mut() = None;
    }

    /// The login item and the permission are read from the system each time.
    pub fn view_state(&self) -> ViewState {
        let status = self.control.status();
        let settings = self.settings();
        let mut text = status_text(&status, permissions::section_name());
        if let Some(error) = self.login_error.borrow().as_ref() {
            text.push_str(&format!("\nLaunch at login failed: {error}"));
        }
        ViewState {
            enabled: settings.enabled,
            gap_ms: settings.gap_ms,
            login_item: status.login_item,
            status_text: text,
            show_settings_button: status.access != Access::Granted,
            icon: IconState::of(settings.enabled, status.access),
        }
    }
}

/// The controls of the panel.
struct Controls {
    enabled: Retained<NSSwitch>,
    gap: Retained<NSSlider>,
    gap_value: Retained<NSTextField>,
    login: Retained<NSSwitch>,
    status: Retained<NSTextField>,
    open_settings: Retained<NSButton>,
}

struct TargetIvars {
    model: PanelModel,
    controls: OnceCell<Controls>,
    on_icon: Box<dyn Fn(IconState)>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Drop is not implemented.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = TargetIvars]
    struct PanelTarget;

    impl PanelTarget {
        #[unsafe(method(enabledChanged:))]
        fn enabled_changed(&self, _sender: Option<&AnyObject>) {
            if let Some(c) = self.ivars().controls.get() {
                let on = c.enabled.state() == NSControlStateValueOn;
                self.ivars().model.set_enabled(on);
                self.refresh();
            }
        }

        #[unsafe(method(gapChanged:))]
        fn gap_changed(&self, _sender: Option<&AnyObject>) {
            if let Some(c) = self.ivars().controls.get() {
                self.ivars().model.set_gap(c.gap.doubleValue());
                self.refresh();
            }
        }

        #[unsafe(method(loginChanged:))]
        fn login_changed(&self, _sender: Option<&AnyObject>) {
            if let Some(c) = self.ivars().controls.get() {
                let on = c.login.state() == NSControlStateValueOn;
                self.ivars().model.set_login_item(on);
                self.refresh();
            }
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            self.ivars().model.open_accessibility_settings();
        }

        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            self.ivars().model.quit();
        }
    }
);

fn switch_state(on: bool) -> isize {
    if on {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    }
}

impl PanelTarget {
    fn refresh(&self) {
        let state = self.ivars().model.view_state();
        if let Some(c) = self.ivars().controls.get() {
            c.enabled.setState(switch_state(state.enabled));
            c.gap.setDoubleValue(f64::from(state.gap_ms));
            c.gap_value
                .setStringValue(&NSString::from_str(&format!("{} ms", state.gap_ms)));
            c.login.setState(switch_state(state.login_item));
            c.status
                .setStringValue(&NSString::from_str(&state.status_text));
            c.open_settings.setHidden(!state.show_settings_button);
        }
        (self.ivars().on_icon)(state.icon);
    }
}

fn row(views: &[&NSView], mtm: MainThreadMarker) -> Retained<NSStackView> {
    let row = NSStackView::stackViewWithViews(&NSArray::from_slice(views), mtm);
    row.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    row.setSpacing(8.0);
    row.widthAnchor()
        .constraintEqualToConstant(PANEL_WIDTH - 2.0 * MARGIN)
        .setActive(true);
    row
}

/// A label on the left and a switch on the right.
fn switch_row(title: &str, switch: &NSSwitch, mtm: MainThreadMarker) -> Retained<NSStackView> {
    let label = NSTextField::labelWithString(&NSString::from_str(title), mtm);
    let spacer = NSView::new(mtm);
    row(&[&label, &spacer, switch], mtm)
}

pub struct SettingsPanel {
    target: Retained<PanelTarget>,
    root: Retained<NSStackView>,
}

impl SettingsPanel {
    /// `on_icon` is called with the icon state after every refresh.
    pub fn new(mtm: MainThreadMarker, model: PanelModel, on_icon: Box<dyn Fn(IconState)>) -> Self {
        let this = PanelTarget::alloc(mtm).set_ivars(TargetIvars {
            model,
            controls: OnceCell::new(),
            on_icon,
        });
        // SAFETY: plain NSObject initialiser.
        let target: Retained<PanelTarget> = unsafe { msg_send![super(this), init] };
        let object: &AnyObject = &target;

        let enabled = NSSwitch::new(mtm);
        let login = NSSwitch::new(mtm);
        // SAFETY: every action below exists on `PanelTarget` with the `(id sender)`
        // signature, and the target lives as long as the panel.
        let (gap, open_settings, quit) = unsafe {
            enabled.setTarget(Some(object));
            enabled.setAction(Some(sel!(enabledChanged:)));
            login.setTarget(Some(object));
            login.setAction(Some(sel!(loginChanged:)));
            (
                NSSlider::sliderWithValue_minValue_maxValue_target_action(
                    f64::from(MIN_GAP_MS),
                    f64::from(MIN_GAP_MS),
                    f64::from(MAX_GAP_MS),
                    Some(object),
                    Some(sel!(gapChanged:)),
                    mtm,
                ),
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(permissions::button_title()),
                    Some(object),
                    Some(sel!(openSettings:)),
                    mtm,
                ),
                NSButton::buttonWithTitle_target_action(
                    ns_string!("Quit"),
                    Some(object),
                    Some(sel!(quitApp:)),
                    mtm,
                ),
            )
        };
        gap.setNumberOfTickMarks(((MAX_GAP_MS - MIN_GAP_MS) / GAP_STEP_MS + 1) as isize);
        gap.setAllowsTickMarkValuesOnly(true);

        let gap_title = NSTextField::labelWithString(ns_string!("Double-press pause"), mtm);
        let gap_value = NSTextField::labelWithString(ns_string!(""), mtm);
        let status = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
        status.setPreferredMaxLayoutWidth(PANEL_WIDTH - 2.0 * MARGIN);

        let enabled_row = switch_row("Enabled", &enabled, mtm);
        let gap_row = row(&[&gap_title, &NSView::new(mtm), &gap_value], mtm);
        let slider_row = row(&[&gap], mtm);
        let login_row = switch_row("Launch at login", &login, mtm);
        let header = header(mtm);
        let views: [&NSView; 8] = [
            &header,
            &enabled_row,
            &gap_row,
            &slider_row,
            &login_row,
            &status,
            &open_settings,
            &quit,
        ];
        let root = NSStackView::stackViewWithViews(&NSArray::from_slice(&views), mtm);
        root.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        root.setAlignment(NSLayoutAttribute::Leading);
        root.setSpacing(10.0);
        root.setEdgeInsets(NSEdgeInsets {
            top: MARGIN,
            left: MARGIN,
            bottom: MARGIN,
            right: MARGIN,
        });
        root.widthAnchor()
            .constraintEqualToConstant(PANEL_WIDTH)
            .setActive(true);

        let _ = target.ivars().controls.set(Controls {
            enabled,
            gap,
            gap_value,
            login,
            status,
            open_settings,
        });
        let panel = Self { target, root };
        panel.target.refresh();
        panel
    }

    pub fn view(&self) -> &NSView {
        &self.root
    }

    /// Reads the status again and shows it.
    pub fn refresh(&self) {
        self.target.refresh();
    }

    /// Call when the panel is about to open.
    pub fn open(&self) {
        self.target.ivars().model.clear_error();
        self.target.refresh();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<String>>,
        status: RefCell<Status>,
        refuse_login: bool,
    }

    impl Fake {
        fn log(&self, call: String) {
            self.calls.borrow_mut().push(call);
        }
    }

    impl AppControl for Fake {
        fn status(&self) -> Status {
            self.status.borrow().clone()
        }
        fn apply(&self, s: Settings) {
            self.log(format!("apply {} {}", s.enabled, s.gap_ms));
        }
        fn set_login_item(&self, on: bool) -> Result<(), String> {
            self.log(format!("login {on}"));
            if self.refuse_login {
                return Err("not a bundle".into());
            }
            self.status.borrow_mut().login_item = on;
            Ok(())
        }
        fn open_accessibility_settings(&self) {
            self.log("open settings".into());
        }
        fn quit(&self) {
            self.log("quit".into());
        }
    }

    #[derive(Clone, Default)]
    struct Memory(Rc<RefCell<Settings>>);

    impl SettingsStore for Memory {
        fn load(&self) -> Settings {
            self.0.borrow().clone()
        }
        fn save(&self, s: &Settings) {
            *self.0.borrow_mut() = s.clone();
        }
    }

    fn model(fake: Fake) -> (Rc<Fake>, Memory, PanelModel) {
        let fake = Rc::new(fake);
        let store = Memory::default();
        let model = PanelModel::new(fake.clone(), Box::new(store.clone()));
        (fake, store, model)
    }

    #[test]
    fn the_header_takes_the_bundle_values_or_falls_back() {
        let build = crate::BUILD_COMMIT;
        assert_eq!(
            header_texts(Some("Other".into()), Some("2.0".into())),
            ("Other".into(), format!("Version 2.0, build {build}"))
        );
        let (name, version) = header_texts(None, None);
        assert_eq!(name, "Transliterust");
        assert_eq!(
            version,
            format!("Version {}, build {build}", env!("CARGO_PKG_VERSION"))
        );
        // The fallback is the name the bundle gives.
        let plist = include_str!("../../../packaging/Info.plist");
        assert!(plist.contains(&format!(
            "<key>CFBundleName</key>\n    <string>{NAME}</string>"
        )));
    }

    #[test]
    fn every_action_calls_its_function() {
        let (fake, _, model) = model(Fake::default());
        model.set_enabled(false);
        model.set_gap(450.0);
        model.set_login_item(true);
        model.open_accessibility_settings();
        model.quit();
        assert_eq!(
            *fake.calls.borrow(),
            [
                "apply false 300",
                "apply false 450",
                "login true",
                "open settings",
                "quit"
            ]
        );
    }

    #[test]
    fn changes_are_saved_and_loaded_again() {
        let (fake, store, model) = model(Fake::default());
        model.set_enabled(false);
        model.set_gap(200.0);
        let reopened = PanelModel::new(fake, Box::new(store));
        assert!(!reopened.settings().enabled);
        assert_eq!(reopened.settings().gap_ms, 200);
    }

    #[test]
    fn unchanged_value_is_not_applied() {
        let (fake, _, model) = model(Fake::default());
        model.set_enabled(true);
        model.set_gap(310.0);
        assert!(fake.calls.borrow().is_empty());
    }

    #[test]
    fn slider_positions_snap_to_steps() {
        for (given, expected) in [(0.0, 200), (224.0, 200), (226.0, 250), (900.0, 500)] {
            assert_eq!(snap_gap(given), expected, "slider {given}");
        }
    }

    #[test]
    fn button_and_icon_follow_the_permission() {
        let (fake, _, model) = model(Fake::default());
        let state = model.view_state();
        assert!(state.show_settings_button);
        assert_eq!(state.icon, IconState::Warning);

        fake.status.borrow_mut().access = Access::Limited;
        let state = model.view_state();
        assert!(state.show_settings_button);
        assert_eq!(state.icon, IconState::Warning);

        fake.status.borrow_mut().access = Access::Granted;
        let state = model.view_state();
        assert!(!state.show_settings_button);
        assert_eq!(state.icon, IconState::Normal);

        model.set_enabled(false);
        assert_eq!(model.view_state().icon, IconState::Off);
    }

    #[test]
    fn login_switch_follows_the_system_and_shows_errors() {
        let (_, _, model) = model(Fake {
            refuse_login: true,
            ..Fake::default()
        });
        model.set_login_item(true);
        let state = model.view_state();
        assert!(!state.login_item);
        assert!(state.status_text.contains("not a bundle"));
        model.clear_error();
        assert!(!model.view_state().status_text.contains("not a bundle"));
    }

    #[test]
    fn status_line() {
        let mut status = Status {
            access: Access::Granted,
            pair: Some(("ABC".into(), "Russian".into())),
            ..Status::default()
        };
        assert_eq!(
            status_text(&status, "Accessibility"),
            "Accessibility: full access granted\nLayouts: ABC - Russian"
        );
        status.access = Access::Missing;
        status.secure_input = true;
        status.pair = None;
        assert_eq!(
            status_text(&status, "Accessibility"),
            "Accessibility: not granted. Add transliterust and allow full access.\n\
             Paused: secure input\nLayouts: no suitable pair"
        );
    }

    #[test]
    fn layouts_outside_the_pair_are_named() {
        let status = Status {
            ignored: vec!["U.S.".into()],
            ..Status::default()
        };
        assert!(status_text(&status, "Accessibility").ends_with("Not converted: U.S."));
    }

    #[test]
    fn limited_access_and_a_failed_tap_are_explained() {
        let text = |access| {
            let status = Status {
                access,
                ..Status::default()
            };
            status_text(&status, "System & App Protection Override")
        };
        let limited = text(Access::Limited);
        assert!(limited.contains("System & App Protection Override: limited access"));
        assert!(limited.contains("Full access is required"));
        assert!(limited.contains("Conversion is off"));
        assert!(text(Access::TapFailed).contains("cannot be watched"));
    }
}
