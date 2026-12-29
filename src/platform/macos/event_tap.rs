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

use objc2_core_foundation::CGPoint;
use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, kCFRunLoopDefaultMode};
use objc2_core_graphics::{
    CGDisplayBounds, CGError, CGEvent, CGEventField, CGEventFlags, CGEventTapCallBack,
    CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
    CGGetDisplaysWithPoint,
};

use crate::core::drag::Tracker;
use crate::core::types::{InputEvent, KeyClass, KeyStroke, LayoutId, Mods, SPACE_CODE};
use crate::platform::macos::inject::{
    OWN_MARK, REPLAY_MARK, REPLAY_TEXT_MARK, Text, UserKey, post_replay,
};

use crate::platform::macos::permissions::trusted;

/// Longest time user keys are held.
pub const HOLD_LIMIT: Duration = Duration::from_millis(800);
/// Longest time they are held when the operation asks for more, counted from the trigger.
pub const MAX_HOLD: Duration = Duration::from_secs(3);
/// How often the permission is checked.
const PERMISSION_PERIOD: Duration = Duration::from_millis(500);
/// How often the taps are checked to be still enabled.
const HEALTH_PERIOD: Duration = Duration::from_secs(5);

const LEFT_SHIFT_CODE: u16 = 56;
const COPY_CODE: u16 = 8;
/// Points from the top of a display that count as the menu bar; more than it is high.
const MENU_BAR_HEIGHT: f64 = 40.0;
/// C: with Control it ends the command line.
const INTERRUPT_CODE: u16 = 8;
/// Enter, and Enter of the keypad.
const ENTER_CODES: [u16; 2] = [36, 76];
const BACKSPACE_CODE: u16 = 51;
/// Highest key code of the keys that type characters (the layout tables end there).
const LAST_CHARACTER_CODE: u16 = 94;
/// F17 to F20: no layout gives them a character. Often bound to switching layouts.
const IDLE_CODES: [u16; 4] = [64, 79, 80, 90];
/// A, B, E, F, H, N, P: with Control they move the cursor or erase beside it.
const CONTROL_CURSOR_CODES: [u16; 7] = [0, 11, 14, 3, 4, 45, 35];
/// Z, X, V: with Command they leave the cursor at the end of text that was not typed.
const EDIT_CODES: [u16; 3] = [6, 7, 9];
/// Tab, the key above it (two codes by keyboard type) and Space: with Command they switch to
/// another application or window.
const SWITCH_CODES: [u16; 4] = [48, 50, 10, 49];
/// Longest string of an event that is kept, in UTF-16 units.
pub(crate) const MAX_TEXT_UNITS: usize = 64;
/// Keys that move the cursor or erase after it: Home, Page Up, forward delete, End, Page
/// Down and the arrows.
const CURSOR_CODES: [u16; 9] = [115, 116, 117, 119, 121, 123, 124, 125, 126];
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

    /// The other layout of the pair; `None` if `id` is not in it.
    fn other_layout(&mut self, id: LayoutId) -> Option<LayoutId>;

    /// What the key gives in its layout; `None` for a dead key or an unknown layout.
    fn key_char(&mut self, stroke: &KeyStroke) -> Option<char>;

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
    /// The key was for the application itself: nobody else gets it.
    Swallow,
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
            Self::NotTrusted => "access to all applications is not granted",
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
    /// Start and end of the latest hold.
    held: Option<(Instant, Instant)>,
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
            // `since` stays: typing on must not postpone the limit for a lost key.
            Mode::Draining { outstanding, .. } => {
                *outstanding += 1;
                Verdict::Repost(key)
            }
        }
    }

    fn on_replayed_key(&mut self) {
        self.settle(1);
    }

    /// `keys` of the re-posted keys have come back or never will.
    fn settle(&mut self, keys: usize) {
        if let Mode::Draining { outstanding, .. } = &mut self.mode {
            *outstanding = outstanding.saturating_sub(keys);
            if *outstanding == 0 {
                self.mode = Mode::Open;
            }
        }
    }

    /// Starts holding; returns the number of the hold.
    fn hold(&mut self, now: Instant) -> u64 {
        if !matches!(self.mode, Mode::Holding(_)) {
            self.mode = Mode::Holding(Vec::new());
            self.generation += 1;
            self.held = Some((now, now + HOLD_LIMIT));
        }
        self.generation
    }

    /// Lets the current hold last `time` from now, but not beyond `MAX_HOLD` in all.
    /// False if the keys are no longer held.
    fn extend(&mut self, time: Duration, now: Instant) -> bool {
        match (&self.mode, &mut self.held) {
            (Mode::Holding(_), Some((start, end))) if now < *end => {
                *end = (now + time).min(*start + MAX_HOLD).max(*end);
                true
            }
            _ => false,
        }
    }

    /// Time until hold `generation` is to be ended; `None` if it is over.
    fn time_left(&self, generation: u64, now: Instant) -> Option<Duration> {
        match (&self.mode, self.held) {
            (Mode::Holding(_), Some((_, end))) if generation == self.generation => {
                Some(end.saturating_duration_since(now))
            }
            _ => None,
        }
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
        mut key: UserKey,
        text: &[u16],
        now: Instant,
    ) -> (Verdict, Option<u64>) {
        let mut layout = self.handler.current_layout();
        let mut expected = match key.kind {
            CGEventType::KeyDown => self.handler.key_char(&stroke_of(&key, layout)),
            _ => None,
        };
        // Around a switch of layout the string of a key may still, or already, be that of
        // the other layout of the pair: it is then the user's key, typed in that layout.
        if let Some(typed) = printable(text)
            && expected != Some(typed)
            && !is_shortcut(&key)
            && let Some(other) = self.handler.other_layout(layout)
            && self.handler.key_char(&stroke_of(&key, other)) == Some(typed)
        {
            layout = other;
            expected = Some(typed);
        }
        if !replayed && is_foreign(&key, text, expected) {
            key.foreign = Some(Text::new(text));
        }
        if replayed {
            self.gate.on_replayed_key();
        } else {
            let verdict = self.gate.on_user_key(key, now);
            if verdict != Verdict::Pass {
                return (verdict, None);
            }
        }
        let flow = match translate(&key, text, layout, expected, replayed) {
            Some(event) => self.handler.on_event(&event, replayed),
            None => Flow::Continue,
        };
        if flow == Flow::Swallow && !replayed {
            return (Verdict::Swallow, None);
        }
        let started = (flow == Flow::Hold && !replayed).then(|| self.gate.hold(now));
        (Verdict::Pass, started)
    }
}

