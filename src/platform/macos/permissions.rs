//! Accessibility permission (slice S7).
//!
//! Only access to all applications counts. Since macOS 27.3 `AXIsProcessTrusted` is also
//! true when the user allowed some applications only, so the question is asked with the
//! "all applications" target, whose constants are looked up at run time to keep macOS 14
//! working. The answer is never cached. No Input Monitoring is asked for, and the
//! `CGPreflight*` functions are not used (they stay false although posting works).
//! [`PermissionWatcher`] reports changes both from the system notification and from a
//! periodic check, because the notification on withdrawal has not been observed yet.

use std::cell::Cell;
use std::ffi::{CStr, c_char, c_void};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Once;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::NSWorkspace;
use objc2_application_services::{
    AXIsProcessTrusted, AXIsProcessTrustedWithOptions, kAXTrustedCheckOptionPrompt,
};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFString, CFType};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationSuspensionBehavior, NSObject,
    NSProcessInfo, NSRunLoop, NSRunLoopCommonModes, NSTimer, NSURL, ns_string,
};

use crate::core::types::Access;

/// Seconds between the periodic checks.
const POLL_SECONDS: f64 = 1.0;
/// The notification can arrive before the new value is readable, so it is read again
/// after these delays.
const RECHECK_SECONDS: [f64; 2] = [0.1, 0.5];

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// Value of a `CFStringRef` constant of a loaded framework; `None` if this system has none.
///
/// # Safety
/// `name` must be the name of a `CFStringRef` variable.
unsafe fn constant(name: &CStr) -> Option<&'static CFString> {
    /// `RTLD_DEFAULT`: search every loaded image.
    const ANY_IMAGE: *mut c_void = -2_isize as *mut c_void;
    // SAFETY: the name is a terminated string.
    let address = unsafe { dlsym(ANY_IMAGE, name.as_ptr()) };
    // SAFETY: the caller guarantees the type; the constant lives as long as the process.
    unsafe { address.cast::<*const CFString>().as_ref()?.as_ref() }
}

/// The option of macOS 27.3 and later that asks about every application: key and value.
fn all_applications() -> Option<(&'static CFString, &'static CFString)> {
    // SAFETY: both names are `CFStringRef` constants in `AXUIElement.h`.
    unsafe {
        Some((
            constant(c"kAXTrustedCheckOptionTargetBundleIdentifier")?,
            constant(c"kAXTrustedCheckTargetAllApplications")?,
        ))
    }
}

/// Asks the system with the all-applications target, where it has one, and with the prompt
/// if `prompt` is set. `None` if there is nothing to ask.
fn ask(prompt: bool) -> Option<bool> {
    let target = all_applications();
    let mut keys: Vec<&CFString> = Vec::new();
    let mut values: Vec<&CFType> = Vec::new();
    if prompt {
        // SAFETY: the constant is a valid CFString for the life of the process.
        keys.push(unsafe { kAXTrustedCheckOptionPrompt });
        values.push(CFBoolean::new(true));
    }
    if let Some((key, value)) = target {
        keys.push(key);
        values.push(value);
    }
    if keys.is_empty() {
        return None;
    }
    let options = CFDictionary::from_slices(&keys, &values);
    // SAFETY: the dictionary holds documented keys with values of their types.
    let trusted = unsafe { AXIsProcessTrustedWithOptions(Some(options.as_opaque())) };
    target.map(|_| trusted)
}

/// The access the process has now. Callable from any thread.
pub fn access() -> Access {
    // SAFETY: no arguments.
    let any = unsafe { AXIsProcessTrusted() };
    Access::of(any, ask(false))
}

/// True if the process may watch and change the input of every application.
pub fn trusted() -> bool {
    access() == Access::Granted
}

/// Shows the system's permission prompt, at most once per run. The prompt itself is
/// asynchronous.
pub fn request_once() {
    static PROMPT: Once = Once::new();
    PROMPT.call_once(|| {
        ask(true);
    });
}

/// Name of the section of Privacy & Security that holds this permission.
pub fn section_name() -> &'static str {
    section().0
}

/// Title of the button that opens that section: its name, shortened to fit the panel.
pub fn button_title() -> &'static str {
    section().1
}

fn section() -> (&'static str, &'static str) {
    let version = NSProcessInfo::processInfo().operatingSystemVersion();
    section_for(all_applications().is_some(), version.majorVersion)
}

/// Name and button title. macOS 27.3, which brought the all-applications target, renamed
/// the section; 27.0 to 27.2 had a name of their own.
fn section_for(
    has_all_applications_target: bool,
    major_version: isize,
) -> (&'static str, &'static str) {
    if has_all_applications_target {
        (
            "System & App Protection Override",
            "Open Protection Override",
        )
    } else if major_version >= 27 {
        ("Device Control and Data Access", "Open Device Control")
    } else {
        ("Accessibility", "Open Accessibility")
    }
}

/// Opens System Settings at the section of the permission, or at Privacy & Security if
/// that fails.
///
/// `Privacy_Accessibility` is the anchor of the permission's service in the settings
/// extension of macOS 27.3 (the list of assistive applications has its own,
/// `Privacy_AccessibilityApps`). System Settings shows the top level of Privacy & Security
/// for an anchor it does not know.
pub fn open_accessibility_settings() -> bool {
    [
        ns_string!("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"),
        ns_string!("x-apple.systempreferences:com.apple.preference.security"),
    ]
    .into_iter()
    .any(|address| {
        NSURL::URLWithString(address)
            .is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url))
    })
}

