//! The engine behind the event tap and the worker that carries out a plan (slice S9).
//!
//! [`Engine`] runs on the tap thread: it follows the typed line and, on a trigger, hands a
//! [`Job`] to the worker and asks for the user's keys to be held. [`Worker`] runs on its own
//! thread: it replaces the word, switches the layout and releases the keys, also on failure.
//! Typed text is never logged.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use crate::core::hotkey::DoubleTap;
use crate::core::layout_map::LayoutPair;
use crate::core::planner;
use crate::core::settings::Settings;
use crate::core::typed_line::TypedLine;
use crate::core::types::{AppKind, InputEvent, KeyStroke, LayoutId, LineSnapshot, Plan, Probe};
use crate::platform::{Injector, LayoutProvider, ScreenReader};

/// Longest wait for the system to report the new layout.
const SWITCH_LIMIT: Duration = Duration::from_millis(300);
/// Longest time one reading of the text at the cursor may take.
const SCREEN_LIMIT: Duration = Duration::from_millis(100);
/// An operation older than this erases nothing: held keys are released after `HOLD_LIMIT`,
/// and may then be on screen before the tap has counted them.
const MAX_AGE: Duration = Duration::from_millis(400);
/// Time the focused application gets to follow the switch before held keys are re-posted.
const SETTLE: Duration = Duration::from_millis(50);

/// The application in front.
#[derive(Debug, Default)]
pub struct Front {
    pub id: String,
    pub kind: AppKind,
}

#[derive(Debug, Default)]
pub struct Line {
    typed: TypedLine,
    /// Counts the events that changed the line, so that the worker can tell whether the
    /// line is still the one it planned for.
    events: u64,
}

impl Line {
    fn apply(&mut self, event: &InputEvent, app: AppKind) {
        if !matches!(
            event,
            InputEvent::LeftShift { .. } | InputEvent::OtherModifier { .. }
        ) {
            self.events += 1;
        }
        self.typed.on_event(event, app);
    }
}

/// State shared by the main thread, the tap thread and the worker.
#[derive(Debug, Default)]
pub struct Shared {
    pub settings: ArcSwap<Settings>,
    pub front: ArcSwap<Front>,
    pub panel_shown: AtomicBool,
    busy: AtomicBool,
    line: Mutex<Line>,
}

impl Shared {
    fn line(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops the remembered line.
    pub fn forget(&self) {
        self.line()
            .apply(&InputEvent::Interrupted, AppKind::Ordinary);
    }
}

/// One trigger, as it was seen on the tap thread.
#[derive(Debug)]
pub struct Job {
    line: LineSnapshot,
    events: u64,
    app: AppKind,
    pair: LayoutPair,
    started: Instant,
}

/// Follows the input and decides on the tap thread whether a trigger starts an operation.
pub struct Engine<L> {
    layouts: L,
    secure_input: fn() -> bool,
    shared: Arc<Shared>,
    jobs: Sender<Job>,
    double_tap: DoubleTap,
}

impl<L: LayoutProvider> Engine<L> {
    pub fn new(
        layouts: L,
        secure_input: fn() -> bool,
        shared: Arc<Shared>,
        jobs: Sender<Job>,
    ) -> Self {
        Self {
            layouts,
            secure_input,
            shared,
            jobs,
            double_tap: DoubleTap::default(),
        }
    }

