//! Accessibility permission (slice S7).
//!
//! The permission is judged by `AXIsProcessTrusted` alone; no Input Monitoring is asked for,
//! and the `CGPreflight*` functions are not used (they stay false although posting works).
//! [`PermissionWatcher`] reports changes both from the system notification and from a
//! periodic check, because the notification on withdrawal has not been observed yet.

use std::cell::Cell;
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
use objc2_core_foundation::{CFBoolean, CFDictionary};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationSuspensionBehavior, NSObject,
    NSRunLoop, NSRunLoopCommonModes, NSTimer, NSURL, ns_string,
};

/// Seconds between the periodic checks.
const POLL_SECONDS: f64 = 1.0;
/// The notification can arrive before the new value is readable, so it is read again
/// after these delays.
const RECHECK_SECONDS: [f64; 2] = [0.1, 0.5];

/// True if the process may use Accessibility. Cheap; callable from any thread.
pub fn trusted() -> bool {
    // SAFETY: no arguments.
    unsafe { AXIsProcessTrusted() }
}

/// Shows the system's permission prompt, at most once per run. Returns the current state;
/// the prompt itself is asynchronous.
pub fn request_once() -> bool {
    static PROMPT: Once = Once::new();
    PROMPT.call_once(|| {
        // SAFETY: the constant is a valid CFString for the life of the process.
        let key = unsafe { kAXTrustedCheckOptionPrompt };
        let options = CFDictionary::from_slices(&[key], &[CFBoolean::new(true)]);
        // SAFETY: the dictionary holds the documented key with a CFBoolean value.
        unsafe { AXIsProcessTrustedWithOptions(Some(options.as_opaque())) };
    });
    trusted()
}

/// Opens System Settings at Privacy & Security > Accessibility.
pub fn open_accessibility_settings() -> bool {
    let url = NSURL::URLWithString(ns_string!(
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
    ));
    url.is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url))
}

/// Remembers the last seen state and tells when it changes.
struct Tracker {
    last: Cell<bool>,
}

impl Tracker {
    fn new(initial: bool) -> Self {
        Self {
            last: Cell::new(initial),
        }
    }

    /// `Some(now)` if `now` differs from the previous observation.
    fn observe(&self, now: bool) -> Option<bool> {
        (self.last.replace(now) != now).then_some(now)
    }
}

struct Watch {
    tracker: Tracker,
    on_change: Box<dyn Fn(bool)>,
}

impl Watch {
    fn check(&self) {
        if let Some(now) = self.tracker.observe(trusted()) {
            log::info!("accessibility permission changed: {now}");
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
    /// [`Self::trusted`].
    pub fn new(mtm: MainThreadMarker, on_change: impl Fn(bool) + 'static) -> Self {
        let watch = Rc::new(Watch {
            tracker: Tracker::new(trusted()),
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
    pub fn trusted(&self) -> bool {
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
        let tracker = Tracker::new(false);
        assert_eq!(tracker.observe(false), None);
        assert_eq!(tracker.observe(true), Some(true));
        assert_eq!(tracker.observe(true), None);
        assert_eq!(tracker.observe(false), Some(false));
    }
}
