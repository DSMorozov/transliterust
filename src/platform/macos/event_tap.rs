//! Event taps, holding and replay of user keys (slice S5).
//!
//! Two taps run on their own thread: an active one for the keyboard, which can hold keys,
//! and a listen-only one for mouse buttons, so that the mouse can never be blocked.
//!
//! Holding keeps the order of what the user types around a replacement: keys pressed after
//! the trigger are swallowed, then re-posted on `release`. Until the re-posted keys have come
//! back through the tap, later keys are queued behind them in the same way.
//!
//! Typing must never stay blocked: held keys are released after `HOLD_LIMIT` whatever
//! happens, and the taps are removed as soon as the Accessibility permission is gone.
//! Keys are never logged.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use objc2_application_services::AXIsProcessTrusted;
use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, kCFRunLoopDefaultMode};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventTapCallBack, CGEventTapLocation, CGEventTapOptions,
    CGEventTapPlacement, CGEventTapProxy, CGEventType,
};

use crate::core::types::{InputEvent, KeyClass, KeyStroke, LayoutId, Mods};
use crate::platform::macos::inject::{OWN_MARK, REPLAY_MARK, UserKey, post_replay};

/// Longest time user keys are held.
pub const HOLD_LIMIT: Duration = Duration::from_millis(800);
/// How often the permission is checked.
const PERMISSION_PERIOD: Duration = Duration::from_millis(500);
/// How often the taps are checked to be still enabled.
const HEALTH_PERIOD: Duration = Duration::from_secs(5);

const LEFT_SHIFT_CODE: u16 = 56;
const SPACE_CODE: u16 = 49;
const BACKSPACE_CODE: u16 = 51;
/// Highest key code of the keys that type characters (the layout tables end there).
const LAST_CHARACTER_CODE: u16 = 94;
/// Bits of the event flags that tell the two Shift keys apart (`IOLLEvent.h`).
const DEVICE_LEFT_SHIFT: u64 = 0x2;
const DEVICE_RIGHT_SHIFT: u64 = 0x4;

/// Receiver of the input seen by the taps (the engine of slice S9).
///
/// Both methods run while the tap holds its lock, usually inside the tap callback: they must
/// be quick, must not wait for anything and must not call `TapHandle`.
pub trait TapHandler: Send + 'static {
    /// Layout in which the current key is typed.
    fn current_layout(&mut self) -> LayoutId;

    /// `replayed` marks a user key that was held and re-posted. It belongs to the line
    /// like any other, but cannot start holding: `Flow::Hold` is ignored for it.
    fn on_event(&mut self, event: &InputEvent, replayed: bool) -> Flow;
}

/// Answer of the handler to an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// The trigger: hold the user's keys from now until `TapHandle::release`.
    Hold,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapError {
    /// The Accessibility permission is missing.
    NotTrusted,
    /// The system refused to create a tap or its thread.
    Create,
}

impl std::fmt::Display for TapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotTrusted => "the Accessibility permission is missing",
            Self::Create => "the event tap could not be created",
        })
    }
}

impl std::error::Error for TapError {}

#[derive(Debug, Default)]
enum Mode {
    #[default]
    Open,
    Holding(Vec<UserKey>),
    /// Re-posted keys that have not come back yet.
    Draining {
        outstanding: usize,
        since: Instant,
    },
}

/// What to do with one user key.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Pass,
    Swallow,
    /// Swallow and post anew, behind the keys already re-posted.
    Repost(UserKey),
}

/// The holding state machine, free of system calls.
#[derive(Debug, Default)]
struct Gate {
    mode: Mode,
    /// Number of the latest hold, so that its timer cannot end a later one.
    generation: u64,
}