/// Remembers the last seen state and tells when it changes.
struct Tracker {
    last: Cell<Access>,
}

impl Tracker {
    fn new(initial: Access) -> Self {
        Self {
            last: Cell::new(initial),
        }
    }

    /// `Some(now)` if `now` differs from the previous observation.
    fn observe(&self, now: Access) -> Option<Access> {
        (self.last.replace(now) != now).then_some(now)
    }
}

struct Watch {
    tracker: Tracker,
    on_change: Box<dyn Fn(Access)>,
}

impl Watch {
    fn check(&self) {
        if let Some(now) = self.tracker.observe(access()) {
            log::info!("accessibility permission changed: {now:?}");
            (self.on_change)(now);
        }
    }
}

/// Runs `watch.check()` on the main run loop, also while a control is being dragged.
fn schedule(watch: &Rc<Watch>, seconds: f64, repeats: bool) -> Retained<NSTimer> {
    let watch = watch.clone();
    let block = RcBlock::new(move |_: NonNull<NSTimer>| watch.check());
    // SAFETY: the timer is added to the main run loop from the main thread only, so the
    // block and the non-Send state it holds never leave that thread.
    unsafe {
        let timer = NSTimer::timerWithTimeInterval_repeats_block(seconds, repeats, &block);
        timer.setTolerance(seconds / 5.0);
        NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
        timer
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Drop is not implemented.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Rc<Watch>]
    struct Observer;

    impl Observer {
        #[unsafe(method(accessibilityChanged:))]
        fn accessibility_changed(&self, _notification: &NSNotification) {
            let watch = self.ivars();
            watch.check();
            for seconds in RECHECK_SECONDS {
                schedule(watch, seconds, false);
            }
        }
    }
);

/// Calls `on_change` on the main thread whenever the permission is granted or withdrawn.
/// Dropping it stops the watching.
pub struct PermissionWatcher {
    watch: Rc<Watch>,
    observer: Retained<Observer>,
    poll: Retained<NSTimer>,
}

impl PermissionWatcher {
    /// The state at this moment is the baseline and is not reported; read it with
    /// [`access`].
    pub fn new(mtm: MainThreadMarker, on_change: impl Fn(Access) + 'static) -> Self {
        let watch = Rc::new(Watch {
            tracker: Tracker::new(access()),
            on_change: Box::new(on_change),
        });
        let this = Observer::alloc(mtm).set_ivars(watch.clone());
        // SAFETY: plain NSObject initialiser.
        let observer: Retained<Observer> = unsafe { msg_send![super(this), init] };
        // An application that is not in front gets distributed notifications late unless
        // immediate delivery is requested.
        // SAFETY: the selector takes one NSNotification; `Drop` removes the observer.
        unsafe {
            NSDistributedNotificationCenter::defaultCenter()
                .addObserver_selector_name_object_suspensionBehavior(
                    &observer,
                    sel!(accessibilityChanged:),
                    Some(ns_string!("com.apple.accessibility.api")),
                    None,
                    NSNotificationSuspensionBehavior::DeliverImmediately,
                );
        }
        let poll = schedule(&watch, POLL_SECONDS, true);
        Self {
            watch,
            observer,
            poll,
        }
    }

    /// The state last seen by the watcher.
    pub fn last_seen(&self) -> Access {
        self.watch.tracker.last.get()
    }
}

impl Drop for PermissionWatcher {
    fn drop(&mut self) {
        self.poll.invalidate();
        // SAFETY: the observer was added in `new`.
        unsafe { NSDistributedNotificationCenter::defaultCenter().removeObserver(&self.observer) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_are_reported() {
        let tracker = Tracker::new(Access::Missing);
        assert_eq!(tracker.observe(Access::Missing), None);
        assert_eq!(tracker.observe(Access::Limited), Some(Access::Limited));
        assert_eq!(tracker.observe(Access::Granted), Some(Access::Granted));
        assert_eq!(tracker.observe(Access::Granted), None);
        assert_eq!(tracker.observe(Access::Missing), Some(Access::Missing));
    }

    #[test]
    fn the_section_is_named_after_the_system() {
        let names = |target, major| section_for(target, major).0;
        assert_eq!(names(true, 27), "System & App Protection Override");
        assert_eq!(names(false, 27), "Device Control and Data Access");
        assert_eq!(names(false, 26), "Accessibility");
        assert_eq!(names(false, 14), "Accessibility");
    }

    #[test]
    fn the_constants_of_27_3_resolve_together_or_not_at_all() {
        // SAFETY: both names are `CFStringRef` constants, where they exist.
        let found = unsafe {
            [
                constant(c"kAXTrustedCheckOptionTargetBundleIdentifier"),
                constant(c"kAXTrustedCheckTargetAllApplications"),
            ]
        };
        assert_eq!(found[0].is_some(), found[1].is_some());
        // SAFETY: no such symbol.
        assert!(unsafe { constant(c"kNoSuchConstant") }.is_none());
    }
}
