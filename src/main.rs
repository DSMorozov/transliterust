//! Start-up and wiring of the menu bar application, with its `AppControl`.
//!
//! Threads: the main thread runs AppKit, the layouts, the icon and the panel; the event taps
//! have their own thread; one worker thread carries out the operations.

use std::cell::{Cell, OnceCell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBeep, NSPopoverDidCloseNotification,
    NSPopoverWillShowNotification,
};
use objc2_core_foundation::CFString;
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationCenter,
    NSNotificationSuspensionBehavior, NSObject, NSRunLoop, NSRunLoopCommonModes, NSString, NSTimer,
};
use transliterust::core::key_caps;
use transliterust::core::outcome::log_level;
use transliterust::core::settings::Settings;
use transliterust::core::types::{InputEvent, Status};
use transliterust::platform::macos::clipboard::MacClipboard;
use transliterust::platform::macos::event_tap::{EventTap, TapHandle};
use transliterust::platform::macos::focus::{FocusWatcher, frontmost_bundle_id};
use transliterust::platform::macos::inject::MacInjector;
use transliterust::platform::macos::layouts::MacLayouts;
use transliterust::platform::macos::permissions::{self, PermissionWatcher};
use transliterust::platform::macos::selection::AxSelection;
use transliterust::platform::macos::settings_store::DefaultsStore;
use transliterust::platform::macos::status_item::{CLOSE_PANEL, MenuBar};
use transliterust::platform::macos::system_shortcuts::input_source_keys;
use transliterust::platform::macos::{app_kind, autostart, ffi};
use transliterust::platform::{Alert, AppControl, LayoutProvider, SettingsStore};
use transliterust::worker::{
    Engine, Front, Job, Journal, ReleaseKeys, SCREEN_SETTLE, Shared, Worker,
};

/// How often the taps and the current layout are checked, in case a notification was lost.
const CHECK_SECONDS: f64 = 1.0;

/// Longest wait on quitting for the worker: it puts the clipboard back, and before that it
/// finishes a replacement that has erased something.
const QUIT_WAIT: Duration = Duration::from_secs(2);

fn close_panel() {
    // SAFETY: no object is passed with the notification.
    unsafe {
        NSNotificationCenter::defaultCenter()
            .postNotificationName_object(&NSString::from_str(CLOSE_PANEL), None);
    }
}

/// What to do with the taps: remove the current ones, create new ones.
fn tap_action(wanted: bool, has_tap: bool, running: bool) -> (bool, bool) {
    let remove = has_tap && (!wanted || !running);
    (remove, wanted && (!has_tap || remove))
}

/// The running tap, as the worker sees it.
#[derive(Clone, Default)]
struct CurrentTap(Arc<Mutex<Option<TapHandle>>>);

impl CurrentTap {
    fn get(&self) -> Option<TapHandle> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, handle: Option<TapHandle>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = handle;
    }
}

impl ReleaseKeys for CurrentTap {
    fn release(&self) {
        if let Some(handle) = self.get() {
            handle.release();
        }
    }

    fn extend(&self, time: Duration) -> bool {
        self.get().is_some_and(|handle| handle.extend(time))
    }
}

struct Beep;

impl Alert for Beep {
    fn beep(&self) {
        NSBeep();
    }
}

struct App {
    mtm: MainThreadMarker,
    shared: Arc<Shared>,
    layouts: MacLayouts,
    jobs: Sender<Job>,
    current_tap: CurrentTap,
    tap: RefCell<Option<EventTap>>,
    menu: OnceCell<MenuBar>,
    /// The last attempt to create the taps failed: said once, not every second.
    tap_failed: Cell<bool>,
}