impl Gate {
    fn on_user_key(&mut self, key: UserKey, now: Instant) -> Verdict {
        match &mut self.mode {
            Mode::Open => Verdict::Pass,
            Mode::Holding(held) => {
                held.push(key);
                Verdict::Swallow
            }
            // A re-posted key got lost: stop waiting for it.
            Mode::Draining { since, .. } if now.duration_since(*since) > HOLD_LIMIT => {
                self.mode = Mode::Open;
                Verdict::Pass
            }
            Mode::Draining { outstanding, since } => {
                *outstanding += 1;
                *since = now;
                Verdict::Repost(key)
            }
        }
    }

    fn on_replayed_key(&mut self) {
        if let Mode::Draining { outstanding, .. } = &mut self.mode {
            *outstanding = outstanding.saturating_sub(1);
            if *outstanding == 0 {
                self.mode = Mode::Open;
            }
        }
    }

    /// Starts holding; returns the number of the hold.
    fn hold(&mut self) -> u64 {
        if !matches!(self.mode, Mode::Holding(_)) {
            self.mode = Mode::Holding(Vec::new());
            self.generation += 1;
        }
        self.generation
    }

    /// Ends holding and returns the keys to re-post; empty if nothing is held.
    fn release(&mut self, now: Instant) -> Vec<UserKey> {
        match std::mem::take(&mut self.mode) {
            Mode::Holding(held) => {
                if !held.is_empty() {
                    self.mode = Mode::Draining {
                        outstanding: held.len(),
                        since: now,
                    };
                }
                held
            }
            other => {
                self.mode = other;
                Vec::new()
            }
        }
    }
}

struct Core {
    gate: Gate,
    handler: Box<dyn TapHandler>,
}

impl Core {
    /// Decides about one user or re-posted key event; `text` is the string of the event.
    /// Also returns the number of the hold that this event started.
    fn on_key(
        &mut self,
        replayed: bool,
        key: UserKey,
        text: &[u16],
        now: Instant,
    ) -> (Verdict, Option<u64>) {
        if replayed {
            self.gate.on_replayed_key();
        } else {
            let verdict = self.gate.on_user_key(key, now);
            if verdict != Verdict::Pass {
                return (verdict, None);
            }
        }
        let layout = self.handler.current_layout();
        let flow = match translate(&key, text, layout) {
            Some(event) => self.handler.on_event(&event, replayed),
            None => Flow::Continue,
        };
        let started = (flow == Flow::Hold && !replayed).then(|| self.gate.hold());
        (Verdict::Pass, started)
    }
}

struct Shared {
    core: Mutex<Core>,
    stop: AtomicBool,
    running: AtomicBool,
}

impl Shared {
    fn core(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The keys are posted under the lock, so that no later key can get ahead of them.
    fn release(&self, only: Option<u64>) {
        let mut core = self.core();
        if only.is_none_or(|generation| generation == core.gate.generation) {
            post_replay(&core.gate.release(Instant::now()));
        }
    }

    fn notify(&self, event: InputEvent) {
        // Only a key or a Shift tap can start holding, so the answer does not matter.
        let _ = self.core().handler.on_event(&event, false);
    }
}

/// Releases the keys of hold `generation` if nobody else does in time.
fn start_hold_timer(shared: &Arc<Shared>, generation: u64) {
    let timed = Arc::clone(shared);
    let timer = thread::Builder::new()
        .name("hold-timer".into())
        .spawn(move || {
            thread::sleep(HOLD_LIMIT);
            timed.release(Some(generation));
        });
    if timer.is_err() {
        log::warn!("no timer for held keys; not holding");
        shared.release(Some(generation));
    }
}

/// Lets other threads end a hold and report events that the taps cannot see.
#[derive(Clone)]
pub struct TapHandle {
    shared: Arc<Shared>,
}

impl TapHandle {
    /// Re-posts the held keys. Call when the replacement has been posted and the layout
    /// switched (50 ms after `select`). Does nothing if no keys are held.
    pub fn release(&self) {
        self.shared.release(None);
    }