    /// Returns `true` if an operation was started: the user's keys must then be held until
    /// the worker releases them. Never waits and never calls the system except for the
    /// secure-input check at a trigger.
    pub fn handle(&mut self, event: &InputEvent, replayed: bool) -> bool {
        let settings = self.shared.settings.load();
        self.double_tap.set_gap_ms(settings.gap_ms);
        let fired = self.double_tap.on_event(event);
        let front = self.shared.front.load();
        let seen = match event {
            InputEvent::Key { stroke, .. } if !self.layouts.in_pair(stroke.layout) => {
                &InputEvent::Interrupted
            }
            _ => event,
        };
        let mut line = self.shared.line();
        line.apply(seen, front.kind);
        if !fired || replayed {
            return false;
        }
        if !settings.enabled
            || self.shared.panel_shown.load(Ordering::Acquire)
            || settings.excluded_apps.contains(&front.id)
            || self.shared.busy.load(Ordering::Acquire)
        {
            return false;
        }
        if (self.secure_input)() {
            line.apply(&InputEvent::Interrupted, front.kind);
            return false;
        }
        let current = self.layouts.current();
        let Some(pair) = self.layouts.pair().filter(|p| p.get(current).is_some()) else {
            return false;
        };
        let snapshot = line.typed.snapshot();
        if snapshot.last_word().is_empty() {
            return false;
        }
        self.shared.busy.store(true, Ordering::Release);
        let job = Job {
            line: snapshot,
            events: line.events,
            app: front.kind,
            pair,
            started: Instant::now(),
        };
        let sent = self.jobs.send(job).is_ok();
        if !sent {
            self.shared.busy.store(false, Ordering::Release);
        }
        sent
    }
}

#[cfg(target_os = "macos")]
impl<L: LayoutProvider + Send + 'static> crate::platform::macos::event_tap::TapHandler
    for Engine<L>
{
    fn current_layout(&mut self) -> LayoutId {
        self.layouts.current()
    }

    fn other_layout(&mut self, id: LayoutId) -> Option<LayoutId> {
        self.layouts.other(id)
    }

    fn key_char(&mut self, stroke: &KeyStroke) -> Option<char> {
        self.layouts.char_for(stroke)
    }

    fn on_event(
        &mut self,
        event: &InputEvent,
        replayed: bool,
    ) -> crate::platform::macos::event_tap::Flow {
        use crate::platform::macos::event_tap::Flow;
        if self.handle(event, replayed) {
            Flow::Hold
        } else {
            Flow::Continue
        }
    }
}

/// Lets the worker end a hold.
pub trait ReleaseKeys {
    fn release(&self);
}

/// Releases the held keys when the operation ends, however it ends.
struct Finish<'a, R: ReleaseKeys> {
    keys: &'a R,
    shared: &'a Shared,
}

impl<R: ReleaseKeys> Drop for Finish<'_, R> {
    fn drop(&mut self) {
        // After a failure the text on screen is unknown.
        if thread::panicking() {
            self.shared.forget();
        }
        self.shared.busy.store(false, Ordering::Release);
        self.keys.release();
    }
}

/// Carries out jobs one at a time.
pub struct Worker<L, I, R, S> {
    pub layouts: L,
    pub injector: I,
    pub screen: S,
    pub keys: R,
    pub shared: Arc<Shared>,
}

impl<L: LayoutProvider, I: Injector, R: ReleaseKeys, S: ScreenReader> Worker<L, I, R, S> {
    /// Returns when all senders are gone.
    pub fn run(&self, jobs: &Receiver<Job>) {
        for job in jobs {
            if catch_unwind(AssertUnwindSafe(|| self.perform(job))).is_err() {
                log::error!("the operation failed");
            }
        }
    }

    fn perform(&self, job: Job) {
        let _finish = Finish {
            keys: &self.keys,
            shared: &self.shared,
        };
        let mut plan = planner::plan(&job.line, job.app, Probe::NotAsked, &job.pair);
        if let Plan::TypeOver { erase, .. } = plan
            && planner::reads_screen(job.app)
        {
            let at = self.screen.at_cursor(erase, SCREEN_LIMIT);
            plan = planner::check_screen(plan, &job.line, job.app, &at, &job.pair);
        }
        // A click, a switch of application or missed keys since the trigger, or a worker
        // that was delayed.
        if self.shared.line().events != job.events || job.started.elapsed() > MAX_AGE {
            return;
        }
        let Plan::TypeOver { erase, out, to } = plan else {
            return;
        };
        self.injector.type_over(erase, &out);
        log::info!(
            "replaced {erase} characters in {:.1} ms",
            job.started.elapsed().as_secs_f64() * 1000.0
        );
        self.record(&job, to);
        self.switch(to);
    }