impl App {
    /// Starts or removes the taps to match the setting and the permission.
    /// Returns `true` if something changed.
    fn sync_tap(&self) -> bool {
        let wanted = self.shared.settings.load().enabled && permissions::trusted();
        let mut tap = self.tap.borrow_mut();
        let mut changed = false;
        let running = tap.as_ref().is_some_and(EventTap::is_running);
        let (remove, start) = tap_action(wanted, tap.is_some(), running);
        if remove {
            self.current_tap.set(None);
            *tap = None;
            self.shared.forget();
            changed = true;
        }
        let mut failed = false;
        if start {
            self.shared.forget();
            let mut engine = Engine::new(
                self.layouts.clone(),
                ffi::secure_input_enabled,
                self.shared.clone(),
                self.jobs.clone(),
            );
            engine.close_panel = Box::new(|| DispatchQueue::main().exec_async(close_panel));
            match EventTap::start(engine) {
                Ok(started) => {
                    self.current_tap.set(Some(started.handle()));
                    *tap = Some(started);
                    changed = true;
                    log::info!("event taps started build={}", transliterust::BUILD_COMMIT);
                }
                Err(error) => {
                    failed = true;
                    if !self.tap_failed.get() {
                        log::warn!("cannot start the event taps: {error}");
                    }
                }
            }
        }
        // The icon shows the failure, so it is redrawn when that changes.
        changed |= self.tap_failed.replace(failed) != failed;
        changed
    }

    /// Puts the letter of the active layout in front on the icon; draws only on a change.
    fn show_layout(&self) {
        if let Some(menu) = self.menu.get() {
            let pair = self.layouts.pair();
            menu.set_caps(key_caps::caps(pair.as_ref(), self.layouts.current()));
        }
    }

    fn refresh_menu(&self) {
        if let Some(menu) = self.menu.get() {
            menu.refresh();
        }
    }

    fn reload_layouts(&self) {
        let settings = self.shared.settings.load();
        self.layouts.reload(self.mtm, settings.layout_pair.as_ref());
        self.shared.forget();
        self.refresh_menu();
        self.show_layout();
    }

    fn front_changed(&self, bundle_id: Option<String>) {
        let id = bundle_id.unwrap_or_default();
        let kind = app_kind::classify(&id);
        self.shared.front.store(Arc::new(Front { id, kind }));
        self.layouts.refresh_current(self.mtm);
        self.show_layout();
        match self.current_tap.get() {
            Some(tap) => tap.notify(InputEvent::FocusChanged),
            None => self.shared.forget(),
        }
    }

    fn check(&self) {
        self.layouts.refresh_current(self.mtm);
        self.show_layout();
        // Keys typed under secure input are not seen: the older ones are stale.
        if ffi::secure_input_enabled() {
            self.shared.forget();
        }
        // The focus may have moved to a password field without a key or a click.
        if !self.shared.guard_periodically(&self.jobs) {
            log::warn!("the worker is not running");
        }
        self.shared.expire();
        // Changed in System Settings while the application runs.
        self.shared.set_source_keys(input_source_keys());
        if let Some(menu) = self.menu.get() {
            // The real state, whatever notices were lost.
            self.shared.set_panel_shown(menu.is_panel_shown());
        }
        if self.sync_tap() {
            self.refresh_menu();
        }
    }
}

impl AppControl for App {
    fn status(&self) -> Status {
        Status {
            access: permissions::access().with_tap(self.tap_failed.get()),
            secure_input: ffi::secure_input_enabled(),
            pair: self
                .layouts
                .pair()
                .map(|pair| (pair.first.name, pair.second.name)),
            ignored: self.layouts.ignored(),
            login_item: autostart::is_login_item(),
        }
    }

    fn apply(&self, settings: Settings) {
        self.shared.settings.store(Arc::new(settings));
        self.sync_tap();
    }

    fn set_login_item(&self, on: bool) -> Result<(), String> {
        autostart::set_login_item(on)
    }

    fn open_accessibility_settings(&self) {
        if !permissions::open_accessibility_settings() {
            log::warn!("could not open System Settings");
        }
    }