    /// Passes `FocusChanged` or `Interrupted` to the handler.
    pub fn notify(&self, event: InputEvent) {
        self.shared.notify(event);
    }
}

/// `CFRunLoop` may be stopped from any thread.
struct RunLoop(CFRetained<CFRunLoop>);

// SAFETY: Core Foundation run loops are thread safe.
unsafe impl Send for RunLoop {}

/// The running taps. Dropping it removes them and releases held keys: this is how the
/// application is switched off.
pub struct EventTap {
    handle: TapHandle,
    run_loop: RunLoop,
    thread: Option<JoinHandle<()>>,
}

impl EventTap {
    /// Creates the taps on a new thread. Needs the Accessibility permission only.
    pub fn start(handler: impl TapHandler) -> Result<Self, TapError> {
        let shared = Arc::new(Shared {
            core: Mutex::new(Core {
                gate: Gate::default(),
                handler: Box::new(handler),
            }),
            stop: AtomicBool::new(false),
            running: AtomicBool::new(false),
        });
        let (ready, started) = mpsc::channel();
        let for_thread = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("event-tap".into())
            .spawn(move || run(for_thread, &ready))
            .map_err(|_| TapError::Create)?;
        let run_loop = started.recv().map_err(|_| TapError::Create)??;
        Ok(Self {
            handle: TapHandle { shared },
            run_loop,
            thread: Some(thread),
        })
    }

    pub fn handle(&self) -> TapHandle {
        self.handle.clone()
    }

    /// False once the taps were removed because the permission was withdrawn; drop this
    /// value and call `start` again when the permission returns.
    pub fn is_running(&self) -> bool {
        self.handle.shared.running.load(Ordering::Acquire)
    }
}

impl Drop for EventTap {
    fn drop(&mut self) {
        self.handle.shared.stop.store(true, Ordering::Release);
        self.run_loop.0.stop();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::error!("the event tap thread panicked");
        }
    }
}

fn trusted() -> bool {
    // SAFETY: no arguments, callable from any thread.
    unsafe { AXIsProcessTrusted() }
}

/// What the callbacks see; lives on the tap thread for as long as the taps.
struct Context {
    shared: Arc<Shared>,
    keyboard: OnceLock<CFRetained<CFMachPort>>,
    mouse: OnceLock<CFRetained<CFMachPort>>,
}

impl Context {
    /// Returns `true` to let the event through.
    fn on_keyboard(&self, kind: CGEventType, event: &CGEvent) -> bool {
        if is_disabled_notice(kind) {
            self.recover();
            return true;
        }
        if ![
            CGEventType::KeyDown,
            CGEventType::KeyUp,
            CGEventType::FlagsChanged,
        ]
        .contains(&kind)
        {
            return true;
        }
        let marker = CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUserData);
        if marker == OWN_MARK {
            return true;
        }
        let key = UserKey::read(kind, event);
        let mut units = [0u16; 8];
        let mut length = 0;
        if kind == CGEventType::KeyDown {
            // SAFETY: the buffer holds `units.len()` units and both pointers are valid.
            unsafe {
                CGEvent::keyboard_get_unicode_string(
                    Some(event),
                    units.len() as _,
                    &mut length,
                    units.as_mut_ptr(),
                );
            }
        }
        let text = units.get(..length as usize).unwrap_or_default();
        let (verdict, started) =
            self.shared
                .core()
                .on_key(marker == REPLAY_MARK, key, text, Instant::now());
        if let Some(generation) = started {
            start_hold_timer(&self.shared, generation);
        }
        match verdict {
            Verdict::Pass => true,
            Verdict::Swallow => false,
            Verdict::Repost(key) => {
                post_replay(&[key]);
                false
            }
        }
    }

    fn on_mouse(&self, kind: CGEventType, event: &CGEvent) {
        if is_disabled_notice(kind) {
            self.recover();
        } else {
            self.shared.notify(InputEvent::MouseDown {
                t_ns: CGEvent::timestamp(Some(event)),
            });
        }
    }

    /// After the system disabled a tap: keys were possibly missed. Without the permission
    /// the taps stay off and the run loop removes them.
    fn recover(&self) {
        if trusted() && !self.shared.stop.load(Ordering::Acquire) {
            self.enable(true);
        } else {
            self.enable(false);
        }
        self.shared.release(None);
        self.shared.notify(InputEvent::Interrupted);
    }

    fn taps(&self) -> impl Iterator<Item = &CFRetained<CFMachPort>> {
        [&self.keyboard, &self.mouse]
            .into_iter()
            .filter_map(OnceLock::get)
    }

    fn enable(&self, on: bool) {
        for tap in self.taps() {
            CGEvent::tap_enable(tap, on);
        }
    }

    fn all_enabled(&self) -> bool {
        self.taps().all(|tap| CGEvent::tap_is_enabled(tap))
    }
}