    /// Updates the line with our own replacement, which the tap does not report.
    fn record(&self, job: &Job, to: LayoutId) {
        let new: Vec<KeyStroke> = job
            .line
            .last_word()
            .iter()
            .map(|&key| KeyStroke { layout: to, ..key })
            .collect();
        let mut line = self.shared.line();
        if line.events == job.events {
            line.typed.replace_tail(new.len(), &new);
        } else {
            line.apply(&InputEvent::Interrupted, job.app);
        }
    }

    /// The switch happens on the main thread: wait for it, so that held keys are re-posted
    /// in the new layout.
    fn switch(&self, to: LayoutId) {
        self.layouts.select(to);
        let asked = Instant::now();
        while self.layouts.current() != to && asked.elapsed() < SWITCH_LIMIT {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(SETTLE);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;
    use std::sync::mpsc::{self, Receiver};

    use super::*;
    use crate::core::layout_map::LayoutMap;
    use crate::core::types::{AtCursor, Chord, KeyClass, Mods, OutChar};

    const EN: LayoutId = LayoutId(1);
    const RU: LayoutId = LayoutId(2);
    const OTHER: LayoutId = LayoutId(3);
    const SPACE: u16 = 49;

    type Log = Arc<Mutex<Vec<String>>>;

    fn note(log: &Log, entry: impl Into<String>) {
        log.lock().unwrap().push(entry.into());
    }

    fn pair() -> LayoutPair {
        let mut first = LayoutMap::new(EN, "en", "English");
        let mut second = LayoutMap::new(RU, "ru", "Russian");
        for (code, latin, cyrillic) in [(5, 'g', 'п'), (4, 'h', 'р'), (SPACE, ' ', ' ')] {
            first.insert(code, Mods::default(), latin);
            second.insert(code, Mods::default(), cyrillic);
        }
        LayoutPair { first, second }
    }

    #[derive(Clone)]
    struct Layouts {
        current: Arc<AtomicU32>,
        /// The system does not switch.
        stuck: Arc<AtomicBool>,
        log: Log,
    }

    impl LayoutProvider for Layouts {
        fn pair(&self) -> Option<LayoutPair> {
            Some(pair())
        }

        fn current(&self) -> LayoutId {
            LayoutId(self.current.load(Ordering::Acquire))
        }

        fn select(&self, id: LayoutId) {
            note(&self.log, format!("select {}", id.0));
            if !self.stuck.load(Ordering::Acquire) {
                self.current.store(id.0, Ordering::Release);
            }
        }
    }

    struct Typist {
        log: Log,
        fail: bool,
    }

    impl Injector for Typist {
        fn type_over(&self, erase: usize, out: &[OutChar]) {
            assert!(!self.fail, "injection failure (expected by the test)");
            let text: String = out.iter().map(|c| c.ch).collect();
            note(&self.log, format!("type {erase} {text}"));
        }

        fn chord(&self, _chord: Chord) {
            unreachable!("the last word needs no shortcut");
        }
    }

    struct Keys(Log);

    impl ReleaseKeys for Keys {
        fn release(&self) {
            note(&self.0, "release");
        }
    }

    #[derive(Default)]
    struct Screen(Mutex<AtCursor>);

    impl ScreenReader for Screen {
        fn at_cursor(&self, _units: usize, _limit: Duration) -> AtCursor {
            self.0.lock().unwrap().clone()
        }
    }

    struct Rig {
        engine: Engine<Layouts>,
        worker: Worker<Layouts, Typist, Keys, Screen>,
        jobs: Receiver<Job>,
        log: Log,
        time: u64,
    }

    impl Rig {
        fn new() -> Self {
            Self::with_secure(|| false)
        }

        fn with_secure(secure: fn() -> bool) -> Self {
            let log = Log::default();
            let layouts = Layouts {
                current: Arc::new(AtomicU32::new(EN.0)),
                stuck: Arc::default(),
                log: log.clone(),
            };
            let shared = Arc::new(Shared::default());
            let (sender, jobs) = mpsc::channel();
            Self {
                engine: Engine::new(layouts.clone(), secure, shared.clone(), sender),
                worker: Worker {
                    layouts,
                    injector: Typist {
                        log: log.clone(),
                        fail: false,
                    },
                    screen: Screen::default(),
                    keys: Keys(log.clone()),
                    shared,
                },
                jobs,
                log,
                time: 0,
            }
        }

        fn shared(&self) -> &Shared {
            &self.worker.shared
        }

        fn key(&mut self, code: u16, replayed: bool) -> bool {
            let class = if code == SPACE {
                KeyClass::Space
            } else {
                KeyClass::Character
            };
            let stroke = KeyStroke {
                code,
                mods: Mods::default(),
                layout: self.engine.layouts.current(),
            };
            let event = InputEvent::Key {
                stroke,
                class,
                t_ns: self.time,
            };
            self.engine.handle(&event, replayed)
        }

        fn typed(&mut self, codes: &[u16]) {
            for &code in codes {
                assert!(!self.key(code, false));
            }
        }

        fn shows(&self, before: &str, selected: bool) {
            *self.worker.screen.0.lock().unwrap() = AtCursor {
                selected,
                before: Some(before.into()),
            };
        }

        /// Two short taps of left Shift; returns the answer to each of the four events.
        fn double_shift(&mut self, replayed: bool) -> [bool; 4] {
            [true, false, true, false].map(|down| {
                self.time += 50_000_000;
                let event = InputEvent::LeftShift {
                    down,
                    t_ns: self.time,
                };
                self.engine.handle(&event, replayed)
            })
        }

        fn trigger(&mut self) -> bool {
            let [a, b, c, fired] = self.double_shift(false);
            assert!(!a && !b && !c);
            fired
        }

        fn work(&mut self) -> Vec<String> {
            while let Ok(job) = self.jobs.try_recv() {
                let (sender, one) = mpsc::channel();
                sender.send(job).unwrap();
                drop(sender);
                self.worker.run(&one);
            }
            std::mem::take(&mut self.log.lock().unwrap())
        }
    }

    #[test]
    fn word_is_replaced_then_layout_switched_then_keys_released() {
        let mut rig = Rig::new();
        rig.typed(&[5, SPACE, 5, 4, SPACE]);
        rig.shows("g gh ", false);
        assert!(rig.trigger(), "the keys must be held");
        assert_eq!(rig.work(), ["type 3 пр ", "select 2", "release"]);

        // A second trigger turns the word back.
        rig.shows("g пр ", false);
        assert!(rig.trigger());
        assert_eq!(rig.work(), ["type 3 gh ", "select 1", "release"]);
    }

    #[test]
    fn a_second_trigger_during_an_operation_is_ignored() {
        let mut rig = Rig::new();
        rig.typed(&[5]);
        assert!(rig.trigger());
        assert!(!rig.trigger());
        assert_eq!(rig.work(), ["type 1 п", "select 2", "release"]);
    }

    #[test]
    fn keys_are_released_when_typing_fails() {
        let mut rig = Rig::new();
        rig.worker.injector.fail = true;
        rig.typed(&[5]);
        assert!(rig.trigger());
        assert_eq!(rig.work(), ["release"]);
        // The line is forgotten and the next trigger is not blocked as busy.
        assert!(!rig.trigger());
        rig.typed(&[5]);
        assert!(rig.trigger());
    }

    #[test]
    fn ignored_while_the_panel_is_shown_disabled_or_excluded() {
        let mut rig = Rig::new();
        rig.typed(&[5]);
        rig.shared().panel_shown.store(true, Ordering::Release);
        assert!(!rig.trigger());
        rig.shared().panel_shown.store(false, Ordering::Release);

        rig.shared().settings.store(Arc::new(Settings {
            enabled: false,
            ..Settings::default()
        }));
        assert!(!rig.trigger());

        rig.shared().settings.store(Arc::new(Settings {
            excluded_apps: vec!["x".into()],
            ..Settings::default()
        }));
        rig.shared().front.store(Arc::new(Front {
            id: "x".into(),
            kind: AppKind::Ordinary,
        }));
        assert!(!rig.trigger());
        assert_eq!(rig.work(), Vec::<String>::new());
    }

    #[test]
    fn replayed_trigger_is_ignored_but_replayed_keys_are_remembered() {
        let mut rig = Rig::new();
        rig.key(5, true);
        assert_eq!(rig.double_shift(true), [false; 4]);
        assert!(rig.trigger());
        assert_eq!(rig.work(), ["type 1 п", "select 2", "release"]);
    }

    #[test]
    fn nothing_on_secure_input() {
        let mut rig = Rig::with_secure(|| true);
        rig.typed(&[5]);
        assert!(!rig.trigger());
        assert!(rig.shared().line().typed.snapshot().keys.is_empty());
        assert_eq!(rig.work(), Vec::<String>::new());
    }

    #[test]
    fn nothing_in_a_layout_outside_the_pair() {
        let mut rig = Rig::new();
        rig.typed(&[5]);
        rig.engine.layouts.current.store(OTHER.0, Ordering::Release);
        assert!(!rig.trigger());
        // A key typed there also drops what was remembered.
        rig.typed(&[5]);
        rig.engine.layouts.current.store(EN.0, Ordering::Release);
        assert!(!rig.trigger());
        assert_eq!(rig.work(), Vec::<String>::new());
    }

    #[test]
    fn nothing_is_typed_when_the_screen_differs_from_the_keys() {
        let mut rig = Rig::new();
        rig.typed(&[5, SPACE]);
        rig.shows("On my way! ", false);
        assert!(rig.trigger());
        assert_eq!(rig.work(), ["release"]);
    }

    #[test]
    fn a_browser_completion_is_erased_and_the_line_keeps_the_word_length() {
        let mut rig = Rig::new();
        rig.shared().front.store(Arc::new(Front {
            id: "b".into(),
            kind: AppKind::Browser,
        }));
        rig.typed(&[5, SPACE, 4]);
        rig.shows("h", true);
        assert!(rig.trigger());
        assert_eq!(rig.work(), ["type 2 р", "select 2", "release"]);
        assert_eq!(rig.shared().line().typed.snapshot().keys.len(), 3);
    }

    #[test]
    fn keys_are_released_when_the_layout_does_not_switch() {
        let mut rig = Rig::new();
        rig.worker.layouts.stuck.store(true, Ordering::Release);
        rig.typed(&[5]);
        assert!(rig.trigger());
        let started = Instant::now();
        assert_eq!(rig.work(), ["type 1 п", "select 2", "release"]);
        assert!(started.elapsed() >= SWITCH_LIMIT);
        assert!(!rig.shared().busy.load(Ordering::Acquire));
    }

    #[test]
    fn a_delayed_operation_erases_nothing() {
        let mut rig = Rig::new();
        rig.typed(&[5]);
        assert!(rig.trigger());
        let mut job = rig.jobs.try_recv().unwrap();
        job.started -= MAX_AGE + Duration::from_millis(1);
        rig.worker.perform(job);
        assert_eq!(rig.work(), ["release"]);
    }

    #[test]
    fn a_click_during_the_operation_drops_the_line() {
        let mut rig = Rig::new();
        rig.typed(&[5]);
        assert!(rig.trigger());
        rig.engine.handle(&InputEvent::MouseDown { t_ns: 0 }, false);
        rig.work();
        assert!(rig.shared().line().typed.snapshot().keys.is_empty());
    }
}