/// Posts user keys anew and returns how many could not be posted.
type Poster = Box<dyn Fn(&[UserKey]) -> usize + Send + Sync>;

struct Shared {
    core: Mutex<Core>,
    post: Poster,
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
            let lost = (self.post)(&core.gate.release(Instant::now()));
            core.gate.settle(lost);
        }
    }

    fn repost(&self, key: UserKey) {
        let lost = (self.post)(&[key]);
        self.core().gate.settle(lost);
    }

    /// Keys or clicks were possibly missed. Held keys stay held: the worker may still be
    /// erasing, and releases them itself; otherwise the timer does.
    fn lost_events(&self) {
        self.notify(InputEvent::Interrupted);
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
            loop {
                let left = timed.core().gate.time_left(generation, Instant::now());
                match left {
                    Some(left) if !left.is_zero() => thread::sleep(left),
                    Some(_) => break timed.release(Some(generation)),
                    None => break,
                }
            }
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

    /// For an operation that needs more than `HOLD_LIMIT`: keeps the keys held for `time`
    /// from now, at most `MAX_HOLD` in all. False if they are no longer held: the operation
    /// must then change nothing.
    pub fn extend(&self, time: Duration) -> bool {
        self.shared.core().gate.extend(time, Instant::now())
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
            post: Box::new(post_replay),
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

/// What the callbacks see; lives on the tap thread for as long as the taps.
struct Context {
    shared: Arc<Shared>,
    keyboard: OnceLock<CFRetained<CFMachPort>>,
    mouse: OnceLock<CFRetained<CFMachPort>>,
    /// The left button, to tell a drag from a click.
    drag: Mutex<Tracker>,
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
        let mut key = UserKey::read(kind, event);
        let mut units = [0u16; MAX_TEXT_UNITS];
        let mut length = 0;
        if kind == CGEventType::KeyDown {
            // SAFETY: the buffer holds `units.len()` units and both pointers are valid.
            unsafe {
                CGEvent::keyboard_get_unicode_string(
                    Some(event),
                    units.len() as _,
                    &raw mut length,
                    units.as_mut_ptr(),
                );
            }
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the length is as wide as usize on macOS and is capped to the buffer"
        )]
        let text = &units[..(length as usize).min(units.len())];
        if marker == REPLAY_TEXT_MARK {
            key.foreign = Some(Text::new(text));
        }
        let replayed = marker == REPLAY_MARK || marker == REPLAY_TEXT_MARK;
        let (verdict, started) = self
            .shared
            .core()
            .on_key(replayed, key, text, Instant::now());
        if let Some(generation) = started {
            start_hold_timer(&self.shared, generation);
        }
        match verdict {
            Verdict::Pass => true,
            Verdict::Swallow => false,
            Verdict::Repost(key) => {
                self.shared.repost(key);
                false
            }
        }
    }

    fn on_mouse(&self, kind: CGEventType, event: &CGEvent) {
        if is_disabled_notice(kind) {
            self.recover();
            return;
        }
        let at = CGEvent::location(Some(event));
        let mut drag = self.drag.lock().unwrap_or_else(PoisonError::into_inner);
        if kind == CGEventType::LeftMouseDragged {
            drag.move_to(at.x, at.y);
        } else if kind == CGEventType::LeftMouseUp {
            if drag.release() {
                drop(drag);
                self.shared.notify(InputEvent::Dragged {
                    t_ns: CGEvent::timestamp(Some(event)),
                });
            }
        } else {
            if kind == CGEventType::LeftMouseDown {
                drag.press(at.x, at.y);
            }
            drop(drag);
            let t_ns = CGEvent::timestamp(Some(event));
            self.shared
                .notify(mouse_event(CGEvent::flags(Some(event)), t_ns));
            if kind != CGEventType::LeftMouseDown || in_menu_bar(at) {
                self.shared.notify(InputEvent::MouseEdit { t_ns });
            }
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
        self.shared.lost_events();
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

/// An Option click moves the cursor in a terminal: what was typed no longer tells where it is.
fn mouse_event(flags: CGEventFlags, t_ns: u64) -> InputEvent {
    if flags.0 & CGEventFlags::MaskAlternate.0 != 0 {
        InputEvent::Interrupted
    } else {
        InputEvent::MouseDown { t_ns }
    }
}

/// Whether the point is at the top of its display, where the menu bar is.
fn in_menu_bar(at: CGPoint) -> bool {
    let (mut display, mut found) = (0, 0);
    // SAFETY: room for one display is given.
    let asked = unsafe { CGGetDisplaysWithPoint(at, 1, &raw mut display, &raw mut found) };
    asked == CGError::Success
        && found > 0
        && at.y - CGDisplayBounds(display).origin.y < MENU_BAR_HEIGHT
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

fn mask<const N: usize>(kinds: [CGEventType; N]) -> u64 {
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
        drag: Mutex::default(),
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
            CGEventType::LeftMouseDragged,
            CGEventType::LeftMouseUp,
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

fn has(key: &UserKey, flag: CGEventFlags) -> bool {
    key.flags.0 & flag.0 != 0
}

fn stroke_of(key: &UserKey, layout: LayoutId) -> KeyStroke {
    KeyStroke {
        code: key.code,
        mods: Mods {
            shift: has(key, CGEventFlags::MaskShift),
            caps: has(key, CGEventFlags::MaskAlphaShift),
            option: has(key, CGEventFlags::MaskAlternate),
        },
        layout,
    }
}

fn is_shortcut(key: &UserKey) -> bool {
    has(key, CGEventFlags::MaskCommand) || has(key, CGEventFlags::MaskControl)
}

/// The character of a string that is exactly one printable character.
fn printable(text: &[u16]) -> Option<char> {
    let mut chars = char::decode_utf16(text.iter().copied());
    match (chars.next(), chars.next()) {
        (Some(Ok(c)), None) if !c.is_control() => Some(c),
        _ => None,
    }
}

fn has_control(text: &[u16]) -> bool {
    char::decode_utf16(text.iter().copied()).any(|c| c.is_ok_and(char::is_control))
}

/// A key going down with a string that its layouts do not give: another character, or
/// several of them.
fn is_foreign(key: &UserKey, text: &[u16], expected: Option<char>) -> bool {
    key.kind == CGEventType::KeyDown
        && !is_shortcut(key)
        && !text.is_empty()
        && !has_control(text)
        && printable(text).is_none_or(|c| expected != Some(c))
}

/// The input event of a key event; `None` for a key going up. `expected` is what the key
/// gives in the layout.
fn translate(
    key: &UserKey,
    text: &[u16],
    layout: LayoutId,
    expected: Option<char>,
    replayed: bool,
) -> Option<InputEvent> {
    let t_ns = key.t_ns;
    if key.kind == CGEventType::FlagsChanged {
        let other_held = has(key, CGEventFlags::MaskCommand)
            || has(key, CGEventFlags::MaskControl)
            || has(key, CGEventFlags::MaskAlternate)
            || has(key, CGEventFlags::MaskSecondaryFn)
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
    if IDLE_CODES.contains(&key.code) && !is_shortcut(key) && (text.is_empty() || has_control(text))
    {
        return Some(InputEvent::OtherModifier { t_ns });
    }
    Some(InputEvent::Key {
        stroke: stroke_of(key, layout),
        class: classify(key, text, expected, replayed),
        t_ns,
    })
}

/// Enter with no modifier, or Ctrl+C alone. Shift+Enter and the like break a line inside the
/// input, and a repeated key is not counted.
fn starts_new_line(key: &UserKey) -> bool {
    let held = |flag| has(key, flag);
    if held(CGEventFlags::MaskCommand)
        || held(CGEventFlags::MaskAlternate)
        || held(CGEventFlags::MaskShift)
        || key.autorepeat != 0
    {
        return false;
    }
    if held(CGEventFlags::MaskControl) {
        key.code == INTERRUPT_CODE
    } else {
        ENTER_CODES.contains(&key.code)
    }
}

/// The layout table decides what a key types, and the string of the event must agree with
/// it. A key re-posted by us is the exception: its string may ignore the modifiers.
fn classify(key: &UserKey, text: &[u16], expected: Option<char>, replayed: bool) -> KeyClass {
    if CURSOR_CODES.contains(&key.code) {
        return KeyClass::Unseen;
    }
    if starts_new_line(key) {
        return KeyClass::NewLine;
    }
    if is_shortcut(key) {
        if has(key, CGEventFlags::MaskCommand) && SWITCH_CODES.contains(&key.code) {
            return KeyClass::Switch;
        }
        if key.code == SPACE_CODE
            && has(key, CGEventFlags::MaskControl)
            && !has(key, CGEventFlags::MaskCommand)
            && !has(key, CGEventFlags::MaskShift)
        {
            return KeyClass::InputSource;
        }
        let moves = has(key, CGEventFlags::MaskControl) && CONTROL_CURSOR_CODES.contains(&key.code);
        let edits = has(key, CGEventFlags::MaskCommand) && EDIT_CODES.contains(&key.code);
        let copies = has(key, CGEventFlags::MaskCommand)
            && !has(key, CGEventFlags::MaskControl)
            && !has(key, CGEventFlags::MaskAlternate)
            && !has(key, CGEventFlags::MaskShift)
            && key.code == COPY_CODE;
        if copies {
            return KeyClass::Copy;
        }
        return if moves || edits {
            KeyClass::Unseen
        } else {
            KeyClass::Reset
        };
    }
    if key.code == BACKSPACE_CODE {
        let modified = has(key, CGEventFlags::MaskShift) || has(key, CGEventFlags::MaskAlternate);
        return if modified {
            KeyClass::Reset
        } else {
            KeyClass::Backspace
        };
    }
    let typed = printable(text);
    // Several characters at once: text from another program.
    if typed.is_none() && !text.is_empty() && !has_control(text) {
        return KeyClass::Unseen;
    }
    // Enter, Tab, Esc, function keys: control characters.
    if key.code > LAST_CHARACTER_CODE || has_control(text) {
        return KeyClass::Reset;
    }
    let own = replayed && key.foreign.is_none();
    // A dead key, or text from another program.
    if expected.is_none() || !(own || typed == expected) {
        return KeyClass::Unseen;
    }
    if has(key, CGEventFlags::MaskSecondaryFn) {
        KeyClass::Unseen
    } else if key.code == SPACE_CODE {
        KeyClass::Space
    } else if key.autorepeat != 0 {
        // Most text fields insert a held letter once, or open the accent menu.
        KeyClass::Unseen
    } else {
        KeyClass::Character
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
            foreign: None,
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

        fn other_layout(&mut self, id: LayoutId) -> Option<LayoutId> {
            Some(LayoutId(3 - id.0))
        }

        fn key_char(&mut self, stroke: &KeyStroke) -> Option<char> {
            Some(if stroke.layout == LayoutId(1) {
                'a'
            } else {
                'ф'
            })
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
        gate.hold(Instant::now());
        assert_eq!(gate.release(now), []);
        assert_eq!(gate.on_user_key(down(4), now), Verdict::Pass);
    }

    #[test]
    fn a_lost_replayed_key_does_not_block_typing() {
        let mut gate = Gate::default();
        let now = Instant::now();
        gate.hold(Instant::now());
        gate.on_user_key(down(4), now);
        assert_eq!(gate.release(now).len(), 1);
        let later = now + HOLD_LIMIT + Duration::from_millis(1);
        assert_eq!(gate.on_user_key(down(5), later), Verdict::Pass);
        assert!(matches!(gate.mode, Mode::Open));
    }

    #[test]
    fn each_hold_has_its_own_number() {
        let mut gate = Gate::default();
        assert_eq!(gate.hold(Instant::now()), 1);
        assert_eq!(gate.hold(Instant::now()), 1);
        gate.release(Instant::now());
        assert_eq!(gate.hold(Instant::now()), 2);
    }

    #[test]
    fn left_shift_is_reported_only_alone() {
        let event = |k| translate(&k, &[], LayoutId(1), None, false);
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

    /// Class of a key going down whose layout gives `expected`.
    fn class_of(key: &UserKey, text: &str, expected: Option<char>, replayed: bool) -> KeyClass {
        let units: Vec<u16> = text.encode_utf16().collect();
        match translate(key, &units, LayoutId(1), expected, replayed) {
            Some(InputEvent::Key { class, .. }) => class,
            other => panic!("not a key: {other:?}"),
        }
    }

    #[test]
    fn keys_are_classified() {
        // The layout agrees with the string of the event, if that is printable.
        let class = |code, flags: CGEventFlags, text: &str| {
            let expected = text.chars().next().filter(|c| !c.is_control());
            let key = key(CGEventType::KeyDown, code, flags.0, 0);
            class_of(&key, text, expected, false)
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
        assert_eq!(class(17, CGEventFlags::MaskCommand, "t"), KeyClass::Reset);
        assert_eq!(class(8, CGEventFlags::MaskCommand, "c"), KeyClass::Copy);
        // The usual hot key of a clipboard manager.
        let managed = CGEventFlags(CGEventFlags::MaskCommand.0 | CGEventFlags::MaskShift.0);
        assert_eq!(class(8, managed, "c"), KeyClass::Reset);
        assert_eq!(
            class(8, CGEventFlags::MaskControl, "\u{3}"),
            KeyClass::NewLine
        );
        for code in ENTER_CODES {
            assert_eq!(class(code, none, "\r"), KeyClass::NewLine);
            for flags in [
                CGEventFlags::MaskShift,
                CGEventFlags::MaskAlternate,
                CGEventFlags::MaskControl,
                CGEventFlags::MaskCommand,
            ] {
                assert_eq!(class(code, flags, "\r"), KeyClass::Reset, "{flags:?}");
            }
        }
        for code in SWITCH_CODES {
            assert_eq!(class(code, CGEventFlags::MaskCommand, ""), KeyClass::Switch);
        }
        // Ctrl+Space and Ctrl+Option+Space change the input source.
        for flags in [
            CGEventFlags::MaskControl,
            CGEventFlags(CGEventFlags::MaskControl.0 | CGEventFlags::MaskAlternate.0),
        ] {
            assert_eq!(class(SPACE_CODE, flags, " "), KeyClass::InputSource);
        }
        assert_eq!(
            class(SPACE_CODE, CGEventFlags::MaskShift, " "),
            KeyClass::Space
        );
        // Paste, undo, cut and the Control cursor keys leave the cursor beside other text.
        for code in EDIT_CODES {
            assert_eq!(
                class(code, CGEventFlags::MaskCommand, "v"),
                KeyClass::Unseen
            );
        }
        for code in CONTROL_CURSOR_CODES {
            let moved = class(code, CGEventFlags::MaskControl, "\u{1}");
            assert_eq!(moved, KeyClass::Unseen);
        }
        for (code, text) in [(48, "\t"), (53, "\u{1b}")] {
            assert_eq!(class(code, none, text), KeyClass::Reset, "code {code}");
        }
        for code in CURSOR_CODES {
            assert_eq!(class(code, none, "\u{1c}"), KeyClass::Unseen);
            let with_command = class(code, CGEventFlags::MaskCommand, "\u{1c}");
            assert_eq!(with_command, KeyClass::Unseen);
        }
        // A dead key gives nothing.
        assert_eq!(class(14, CGEventFlags::MaskAlternate, ""), KeyClass::Unseen);
    }

    #[test]
    fn repeats_and_fn_combinations_are_not_counted() {
        let repeated = |code| UserKey {
            autorepeat: 1,
            ..down(code)
        };
        let letter = class_of(&repeated(5), "g", Some('g'), false);
        assert_eq!(letter, KeyClass::Unseen);
        let space = class_of(&repeated(49), " ", Some(' '), false);
        assert_eq!(space, KeyClass::Space);
        let erase = class_of(&repeated(51), "\u{7f}", None, false);
        assert_eq!(erase, KeyClass::Backspace);

        let globe = CGEventFlags::MaskSecondaryFn.0;
        let with_fn = key(CGEventType::KeyDown, 14, globe, 0);
        assert_eq!(class_of(&with_fn, "e", Some('e'), false), KeyClass::Unseen);
    }

    #[test]
    fn a_string_that_differs_from_the_layout_is_not_counted() {
        let expander = down(0);
        assert_eq!(class_of(&expander, "ж", Some('a'), false), KeyClass::Unseen);
        assert!(is_foreign(&expander, &['ж' as u16], Some('a')));
        assert!(!is_foreign(&expander, &['a' as u16], Some('a')));
        let paste = key(CGEventType::KeyDown, 9, CGEventFlags::MaskCommand.0, 0);
        assert!(!is_foreign(&paste, &['v' as u16], Some('м')));

        // Our own re-posted key may come with the string of the key without modifiers.
        let shifted = key(CGEventType::KeyDown, 5, CGEventFlags::MaskShift.0, 0);
        let own = class_of(&shifted, "g", Some('G'), true);
        assert_eq!(own, KeyClass::Character);
        let dead = class_of(&shifted, "e", None, true);
        assert_eq!(dead, KeyClass::Unseen);
        let kept = UserKey {
            foreign: Some(Text::new(&['ж' as u16])),
            ..down(0)
        };
        assert_eq!(class_of(&kept, "ж", Some('a'), true), KeyClass::Unseen);
    }

    #[test]
    fn a_string_of_the_other_layout_is_a_key_typed_there() {
        let (mut core, seen) = core();
        let now = Instant::now();
        core.on_key(false, down(0), &['ф' as u16], now);
        let InputEvent::Key { stroke, class, .. } = seen.lock().unwrap()[0].0 else {
            panic!("not a key");
        };
        assert_eq!((stroke.layout, class), (LayoutId(2), KeyClass::Character));
        // Held: it is rebuilt from the key, so it follows the layout at release.
        double_tap(&mut core, false);
        core.on_key(false, down(0), &['ф' as u16], now);
        assert_eq!(core.gate.release(now)[0].foreign, None);
    }

    #[test]
    fn a_held_string_of_several_characters_is_kept_whole() {
        let (mut core, _seen) = core();
        let now = Instant::now();
        double_tap(&mut core, false);
        let text: Vec<u16> = "hello, world".encode_utf16().collect();
        core.on_key(false, down(0), &text, now);
        let held = core.gate.release(now);
        assert_eq!(held[0].foreign, Some(Text::new(&text)));
        assert_eq!(
            class_of(&down(0), "hello", Some('a'), false),
            KeyClass::Unseen
        );
        assert_eq!(
            class_of(&down(49), "ab", Some(' '), false),
            KeyClass::Unseen
        );
    }

    #[test]
    fn a_function_key_without_a_character_leaves_the_line_alone() {
        for code in IDLE_CODES {
            let event = translate(&down(code), &[], LayoutId(1), None, false);
            assert_eq!(event, Some(InputEvent::OtherModifier { t_ns: 0 }));
        }
    }

    #[test]
    fn a_held_key_keeps_a_foreign_string() {
        let (mut core, _seen) = core();
        let now = Instant::now();
        double_tap(&mut core, false);
        core.on_key(false, down(0), &['ж' as u16], now);
        core.on_key(false, down(0), &['a' as u16], now);
        let held = core.gate.release(now);
        assert_eq!(held[0].foreign, Some(Text::new(&['ж' as u16])));
        assert_eq!(held[1].foreign, None);
    }

    type Posted = Arc<Mutex<Vec<u16>>>;

    /// Shared state whose re-posted keys are recorded, never posted; `lose` is how many
    /// of each batch fail.
    fn shared(lose: usize) -> (Arc<Shared>, Posted) {
        let (core, _seen) = core();
        let posted = Posted::default();
        let record = Arc::clone(&posted);
        let shared = Arc::new(Shared {
            core: Mutex::new(core),
            post: Box::new(move |keys| {
                record.lock().unwrap().extend(keys.iter().map(|k| k.code));
                lose.min(keys.len())
            }),
            stop: AtomicBool::new(false),
            running: AtomicBool::new(false),
        });
        (shared, posted)
    }

    fn hold_one_key(shared: &Shared, code: u16) -> u64 {
        let mut core = shared.core();
        let generation = core.gate.hold(Instant::now());
        core.on_key(false, down(code), &[0x61], Instant::now());
        generation
    }

    #[test]
    fn missed_events_do_not_release_held_keys() {
        let (shared, posted) = shared(0);
        hold_one_key(&shared, 4);
        shared.lost_events();
        assert!(matches!(shared.core().gate.mode, Mode::Holding(_)));
        assert!(posted.lock().unwrap().is_empty());
        shared.release(None);
        assert_eq!(*posted.lock().unwrap(), [4]);
    }

    #[test]
    fn the_timer_of_an_older_hold_releases_nothing() {
        let (shared, posted) = shared(0);
        let first = hold_one_key(&shared, 4);
        shared.release(None);
        shared.core().on_key(true, down(4), &[0x61], Instant::now());
        let second = hold_one_key(&shared, 5);
        shared.release(Some(first));
        assert_eq!(*posted.lock().unwrap(), [4]);
        shared.release(Some(second));
        assert_eq!(*posted.lock().unwrap(), [4, 5]);
    }

    #[test]
    fn keys_that_cannot_be_posted_are_not_waited_for() {
        let (shared, _posted) = shared(1);
        hold_one_key(&shared, 4);
        shared.release(None);
        assert!(matches!(shared.core().gate.mode, Mode::Open));
    }

    #[test]
    fn typing_on_does_not_extend_the_wait_for_a_lost_key() {
        let mut gate = Gate::default();
        let now = Instant::now();
        gate.hold(Instant::now());
        gate.on_user_key(down(4), now);
        gate.release(now);
        let half = now + HOLD_LIMIT / 2;
        assert_eq!(gate.on_user_key(down(5), half), Verdict::Repost(down(5)));
        let later = now + HOLD_LIMIT + Duration::from_millis(1);
        assert_eq!(gate.on_user_key(down(6), later), Verdict::Pass);
    }

    #[test]
    fn keys_typed_while_releasing_stay_in_order() {
        const KEYS: u16 = 90;
        let (shared, posted) = shared(0);
        shared.core().gate.hold(Instant::now());
        let typist = {
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                let mut passed = Vec::new();
                for code in 0..KEYS {
                    let answer = shared
                        .core()
                        .on_key(false, down(code), &[0x61], Instant::now());
                    match answer.0 {
                        Verdict::Pass => passed.push(code),
                        Verdict::Swallow => {}
                        Verdict::Repost(key) => shared.repost(key),
                    }
                }
                passed
            })
        };
        shared.release(None);
        let passed = typist.join().unwrap();
        let mut order = posted.lock().unwrap().clone();
        order.extend(passed);
        assert_eq!(order, (0..KEYS).collect::<Vec<_>>());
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

    #[test]
    fn a_hold_can_be_extended_but_never_without_end() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut gate = Gate::default();
        assert!(!gate.extend(ms(100), start), "nothing is held");
        let generation = gate.hold(start);
        assert_eq!(gate.time_left(generation, start), Some(HOLD_LIMIT));
        assert!(gate.extend(ms(2000), start + ms(100)));
        assert_eq!(gate.time_left(generation, start + ms(100)), Some(ms(2000)));
        // A shorter request does not end the hold earlier.
        assert!(gate.extend(ms(1), start + ms(200)));
        assert_eq!(gate.time_left(generation, start + ms(200)), Some(ms(1900)));
        assert!(gate.extend(ms(60_000), start + ms(2000)));
        let left = gate.time_left(generation, start + ms(2000));
        assert_eq!(left, Some(MAX_HOLD - ms(2000)));
        assert!(!gate.extend(ms(1000), start + MAX_HOLD), "too late");
        gate.release(start + MAX_HOLD);
        assert_eq!(gate.time_left(generation, start), None);
        assert!(!gate.extend(ms(100), start));
    }

    #[test]
    fn an_option_click_is_not_an_ordinary_click() {
        assert_eq!(
            mouse_event(CGEventFlags(0), 5),
            InputEvent::MouseDown { t_ns: 5 }
        );
        assert_eq!(
            mouse_event(CGEventFlags::MaskAlternate, 5),
            InputEvent::Interrupted
        );
    }
}