fn is_disabled_notice(kind: CGEventType) -> bool {
    kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput
}

/// # Safety
/// `info` must point to the `Context` of the tap, and `event` to a live event.
unsafe extern "C-unwind" fn keyboard_callback(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    info: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: guaranteed by the caller.
    let (context, seen) = unsafe { (&*info.cast::<Context>(), event.as_ref()) };
    // A panic must not take the user's key with it.
    let pass = catch_unwind(AssertUnwindSafe(|| context.on_keyboard(kind, seen))).unwrap_or(true);
    if pass {
        event.as_ptr()
    } else {
        std::ptr::null_mut()
    }
}

/// # Safety
/// As for `keyboard_callback`.
unsafe extern "C-unwind" fn mouse_callback(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    info: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: guaranteed by the caller.
    let (context, seen) = unsafe { (&*info.cast::<Context>(), event.as_ref()) };
    if catch_unwind(AssertUnwindSafe(|| context.on_mouse(kind, seen))).is_err() {
        log::error!("the mouse callback panicked");
    }
    event.as_ptr()
}

fn mask(kinds: [CGEventType; 3]) -> u64 {
    kinds.iter().fold(0, |mask, kind| mask | 1 << kind.0)
}

fn add_tap(
    context: &Context,
    run_loop: &CFRunLoop,
    options: CGEventTapOptions,
    events: u64,
    callback: CGEventTapCallBack,
) -> Option<CFRetained<CFMachPort>> {
    // SAFETY: the callbacks match the expected signature, and `context` outlives the tap,
    // which is invalidated before `run` returns.
    let tap = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            options,
            events,
            callback,
            std::ptr::from_ref(context).cast_mut().cast(),
        )
    }?;
    let source = CFMachPort::new_run_loop_source(None, Some(&tap), 0)?;
    // SAFETY: the constant is set by the framework at load time.
    run_loop.add_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
    Some(tap)
}