    fn quit(&self) {
        // Termination does not run destructors: remove the taps and release keys first.
        self.current_tap.set(None);
        *self.tap.borrow_mut() = None;
        // The user's clipboard may still be awaiting its return.
        let (done, settled) = mpsc::channel();
        if self.jobs.send(Job::Settle(done)).is_ok() {
            let _ = settled.recv_timeout(QUIT_WAIT);
        }
        NSApplication::sharedApplication(self.mtm).terminate(None);
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Drop is not implemented.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Rc<App>]
    struct LayoutObserver;

    impl LayoutObserver {
        #[unsafe(method(layoutsChanged:))]
        fn layouts_changed(&self, _notification: &NSNotification) {
            self.ivars().reload_layouts();
        }

        #[unsafe(method(selectionChanged:))]
        fn selection_changed(&self, _notification: &NSNotification) {
            self.ivars().layouts.refresh_current(self.mtm());
            self.ivars().show_layout();
        }
    }
);

/// Subscribes to the two layout notifications. The observer must be kept alive.
fn watch_layouts(app: &Rc<App>) -> Retained<LayoutObserver> {
    let this = LayoutObserver::alloc(app.mtm).set_ivars(app.clone());
    // SAFETY: plain NSObject initialiser.
    let observer: Retained<LayoutObserver> = unsafe { msg_send![super(this), init] };
    // SAFETY: the constants are valid for the life of the process.
    let names: [(&CFString, objc2::runtime::Sel); 2] = unsafe {
        [
            (
                ffi::kTISNotifyEnabledKeyboardInputSourcesChanged,
                sel!(layoutsChanged:),
            ),
            (
                ffi::kTISNotifySelectedKeyboardInputSourceChanged,
                sel!(selectionChanged:),
            ),
        ]
    };
    for (name, selector) in names {
        // SAFETY: CFString and NSString are toll-free bridged.
        let name = unsafe { &*std::ptr::from_ref(name).cast::<NSString>() };
        // An application that is not in front gets distributed notifications late unless
        // immediate delivery is requested.
        // SAFETY: the selectors take one NSNotification; the observer lives as long as
        // the application.
        unsafe {
            NSDistributedNotificationCenter::defaultCenter()
                .addObserver_selector_name_object_suspensionBehavior(
                    &observer,
                    selector,
                    Some(name),
                    None,
                    NSNotificationSuspensionBehavior::DeliverImmediately,
                );
        }
    }
    observer
}

/// Keeps `panel_shown` equal to the state of the popover, the only one of the application.
fn watch_panel(app: &Rc<App>) {
    // SAFETY: the constants are valid for the life of the process.
    let names = unsafe {
        [
            (NSPopoverWillShowNotification, true),
            (NSPopoverDidCloseNotification, false),
        ]
    };
    for (name, shown) in names {
        let app = app.clone();
        let block = RcBlock::new(move |_: NonNull<NSNotification>| {
            app.shared.set_panel_shown(shown);
            if shown {
                app.shared.forget();
            }
        });
        // SAFETY: popover notifications are posted on the main thread and no queue is
        // given, so the block and its non-Send state stay there. Never removed.
        let token = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(name),
                None,
                None,
                &block,
            )
        };
        std::mem::forget(token);
    }
}

fn check_periodically(app: &Rc<App>) {
    let app = app.clone();
    let block = RcBlock::new(move |_: NonNull<NSTimer>| app.check());
    // SAFETY: the timer is added to the main run loop from the main thread only, so the
    // block and the non-Send state it holds never leave that thread.
    unsafe {
        let timer = NSTimer::timerWithTimeInterval_repeats_block(CHECK_SECONDS, true, &block);
        timer.setTolerance(CHECK_SECONDS / 5.0);
        NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
    }
}

/// The system log, with the filter that lets the line about a double tap through.
fn system_logger() -> oslog::OsLogger {
    oslog::OsLogger::new("local.transliterust").level_filter(log::LevelFilter::Debug)
}

/// Where that line goes, as the hidden setting asks.
fn journal(settings: &Settings) -> Journal {
    Journal::system_log(log_level(settings.persist_outcome_log))
}

