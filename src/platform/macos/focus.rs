//! Application switch notifications (slice S7).

use std::ptr::NonNull;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSRunningApplication, NSWorkspace, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification,
};
use objc2_foundation::{NSNotification, NSObjectProtocol};

fn bundle_id(app: &NSRunningApplication) -> Option<String> {
    app.bundleIdentifier().map(|id| id.to_string())
}

/// Bundle identifier of the application in front; `None` if there is none or it has none.
pub fn frontmost_bundle_id() -> Option<String> {
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .and_then(|app| bundle_id(&app))
}

/// The application named by an activation notification.
fn activated(notification: &NSNotification) -> Option<Retained<NSRunningApplication>> {
    // SAFETY: the constant is a valid NSString for the life of the process.
    let key = unsafe { NSWorkspaceApplicationKey };
    let value: Retained<AnyObject> = notification.userInfo()?.objectForKey(key)?;
    value.downcast().ok()
}

/// Calls `on_switch` on the main thread each time another application becomes active, with
/// its bundle identifier. Dropping it stops the watching.
pub struct FocusWatcher {
    observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl FocusWatcher {
    /// The application already in front is not reported; see [`frontmost_bundle_id`].
    pub fn new(_mtm: MainThreadMarker, on_switch: impl Fn(Option<String>) + 'static) -> Self {
        let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
            // SAFETY: the notification is valid for the duration of the block.
            let notification = unsafe { notification.as_ref() };
            on_switch(activated(notification).and_then(|app| bundle_id(&app)));
        });
        // SAFETY: the notification is posted on the main thread and no queue is given, so
        // the block and its non-Send state stay on the main thread.
        let observer = unsafe {
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidActivateApplicationNotification),
                    None,
                    None,
                    &block,
                )
        };
        Self { observer }
    }
}

impl Drop for FocusWatcher {
    fn drop(&mut self) {
        // SAFETY: the token was returned by the same centre.
        unsafe {
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .removeObserver((*self.observer).as_ref());
        }
    }
}