/// Body of the tap thread.
fn run(shared: Arc<Shared>, ready: &mpsc::Sender<Result<RunLoop, TapError>>) {
    let context = Context {
        shared,
        keyboard: OnceLock::new(),
        mouse: OnceLock::new(),
    };
    let remove = |context: &Context| {
        context.enable(false);
        for tap in context.taps() {
            tap.invalidate();
        }
    };
    let create = || {
        if !trusted() {
            return Err(TapError::NotTrusted);
        }
        let run_loop = CFRunLoop::current().ok_or(TapError::Create)?;
        let keys = mask([
            CGEventType::KeyDown,
            CGEventType::KeyUp,
            CGEventType::FlagsChanged,
        ]);
        let buttons = mask([
            CGEventType::LeftMouseDown,
            CGEventType::RightMouseDown,
            CGEventType::OtherMouseDown,
        ]);
        // The mouse tap comes first: if the second one fails, keys were never held up.
        let mouse = add_tap(
            &context,
            &run_loop,
            CGEventTapOptions::ListenOnly,
            buttons,
            Some(mouse_callback),
        )
        .ok_or(TapError::Create)?;
        let _ = context.mouse.set(mouse);
        let keyboard = add_tap(
            &context,
            &run_loop,
            CGEventTapOptions::Default,
            keys,
            Some(keyboard_callback),
        )
        .ok_or(TapError::Create)?;
        let _ = context.keyboard.set(keyboard);
        context.enable(true);
        Ok(RunLoop(run_loop))
    };
    match create() {
        Ok(run_loop) => {
            context.shared.running.store(true, Ordering::Release);
            if ready.send(Ok(run_loop)).is_err() {
                remove(&context);
                return;
            }
        }
        Err(error) => {
            remove(&context);
            let _ = ready.send(Err(error));
            return;
        }
    }
    let mut health = Instant::now();
    while !context.shared.stop.load(Ordering::Acquire) {
        // SAFETY: the constant is set by the framework at load time.
        let mode = unsafe { kCFRunLoopDefaultMode };
        CFRunLoop::run_in_mode(mode, PERMISSION_PERIOD.as_secs_f64(), false);
        if !trusted() {
            log::warn!("the Accessibility permission is gone; removing the event taps");
            break;
        }
        if health.elapsed() >= HEALTH_PERIOD {
            health = Instant::now();
            if !context.all_enabled() {
                log::warn!("an event tap was disabled; enabling it again");
                context.recover();
            }
        }
    }
    remove(&context);
    context.shared.release(None);
    context.shared.notify(InputEvent::Interrupted);
    context.shared.running.store(false, Ordering::Release);
}

/// The input event of a key event; `None` for a key going up.
fn translate(key: &UserKey, text: &[u16], layout: LayoutId) -> Option<InputEvent> {
    let t_ns = key.t_ns;
    let has = |flag: CGEventFlags| key.flags.0 & flag.0 != 0;
    if key.kind == CGEventType::FlagsChanged {
        let other_held = has(CGEventFlags::MaskCommand)
            || has(CGEventFlags::MaskControl)
            || has(CGEventFlags::MaskAlternate)
            || has(CGEventFlags::MaskSecondaryFn)
            || key.flags.0 & DEVICE_RIGHT_SHIFT != 0;
        return Some(if key.code == LEFT_SHIFT_CODE && !other_held {
            InputEvent::LeftShift {
                down: key.flags.0 & DEVICE_LEFT_SHIFT != 0,
                t_ns,
            }
        } else {
            InputEvent::OtherModifier { t_ns }
        });
    }
    if key.kind != CGEventType::KeyDown {
        return None;
    }
    let mods = Mods {
        shift: has(CGEventFlags::MaskShift),
        caps: has(CGEventFlags::MaskAlphaShift),
        option: has(CGEventFlags::MaskAlternate),
    };
    let shortcut = has(CGEventFlags::MaskCommand) || has(CGEventFlags::MaskControl);
    Some(InputEvent::Key {
        stroke: KeyStroke {
            code: key.code,
            mods,
            layout,
        },
        class: classify(key.code, mods, shortcut, text),
        t_ns,
    })
}

/// Enter, arrows, function keys and the like give control characters or nothing; a dead
/// key gives nothing.
fn classify(code: u16, mods: Mods, shortcut: bool, text: &[u16]) -> KeyClass {
    if shortcut {
        return KeyClass::Reset;
    }
    match code {
        SPACE_CODE => KeyClass::Space,
        BACKSPACE_CODE if !mods.shift && !mods.option => KeyClass::Backspace,
        BACKSPACE_CODE => KeyClass::Reset,
        _ => {
            let mut chars = char::decode_utf16(text.iter().copied());
            match (chars.next(), chars.next()) {
                (Some(Ok(c)), None) if code <= LAST_CHARACTER_CODE && !c.is_control() => {
                    KeyClass::Character
                }
                _ => KeyClass::Reset,
            }
        }
    }
}