#[expect(
    clippy::print_stderr,
    reason = "the log did not start, so stderr is the only place left"
)]
fn init_log() {
    if system_logger().init().is_err() {
        eprintln!("transliterust: the system log is not available");
    }
}

fn main() {
    init_log();
    let Some(mtm) = MainThreadMarker::new() else {
        log::error!("not started on the main thread");
        return;
    };
    let application = NSApplication::sharedApplication(mtm);
    application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let settings = DefaultsStore::default().load();
    let shared = Arc::new(Shared::with_journal(journal(&settings)));
    shared.settings.store(Arc::new(settings));
    let layouts = MacLayouts::default();
    let current_tap = CurrentTap::default();
    let (jobs, queue) = mpsc::channel();
    shared.set_source_keys(input_source_keys());
    let worker = Worker {
        layouts: layouts.clone(),
        injector: MacInjector::default(),
        screen: AxSelection::default(),
        clipboard: MacClipboard::default(),
        alert: Beep,
        keys: current_tap.clone(),
        shared: shared.clone(),
        screen_settle: SCREEN_SETTLE,
    };
    if let Err(error) = thread::Builder::new()
        .name("worker".into())
        .spawn(move || worker.run(&queue))
    {
        log::error!("cannot start the worker thread: {error}");
        return;
    }
    let app = Rc::new(App {
        mtm,
        shared,
        layouts,
        jobs,
        current_tap,
        tap: RefCell::new(None),
        menu: OnceCell::new(),
        tap_failed: Cell::new(false),
    });

    app.reload_layouts();
    app.front_changed(frontmost_bundle_id());
    let _layout_observer = watch_layouts(&app);
    watch_panel(&app);
    let for_focus = app.clone();
    let _focus = FocusWatcher::new(mtm, move |id| for_focus.front_changed(id));
    let for_permission = app.clone();
    let _permission = PermissionWatcher::new(mtm, move |_| {
        for_permission.sync_tap();
        for_permission.refresh_menu();
    });
    if !permissions::trusted() {
        permissions::request_once();
    }
    app.sync_tap();
    let _ = app.menu.set(MenuBar::new(
        mtm,
        app.clone(),
        Box::new(DefaultsStore::default()),
    ));
    app.refresh_menu();
    app.show_layout();
    check_periodically(&app);
    application.run();
}

#[cfg(test)]
mod tests {
    use transliterust::core::outcome::{Details, Record};

    use super::*;

    /// The levels of the lines about a double tap that pass the global filter.
    struct Levels(Mutex<Vec<log::Level>>);

    impl log::Log for Levels {
        fn enabled(&self, _metadata: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            if record.args().to_string().starts_with("hotkey ") {
                self.0.lock().unwrap().push(record.level());
            }
        }

        fn flush(&self) {}
    }

    #[test]
    fn the_line_about_a_double_tap_is_written_at_the_level_of_the_setting() {
        static SEEN: Levels = Levels(Mutex::new(Vec::new()));
        log::set_logger(&SEEN).unwrap();
        // Sets the global filter the application runs with.
        drop(system_logger());
        for persist_outcome_log in [false, true] {
            let settings = Settings {
                persist_outcome_log,
                ..Settings::default()
            };
            (journal(&settings).0)(&Record {
                app: String::new(),
                details: Details::default(),
            });
        }
        // `oslog` writes `Debug` as "info", kept in memory, and `Info` as "default", kept
        // on disk.
        assert_eq!(
            *SEEN.0.lock().unwrap(),
            [log::Level::Debug, log::Level::Info]
        );
    }

    #[test]
    fn taps_follow_the_setting_the_permission_and_their_own_end() {
        // (wanted, has a tap, it runs) -> (remove, start)
        for (state, action) in [
            ((false, false, false), (false, false)),
            ((true, false, false), (false, true)),
            ((true, true, true), (false, false)),
            ((false, true, true), (true, false)),
            ((true, true, false), (true, true)),
            ((false, true, false), (true, false)),
        ] {
            assert_eq!(tap_action(state.0, state.1, state.2), action, "{state:?}");
        }
    }
}