// The taps need the permission and a live session, so only the logic behind them is tested.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::hotkey::DoubleTap;

    fn key(kind: CGEventType, code: u16, flags: u64, ms: u64) -> UserKey {
        UserKey {
            kind,
            code,
            flags: CGEventFlags(flags),
            autorepeat: 0,
            t_ns: ms * 1_000_000,
        }
    }

    fn down(code: u16) -> UserKey {
        key(CGEventType::KeyDown, code, 0, 0)
    }

    const SHIFT_DOWN: u64 = 0x0002_0002;

    fn shift(flags: u64, ms: u64) -> UserKey {
        key(CGEventType::FlagsChanged, 56, flags, ms)
    }

    /// Events with their `replayed` mark.
    type Seen = Arc<Mutex<Vec<(InputEvent, bool)>>>;

    /// Fires on a double tap and remembers what it was told.
    #[derive(Default)]
    struct Recorder {
        tap: DoubleTap,
        seen: Seen,
    }

    impl TapHandler for Recorder {
        fn current_layout(&mut self) -> LayoutId {
            LayoutId(1)
        }

        fn on_event(&mut self, event: &InputEvent, replayed: bool) -> Flow {
            self.seen.lock().unwrap().push((*event, replayed));
            if self.tap.on_event(event) {
                Flow::Hold
            } else {
                Flow::Continue
            }
        }
    }

    fn core() -> (Core, Seen) {
        let recorder = Recorder::default();
        let seen = Arc::clone(&recorder.seen);
        let core = Core {
            gate: Gate::default(),
            handler: Box::new(recorder),
        };
        (core, seen)
    }

    fn double_tap(core: &mut Core, replayed: bool) -> Vec<Option<u64>> {
        [(SHIFT_DOWN, 0), (0, 50), (SHIFT_DOWN, 100), (0, 150)]
            .map(|(flags, ms)| {
                let (verdict, started) =
                    core.on_key(replayed, shift(flags, ms), &[], Instant::now());
                assert_eq!(verdict, Verdict::Pass);
                started
            })
            .to_vec()
    }

    #[test]
    fn trigger_holds_keys_and_replays_them_in_order() {
        let (mut core, seen) = core();
        let now = Instant::now();
        assert_eq!(double_tap(&mut core, false), [None, None, None, Some(1)]);
        let typed = [down(4), key(CGEventType::KeyUp, 4, 0, 0), down(5)];
        for k in typed {
            assert_eq!(core.on_key(false, k, &[], now).0, Verdict::Swallow);
        }
        assert_eq!(seen.lock().unwrap().len(), 4, "held keys are not reported");

        assert_eq!(core.gate.release(now), typed);
        // A key typed before the replayed ones are back queues behind them.
        assert_eq!(
            core.on_key(false, down(6), &[], now).0,
            Verdict::Repost(down(6))
        );
        for k in typed.into_iter().chain([down(6)]) {
            assert!(matches!(core.gate.mode, Mode::Draining { .. }));
            assert_eq!(core.on_key(true, k, &[0x61], now).0, Verdict::Pass);
        }
        assert!(matches!(core.gate.mode, Mode::Open));
        let seen = seen.lock().unwrap();
        let replayed = seen.iter().filter(|(_, replayed)| *replayed).count();
        assert_eq!(replayed, 3, "key downs only");
    }

    #[test]
    fn replayed_events_never_start_holding() {
        let (mut core, _seen) = core();
        assert_eq!(double_tap(&mut core, true), [None; 4]);
        assert!(matches!(core.gate.mode, Mode::Open));
    }

    #[test]
    fn release_without_held_keys_opens_at_once() {
        let mut gate = Gate::default();
        let now = Instant::now();
        assert_eq!(gate.release(now), []);
        gate.hold();
        assert_eq!(gate.release(now), []);
        assert_eq!(gate.on_user_key(down(4), now), Verdict::Pass);
    }

    #[test]
    fn a_lost_replayed_key_does_not_block_typing() {
        let mut gate = Gate::default();
        let now = Instant::now();
        gate.hold();
        gate.on_user_key(down(4), now);
        assert_eq!(gate.release(now).len(), 1);
        let later = now + HOLD_LIMIT + Duration::from_millis(1);
        assert_eq!(gate.on_user_key(down(5), later), Verdict::Pass);
        assert!(matches!(gate.mode, Mode::Open));
    }

    #[test]
    fn each_hold_has_its_own_number() {
        let mut gate = Gate::default();
        assert_eq!(gate.hold(), 1);
        assert_eq!(gate.hold(), 1);
        gate.release(Instant::now());
        assert_eq!(gate.hold(), 2);
    }

    #[test]
    fn left_shift_is_reported_only_alone() {
        let event = |k| translate(&k, &[], LayoutId(1));
        let t_ns = 7_000_000;
        assert_eq!(
            event(shift(SHIFT_DOWN, 7)),
            Some(InputEvent::LeftShift { down: true, t_ns })
        );
        // Caps Lock may be on.
        assert_eq!(
            event(shift(0x0001_0000, 7)),
            Some(InputEvent::LeftShift { down: false, t_ns })
        );
        let other = Some(InputEvent::OtherModifier { t_ns });
        for held in [
            CGEventFlags::MaskCommand,
            CGEventFlags::MaskControl,
            CGEventFlags::MaskAlternate,
            CGEventFlags::MaskSecondaryFn,
            CGEventFlags(DEVICE_RIGHT_SHIFT),
        ] {
            assert_eq!(event(shift(SHIFT_DOWN | held.0, 7)), other);
        }
        assert_eq!(
            event(key(CGEventType::FlagsChanged, 60, 0x0002_0004, 7)),
            other
        );
        assert_eq!(event(key(CGEventType::KeyUp, 4, 0, 7)), None);
    }

    #[test]
    fn keys_are_classified() {
        let class = |code, flags: CGEventFlags, text: &str| {
            let units: Vec<u16> = text.encode_utf16().collect();
            match translate(
                &key(CGEventType::KeyDown, code, flags.0, 0),
                &units,
                LayoutId(1),
            ) {
                Some(InputEvent::Key { class, .. }) => class,
                other => panic!("not a key: {other:?}"),
            }
        };
        let none = CGEventFlags(0);
        assert_eq!(class(5, none, "g"), KeyClass::Character);
        assert_eq!(class(83, none, "1"), KeyClass::Character, "keypad");
        assert_eq!(class(5, CGEventFlags::MaskShift, "G"), KeyClass::Character);
        assert_eq!(class(49, none, " "), KeyClass::Space);
        assert_eq!(class(51, none, "\u{7f}"), KeyClass::Backspace);
        assert_eq!(
            class(51, CGEventFlags::MaskAlternate, "\u{7f}"),
            KeyClass::Reset
        );
        assert_eq!(class(9, CGEventFlags::MaskCommand, "v"), KeyClass::Reset);
        assert_eq!(
            class(8, CGEventFlags::MaskControl, "\u{3}"),
            KeyClass::Reset
        );
        for (code, text) in [(36, "\r"), (48, "\t"), (53, "\u{1b}"), (123, "\u{1c}")] {
            assert_eq!(class(code, none, text), KeyClass::Reset, "code {code}");
        }
        assert_eq!(
            class(117, none, "\u{7f}"),
            KeyClass::Reset,
            "forward delete"
        );
        assert_eq!(class(14, CGEventFlags::MaskAlternate, ""), KeyClass::Reset);
    }

    #[test]
    fn masks_select_the_given_events() {
        let keys = mask([
            CGEventType::KeyDown,
            CGEventType::KeyUp,
            CGEventType::FlagsChanged,
        ]);
        assert_eq!(keys, 1 << 10 | 1 << 11 | 1 << 12);
    }
}
