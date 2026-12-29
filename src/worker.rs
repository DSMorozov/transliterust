//! The engine behind the event tap and the worker that carries out a plan (slice S9).
//!
//! [`Engine`] runs on the tap thread: it follows the typed line and, on a trigger, sends a
//! [`Job`] to the worker and asks for the user's keys to be held. [`Worker`] runs on its own
//! thread: it replaces the word, switches the layout and releases the keys, also on failure.
//! Typed text is never logged.
//!
//! A trigger does one of three things: converts the last word (the last thing the user did was
//! typing), converts the selection (after a click, cursor key or shortcut), or turns the
//! replaced selection back (nothing happened since it was replaced).
//!
//! A click or a switch of window does not lose the typed word in ordinary applications and
//! browsers: it is kept for the field it was typed in ([`FieldMemory`]). When nothing is
//! selected, it is converted if the same field has it right before the cursor. The field is
//! identified by the worker when a word starts.

use std::cell::Cell;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use crate::core::claude_prompt;
use crate::core::drag;
use crate::core::field_memory::FieldMemory;
use crate::core::hotkey::DoubleTap;
use crate::core::layout_map::{LayoutMap, LayoutPair};
use crate::core::outcome::{Ax, Details, Outcome, Path, Read, Record, Rule};
use crate::core::planner;
use crate::core::settings::Settings;
use crate::core::typed_line::TypedLine;
use crate::core::types::{
    AppKind, AtCursor, Chord, Copied, CopyMiss, EditState, FieldId, InputEvent, KeyClass,
    KeyStroke, LayoutId, LineSnapshot, OutChar, Pasted, Plan, Probe, SourceKeys,
};
use crate::platform::macos::app_kind;
use crate::platform::{Alert, Clipboard, Injector, LayoutProvider, ScreenReader, SelectionReader};

/// Longest wait for the system to report the new layout.
const SWITCH_LIMIT: Duration = Duration::from_millis(300);
/// Longest time one reading of the text at the cursor may take.
const SCREEN_LIMIT: Duration = Duration::from_millis(100);
/// An operation older than this erases nothing: held keys are released after `HOLD_LIMIT`,
/// and may then be on screen before the tap has counted them.
const MAX_AGE: Duration = Duration::from_millis(400);
/// How long the keys are held for a selection, counted anew before each long step. The tap
/// caps the whole hold.
const SELECTION_HOLD: Duration = Duration::from_secs(3);
/// Ghostty serves its screen text from a cache of half a second (measured: 507 to 532 ms).
pub const SCREEN_SETTLE: Duration = Duration::from_millis(550);
/// Longest wait for a screen text that is new enough and the same twice.
const SCREEN_WAIT: Duration = Duration::from_millis(1200);
/// Longest time the keys of a terminal line are kept while another application is in front.
const TERMINAL_KEPT: Duration = Duration::from_secs(5 * 60);
/// Text read on each side of the cursor to see whether anything is selected, in UTF-16 units.
const CURSOR_PROOF_UNITS: usize = 200;
/// Pause between two looks at a late copy or paste.
const FOLLOW_STEP: Duration = Duration::from_millis(10);
/// Text read after a terminal selection; more than the longest typed line.
const TERMINAL_SCREEN_UNITS: usize = 600;
const ESCAPE_CODE: u16 = 53;
/// How long a confirmation that the settings panel is shown holds; it comes every second.
const PANEL_FRESH: Duration = Duration::from_secs(3);
/// Shortest text taken from the clipboard as a selection.
const MIN_DRAGGED_CHARS: usize = 2;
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
    /// The last replaced selection and the value of `events` at that time: while nothing
    /// happens, a trigger turns it back.
    replaced: Option<(u64, Replaced)>,
    /// Counts the times the line was ended, so that a late identification is not applied to
    /// another line.
    serial: u64,
    /// Mouse buttons pressed since the last key.
    clicks: u32,
    /// Counts keys, clicks and changes of application, after which the clipboard may have been
    /// changed by the user.
    acts: u64,
    /// The field the line is typed in, if it was identified.
    field: Option<FieldId>,
    memory: FieldMemory<Remembered>,
    /// The mouse was dragged in a terminal after the last typed key.
    drag: Option<drag::Watch>,
    /// Numbers the button presses in terminals, and the clipboard's change count at the last
    /// one, taken by the worker.
    presses: u64,
    count_at_press: Option<isize>,
    /// Terminals: the focused element when the latest word was started.
    home: Option<FieldId>,
    /// When a key, a paste by mouse or our own typing may last have changed the text.
    changed: Option<Instant>,
    /// The last key of the line was typed in a terminal whose keys are kept over a switch.
    in_terminal: bool,
    /// A button went down in a terminal, and it is not yet known what that did.
    open_press: bool,
    /// Since the last key, a button press may have moved the cursor.
    stirred: bool,
    /// A button went down in another application since the last switch by keys: it may have
    /// been the click that brought the terminal back.
    pressed_outside: bool,
    /// A key other than a switch since the last switch key or button press. The notice of a
    /// new front application may come after keys that already went to it.
    keys_since_switch: bool,
}

/// What is kept for a field that was left.
#[derive(Clone, Debug)]
enum Remembered {
    Word(LineSnapshot),
    Replaced(Replaced),
    /// The keys of a terminal line, to be proven by the screen.
    Terminal(Kept),
}

/// The keys of a terminal line that was left. They are kept only until anything that can move
/// the cursor or change the line reaches a terminal: any key but the switch itself, Cmd+C and
/// the input source shortcut, or a paste by mouse.
#[derive(Clone, Debug)]
struct Kept {
    keys: Vec<KeyStroke>,
    /// They were the whole line, in its order.
    whole: bool,
    /// A button press since the last of them may have moved the cursor.
    stirred: bool,
    at: Instant,
}

/// Text that was put in place of other text, the unit a second trigger turns back.
#[derive(Clone, Debug)]
struct Replaced {
    old: String,
    new: String,
    from: LayoutId,
    to: LayoutId,
    /// The text area of VS Code it was typed into: it is turned back only where the text
    /// is seen before the cursor there.
    input: Option<FieldId>,
}

impl Line {
    fn apply(&mut self, event: &InputEvent, app: AppKind) {
        self.note_cursor(event, app);
        match event {
            InputEvent::MouseDown { .. }
            | InputEvent::FocusChanged
            | InputEvent::Key {
                class: KeyClass::Switch,
                ..
            } => {
                self.park();
                if !matches!(event, InputEvent::MouseDown { .. }) {
                    self.park_terminal();
                }
            }
            // Keys were possibly missed, or must not be kept.
            InputEvent::Interrupted => self.memory.clear(),
            _ => {}
        }
        match event {
            InputEvent::MouseDown { .. } => self.clicks = self.clicks.saturating_add(1),
            InputEvent::Key { .. } => self.clicks = 0,
            _ => {}
        }
        if matches!(
            event,
            InputEvent::Key { .. }
                | InputEvent::MouseDown { .. }
                | InputEvent::FocusChanged
                | InputEvent::Interrupted
        ) {
            self.drag = None;
            self.count_at_press = None;
        }
        // Everything but the Shift of the trigger itself.
        if !matches!(event, InputEvent::LeftShift { .. }) {
            self.acts += 1;
        }
        if !matches!(
            event,
            InputEvent::LeftShift { .. } | InputEvent::OtherModifier { .. }
        ) {
            self.events += 1;
            // No longer the unit to turn back: it is not kept in memory either.
            self.replaced = None;
            let typing = matches!(
                event,
                InputEvent::Key {
                    class: KeyClass::Character | KeyClass::Space | KeyClass::Backspace,
                    ..
                }
            );
            if !typing {
                self.serial += 1;
                self.field = None;
            }
        }
        self.typed.on_event(event, app);
    }

    /// Follows what may have moved the cursor of a terminal, before the event is applied.
    fn note_cursor(&mut self, event: &InputEvent, app: AppKind) {
        let switch = matches!(
            event,
            InputEvent::Key {
                class: KeyClass::Switch,
                ..
            }
        );
        match event {
            InputEvent::MouseDown { .. } => {
                self.keys_since_switch = false;
                self.conclude_press();
                if app == AppKind::Terminal {
                    self.open_press = true;
                } else {
                    self.pressed_outside = true;
                }
            }
            InputEvent::FocusChanged => {
                // Such a key may have gone to the terminal that is only now reported. After a
                // switch by another shortcut (Cmd+Q, Cmd+H) this costs a sound.
                if app == AppKind::Terminal && self.keys_since_switch {
                    self.drop_kept();
                }
                self.conclude_press();
                if app == AppKind::Terminal && self.pressed_outside {
                    self.stir();
                }
            }
            _ if switch => {
                self.keys_since_switch = false;
                self.conclude_press();
                self.pressed_outside = false;
            }
            InputEvent::Key { .. } => {
                self.keys_since_switch = true;
                self.open_press = false;
                self.stirred = false;
                if app == AppKind::Terminal {
                    self.drop_kept();
                }
            }
            InputEvent::MouseEdit { .. } if app == AppKind::Terminal => self.drop_kept(),
            _ => {}
        }
    }

    /// A press that did not become a drag with a copy may have moved the cursor. (A drag does
    /// not move it: see `cursor_after_keys`.)
    fn conclude_press(&mut self) {
        let copied = self.drag.is_some_and(|watch| watch.has_copy());
        if std::mem::take(&mut self.open_press) && !copied {
            self.stir();
        }
    }

    fn stir(&mut self) {
        self.stirred = true;
        self.memory.for_each_mut(|content| {
            if let Remembered::Terminal(kept) = content {
                kept.stirred = true;
            }
        });
    }

    fn drop_kept(&mut self) {
        self.memory
            .retain(|content| !matches!(content, Remembered::Terminal(_)));
    }

    /// Keeps what a second trigger would act on for the field that is being left.
    fn park(&mut self) {
        let Some(field) = self.field else {
            return;
        };
        let content = match &self.replaced {
            Some((at, replaced)) if *at == self.events => {
                // Longer text cannot be turned back anyway.
                planner::backspaces(&replaced.new).map(|_| Remembered::Replaced(replaced.clone()))
            }
            _ => {
                let line = self.typed.snapshot();
                let word = line.last_word().to_vec();
                (!word.is_empty()).then_some(Remembered::Word(LineSnapshot {
                    keys: word,
                    ..LineSnapshot::default()
                }))
            }
        };
        if let Some(content) = content {
            self.memory.put(field, content, Instant::now());
        }
    }

    /// Keeps the keys of a terminal line under its element while another application or
    /// window is in front.
    fn park_terminal(&mut self) {
        // Once: the notice of the change follows the keys that asked for it.
        if !std::mem::take(&mut self.in_terminal) {
            return;
        }
        let Some(home) = self.home else {
            return;
        };
        let line = self.typed.snapshot();
        // Keys typed after a click may not be where the cursor is.
        if line.keys.is_empty() || line.cursor_unsure || line.cursor_adrift {
            self.memory.remove(home);
            return;
        }
        let now = Instant::now();
        let kept = Kept {
            whole: line.known_from_start || line.was_whole,
            keys: line.keys,
            stirred: self.stirred,
            at: now,
        };
        self.memory.put(home, Remembered::Terminal(kept), now);
    }

    /// Drops the current line only, not what is kept for other fields.
    fn drop_current(&mut self) {
        self.events += 1;
        self.serial += 1;
        self.field = None;
        self.typed
            .on_event(&InputEvent::Interrupted, AppKind::Ordinary);
    }
}

/// Where the record of each trigger goes: the system log, or a test.
pub struct Journal(pub Box<dyn Fn(&Record) + Send + Sync>);

impl Default for Journal {
    fn default() -> Self {
        Self(Box::new(|record| log::info!("{record}")))
    }
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Journal")
    }
}

/// State shared by the main thread, the tap thread and the worker.
#[derive(Debug, Default)]
pub struct Shared {
    pub settings: ArcSwap<Settings>,
    pub front: ArcSwap<Front>,
    /// When the settings panel was last seen shown; see `set_panel_shown`.
    panel_seen: Mutex<Option<Instant>>,
    pub journal: Journal,
    busy: AtomicBool,
    /// `Line::acts` when the clipboard was last used.
    clipboard_acts: AtomicU64,
    /// Our text is on the clipboard, waiting for a paste that was not taken in time.
    awaited: Mutex<Option<Awaited>>,
    line: Mutex<Line>,
    /// See `set_source_keys`.
    source_keys: Mutex<SourceKeys>,
}

/// Where and when a paste was sent that the application has not taken.
#[derive(Debug)]
struct Awaited {
    since: Instant,
    app: String,
    field: Option<FieldId>,
    /// `Line::acts` at the start of the wait, and when the field was last looked at.
    acts: u64,
    looked: u64,
}

impl Shared {
    fn awaited(&self) -> MutexGuard<'_, Option<Awaited>> {
        self.awaited.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn line(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Told by the main thread: by the notices of the popover, and by looking at it once a
    /// second, which keeps the answer fresh.
    pub fn set_panel_shown(&self, shown: bool) {
        *self.panel_seen() = shown.then(Instant::now);
    }

    /// False once nothing has confirmed the panel for `PANEL_FRESH`: a state that stuck must
    /// not keep Esc from other applications.
    pub fn panel_shown(&self) -> bool {
        self.panel_seen()
            .is_some_and(|seen| seen.elapsed() < PANEL_FRESH)
    }

    fn panel_seen(&self) -> MutexGuard<'_, Option<Instant>> {
        self.panel_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops the fields left too long ago.
    pub fn expire(&self) {
        let mut line = self.line();
        line.memory.expire(Instant::now());
        // Terminal keys are of no use sooner, so they do not stay longer either.
        line.memory.retain(|content| {
            !matches!(content, Remembered::Terminal(kept) if kept.at.elapsed() >= TERMINAL_KEPT)
        });
    }

    /// Which shortcuts change the input source; told by the main thread, none until then.
    pub fn set_source_keys(&self, keys: SourceKeys) {
        *self
            .source_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = keys;
    }

    fn takes_source_key(&self, stroke: &KeyStroke) -> bool {
        let keys = *self
            .source_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if stroke.mods.option {
            keys.control_option_space
        } else {
            keys.control_space
        }
    }

    /// Drops the remembered line and everything kept for other fields.
    pub fn forget(&self) {
        self.line()
            .apply(&InputEvent::Interrupted, AppKind::Ordinary);
    }
}

/// Work handed from the tap thread to the worker.
#[derive(Debug)]
pub enum Job {
    Operation(Box<Operation>),
    /// A word was started: identify the field of line `serial`.
    Identify(u64),
    /// The text of the focused field was edited: what is kept for it no longer holds.
    Forget,
    /// A button went down in a terminal: take the clipboard's change count for this press.
    Press(u64),
    /// A word was started in a terminal: note where.
    Home(u64),
    /// A drag in a terminal with nothing remembered: take up what was typed in this element
    /// before another application was in front. The number is that of the line.
    TakeUp(u64),
    /// Cmd+C while the copy of a drag is remembered.
    CopyAgain,
    /// The mouse was dragged in a terminal: watch for the copy of the program.
    Watch,
    /// The application quits: put the clipboard back and say so.
    Settle(Sender<()>),
}

/// One trigger, as it was seen on the tap thread.
#[derive(Debug)]
pub struct Operation {
    line: LineSnapshot,
    events: u64,
    app: AppKind,
    app_id: String,
    pair: LayoutPair,
    current: LayoutId,
    task: Task,
    /// See `Line::drag`; only with something typed.
    dragged: bool,
    /// See `Line::stirred`.
    stirred: bool,
    /// The text area whose selection was proven, in the VS Code family.
    input: Cell<Option<FieldId>>,
    started: Instant,
    /// The record of this trigger, filled in as the operation goes.
    details: Cell<Details>,
}

impl Operation {
    fn note(&self, change: impl FnOnce(&mut Details)) {
        let mut details = self.details.get();
        change(&mut details);
        self.details.set(details);
    }

    /// Nothing is changed, because of `rule`.
    fn left(&self, rule: Rule) {
        self.note(|d| d.rule = rule);
    }

    fn converted(&self) {
        self.note(|d| {
            d.outcome = Outcome::Converted;
            d.rule = Rule::None;
        });
    }
}

/// Writes the record when the operation ends, however it ends.
struct Report<'a> {
    job: &'a Operation,
    shared: &'a Shared,
}

impl Drop for Report<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.job.left(Rule::Failed);
        }
        self.job.note(|d| d.elapsed = self.job.started.elapsed());
        (self.shared.journal.0)(&Record {
            app: self.job.app_id.clone(),
            details: self.job.details.get(),
        });
    }
}

#[derive(Debug)]
enum Task {
    LastWord,
    Selection,
    TurnBack(Replaced),
}

/// Follows the input and decides on the tap thread whether a trigger starts an operation.
pub struct Engine<L> {
    layouts: L,
    secure_input: fn() -> bool,
    shared: Arc<Shared>,
    jobs: Sender<Job>,
    double_tap: DoubleTap,
    /// Asks the main thread to close the settings panel. Must not wait.
    pub close_panel: Box<dyn Fn() + Send>,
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
            close_panel: Box::new(|| {}),
        }
    }

    /// Esc while the settings panel is shown closes it, whichever application gets the keys.
    /// True if the key was used for that.
    pub fn closes_panel(&self, event: &InputEvent) -> bool {
        let InputEvent::Key { stroke, .. } = event else {
            return false;
        };
        let closes = stroke.code == ESCAPE_CODE
            && !stroke.mods.option
            && !stroke.mods.shift
            && self.shared.panel_shown();
        if closes {
            // One Esc per confirmation: if the panel stays open, it is confirmed again.
            self.shared.set_panel_shown(false);
            (self.close_panel)();
        }
        closes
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
            // Where the system does not take the shortcut, the application gets it.
            InputEvent::Key {
                stroke,
                class: KeyClass::InputSource,
                t_ns,
            } if !self.shared.takes_source_key(stroke) => &InputEvent::Key {
                stroke: *stroke,
                class: KeyClass::Reset,
                t_ns: *t_ns,
            },
            _ => event,
        };
        let mut line = self.shared.line();
        // The one terminal whose screen is read, and so the one whose keys are kept.
        let shows_screen = front.kind == AppKind::Terminal
            && planner::terminal_replaces(&front.id).is_some_and(|rule| rule.screen_text);
        // Nothing is kept of what may have been typed as a secret.
        if matches!(
            seen,
            InputEvent::FocusChanged
                | InputEvent::Key {
                    class: KeyClass::Switch,
                    ..
                }
        ) && (self.secure_input)()
        {
            line.apply(&InputEvent::Interrupted, front.kind);
        }
        let active = settings.enabled && !settings.excluded_apps.contains(&front.id);
        if matches!(
            seen,
            InputEvent::Key { .. } | InputEvent::MouseEdit { .. } | InputEvent::Interrupted
        ) && !matches!(
            seen,
            InputEvent::Key {
                class: KeyClass::Copy | KeyClass::InputSource,
                ..
            }
        ) {
            line.changed = Some(Instant::now());
        }
        // Cmd+C in a terminal leaves the line, the drag and what can be turned back as they are.
        if let InputEvent::Key {
            class: KeyClass::Copy,
            ..
        } = seen
            && front.kind == AppKind::Terminal
        {
            line.acts += 1;
            if line.drag.is_some() {
                let _ = self.jobs.send(Job::CopyAgain);
            }
        } else if let InputEvent::Key {
            class: KeyClass::InputSource,
            ..
        } = seen
            && front.kind == AppKind::Terminal
        {
            // The system changes the input source; the line stays as it is.
            line.acts += 1;
        } else {
            line.apply(seen, front.kind);
        }
        if matches!(
            seen,
            InputEvent::Key {
                class: KeyClass::Character | KeyClass::Space | KeyClass::Backspace,
                ..
            }
        ) {
            line.in_terminal = shows_screen;
        }
        if active && front.kind == AppKind::Terminal {
            match event {
                // The clipboard is never asked here: the taps must not wait for it.
                InputEvent::MouseDown { .. } => {
                    line.presses += 1;
                    let _ = self.jobs.send(Job::Press(line.presses));
                }
                InputEvent::Dragged { .. } => {
                    let before = line.count_at_press.take();
                    line.drag = Some(drag::Watch::new(before, Instant::now()));
                    if shows_screen && line.typed.is_empty() && !line.memory.is_empty() {
                        let _ = self.jobs.send(Job::TakeUp(line.serial));
                    }
                    let _ = self.jobs.send(Job::Watch);
                }
                InputEvent::Key {
                    class: KeyClass::Character,
                    ..
                } if line.typed.starts_word() => {
                    line.home = None;
                    let _ = self.jobs.send(Job::Home(line.serial));
                }
                _ => {}
            }
        }
        if active && app_kind::keeps_memory(&front.id) {
            self.follow(seen, &line);
        }
        if !fired {
            return false;
        }
        let started = Instant::now();
        let mut details = Details {
            kind: front.kind,
            typed: line.typed.snapshot().keys.len(),
            clicks: line.clicks,
            ..Details::default()
        };
        let ignored = |mut details: Details, rule| {
            details.outcome = Outcome::Ignored;
            details.rule = rule;
            details.elapsed = started.elapsed();
            (self.shared.journal.0)(&Record {
                app: front.id.clone(),
                details,
            });
            false
        };
        let refused = if replayed {
            Some(Rule::Replayed)
        } else if !settings.enabled {
            Some(Rule::Disabled)
        } else if self.shared.panel_shown() {
            Some(Rule::PanelShown)
        } else if settings.excluded_apps.contains(&front.id) {
            Some(Rule::ExcludedApp)
        } else if self.shared.busy.load(Ordering::Acquire) {
            Some(Rule::Busy)
        } else {
            None
        };
        if let Some(rule) = refused {
            return ignored(details, rule);
        }
        if (self.secure_input)() {
            line.apply(&InputEvent::Interrupted, front.kind);
            return ignored(details, Rule::SecureInput);
        }
        let current = self.layouts.current();
        let Some(pair) = self.layouts.pair() else {
            return ignored(details, Rule::NoPair);
        };
        let snapshot = line.typed.snapshot();
        let replaced = line.replaced.as_ref().filter(|(at, _)| *at == line.events);
        let task = if let Some((_, replaced)) = replaced {
            details.path = Path::TurnBack;
            Task::TurnBack(replaced.clone())
        } else if snapshot.state != EditState::Typed {
            // Something happened that may have selected text.
            details.path = Path::Selection;
            Task::Selection
        } else if snapshot.last_word().is_empty() {
            return ignored(details, Rule::NothingRemembered);
        } else if pair.get(current).is_none() {
            return ignored(details, Rule::OutsidePair);
        } else {
            details.path = Path::LastWord;
            Task::LastWord
        };
        self.shared.busy.store(true, Ordering::Release);
        // With nothing remembered, a drag that the program copied still gets the sound.
        let dragged = line
            .drag
            .is_some_and(|watch| !snapshot.keys.is_empty() || (shows_screen && watch.has_copy()));
        let job = Job::Operation(Box::new(Operation {
            dragged,
            stirred: line.stirred,
            input: Cell::new(None),
            line: snapshot,
            events: line.events,
            app: front.kind,
            app_id: front.id.clone(),
            pair,
            current,
            task,
            started,
            details: Cell::new(details),
        }));
        let sent = self.jobs.send(job).is_ok();
        if !sent {
            self.shared.busy.store(false, Ordering::Release);
            return ignored(details, Rule::NotStarted);
        }
        sent
    }

    /// Asks the worker for what the memory of fields needs after this event.
    fn follow(&self, event: &InputEvent, line: &Line) {
        let InputEvent::Key { class, .. } = event else {
            return;
        };
        let job = match class {
            KeyClass::Character if line.typed.starts_word() => Job::Identify(line.serial),
            // An edit, or erasing what was typed before the field was left.
            KeyClass::Reset
            | KeyClass::NewLine
            | KeyClass::Unseen
            | KeyClass::Copy
            | KeyClass::InputSource
                if !line.memory.is_empty() =>
            {
                Job::Forget
            }
            KeyClass::Backspace if line.typed.is_empty() && !line.memory.is_empty() => Job::Forget,
            _ => return,
        };
        // A lost worker is noticed at the next trigger.
        let _ = self.jobs.send(job);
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
        if !replayed && self.closes_panel(event) {
            Flow::Swallow
        } else if self.handle(event, replayed) {
            Flow::Hold
        } else {
            Flow::Continue
        }
    }
}

/// Lets the worker end a hold.
pub trait ReleaseKeys {
    fn release(&self);
    /// Keeps the keys held for `time` from now, within a fixed limit. False if they are no
    /// longer held: nothing may be changed then.
    fn extend(&self, time: Duration) -> bool;
}

/// The one assumption about the cursor: a drag of the mouse that the program copied leaves its
/// cursor where it was. So if every button press since the last key was such a drag, the
/// cursor is still right after the remembered keys. Measured with the cursor at the end of the
/// line (artifacts/36); in the middle of a line it is still to be confirmed.
fn cursor_after_keys(stirred: bool) -> bool {
    !stirred
}

/// Why a line is not known from its start.
fn unknown(line: &LineSnapshot) -> Rule {
    if line.switched_away {
        Rule::SwitchedAway
    } else {
        Rule::LineNotKnown
    }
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

/// The jobs that have piled up: one `Forget` first, then the triggers, so that they do not grow
/// old behind requests to the application, then the latest `Identify`.
fn in_order(jobs: impl Iterator<Item = Job>) -> VecDeque<Job> {
    let mut ordered = VecDeque::new();
    let (mut forget, mut identify) = (false, None);
    for job in jobs {
        match job {
            Job::Operation(_)
            | Job::Settle(_)
            | Job::Press(_)
            | Job::Home(_)
            | Job::TakeUp(_)
            | Job::CopyAgain
            | Job::Watch => {
                ordered.push_back(job);
            }
            Job::Identify(_) => identify = Some(job),
            Job::Forget => forget = true,
        }
    }
    if forget {
        ordered.push_front(Job::Forget);
    }
    ordered.extend(identify);
    ordered
}

/// Carries out jobs one at a time.
pub struct Worker<L, I, R, S, C, A> {
    pub layouts: L,
    pub injector: I,
    pub screen: S,
    pub clipboard: C,
    pub alert: A,
    pub keys: R,
    pub shared: Arc<Shared>,
    /// How long after a change the screen text is taken to show it (`SCREEN_SETTLE`).
    pub screen_settle: Duration,
}

/// Sends a shortcut only if nothing has happened and the keys are still held, both checked
/// right before it: saving the clipboard can take long. Erases first where asked, so that
/// nothing is erased if the clipboard is unusable.
struct Guarded<'a> {
    injector: &'a dyn Injector,
    go_on: &'a dyn Fn() -> bool,
    erase: usize,
}

impl Injector for Guarded<'_> {
    fn type_over(&self, erase: usize, out: &[OutChar]) {
        self.injector.type_over(erase, out);
    }

    fn chord(&self, chord: Chord) -> bool {
        if !(self.go_on)() {
            return false;
        }
        if self.erase > 0 {
            self.injector.type_over(self.erase, &[]);
        }
        self.injector.chord(chord)
    }
}

impl<L, I, R, S, C, A> Worker<L, I, R, S, C, A>
where
    L: LayoutProvider,
    I: Injector,
    R: ReleaseKeys,
    S: ScreenReader + SelectionReader,
    C: Clipboard,
    A: Alert,
{
    /// Returns when all senders are gone.
    pub fn run(&self, jobs: &Receiver<Job>) {
        let mut pending = false;
        loop {
            let first = if pending {
                match jobs.recv_timeout(FOLLOW_STEP) {
                    Ok(job) => job,
                    Err(RecvTimeoutError::Timeout) => {
                        pending = self.follow_up_safely();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match jobs.recv() {
                    Ok(job) => job,
                    Err(_) => break,
                }
            };
            let waiting = std::iter::once(first).chain(std::iter::from_fn(|| jobs.try_recv().ok()));
            for job in in_order(waiting) {
                if matches!(job, Job::Operation(_)) {
                    // Settles what an earlier operation left, before the clipboard is used.
                    self.follow_up_safely();
                }
                if catch_unwind(AssertUnwindSafe(|| self.perform(job))).is_err() {
                    log::error!("the operation failed");
                }
            }
            pending = true;
        }
    }

    /// A failure here must not end the worker.
    fn follow_up_safely(&self) -> bool {
        catch_unwind(AssertUnwindSafe(|| self.follow_up())).unwrap_or_else(|_| {
            log::error!("the follow-up of the clipboard failed");
            false
        })
    }

    fn note_home(&self, serial: u64) {
        let field = self.screen.field(SCREEN_LIMIT);
        let mut line = self.shared.line();
        if line.serial == serial {
            line.home = field;
        }
    }

    fn take_up(&self, serial: u64) {
        let Some(field) = self.screen.field(SCREEN_LIMIT) else {
            return;
        };
        let mut line = self.shared.line();
        if line.serial != serial || !line.typed.is_empty() {
            return;
        }
        if let Some(Remembered::Terminal(kept)) = line.memory.get(field, Instant::now()) {
            line.memory.remove(field);
            if kept.at.elapsed() >= TERMINAL_KEPT {
                return;
            }
            line.typed.take_up(&kept.keys, kept.whole);
            line.stirred |= kept.stirred;
            line.home = Some(field);
            line.in_terminal = true;
        }
    }

    /// The window for the copy is opened again only while the clipboard still holds the copy of
    /// the drag, so that nothing another program put there is taken up.
    fn expect_copy_again(&self) {
        let count = self.clipboard.change_count();
        if let Some(watch) = self.shared.line().drag.as_mut()
            && watch.check(count).is_ok()
        {
            watch.expect_again(Instant::now());
        }
    }

    fn note_press(&self, press: u64) {
        let count = self.clipboard.change_count();
        let mut line = self.shared.line();
        // A late answer, after the button went up, is of no use: the watch is made already.
        if line.presses == press && line.drag.is_none() {
            line.count_at_press = Some(count);
        }
    }

    /// Notes the count of the clipboard after a drag; true while a copy is expected.
    fn watch_drag(&self) -> bool {
        if self.shared.line().drag.is_none() {
            return false;
        }
        // Read before the lock is taken: the tap thread waits for it.
        let count = self.clipboard.change_count();
        let mut line = self.shared.line();
        line.drag
            .as_mut()
            .is_some_and(|watch| watch.observe(count, Instant::now()))
    }

    fn follow_up(&self) -> bool {
        let watching = self.watch_drag();
        self.end_stale_wait();
        let acts = self.shared.line().acts;
        let acted = acts != self.shared.clipboard_acts.load(Ordering::Acquire);
        let pending = self.clipboard.follow_up(acted);
        if !pending {
            *self.shared.awaited() = None;
        }
        pending || watching
    }

    /// Takes our text off the clipboard once it could arrive somewhere else.
    fn end_stale_wait(&self) {
        let mut awaited = self.shared.awaited();
        let Some(wait) = awaited.as_mut() else {
            return;
        };
        let acts = self.shared.line().acts;
        let mut moved = self.shared.front.load().id != wait.app;
        // The field is asked for only after something happened.
        if !moved && acts != wait.looked && wait.field.is_some() {
            moved = self.screen.field(SCREEN_LIMIT) != wait.field;
            wait.looked = acts;
        }
        if planner::ends_paste_wait(wait.since.elapsed(), moved, acts != wait.acts) {
            self.clipboard.end_paste_wait();
            *awaited = None;
        }
    }

    fn perform(&self, job: Job) {
        match job {
            Job::Operation(job) => self.operate(&job),
            Job::Identify(serial) => self.identify(serial),
            Job::Forget => self.forget_field(),
            Job::Press(press) => self.note_press(press),
            Job::Home(serial) => self.note_home(serial),
            Job::TakeUp(serial) => self.take_up(serial),
            Job::CopyAgain => self.expect_copy_again(),
            // The follow-up does the watching.
            Job::Watch => {}
            Job::Settle(done) => {
                self.follow_up();
                self.clipboard.end_paste_wait();
                *self.shared.awaited() = None;
                // The application may have given up waiting.
                let _ = done.send(());
            }
        }
    }

    fn identify(&self, serial: u64) {
        let field = self.screen.field(SCREEN_LIMIT);
        let mut line = self.shared.line();
        if line.serial == serial {
            line.field = field;
            // What is being typed now replaces what was kept for this field.
            if let Some(field) = field {
                line.memory.remove(field);
            }
        }
    }

    fn forget_field(&self) {
        let field = self.screen.field(SCREEN_LIMIT);
        let memory = &mut self.shared.line().memory;
        match field {
            Some(field) => memory.remove(field),
            None => memory.clear(),
        }
    }

    fn operate(&self, job: &Operation) {
        // Dropped after the keys are released.
        let _report = Report {
            job,
            shared: &self.shared,
        };
        let _finish = Finish {
            keys: &self.keys,
            shared: &self.shared,
        };
        // A paste is still awaited in the place it was sent to: the clipboard is in use.
        if !matches!(job.task, Task::LastWord) {
            self.end_stale_wait();
            let young = self
                .shared
                .awaited()
                .as_ref()
                .map(|wait| wait.since.elapsed() < planner::PASTE_GRACE);
            match young {
                Some(true) => return self.refuse(job, Rule::PasteAwaited),
                Some(false) => {
                    self.clipboard.end_paste_wait();
                    *self.shared.awaited() = None;
                }
                None => {}
            }
        }
        match &job.task {
            Task::LastWord => self.last_word(job),
            Task::Selection => self.selection(job),
            Task::TurnBack(replaced) => self.turn_back(job, replaced),
        }
    }

    fn last_word(&self, job: &Operation) {
        let mut plan = planner::plan(&job.line, job.app, Probe::NotAsked, &job.pair);
        if let Plan::TypeOver { erase, .. } = plan
            && planner::reads_screen(job.app)
        {
            let at = self.at_cursor(job, erase);
            plan = planner::check_screen(plan, &job.line, job.app, &at, &job.pair);
        }
        // A click, a switch of application or missed keys since the trigger, or a worker
        // that was delayed.
        if !self.unchanged(job) {
            return job.left(Rule::Changed);
        }
        if job.started.elapsed() > MAX_AGE {
            return job.left(Rule::Delayed);
        }
        let Plan::TypeOver { erase, out, to } = plan else {
            let typed_word = planner::plan(&job.line, job.app, Probe::NotAsked, &job.pair);
            return job.left(if typed_word == Plan::Nothing {
                Rule::NoPlan
            } else {
                Rule::ScreenDiffers
            });
        };
        self.injector.type_over(erase, &out);
        job.converted();
        self.record(job, to);
        self.switch(to);
    }

    fn at_cursor(&self, job: &Operation, units: usize) -> AtCursor {
        let mut at = self.screen.at_cursor(units, SCREEN_LIMIT);
        at.unsure |= app_kind::corrects_text(&job.app_id);
        at
    }

    fn selection(&self, job: &Operation) {
        // A delayed worker does not even send Cmd+C.
        if job.started.elapsed() > MAX_AGE {
            return job.left(Rule::Delayed);
        }
        if !self.may_go_on(job) {
            return job.left(Rule::Changed);
        }
        if app_kind::never_copies(&job.app_id) {
            return job.left(Rule::NeverCopy);
        }
        let selected = match self.read_selection(job) {
            Probe::Text(text) => text,
            // Too long, not text, possibly only the current line, or the clipboard may not be
            // used.
            Probe::Unavailable => {
                let rule = job.details.get().rule;
                let rule = if rule == Rule::None {
                    Rule::Unreadable
                } else {
                    rule
                };
                return self.refuse(job, rule);
            }
            Probe::Empty => {
                job.left(Rule::NoSelection);
                return self.recall(job);
            }
            Probe::NotAsked => return job.left(Rule::Changed),
        };
        job.note(|d| d.selected = selected.chars().count());
        let Some(converted) = job.pair.convert_text(&selected, job.current) else {
            return job.left(Rule::NothingToConvert);
        };
        let Some(to) = job.pair.get(converted.to) else {
            return job.left(Rule::NoPair);
        };
        if job.app == AppKind::Terminal {
            let matches = planner::occurrences(&job.line, &selected, &job.pair);
            job.note(|d| d.matches = matches);
            let Some(mut rule) = planner::terminal_replaces(&job.app_id) else {
                return self.refuse(job, Rule::NoTerminalRule);
            };
            let from_drag = job.details.get().read == Read::DragClipboard;
            // The program that owns the selection also takes the clicks.
            rule.clicks_move_cursor |= from_drag;
            // After a double click, or a click and a drag, the cursor may be anywhere in the
            // line; where the program owns the selection it is never known.
            let to_end = from_drag || (rule.clicks_move_cursor && job.details.get().clicks > 1);
            let program = from_drag && rule.screen_text;
            // Where the cursor still is, Backspaces erase the typed keys without Ctrl+E.
            let send_end = to_end && !(program && cursor_after_keys(job.stirred));
            // Ctrl+E and Backspaces erase the right text only if the keys are the whole line,
            // in their order, or if the screen shows that the line ends with them.
            let known = job.line.known_from_start;
            let by_screen = program && (!known || job.line.cursor_unsure);
            if to_end && !known && !by_screen {
                return self.refuse(job, unknown(&job.line));
            }
            // Another tab or split of the terminal has another line. Where the program owns
            // the selection, no answer counts as another one.
            let home = self.shared.line().home;
            if to_end
                && let Some(home) = home
                && match self.screen.field(SCREEN_LIMIT) {
                    Some(field) => field != home,
                    None => program,
                }
            {
                return self.refuse(job, Rule::TypedElsewhere);
            }
            if by_screen {
                if let Err(why) = self.seen_on_screen(job, &selected, send_end) {
                    return match why {
                        Rule::Changed => job.left(why),
                        why => self.refuse(job, why),
                    };
                }
                // Keys typed after a click are at the end too: the screen showed it.
                rule.clicks_move_cursor = false;
            } else if program && let Some(why) = self.screen_contradicts(job, &selected) {
                return self.refuse(job, why);
            }
            let tail =
                planner::terminal_tail(&job.line, &selected, &converted.text, &job.pair, rule);
            let Some((old, new)) = tail else {
                let why = if job.line.keys.is_empty() {
                    Rule::NothingTyped
                } else if matches == 0 {
                    Rule::NotInCommand
                } else if matches > 1 {
                    Rule::FoundTwice
                } else if rule.clicks_move_cursor && job.line.cursor_unsure {
                    Rule::Clicks
                } else {
                    // A key of the line has no character in the pair.
                    Rule::NotInCommand
                };
                return self.refuse(job, why);
            };
            // Terminal.app is always checked by the screen; a selection that Ghostty reports
            // itself wherever the screen can be read, and always before Ctrl+E.
            if rule.screen_checked || !from_drag {
                let required = rule.screen_checked || to_end;
                let at = self
                    .screen
                    .around_cursor(TERMINAL_SCREEN_UNITS, SCREEN_LIMIT);
                let readable = at.selected && at.after.is_some();
                if required && !at.selected {
                    return self.refuse(job, Rule::NoRange);
                }
                // A full read may have cut off what follows.
                let cut = at
                    .after
                    .as_ref()
                    .is_some_and(|after| after.encode_utf16().count() >= TERMINAL_SCREEN_UNITS);
                if (required || readable)
                    && (cut || !planner::ends_the_screen(&old, &selected, at.after.as_deref()))
                {
                    return self.refuse(job, Rule::AfterDiffers);
                }
            }
            let Some(erase) = planner::backspaces(&old) else {
                return self.refuse(job, Rule::Uncountable);
            };
            if !self.may_go_on(job) {
                return job.left(Rule::Changed);
            }
            if send_end && !self.injector.chord(drag::LINE_END) {
                return job.left(Rule::Changed);
            }
            self.injector
                .type_over(erase, &planner::typed_chars(&new, to));
            job.converted();
            if by_screen {
                job.left(Rule::ScreenAccepted);
            }
            let replaced = Replaced {
                old,
                new,
                from: converted.from,
                to: converted.to,
                input: None,
            };
            return self.finish(job, replaced);
        }
        let replaced = Replaced {
            old: selected,
            new: converted.text,
            from: converted.from,
            to: converted.to,
            input: job.input.get(),
        };
        if self.put(job, 0, &replaced.new, to) {
            self.finish(job, replaced);
        }
    }

    /// For a line whose keys may not be all of it, or not in this order: the input field on
    /// the screen ends with the remembered keys and holds the selection once. Without Ctrl+E
    /// the cursor is right after these keys, so the field may have several rows; with it the
    /// field must be one row that holds nothing but them.
    fn seen_on_screen(&self, job: &Operation, selected: &str, send_end: bool) -> Result<(), Rule> {
        if job.line.keys.is_empty() {
            return Err(Rule::NothingTyped);
        }
        // Without knowing where the keys went, the screen cannot be told to be theirs.
        let Some(home) = self.shared.line().home else {
            return Err(if job.line.known_from_start {
                Rule::Clicks
            } else {
                unknown(&job.line)
            });
        };
        if self.screen.field(SCREEN_LIMIT) != Some(home) {
            return Err(Rule::TypedElsewhere);
        }
        let typed = planner::typed_text(&job.line.keys, &job.pair).ok_or(Rule::NotInCommand)?;
        let rows = self.fresh_field(job)?;
        // Without Ctrl+E: after some clicks the screen cannot show where the cursor is.
        if !send_end && !planner::cursor_shows(&job.line, &typed, &rows, selected) {
            return Err(Rule::CursorUnseen);
        }
        // Ctrl+E reaches only the end of the first line of a prompt of two.
        if send_end && rows.len() > 1 {
            return Err(Rule::PromptRows);
        }
        if !planner::field_ends_with(&rows, &typed) {
            return Err(Rule::ScreenTailDiffers);
        }
        match planner::times_in_field(&rows, selected) {
            0 => return Err(Rule::NotInCommand),
            1 => {}
            _ => return Err(Rule::FoundTwice),
        }
        // Ctrl+E goes behind blanks that the screen does not show. There are none only if the
        // whole line was typed here and the field holds nothing else.
        let whole = (job.line.known_from_start || job.line.was_whole)
            && rows
                .first()
                .is_some_and(|row| planner::field_is(row, &typed));
        if send_end && !whole {
            return Err(Rule::BlankNotExcluded);
        }
        Ok(())
    }

    /// Waits until the screen text can show the last change, then until two reads agree on the
    /// input field. The user's keys stay held.
    ///
    /// That the text is new rests on the wait alone: Ghostty serves the same stored text for
    /// half a second, so the second read differs only if that copy ran out between the two.
    fn fresh_field(&self, job: &Operation) -> Result<Vec<String>, Rule> {
        let deadline = Instant::now() + SCREEN_WAIT;
        let mut last = None;
        loop {
            if !self.may_go_on(job) {
                return Err(Rule::Changed);
            }
            if self.screen_is_current() {
                let read = self
                    .screen
                    .screen_text(SCREEN_LIMIT)
                    .and_then(|text| claude_prompt::input_field(&text));
                if last.as_ref() == Some(&read) {
                    return read.ok_or(Rule::PromptNotFound);
                }
                last = Some(read);
            }
            if Instant::now() >= deadline {
                return Err(Rule::ScreenStale);
            }
            thread::sleep(FOLLOW_STEP);
        }
    }

    fn screen_is_current(&self) -> bool {
        let changed = self.shared.line().changed;
        changed.is_none_or(|at| at.elapsed() >= self.screen_settle)
    }

    /// A line taken for known, against a screen that costs no waiting: an input field that
    /// does not end with the typed keys (a dropped file, a cursor that was inside older text,
    /// an answer to a question) or holds the selection more than once.
    fn screen_contradicts(&self, job: &Operation, selected: &str) -> Option<Rule> {
        if !self.screen_is_current() {
            return None;
        }
        let typed = planner::typed_text(&job.line.keys, &job.pair)?;
        let text = self.screen.screen_text(SCREEN_LIMIT)?;
        let rows = claude_prompt::input_field(&text)?;
        if !planner::field_ends_with(&rows, &typed) {
            Some(Rule::ScreenTailDiffers)
        } else {
            (planner::times_in_field(&rows, selected) != 1).then_some(Rule::FoundTwice)
        }
    }

    /// Accessibility first, then Cmd+C where its "nothing selected" cannot be trusted.
    /// `NotAsked`: nothing may be done any more.
    fn read_selection(&self, job: &Operation) -> Probe {
        let vscode = app_kind::is_vscode_family(&job.app_id);
        let asked = Instant::now();
        let answer = self.screen.read(SCREEN_LIMIT);
        let ax = match &answer {
            Probe::Text(_) => Ax::Selected,
            Probe::Empty => Ax::Empty,
            _ if asked.elapsed() >= SCREEN_LIMIT => Ax::TimedOut,
            Probe::Unavailable => Ax::Failed,
            Probe::NotAsked => Ax::NotAsked,
        };
        job.note(|d| d.ax = ax);
        // Read before the copy: what a text area of VS Code must agree with.
        let ax_text = match &answer {
            Probe::Text(text) if vscode => Some(text.clone()),
            _ => None,
        };
        let found = |read| job.note(|d| d.read = read);
        match answer {
            // The terminal has no selection, but the mouse was dragged: the program in it
            // may own the selection and have copied it.
            Probe::Empty | Probe::Unavailable | Probe::NotAsked if job.dragged => {
                job.note(|d| d.path = Path::DragClipboard);
                return match self.dragged_text(job) {
                    Ok(text) => {
                        found(Read::DragClipboard);
                        Probe::Text(text)
                    }
                    Err(rule) => {
                        job.left(rule);
                        Probe::Unavailable
                    }
                };
            }
            // Two clicks after typing may have selected a word that only the program knows.
            Probe::Empty | Probe::Unavailable | Probe::NotAsked
                if job.app == AppKind::Terminal
                    && job.details.get().clicks > 1
                    && !job.line.keys.is_empty() =>
            {
                job.left(Rule::DoubleClick);
                return Probe::Unavailable;
            }
            // In the VS Code family only the copy tells where the selection is.
            Probe::Text(text) if !vscode => {
                found(Read::Accessibility);
                return Probe::Text(text);
            }
            Probe::Empty if app_kind::trusts_empty_selection(&job.app_id) => {
                found(Read::TrustedEmpty);
                return Probe::Empty;
            }
            // Writer shares its identifier with Calc: a selection may not be reported.
            _ if job.app_id == "org.libreoffice.script" => {
                found(Read::Spreadsheet);
                return Probe::Unavailable;
            }
            // A clicked cell is not selected text.
            _ if app_kind::is_spreadsheet(&job.app_id) => {
                found(Read::Spreadsheet);
                return Probe::Empty;
            }
            _ => {}
        }
        let at = if vscode || job.app == AppKind::Terminal {
            AtCursor::default()
        } else {
            self.screen.around_cursor(CURSOR_PROOF_UNITS, SCREEN_LIMIT)
        };
        if planner::cursor_without_selection(&at) {
            found(Read::CursorProof);
            return Probe::Empty;
        }
        if !self.may_go_on(job) {
            found(Read::NotSent);
            return Probe::NotAsked;
        }
        let acts = self.shared.line().acts;
        self.shared.clipboard_acts.store(acts, Ordering::Release);
        let go_on = || self.may_go_on(job);
        let copied = self.clipboard.copy_selection(&Guarded {
            injector: &self.injector,
            go_on: &go_on,
            erase: 0,
        });
        let (miss, note) = (copied.miss, copied.from_empty_selection);
        let proven_input = vscode && self.proven_input(job, ax_text.as_deref(), &copied);
        let had_text = matches!(copied.probe, Probe::Text(_));
        let several = matches!(&copied.probe, Probe::Text(text) if planner::several_lines(text));
        let probe = planner::selected_text(
            copied,
            planner::CopyFacts {
                vscode,
                copies_only_selections: app_kind::copies_nothing_without_selection(&job.app_id),
                selected: at.selected,
                proven_input,
            },
        );
        found(match (&probe, miss) {
            (_, Some(CopyMiss::Concealed)) => Read::Concealed,
            (_, Some(CopyMiss::NotText)) => Read::NotText,
            (Probe::Text(_), _) if proven_input => Read::InputCopy,
            (Probe::Text(_), _) => Read::Copy,
            (Probe::NotAsked, _) => Read::NotSent,
            (Probe::Empty, _) if note == Some(true) => Read::EditorNoteEmpty,
            (Probe::Empty, _) if had_text => Read::BlankCopy,
            (Probe::Empty, _) => Read::CopyNothing,
            (Probe::Unavailable, _) if had_text && vscode => Read::NoEditorNote,
            (Probe::Unavailable, _) if had_text && several => {
                job.left(Rule::LinesNotProven);
                Read::LinesNotOnAllowList
            }
            (Probe::Unavailable, _) if had_text => Read::NotOnAllowList,
            (Probe::Unavailable, _) => Read::CopyUnusable,
        });
        probe
    }

    /// A copy without the editor's note is a selection of a text input only if the input
    /// itself reported the same one line, and it is positively not the terminal.
    fn proven_input(&self, job: &Operation, selected: Option<&str>, copied: &Copied) -> bool {
        let (Probe::Text(text), None, Some(selected)) =
            (&copied.probe, copied.from_empty_selection, selected)
        else {
            return false;
        };
        if text.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
            return false;
        }
        if text != selected {
            job.left(Rule::CopyDiffers);
            return false;
        }
        let area = self.screen.text_area(SCREEN_LIMIT);
        if area.is_none() {
            job.left(Rule::NotTextArea);
        }
        job.input.set(area);
        area.is_some()
    }

    /// The clipboard text, only if it was copied right after the drag, is plain, is one line
    /// and stands exactly once in the typed line. It is never logged.
    fn dragged_text(&self, job: &Operation) -> Result<String, Rule> {
        self.watch_drag();
        let Some(watch) = self.shared.line().drag else {
            return Err(Rule::Changed);
        };
        let check = || {
            watch
                .check(self.clipboard.change_count())
                .map_err(|stale| match stale {
                    drag::Stale::Unchanged => Rule::ClipboardUnchanged,
                    drag::Stale::ChangedAgain => Rule::ClipboardChangedAgain,
                })
        };
        check()?;
        let copied = self.clipboard.read_text();
        check()?;
        let text = match (copied.probe, copied.miss) {
            (_, Some(CopyMiss::Concealed)) => return Err(Rule::ClipboardConcealed),
            (Probe::Text(text), None) => text,
            _ => return Err(Rule::ClipboardNotText),
        };
        if text.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
            return Err(Rule::SeveralLines);
        }
        // A single letter is too likely to stand somewhere else on the screen.
        if text.chars().count() < MIN_DRAGGED_CHARS {
            return Err(Rule::TooShort);
        }
        if job.line.keys.is_empty() {
            return Err(Rule::NothingKept);
        }
        let matches = planner::occurrences(&job.line, &text, &job.pair);
        job.note(|d| d.matches = matches);
        match matches {
            0 => Err(Rule::NotInCommand),
            1 => Ok(text),
            _ => Err(Rule::FoundTwice),
        }
    }

    fn turn_back(&self, job: &Operation, last: &Replaced) {
        if job.started.elapsed() > MAX_AGE {
            return job.left(Rule::Delayed);
        }
        if !self.may_go_on(job) {
            return job.left(Rule::Changed);
        }
        job.note(|d| d.selected = last.new.chars().count());
        let Some(to) = job.pair.get(last.from) else {
            return job.left(Rule::NoPair);
        };
        if let Some(area) = last.input {
            return self.turn_back_in_input(job, last, area, to);
        }
        let at = if planner::reads_screen(job.app) {
            let units = last.new.encode_utf16().count();
            self.at_cursor(job, units)
        } else {
            Default::default()
        };
        let code_editor = app_kind::is_code_editor(&job.app_id);
        let Some(erase) = planner::turn_back(&last.new, job.app, code_editor, &at) else {
            if job.app == AppKind::Terminal {
                return self.refuse(job, Rule::TurnBackUnverified);
            }
            return job.left(Rule::TurnBackUnverified);
        };
        self.swap_back(job, last, erase, to);
    }

    /// A text area of VS Code: Backspaces only where the converted text is seen right before
    /// the cursor of the same element, with nothing selected.
    fn turn_back_in_input(&self, job: &Operation, last: &Replaced, area: FieldId, to: &LayoutMap) {
        let at = self.at_cursor(job, last.new.encode_utf16().count());
        let seen = self.screen.text_area(SCREEN_LIMIT) == Some(area)
            && !at.selected
            && !at.unsure
            && at.before.is_some_and(|before| before.ends_with(&last.new));
        match planner::backspaces(&last.new) {
            Some(erase) if seen => self.swap_back(job, last, erase, to),
            _ => self.refuse(job, Rule::TurnBackUnverified),
        }
    }

    fn swap_back(&self, job: &Operation, last: &Replaced, erase: usize, to: &LayoutMap) {
        if self.put(job, erase, &last.old, to) {
            let replaced = Replaced {
                old: last.new.clone(),
                new: last.old.clone(),
                from: last.to,
                to: last.from,
                input: last.input,
            };
            self.finish(job, replaced);
        }
    }

    /// Nothing is selected: converts what was typed in this field before it was left, if it
    /// still stands before the cursor. In every other case nothing is changed.
    fn recall(&self, job: &Operation) {
        if !app_kind::keeps_memory(&job.app_id) {
            return job.left(Rule::NoMemoryHere);
        }
        if self.shared.line().memory.is_empty() {
            return job.left(Rule::MemoryEmpty);
        }
        let Some(field) = self.screen.field(SCREEN_LIMIT) else {
            return job.left(Rule::FieldUnknown);
        };
        let remembered = self.shared.line().memory.get(field, Instant::now());
        match remembered {
            Some(Remembered::Word(line)) => {
                job.note(|d| d.path = Path::RememberedWord);
                self.recall_word(job, field, &line);
            }
            Some(Remembered::Replaced(last)) => {
                job.note(|d| d.path = Path::RememberedSelection);
                let (Some(to), Some(erase)) =
                    (job.pair.get(last.from), planner::backspaces(&last.new))
                else {
                    return job.left(Rule::Uncountable);
                };
                if !self.stands_before_cursor(job, &last.new) {
                    return job.left(Rule::NotBeforeCursor);
                }
                if !self.may_go_on(job) {
                    return job.left(Rule::Changed);
                }
                self.shared.line().memory.remove(field);
                self.swap_back(job, &last, erase, to);
            }
            // A terminal never gets here: it keeps no memory to recall.
            Some(Remembered::Terminal(_)) | None => job.left(Rule::OtherField),
        }
    }

    fn recall_word(&self, job: &Operation, field: FieldId, line: &LineSnapshot) {
        let plan = planner::plan(line, job.app, Probe::NotAsked, &job.pair);
        let Plan::TypeOver { erase, out, to } = plan else {
            return job.left(Rule::NoPlan);
        };
        let word = line.last_word();
        let shown: String = word
            .iter()
            .map(|key| job.pair.render(std::slice::from_ref(key), key.layout))
            .collect();
        if !self.stands_before_cursor(job, &shown) {
            return job.left(Rule::NotBeforeCursor);
        }
        if !self.may_go_on(job) {
            return job.left(Rule::Changed);
        }
        self.injector.type_over(erase, &out);
        job.converted();
        {
            let mut line = self.shared.line();
            line.memory.remove(field);
            if line.events == job.events {
                let new: Vec<KeyStroke> = word
                    .iter()
                    .map(|&key| KeyStroke { layout: to, ..key })
                    .collect();
                line.typed.restore(&new);
                line.field = Some(field);
            }
        }
        self.switch(to);
    }

    /// One unit more than the text is read, to see that it does not end a longer word.
    fn stands_before_cursor(&self, job: &Operation, text: &str) -> bool {
        let at = self.at_cursor(job, text.encode_utf16().count() + 1);
        planner::recalls(text, &at)
    }

    /// Erases `erase` characters and puts `text` in place of them or of the selection, typed
    /// or pasted. True if it was done.
    fn put(&self, job: &Operation, erase: usize, text: &str, to: &LayoutMap) -> bool {
        let stop = |rule| {
            job.left(rule);
            false
        };
        if !self.may_go_on(job) {
            return stop(Rule::Changed);
        }
        let editable = self.screen.editable(SCREEN_LIMIT);
        // Text selected where nothing can be edited: letters would be taken as commands.
        if editable == Some(false) {
            self.refuse(job, Rule::NotEditable);
            return false;
        }
        if !self.may_go_on(job) {
            return stop(Rule::Changed);
        }
        let can_type = editable == Some(true);
        match planner::insert(text.to_owned(), job.app, to, can_type) {
            Plan::TypeOver { out, .. } => self.injector.type_over(erase, &out),
            Plan::Paste { text, .. } => {
                let acts = self.shared.line().acts;
                self.shared.clipboard_acts.store(acts, Ordering::Release);
                let go_on = || self.may_go_on(job);
                let injector = Guarded {
                    injector: &self.injector,
                    go_on: &go_on,
                    erase,
                };
                match self.clipboard.paste(&text, &injector) {
                    Pasted::Done => {}
                    Pasted::Cancelled => return stop(Rule::PasteCancelled),
                    Pasted::NoClipboard
                        if can_type && planner::can_be_typed(&text) && self.may_go_on(job) =>
                    {
                        self.injector
                            .type_over(erase, &planner::typed_chars(&text, to));
                    }
                    Pasted::NoClipboard => {
                        self.refuse(job, Rule::ClipboardUnusable);
                        return false;
                    }
                    Pasted::NotFetched => {
                        self.shared.forget();
                        self.refuse(job, Rule::PasteNotTaken);
                        let field = self.screen.field(SCREEN_LIMIT);
                        let acts = self.shared.line().acts;
                        *self.shared.awaited() = Some(Awaited {
                            since: Instant::now(),
                            app: job.app_id.clone(),
                            field,
                            acts,
                            looked: acts,
                        });
                        return false;
                    }
                }
            }
            Plan::Nothing | Plan::Refuse => return stop(Rule::NoPlan),
        }
        job.converted();
        true
    }

    /// Nothing happened since the trigger.
    fn unchanged(&self, job: &Operation) -> bool {
        self.shared.line().events == job.events
    }

    /// Asked before every step of a long operation: the user's keys are still held, so that
    /// none of them can get ahead, and nothing else happened.
    fn may_go_on(&self, job: &Operation) -> bool {
        self.keys.extend(SELECTION_HOLD) && self.unchanged(job)
    }

    /// Nothing is changed and the sound is given.
    fn refuse(&self, job: &Operation, rule: Rule) {
        job.note(|d| {
            d.outcome = Outcome::Refused;
            d.rule = rule;
        });
        self.alert.beep();
    }

    /// Remembers the replaced selection as the unit to turn back, then switches the layout.
    fn finish(&self, job: &Operation, replaced: Replaced) {
        let to = replaced.to;
        let field = app_kind::keeps_memory(&job.app_id)
            .then(|| self.screen.field(SCREEN_LIMIT))
            .flatten();
        {
            let mut line = self.shared.line();
            let unchanged = line.events == job.events;
            // In a terminal the line stays known with its new content, so that another word of
            // it can be converted.
            let terminal = job.app == AppKind::Terminal && unchanged;
            line.changed = Some(Instant::now());
            match terminal
                .then(|| planner::retyped(&job.line.keys, &replaced.old, &replaced.new, &job.pair))
                .flatten()
            {
                Some(keys) => {
                    let count = keys.len();
                    line.typed.replace_tail(count, &keys);
                    line.clicks = 0;
                }
                None => line.typed.lose(),
            }
            line.drag = None;
            // Where the text was typed over, the cursor is after it.
            if unchanged {
                line.open_press = false;
                line.stirred = false;
            }
            // A click during the operation: the cursor may be anywhere.
            line.replaced = unchanged.then_some((job.events, replaced));
            if unchanged {
                line.field = field;
                if let Some(field) = field {
                    line.memory.remove(field);
                }
            }
        }
        self.switch(to);
    }

    /// Updates the line with our own replacement, which the tap does not report.
    fn record(&self, job: &Operation, to: LayoutId) {
        let new: Vec<KeyStroke> = job
            .line
            .last_word()
            .iter()
            .map(|&key| KeyStroke { layout: to, ..key })
            .collect();
        let mut line = self.shared.line();
        line.changed = Some(Instant::now());
        if line.events == job.events {
            line.typed.replace_tail(new.len(), &new);
        } else {
            line.drop_current();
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
    use std::sync::atomic::{AtomicIsize, AtomicU32};
    use std::sync::mpsc::{self, Receiver};

    use super::*;
    use crate::core::layout_map::LayoutMap;
    use crate::core::types::{KeyClass, Mods};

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
        for (code, latin, cyrillic) in [
            (5, 'g', 'п'),
            (4, 'h', 'р'),
            (11, 'b', 'и'),
            (SPACE, ' ', ' '),
        ] {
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

        fn chord(&self, chord: Chord) -> bool {
            note(&self.log, format!("{chord:?}"));
            true
        }
    }

    struct Keys {
        log: Log,
        /// The hold timer has already released them.
        gone: Arc<AtomicBool>,
    }

    impl ReleaseKeys for Keys {
        fn release(&self) {
            note(&self.log, "release");
        }

        fn extend(&self, time: Duration) -> bool {
            assert_eq!(time, SELECTION_HOLD);
            !self.gone.load(Ordering::Acquire)
        }
    }

    struct Screen {
        field: Mutex<Option<FieldId>>,
        at: Mutex<AtCursor>,
        selected: Mutex<Probe>,
        editable: Mutex<Option<bool>>,
        /// The screen texts of the next reads; the last one stays.
        texts: Mutex<VecDeque<String>>,
        /// Every read shows something else.
        flicker: AtomicBool,
        /// The focused text area outside the terminal.
        area: Mutex<Option<FieldId>>,
    }

    impl ScreenReader for Screen {
        fn screen_text(&self, _limit: Duration) -> Option<String> {
            static READS: AtomicU32 = AtomicU32::new(0);
            if self.flicker.load(Ordering::Acquire) {
                let n = READS.fetch_add(1, Ordering::AcqRel);
                return Some(claude_screen(&format!("\u{276f}\u{a0}{n}")));
            }
            let mut texts = self.texts.lock().unwrap();
            if texts.len() > 1 {
                texts.pop_front()
            } else {
                texts.front().cloned()
            }
        }

        fn field(&self, _limit: Duration) -> Option<FieldId> {
            *self.field.lock().unwrap()
        }

        fn at_cursor(&self, _units: usize, _limit: Duration) -> AtCursor {
            self.at.lock().unwrap().clone()
        }
    }

    impl SelectionReader for Screen {
        fn read(&self, _limit: Duration) -> Probe {
            self.selected.lock().unwrap().clone()
        }

        fn editable(&self, _limit: Duration) -> Option<bool> {
            *self.editable.lock().unwrap()
        }

        fn text_area(&self, _limit: Duration) -> Option<FieldId> {
            *self.area.lock().unwrap()
        }
    }

    /// The clipboard path: sends the shortcuts through the injector, as the real one does.
    struct Board {
        log: Log,
        copy: Mutex<Copied>,
        pasted: Mutex<Pasted>,
        /// Saving the clipboard takes so long that the hold ends before the shortcut.
        slow: Mutex<Option<Arc<AtomicBool>>>,
        /// Something is still awaited; what `follow_up` was told last.
        waiting: AtomicBool,
        acted: AtomicBool,
        /// The change count, and what `read_text` finds.
        count: Arc<AtomicIsize>,
        text: Mutex<Copied>,
    }

    impl Board {
        fn save(&self) {
            if let Some(gone) = &*self.slow.lock().unwrap() {
                gone.store(true, Ordering::Release);
            }
        }
    }

    impl Clipboard for Board {
        fn change_count(&self) -> isize {
            self.count.load(Ordering::Acquire)
        }

        fn read_text(&self) -> Copied {
            self.text.lock().unwrap().clone()
        }

        fn end_paste_wait(&self) {
            if self.waiting.swap(false, Ordering::AcqRel) {
                note(&self.log, "clipboard back");
            }
        }

        fn follow_up(&self, user_acted: bool) -> bool {
            self.acted.store(user_acted, Ordering::Release);
            self.waiting.load(Ordering::Acquire)
        }

        fn copy_selection(&self, injector: &dyn Injector) -> Copied {
            self.save();
            if !injector.chord(Chord::Copy) {
                return Copied {
                    probe: Probe::NotAsked,
                    from_empty_selection: None,
                    miss: None,
                };
            }
            self.copy.lock().unwrap().clone()
        }

        fn paste(&self, text: &str, injector: &dyn Injector) -> Pasted {
            let answer = *self.pasted.lock().unwrap();
            self.save();
            if answer != Pasted::NoClipboard {
                if !injector.chord(Chord::Paste) {
                    return Pasted::Cancelled;
                }
                note(&self.log, format!("pasted {text:?}"));
                self.waiting
                    .store(answer == Pasted::NotFetched, Ordering::Release);
            }
            answer
        }
    }

    struct Beeps(Log);

    impl Alert for Beeps {
        fn beep(&self) {
            note(&self.0, "beep");
        }
    }

    struct Rig {
        engine: Engine<Layouts>,
        worker: Worker<Layouts, Typist, Keys, Screen, Board, Beeps>,
        jobs: Receiver<Job>,
        log: Log,
        records: Arc<Mutex<Vec<Record>>>,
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
            let records = Arc::<Mutex<Vec<Record>>>::default();
            let journal = records.clone();
            let shared = Arc::new(Shared {
                journal: Journal(Box::new(move |record| {
                    journal.lock().unwrap().push(record.clone());
                })),
                ..Shared::default()
            });
            let (sender, jobs) = mpsc::channel();
            Self {
                engine: Engine::new(layouts.clone(), secure, shared.clone(), sender),
                worker: Worker {
                    layouts,
                    injector: Typist {
                        log: log.clone(),
                        fail: false,
                    },
                    screen: Screen {
                        field: Mutex::default(),
                        at: Mutex::default(),
                        selected: Mutex::new(Probe::Empty),
                        editable: Mutex::new(Some(true)),
                        texts: Mutex::default(),
                        flicker: AtomicBool::new(false),
                        area: Mutex::default(),
                    },
                    clipboard: Board {
                        log: log.clone(),
                        copy: Mutex::new(Copied {
                            probe: Probe::Empty,
                            from_empty_selection: None,
                            miss: None,
                        }),
                        pasted: Mutex::new(Pasted::Done),
                        slow: Mutex::default(),
                        waiting: AtomicBool::new(false),
                        acted: AtomicBool::new(false),
                        count: Arc::default(),
                        text: Mutex::new(Copied {
                            probe: Probe::Empty,
                            from_empty_selection: None,
                            miss: None,
                        }),
                    },
                    alert: Beeps(log.clone()),
                    keys: Keys {
                        log: log.clone(),
                        gone: Arc::default(),
                    },
                    shared,
                    screen_settle: Duration::ZERO,
                },
                jobs,
                log,
                records,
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
            *self.worker.screen.at.lock().unwrap() = AtCursor {
                selected,
                before: Some(before.into()),
                after: None,
                unsure: false,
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
        assert!(rig.trigger(), "only the selection is asked for");
        assert_eq!(rig.work(), ["Copy", "release"]);
        rig.typed(&[5]);
        assert!(rig.trigger());
    }

    #[test]
    fn ignored_while_the_panel_is_shown_disabled_or_excluded() {
        let mut rig = Rig::new();
        rig.typed(&[5]);
        rig.shared().set_panel_shown(true);
        assert!(!rig.trigger());
        rig.shared().set_panel_shown(false);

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
        // Only the selection is asked for; there is none.
        assert!(rig.trigger());
        assert_eq!(rig.work(), ["Copy", "release"]);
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
        let mut job = std::iter::from_fn(|| rig.jobs.try_recv().ok())
            .find_map(|job| match job {
                Job::Operation(operation) => Some(operation),
                _ => None,
            })
            .unwrap();
        job.started -= MAX_AGE + Duration::from_millis(1);
        rig.worker.operate(&job);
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

    fn front(rig: &Rig, id: &str) {
        rig.shared().front.store(Arc::new(Front {
            id: id.into(),
            kind: crate::platform::macos::app_kind::classify(id),
        }));
    }

    fn click(rig: &mut Rig) {
        rig.engine.handle(&InputEvent::MouseDown { t_ns: 0 }, false);
    }

    fn accessibility(rig: &Rig, probe: Probe) {
        *rig.worker.screen.selected.lock().unwrap() = probe;
    }

    fn selected(rig: &Rig, text: &str) {
        accessibility(rig, Probe::Text(text.into()));
    }

    fn copies(rig: &Rig, probe: Probe, note: Option<bool>) {
        *rig.worker.clipboard.copy.lock().unwrap() = Copied {
            probe,
            from_empty_selection: note,
            miss: None,
        };
    }

    fn pasted(rig: &Rig, answer: Pasted) {
        *rig.worker.clipboard.pasted.lock().unwrap() = answer;
    }

    fn run_selection(rig: &mut Rig) -> Vec<String> {
        assert!(rig.trigger());
        rig.work()
    }

    const TEXTEDIT: &str = "com.apple.TextEdit";
    const VSCODE: &str = "com.microsoft.VSCode";
    const GHOSTTY: &str = "com.mitchellh.ghostty";

    #[test]
    fn a_selection_is_converted_and_the_next_triggers_turn_it_back_and_forth() {
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        click(&mut rig);
        selected(&rig, "gh hg");
        assert_eq!(
            run_selection(&mut rig),
            ["type 0 пр рп", "select 2", "release"]
        );
        rig.shows("x пр рп", false);
        assert_eq!(
            run_selection(&mut rig),
            ["type 5 gh hg", "select 1", "release"]
        );
        rig.shows("x gh hg", false);
        assert_eq!(
            run_selection(&mut rig),
            ["type 5 пр рп", "select 2", "release"]
        );
    }

    #[test]
    fn after_a_click_the_replaced_text_is_no_longer_the_unit() {
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        click(&mut rig);
        selected(&rig, "gh");
        run_selection(&mut rig);
        click(&mut rig);
        accessibility(&rig, Probe::Empty);
        // A trusted empty answer: no Cmd+C.
        assert_eq!(run_selection(&mut rig), ["release"]);
    }

    #[test]
    fn several_lines_are_pasted_and_erased_only_together_with_a_paste() {
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        click(&mut rig);
        selected(&rig, "gh\ngh");
        assert_eq!(
            run_selection(&mut rig),
            ["Paste", "pasted \"пр\\nпр\"", "select 2", "release"]
        );
        rig.shows("пр\nпр", false);
        assert_eq!(
            run_selection(&mut rig),
            [
                "type 5 ",
                "Paste",
                "pasted \"gh\\ngh\"",
                "select 1",
                "release"
            ]
        );
        // The clipboard is unusable: nothing is erased.
        pasted(&rig, Pasted::NoClipboard);
        rig.shows("gh\ngh", false);
        assert_eq!(run_selection(&mut rig), ["beep", "release"]);
    }

    #[test]
    fn a_failed_paste_changes_nothing_else_and_one_line_is_typed_without_a_clipboard() {
        let mut rig = Rig::new();
        front(&rig, "com.google.Chrome");
        click(&mut rig);
        selected(&rig, "gh");
        pasted(&rig, Pasted::NotFetched);
        assert_eq!(
            run_selection(&mut rig),
            ["Paste", "pasted \"пр\"", "beep", "release"]
        );
        pasted(&rig, Pasted::NoClipboard);
        click(&mut rig);
        // The wait for the first paste is over.
        age_the_wait(&rig);
        assert_eq!(
            run_selection(&mut rig),
            ["clipboard back", "type 0 пр", "select 2", "release"]
        );
    }

    #[test]
    fn the_clipboard_is_asked_where_accessibility_cannot_be_trusted() {
        let mut rig = Rig::new();
        front(&rig, "com.google.Chrome");
        // With a reported range several lines are the selection.
        click(&mut rig);
        rig.shows("", true);
        copies(&rig, Probe::Text("gh\ngh".into()), None);
        assert_eq!(
            run_selection(&mut rig),
            ["Copy", "Paste", "pasted \"пр\\nпр\"", "select 2", "release"]
        );
        rig.shows("", false);
        // A single line may be the one at the cursor: nothing is reported, so the sound.
        for line in ["gh", "gh\n"] {
            click(&mut rig);
            copies(&rig, Probe::Text(line.into()), None);
            assert_eq!(run_selection(&mut rig), ["Copy", "beep", "release"]);
        }
        // Nothing selected anywhere: nothing but the question.
        click(&mut rig);
        copies(&rig, Probe::Empty, None);
        assert_eq!(run_selection(&mut rig), ["Copy", "release"]);
    }

    #[test]
    fn vs_code_whole_line_copy_is_not_a_selection() {
        let mut rig = Rig::new();
        front(&rig, VSCODE);
        click(&mut rig);
        copies(&rig, Probe::Text("gh gh\n".into()), Some(true));
        assert_eq!(run_selection(&mut rig), ["Copy", "release"]);
        click(&mut rig);
        copies(&rig, Probe::Text("gh".into()), Some(false));
        assert_eq!(
            run_selection(&mut rig),
            ["Copy", "type 0 пр", "select 2", "release"]
        );
    }

    #[test]
    fn a_vs_code_copy_without_the_editor_note_never_reaches_the_terminal() {
        let mut rig = Rig::new();
        front(&rig, VSCODE);
        // Whatever Accessibility answers, in any interface language.
        for answer in [Probe::Empty, Probe::Unavailable, Probe::Text("gh".into())] {
            click(&mut rig);
            accessibility(&rig, answer);
            copies(&rig, Probe::Text("gh\ngh".into()), None);
            assert_eq!(run_selection(&mut rig), ["Copy", "beep", "release"]);
        }
    }

    #[test]
    fn an_unreadable_or_oversized_selection_gives_the_sound() {
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        click(&mut rig);
        accessibility(&rig, Probe::Unavailable);
        copies(&rig, Probe::Unavailable, None);
        assert_eq!(run_selection(&mut rig), ["Copy", "beep", "release"]);
    }

    #[test]
    fn a_ghostty_selection_in_the_typed_line_is_replaced_and_turned_back() {
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        rig.typed(&[5, 4, SPACE, 11]);
        click(&mut rig);
        selected(&rig, "gh");
        assert_eq!(
            run_selection(&mut rig),
            ["type 4 пр b", "select 2", "release"]
        );
        assert_eq!(
            run_selection(&mut rig),
            ["type 4 gh b", "select 1", "release"]
        );
    }

    #[test]
    fn a_terminal_selection_that_cannot_be_replaced_gives_the_sound() {
        // Not in the typed line.
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        interrupt(&mut rig);
        rig.typed(&[5]);
        click(&mut rig);
        selected(&rig, "hh");
        assert_eq!(run_selection(&mut rig), ["beep", "release"]);
        // Two clicks: the cursor may have moved, so it is sent to the end of the line first.
        click(&mut rig);
        selected(&rig, "g");
        screen_after(&rig, "");
        assert_eq!(
            run_selection(&mut rig),
            ["LineEnd", "type 1 п", "select 2", "release"]
        );
        // Terminal.app without a selected range to check the screen by: the sound.
        front(&rig, "com.apple.Terminal");
        rig.shared().forget();
        rig.typed(&[5]);
        click(&mut rig);
        accessibility(&rig, Probe::Empty);
        copies(&rig, Probe::Text("g".into()), None);
        assert_eq!(run_selection(&mut rig), ["Copy", "beep", "release"]);
    }

    #[test]
    fn nothing_is_changed_once_the_keys_are_released_or_after_a_click() {
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        click(&mut rig);
        selected(&rig, "gh");
        rig.worker.keys.gone.store(true, Ordering::Release);
        assert_eq!(run_selection(&mut rig), ["release"]);

        rig.worker.keys.gone.store(false, Ordering::Release);
        assert!(rig.trigger());
        click(&mut rig);
        assert_eq!(rig.work(), ["release"]);
    }

    #[test]
    fn turning_back_stops_when_the_screen_differs() {
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        click(&mut rig);
        selected(&rig, "gh");
        run_selection(&mut rig);
        rig.shows("something else", false);
        assert_eq!(run_selection(&mut rig), ["release"]);
    }

    #[test]
    fn safari_does_not_erase_a_finished_word_it_does_not_report() {
        // "gh " may have been expanded to something longer.
        for (id, expected) in [
            ("com.apple.Safari", &["release"][..]),
            (
                "com.google.Chrome",
                &["type 3 пр ", "select 2", "release"][..],
            ),
        ] {
            let mut rig = Rig::new();
            front(&rig, id);
            rig.typed(&[5, 4, SPACE]);
            assert!(rig.trigger());
            assert_eq!(rig.work(), expected, "{id}");
        }
    }

    fn focus(rig: &Rig, element: u64) {
        *rig.worker.screen.field.lock().unwrap() = Some(FieldId {
            pid: 1,
            window: 1,
            element,
        });
    }

    fn key_of(rig: &mut Rig, class: KeyClass) {
        let stroke = KeyStroke {
            code: 48,
            mods: Mods::default(),
            layout: EN,
        };
        let event = InputEvent::Key {
            stroke,
            class,
            t_ns: 0,
        };
        rig.engine.handle(&event, false);
        rig.work();
    }

    /// Types "gh " in field 1 of `id`; the worker identifies the field.
    fn typed_in_field(id: &str) -> Rig {
        let mut rig = Rig::new();
        front(&rig, id);
        focus(&rig, 1);
        rig.typed(&[5, 4, SPACE]);
        assert_eq!(rig.work(), Vec::<String>::new(), "no keys are released");
        rig
    }

    const RECALLED: [&str; 3] = ["type 3 пр ", "select 2", "release"];

    #[test]
    fn a_click_keeps_the_word_of_the_field() {
        let mut rig = typed_in_field(TEXTEDIT);
        click(&mut rig);
        rig.shows("a gh ", false);
        assert_eq!(run_selection(&mut rig), RECALLED);
        // It is the current line again, and survives the next click too.
        click(&mut rig);
        rig.shows("a пр ", false);
        assert_eq!(
            run_selection(&mut rig),
            ["type 3 gh ", "select 1", "release"]
        );
    }

    #[test]
    fn switching_away_and_back_keeps_the_word() {
        let mut rig = typed_in_field("com.google.Chrome");
        key_of(&mut rig, KeyClass::Switch);
        rig.engine.handle(&InputEvent::FocusChanged, false);
        // Another application, with a word of its own.
        front(&rig, TEXTEDIT);
        focus(&rig, 2);
        rig.typed(&[11]);
        rig.work();
        front(&rig, "com.google.Chrome");
        rig.engine.handle(&InputEvent::FocusChanged, false);
        focus(&rig, 1);
        rig.shows("gh ", false);
        assert_eq!(
            run_selection(&mut rig),
            ["type 3 пр ", "select 2", "release"]
        );
    }

    #[test]
    fn nothing_without_the_same_field_and_the_same_text() {
        let mut rig = typed_in_field(TEXTEDIT);
        click(&mut rig);
        rig.shows("gh ", false);
        focus(&rig, 2);
        assert_eq!(run_selection(&mut rig), ["release"], "another field");
        *rig.worker.screen.field.lock().unwrap() = None;
        assert_eq!(run_selection(&mut rig), ["release"], "not identified");
        focus(&rig, 1);
        rig.shows("laugh ", false);
        assert_eq!(run_selection(&mut rig), ["release"], "another word");
        *rig.worker.screen.at.lock().unwrap() = AtCursor::default();
        assert_eq!(run_selection(&mut rig), ["release"], "not read");
        rig.shows("gh ", true);
        assert_eq!(run_selection(&mut rig), ["release"], "selected");
    }

    #[test]
    fn a_selection_comes_before_the_remembered_word() {
        let mut rig = typed_in_field(TEXTEDIT);
        click(&mut rig);
        rig.shows("gh ", false);
        selected(&rig, "hg");
        assert_eq!(
            run_selection(&mut rig),
            ["type 0 рп", "select 2", "release"]
        );
    }

    #[test]
    fn edits_interruptions_and_unidentified_fields_lose_the_memory() {
        for class in [KeyClass::Unseen, KeyClass::Reset, KeyClass::Backspace] {
            let mut rig = typed_in_field(TEXTEDIT);
            click(&mut rig);
            key_of(&mut rig, class);
            rig.shows("gh ", false);
            // Backspace leaves the state "typed": a click makes the trigger ask again.
            click(&mut rig);
            assert_eq!(run_selection(&mut rig), ["release"], "{class:?}");
        }
        // Secure input and missed keys.
        let mut rig = typed_in_field(TEXTEDIT);
        click(&mut rig);
        rig.shared().forget();
        rig.shows("gh ", false);
        assert_eq!(run_selection(&mut rig), ["release"]);
        // The field could not be identified while typing.
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        rig.typed(&[5, 4, SPACE]);
        rig.work();
        click(&mut rig);
        focus(&rig, 1);
        rig.shows("gh ", false);
        assert_eq!(run_selection(&mut rig), ["release"]);
        // Identified only after the click: it is not known where the word was typed.
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        focus(&rig, 1);
        rig.typed(&[5, 4, SPACE]);
        click(&mut rig);
        rig.shows("gh ", false);
        rig.work();
        assert_eq!(run_selection(&mut rig), ["release"]);
    }

    #[test]
    fn terminals_and_code_editors_keep_the_reset_on_a_click() {
        for id in [VSCODE, "com.apple.dt.Xcode", "com.apple.Terminal", GHOSTTY] {
            let mut rig = typed_in_field(id);
            click(&mut rig);
            assert!(rig.shared().line().memory.is_empty(), "{id}");
        }
    }

    #[test]
    fn a_replaced_selection_is_turned_back_after_a_click_in_the_same_field() {
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        focus(&rig, 1);
        click(&mut rig);
        selected(&rig, "gh hg");
        run_selection(&mut rig);
        click(&mut rig);
        accessibility(&rig, Probe::Empty);
        rig.shows("x пр", false);
        assert_eq!(run_selection(&mut rig), ["release"], "other text");
        focus(&rig, 2);
        rig.shows("x пр рп", false);
        assert_eq!(run_selection(&mut rig), ["release"], "another field");
        focus(&rig, 1);
        assert_eq!(
            run_selection(&mut rig),
            ["type 5 gh hg", "select 1", "release"]
        );
    }

    fn editable(rig: &Rig, answer: Option<bool>) {
        *rig.worker.screen.editable.lock().unwrap() = answer;
    }

    #[test]
    fn a_cursor_in_visible_text_means_nothing_is_selected() {
        let mut rig = Rig::new();
        front(&rig, "com.google.Chrome");
        click(&mut rig);
        copies(&rig, Probe::Text("gh gh".into()), None);
        rig.shows("gh gh", false);
        assert_eq!(run_selection(&mut rig), ["release"], "no Cmd+C at all");
        // At the start of the text, and after eight blanks.
        for before in ["", "        "] {
            rig.shows(before, false);
            rig.worker.screen.at.lock().unwrap().after = Some("gh gh".into());
            assert_eq!(run_selection(&mut rig), ["release"], "{before:?}");
        }
        // Nothing reported: a single line is not guessed about, also in an unlisted one.
        for id in ["com.google.Chrome", "org.example.editor", "md.obsidian"] {
            front(&rig, id);
            click(&mut rig);
            *rig.worker.screen.at.lock().unwrap() = AtCursor::default();
            assert_eq!(run_selection(&mut rig), ["Copy", "beep", "release"], "{id}");
        }
        // A reported range is a selection; so is a copy of an application measured safe.
        rig.shows("", true);
        assert_eq!(
            run_selection(&mut rig),
            ["Copy", "type 0 пр пр", "select 2", "release"]
        );
        front(&rig, TEXTEDIT);
        click(&mut rig);
        accessibility(&rig, Probe::Unavailable);
        *rig.worker.screen.at.lock().unwrap() = AtCursor::default();
        assert_eq!(
            run_selection(&mut rig),
            ["Copy", "type 0 пр пр", "select 2", "release"]
        );
    }

    #[test]
    fn indented_lines_are_not_erased_by_counting_in_a_code_editor() {
        let mut rig = Rig::new();
        front(&rig, VSCODE);
        click(&mut rig);
        copies(&rig, Probe::Text("gh\n    gh".into()), Some(false));
        assert!(run_selection(&mut rig).contains(&"select 2".to_string()));
        assert_eq!(run_selection(&mut rig), ["release"]);
    }

    #[test]
    fn a_web_application_that_shows_nothing_is_not_turned_back() {
        let mut rig = Rig::new();
        front(&rig, "com.microsoft.teams2");
        click(&mut rig);
        selected(&rig, "gh");
        run_selection(&mut rig);
        assert_eq!(run_selection(&mut rig), ["release"]);
    }

    #[test]
    fn no_shortcut_once_the_hold_ended_while_the_clipboard_was_saved() {
        let mut rig = Rig::new();
        front(&rig, "com.google.Chrome");
        click(&mut rig);
        let gone = rig.worker.keys.gone.clone();
        *rig.worker.clipboard.slow.lock().unwrap() = Some(gone.clone());
        // Before Cmd+C.
        assert_eq!(run_selection(&mut rig), ["release"]);
        // Before Cmd+V.
        gone.store(false, Ordering::Release);
        selected(&rig, "gh");
        click(&mut rig);
        assert_eq!(run_selection(&mut rig), ["release"]);
    }

    #[test]
    fn a_selection_where_nothing_can_be_edited_gives_the_sound() {
        let mut rig = Rig::new();
        front(&rig, "com.tinyspeck.slackmacgap");
        click(&mut rig);
        selected(&rig, "gh");
        editable(&rig, Some(false));
        assert_eq!(run_selection(&mut rig), ["beep", "release"]);
        // Not known: pasted, never typed.
        editable(&rig, None);
        click(&mut rig);
        assert_eq!(
            run_selection(&mut rig),
            ["Paste", "pasted \"пр\"", "select 2", "release"]
        );
    }

    #[test]
    fn password_managers_remote_desktops_and_spreadsheet_cells_are_left_alone() {
        for id in [
            "org.keepassxc.keepassxc",
            "com.philandro.anydesk",
            "com.microsoft.Excel",
            "com.apple.ScreenSharing",
        ] {
            let mut rig = Rig::new();
            front(&rig, id);
            click(&mut rig);
            copies(&rig, Probe::Text("gh".into()), None);
            assert_eq!(run_selection(&mut rig), ["release"], "{id}");
        }
    }

    #[test]
    fn queued_requests_do_not_get_ahead_of_a_trigger() {
        let mut rig = typed_in_field(TEXTEDIT);
        click(&mut rig);
        rig.shows("gh ", false);
        assert!(rig.trigger());
        let operation = rig.jobs.try_recv().unwrap();
        let queued = [
            Job::Identify(1),
            Job::Forget,
            Job::Identify(2),
            Job::Forget,
            operation,
        ];
        let order: Vec<String> = in_order(queued.into_iter())
            .iter()
            .map(|job| match job {
                Job::Forget => "forget".into(),
                Job::Identify(serial) => format!("identify {serial}"),
                Job::Operation(_) => "operation".into(),
                Job::Settle(_) => "settle".into(),
                Job::Press(_) => "press".into(),
                Job::Home(_) => "home".into(),
                Job::TakeUp(_) => "take up".into(),
                Job::CopyAgain => "copy again".into(),
                Job::Watch => "watch".into(),
            })
            .collect();
        assert_eq!(order, ["forget", "operation", "identify 2"]);
    }

    #[test]
    fn replaced_text_is_dropped_from_memory_when_something_happens() {
        let mut rig = Rig::new();
        front(&rig, TEXTEDIT);
        click(&mut rig);
        selected(&rig, "gh");
        run_selection(&mut rig);
        assert!(rig.shared().line().replaced.is_some());
        click(&mut rig);
        assert!(rig.shared().line().replaced.is_none());
    }

    /// A paste in Chrome that the page did not take; field 1.
    fn awaiting_a_paste() -> Rig {
        let mut rig = Rig::new();
        front(&rig, "com.google.Chrome");
        focus(&rig, 1);
        click(&mut rig);
        selected(&rig, "gh");
        pasted(&rig, Pasted::NotFetched);
        assert_eq!(
            run_selection(&mut rig),
            ["Paste", "pasted \"пр\"", "beep", "release"]
        );
        rig
    }

    fn followed(rig: &mut Rig) -> Vec<String> {
        rig.worker.follow_up();
        rig.work()
    }

    fn age_the_wait(rig: &Rig) {
        rig.shared().awaited().as_mut().unwrap().since -= planner::PASTE_GRACE;
    }

    const BACK: [&str; 1] = ["clipboard back"];

    #[test]
    fn the_wait_for_a_paste_ends_in_another_application_or_field() {
        let mut rig = awaiting_a_paste();
        assert_eq!(followed(&mut rig), Vec::<String>::new());
        front(&rig, TEXTEDIT);
        assert_eq!(followed(&mut rig), BACK);

        let mut rig = awaiting_a_paste();
        click(&mut rig);
        focus(&rig, 2);
        assert_eq!(followed(&mut rig), BACK);
    }

    #[test]
    fn in_the_same_field_the_wait_ends_at_an_action_after_a_while() {
        let mut rig = awaiting_a_paste();
        click(&mut rig);
        assert_eq!(followed(&mut rig), Vec::<String>::new());
        age_the_wait(&rig);
        assert_eq!(followed(&mut rig), BACK);
    }

    #[test]
    fn a_trigger_during_the_wait_is_answered() {
        let mut rig = awaiting_a_paste();
        click(&mut rig);
        assert_eq!(run_selection(&mut rig), ["beep", "release"]);
        age_the_wait(&rig);
        pasted(&rig, Pasted::Done);
        assert_eq!(
            run_selection(&mut rig),
            [
                "clipboard back",
                "Paste",
                "pasted \"пр\"",
                "select 2",
                "release"
            ]
        );
    }

    #[test]
    fn quitting_puts_the_clipboard_back() {
        let mut rig = awaiting_a_paste();
        let (done, settled) = mpsc::channel();
        rig.worker.perform(Job::Settle(done));
        assert!(settled.try_recv().is_ok());
        assert_eq!(rig.work(), BACK);
    }

    #[test]
    fn any_key_or_change_of_application_counts_as_an_action_of_the_user() {
        let mut rig = Rig::new();
        front(&rig, "com.google.Chrome");
        click(&mut rig);
        assert_eq!(run_selection(&mut rig), ["Copy", "release"]);
        let acted = |rig: &Rig| {
            rig.worker.follow_up();
            rig.worker.clipboard.acted.load(Ordering::Acquire)
        };
        assert!(!acted(&rig), "the trigger itself is not one");
        rig.typed(&[5]);
        assert!(acted(&rig), "a letter");
        for event in [InputEvent::FocusChanged, InputEvent::Interrupted] {
            click(&mut rig);
            run_selection(&mut rig);
            rig.engine.handle(&event, false);
            assert!(acted(&rig), "{event:?}");
        }
    }

    #[test]
    fn esc_closes_the_panel_and_is_not_passed_on() {
        let mut rig = Rig::new();
        let closed = Arc::new(AtomicU32::new(0));
        let count = closed.clone();
        rig.engine.close_panel = Box::new(move || {
            count.fetch_add(1, Ordering::AcqRel);
        });
        let key = |code, mods| InputEvent::Key {
            stroke: KeyStroke {
                code,
                mods,
                layout: EN,
            },
            class: KeyClass::Reset,
            t_ns: 0,
        };
        let plain = Mods::default();
        let option = Mods {
            option: true,
            ..plain
        };
        assert!(
            !rig.engine.closes_panel(&key(ESCAPE_CODE, plain)),
            "no panel"
        );
        rig.shared().set_panel_shown(true);
        assert!(!rig.engine.closes_panel(&key(36, plain)), "another key");
        assert!(!rig.engine.closes_panel(&key(ESCAPE_CODE, option)));
        assert!(rig.engine.closes_panel(&key(ESCAPE_CODE, plain)));
        assert_eq!(closed.load(Ordering::Acquire), 1);
    }

    const TERMINAL: &str = "com.apple.Terminal";

    /// "gh hb" typed in Terminal.app, then `clicks` mouse downs; `selection` is selected and
    /// `after` follows it on the screen.
    fn terminal_selection(clicks: usize, selection: &str, after: &str) -> Rig {
        let mut rig = Rig::new();
        front(&rig, TERMINAL);
        rig.typed(&[5, 4, SPACE, 4, 11]);
        for _ in 0..clicks {
            click(&mut rig);
        }
        selected(&rig, selection);
        screen_after(&rig, after);
        rig
    }

    fn screen_after(rig: &Rig, after: &str) {
        *rig.worker.screen.at.lock().unwrap() = AtCursor {
            selected: true,
            after: Some(after.into()),
            ..AtCursor::default()
        };
    }

    #[test]
    fn terminal_app_replaces_a_selection_of_the_typed_command_and_turns_it_back() {
        // A drag, and a double click.
        for clicks in [1, 2] {
            let mut rig = terminal_selection(clicks, "gh", " hb\n\n");
            assert_eq!(
                run_selection(&mut rig),
                ["type 5 пр hb", "select 2", "release"],
                "{clicks}"
            );
            assert_eq!(
                run_selection(&mut rig),
                ["type 5 gh hb", "select 1", "release"]
            );
        }
    }

    #[test]
    fn terminal_app_gives_the_sound_for_any_other_selection() {
        let sound = ["beep", "release"];
        // Twice in the command.
        let mut rig = terminal_selection(1, "h", " hb");
        assert_eq!(run_selection(&mut rig), sound);
        // The same text in earlier output or in a full-screen program: more follows it.
        let mut rig = terminal_selection(1, "gh", " hb\n$ gh hb");
        assert_eq!(run_selection(&mut rig), sound);
        // Not in the command at all.
        let mut rig = terminal_selection(1, "bb", "");
        assert_eq!(run_selection(&mut rig), sound);
        // Nothing typed.
        let mut rig = Rig::new();
        front(&rig, TERMINAL);
        click(&mut rig);
        selected(&rig, "gh");
        screen_after(&rig, "");
        assert_eq!(run_selection(&mut rig), sound);
        // A command recalled with the arrows.
        let mut rig = terminal_selection(0, "gh", " hb");
        key_of(&mut rig, KeyClass::Unseen);
        click(&mut rig);
        assert_eq!(run_selection(&mut rig), sound);
    }

    /// The one record since the last call: path, read, outcome and rule.
    fn record(rig: &Rig) -> (Record, [&'static str; 4]) {
        let mut records = rig.records.lock().unwrap();
        assert_eq!(records.len(), 1, "one line per trigger: {records:?}");
        let record = records.pop().unwrap();
        let d = record.details;
        let names = [
            d.path.name(),
            d.read.name(),
            d.outcome.name(),
            d.rule.name(),
        ];
        (record, names)
    }

    fn ignored(rig: &mut Rig, rule: &str) {
        assert!(!rig.trigger());
        assert_eq!(record(rig).1, ["none", "not_read", "ignored", rule]);
    }

    #[test]
    fn every_early_return_is_recorded_once() {
        let mut rig = Rig::new();
        rig.typed(&[SPACE]);
        ignored(&mut rig, "nothing_remembered");
        rig.typed(&[5]);
        rig.shared().set_panel_shown(true);
        ignored(&mut rig, "panel_open");
        rig.shared().set_panel_shown(false);
        for (settings, rule) in [
            (
                Settings {
                    enabled: false,
                    ..Settings::default()
                },
                "switched_off",
            ),
            (
                Settings {
                    excluded_apps: vec![String::new()],
                    ..Settings::default()
                },
                "excluded_application",
            ),
        ] {
            rig.shared().settings.store(Arc::new(settings));
            ignored(&mut rig, rule);
        }
        rig.shared().settings.store(Arc::default());
        rig.engine.layouts.current.store(OTHER.0, Ordering::Release);
        ignored(&mut rig, "layout_outside_pair");
        rig.engine.layouts.current.store(EN.0, Ordering::Release);
        rig.double_shift(true);
        assert_eq!(record(&rig).1[3], "replayed_trigger");
        assert!(rig.trigger());
        ignored(&mut rig, "operation_running");
        rig.work();
        assert_eq!(record(&rig).1, ["last_word", "not_read", "converted", "-"]);

        let mut rig = Rig::with_secure(|| true);
        rig.typed(&[5]);
        ignored(&mut rig, "secure_input");
    }

    #[test]
    fn a_ghostty_attempt_that_finds_nothing_leaves_a_trace_without_text() {
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        rig.typed(&[5, 4]);
        click(&mut rig);
        accessibility(&rig, Probe::Empty);
        run_selection(&mut rig);
        let (record, names) = record(&rig);
        assert_eq!(
            names,
            [
                "selection",
                "trusted_empty",
                "nothing",
                "no_field_memory_in_this_application"
            ]
        );
        let d = record.details;
        assert_eq!((d.typed, d.clicks, d.ax.name()), (2, 1, "empty"));
    }

    #[test]
    fn terminal_refusals_name_their_rule() {
        let run = |mut rig: Rig| {
            run_selection(&mut rig);
            let (record, names) = record(&rig);
            let line = record.to_string();
            for text in ["gh", "hb", "bb", "пр"] {
                assert!(!line.replace("ghostty", "").contains(text), "{line}");
            }
            (names[2], names[3], record.details.matches)
        };
        let refused = |rule, matches| ("refused", rule, matches);
        assert_eq!(
            run(terminal_selection(1, "bb", "")),
            refused("terminal_text_not_in_typed_command", 0)
        );
        assert_eq!(
            run(terminal_selection(1, "h", "")),
            refused("terminal_text_found_more_than_once", 2)
        );
        assert_eq!(
            run(terminal_selection(1, "gh", "x")),
            refused("terminal_text_after_selection_differs", 1)
        );
        assert_eq!(
            run(terminal_selection(2, "gh", " hb")),
            ("converted", "-", 1)
        );
        for (id, clicks, rule) in [("com.googlecode.iterm2", 1, "terminal_not_supported")] {
            let mut rig = terminal_selection(0, "gh", " hb");
            rig.shared().forget();
            front(&rig, id);
            rig.typed(&[5, 4, SPACE, 4, 11]);
            for _ in 0..clicks {
                click(&mut rig);
            }
            assert_eq!(run(rig), refused(rule, 1), "{id}");
        }
        let mut rig = Rig::new();
        front(&rig, TERMINAL);
        click(&mut rig);
        selected(&rig, "gh");
        assert_eq!(run(rig), refused("terminal_nothing_typed", 0));
    }

    #[test]
    fn other_outcomes_are_named() {
        let mut rig = Rig::new();
        front(&rig, "com.google.Chrome");
        let run = |rig: &mut Rig, probe: Probe| {
            click(rig);
            copies(rig, probe, None);
            run_selection(rig);
            record(rig).1
        };
        assert_eq!(
            run(&mut rig, Probe::Empty)[1..],
            ["copy_nothing", "nothing", "field_memory_empty"]
        );
        assert_eq!(
            run(&mut rig, Probe::Text("gh".into()))[1..],
            [
                "single_line_not_on_allow_list",
                "refused",
                "selection_cannot_be_used"
            ]
        );
        rig.shows("", true);
        assert_eq!(
            run(&mut rig, Probe::Text("12\n34".into()))[1..],
            ["copy", "nothing", "nothing_to_convert"]
        );
        // A failure is recorded too.
        let mut rig = Rig::new();
        rig.worker.injector.fail = true;
        rig.typed(&[5]);
        assert!(rig.trigger());
        rig.work();
        assert_eq!(record(&rig).1[3], "operation_failed");
    }

    /// The jobs that do not start an operation.
    fn serve(rig: &mut Rig) {
        while let Ok(job) = rig.jobs.try_recv() {
            rig.worker.perform(job);
        }
    }

    fn dragged(rig: &mut Rig) {
        click(rig);
        // The worker takes the count while the button is down.
        serve(rig);
        rig.engine.handle(&InputEvent::Dragged { t_ns: 0 }, false);
    }

    /// The program in the terminal copies `text`.
    fn program_copies(rig: &Rig, text: &str, miss: Option<CopyMiss>) {
        rig.worker.clipboard.count.fetch_add(1, Ordering::AcqRel);
        *rig.worker.clipboard.text.lock().unwrap() = Copied {
            probe: if miss.is_some() {
                Probe::Empty
            } else {
                Probe::Text(text.into())
            },
            from_empty_selection: None,
            miss,
        };
    }

    fn enter(rig: &mut Rig) {
        key_event(rig, 36, KeyClass::NewLine);
    }

    /// Ctrl+C: the line is known from here.
    fn interrupt(rig: &mut Rig) {
        key_event(rig, 8, KeyClass::NewLine);
    }

    /// Seven keys, "gh hbgh", typed in `id` on a new command line.
    fn prompt(id: &str) -> Rig {
        let mut rig = Rig::new();
        front(&rig, id);
        interrupt(&mut rig);
        enter(&mut rig);
        rig.typed(&[5, 4, SPACE, 4, 11, 5, 4]);
        rig
    }

    fn key_event(rig: &mut Rig, code: u16, class: KeyClass) {
        let stroke = KeyStroke {
            code,
            mods: Mods::default(),
            layout: EN,
        };
        rig.engine.handle(
            &InputEvent::Key {
                stroke,
                class,
                t_ns: 0,
            },
            false,
        );
    }

    const REPLACED: [&str; 3] = ["type 4 риgh", "select 2", "release"];

    #[test]
    fn a_selection_the_program_copied_is_replaced_from_the_end_and_turned_back() {
        let mut rig = prompt(GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        assert_eq!(
            run_selection(&mut rig),
            ["type 4 риgh", "select 2", "release"]
        );
        let (record, names) = record(&rig);
        assert_eq!(
            names,
            ["drag_clipboard", "clipboard_after_drag", "converted", "-"]
        );
        let d = record.details;
        assert_eq!((d.typed, d.selected, d.matches), (7, 2, 1));
        assert_eq!(
            run_selection(&mut rig),
            ["type 4 hbgh", "select 1", "release"]
        );
    }

    #[test]
    fn clipboard_text_that_does_not_pass_gives_the_sound() {
        let refused = |rig: &mut Rig, rule: &str| {
            assert_eq!(run_selection(rig), ["beep", "release"], "{rule}");
            let (record, names) = record(rig);
            assert_eq!(names, ["drag_clipboard", "not_read", "refused", rule]);
            assert!(!record.to_string().contains("hb"));
        };
        for (text, miss, rule) in [
            ("gh", None, "terminal_text_found_more_than_once"),
            ("bb", None, "terminal_text_not_in_typed_command"),
            ("hb\n", None, "drag_selection_several_lines"),
            ("hb\ngh", None, "drag_selection_several_lines"),
            ("hb", Some(CopyMiss::Concealed), "drag_clipboard_concealed"),
            (
                "hb",
                Some(CopyMiss::NotText),
                "drag_clipboard_not_plain_text",
            ),
        ] {
            let mut rig = prompt(GHOSTTY);
            dragged(&mut rig);
            program_copies(&rig, text, miss);
            refused(&mut rig, rule);
        }
        // Nothing copied, or copied before the drag only.
        let mut rig = prompt(GHOSTTY);
        program_copies(&rig, "hb", None);
        dragged(&mut rig);
        refused(&mut rig, "drag_clipboard_not_changed");
        // Something else was put there later.
        let mut rig = prompt(GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        assert!(rig.worker.follow_up());
        thread::sleep(drag::COPY_WINDOW + Duration::from_millis(20));
        program_copies(&rig, "hb", None);
        refused(&mut rig, "drag_clipboard_changed_again");
    }

    #[test]
    fn copying_again_by_hand_keeps_the_drag() {
        let mut rig = prompt(GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        assert!(rig.worker.follow_up());
        thread::sleep(drag::COPY_WINDOW + Duration::from_millis(20));
        key_event(&mut rig, 8, KeyClass::Copy);
        serve(&mut rig);
        program_copies(&rig, "hb", None);
        assert_eq!(
            run_selection(&mut rig),
            ["type 4 риgh", "select 2", "release"]
        );
    }

    #[test]
    fn without_a_drag_or_with_nothing_typed_the_clipboard_is_not_used() {
        // A click only.
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        program_copies(&rig, "hb", None);
        assert_eq!(run_selection(&mut rig), ["release"]);
        assert_eq!(record(&rig).1[1], "trusted_empty");
        // A key after the drag.
        let mut rig = prompt(GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        rig.typed(&[5]);
        assert!(rig.trigger());
        assert!(!rig.work().contains(&"LineEnd".to_owned()));
        assert_eq!(record(&rig).1[0], "last_word");
        // A drag in the output with nothing typed stays silent.
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        assert_eq!(run_selection(&mut rig), ["release"]);
    }

    #[test]
    fn a_line_end_is_sent_only_where_the_cursor_is_unsure() {
        // Terminal.app's own selection, dragged: as before.
        let mut rig = prompt(TERMINAL);
        dragged(&mut rig);
        selected(&rig, "hb");
        screen_after(&rig, "gh");
        assert_eq!(
            run_selection(&mut rig),
            ["type 4 риgh", "select 2", "release"]
        );
        // Ghostty's own selection: not after a plain drag, but after a double click.
        for (clicks, expected) in [(1, 3), (2, 4)] {
            let mut rig = prompt(GHOSTTY);
            for _ in 0..clicks {
                click(&mut rig);
            }
            selected(&rig, "hb");
            if clicks == 2 {
                screen_after(&rig, "gh");
            }
            let done = run_selection(&mut rig);
            assert_eq!(done.len(), expected, "{done:?}");
            assert_eq!(done[0] == "LineEnd", clicks == 2);
        }
    }

    /// The sound, nothing typed, and this rule in the log.
    fn sound(rig: &mut Rig, rule: &str) {
        assert_eq!(run_selection(rig), ["beep", "release"], "{rule}");
        assert_eq!(record(rig).1[2..], ["refused", rule]);
    }

    const UNKNOWN: &str = "terminal_line_not_typed_from_its_start";

    #[test]
    fn a_line_not_typed_from_its_start_is_never_erased_from_its_end() {
        fn option_b(rig: &mut Rig) {
            let stroke = KeyStroke {
                code: 11,
                mods: Mods {
                    option: true,
                    ..Mods::default()
                },
                layout: EN,
            };
            let event = InputEvent::Key {
                stroke,
                class: KeyClass::Character,
                t_ns: 0,
            };
            rig.engine.handle(&event, false);
        }
        type Happens = fn(&mut Rig);
        let cases: [(&str, Happens); 9] = [
            ("back to a draft and click into it", |rig| {
                rig.engine.handle(&InputEvent::FocusChanged, false);
                click(rig);
            }),
            ("Option+click", |rig| {
                rig.engine.handle(&InputEvent::Interrupted, false);
            }),
            ("arrow, then Shift+Enter", |rig| {
                key_event(rig, 123, KeyClass::Unseen);
                key_event(rig, 36, KeyClass::Reset);
            }),
            ("Shift+Enter", |rig| key_event(rig, 36, KeyClass::Reset)),
            ("Esc, then B", |rig| {
                key_event(rig, 53, KeyClass::Reset);
                rig.typed(&[11]);
            }),
            ("Option+B", option_b),
            ("paste", |rig| key_event(rig, 9, KeyClass::Unseen)),
            ("a backslash, then Enter", |rig| {
                rig.typed(&[42]);
                enter(rig);
            }),
            ("a click into the empty line", |rig| {
                enter(rig);
                click(rig);
            }),
        ];
        for (name, happens) in cases {
            // Dragged, the program owns the selection.
            let mut rig = prompt(GHOSTTY);
            happens(&mut rig);
            rig.typed(&[SPACE, 4, 11]);
            dragged(&mut rig);
            program_copies(&rig, "hb", None);
            assert_eq!(run_selection(&mut rig), ["beep", "release"], "{name}");
            let rule = if name.starts_with("back to a draft") {
                "terminal_line_continued_after_switching_application"
            } else {
                UNKNOWN
            };
            assert_eq!(record(&rig).1[3], rule, "{name}");
            // Double clicked, the terminal reports the selection.
            let mut rig = prompt(GHOSTTY);
            happens(&mut rig);
            rig.typed(&[SPACE, 4, 11]);
            click(&mut rig);
            click(&mut rig);
            selected(&rig, "hb");
            screen_after(&rig, "");
            assert_eq!(run_selection(&mut rig), ["beep", "release"], "{name}");
            assert_eq!(record(&rig).1[3], rule, "{name}");
        }
        // A second Enter makes the line known again.
        let mut rig = prompt(GHOSTTY);
        key_event(&mut rig, 123, KeyClass::Unseen);
        enter(&mut rig);
        enter(&mut rig);
        rig.typed(&[4, 11]);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        assert_eq!(
            run_selection(&mut rig),
            ["type 2 ри", "select 2", "release"]
        );
        // Longer than what is remembered.
        let mut rig = prompt(GHOSTTY);
        rig.typed(&[5; 300]);
        rig.typed(&[SPACE, 4, 11]);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        sound(&mut rig, UNKNOWN);
        // Typed after a click: the keys may be out of order.
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        rig.typed(&[5]);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        sound(&mut rig, "terminal_clicks_before_the_drag");
    }

    #[test]
    fn the_screen_is_checked_where_the_terminal_reports_the_selection() {
        // Terminal.app cannot say where a selection of the program stands.
        let mut rig = prompt(TERMINAL);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        sound(&mut rig, "terminal_no_selected_range");
        // Ghostty: other text follows, after a plain drag and after a double click.
        for clicks in [1, 2] {
            let mut rig = prompt(GHOSTTY);
            for _ in 0..clicks {
                click(&mut rig);
            }
            selected(&rig, "hb");
            screen_after(&rig, "gh please");
            sound(&mut rig, "terminal_text_after_selection_differs");
        }
        // Before Ctrl+E the screen must be readable.
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        click(&mut rig);
        selected(&rig, "hb");
        sound(&mut rig, "terminal_no_selected_range");
        // A read that is full may have cut off what follows.
        for id in [GHOSTTY, TERMINAL] {
            let mut rig = prompt(id);
            click(&mut rig);
            selected(&rig, "hb");
            screen_after(&rig, &format!("gh{}", " ".repeat(600)));
            sound(&mut rig, "terminal_text_after_selection_differs");
        }
    }

    #[test]
    fn short_texts_double_clicks_and_blank_starts_give_the_sound() {
        let mut rig = prompt(GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, "b", None);
        sound(&mut rig, "drag_selection_too_short");
        // A double click where the program owns the selection.
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        click(&mut rig);
        sound(&mut rig, "terminal_double_click_selection_not_readable");
        // Turning back text that begins with a blank.
        let mut rig = prompt(GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, " hb", None);
        assert_eq!(run_selection(&mut rig)[0], "type 5  риgh");
        record(&rig);
        sound(&mut rig, "turn_back_not_verified");
    }

    #[test]
    fn late_or_interrupted_presses_change_nothing() {
        // The application in front changes while the button is down.
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        serve(&mut rig);
        rig.engine.handle(&InputEvent::FocusChanged, false);
        rig.engine.handle(&InputEvent::Dragged { t_ns: 0 }, false);
        program_copies(&rig, "hb", None);
        assert_eq!(run_selection(&mut rig), ["release"]);
        // The worker takes the count only after the button went up.
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        rig.engine.handle(&InputEvent::Dragged { t_ns: 0 }, false);
        program_copies(&rig, "hb", None);
        sound(&mut rig, "drag_clipboard_not_changed");
        // The worker is busy for the whole time the copy is watched for.
        let mut rig = prompt(GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        thread::sleep(drag::COPY_WINDOW + Duration::from_millis(20));
        sound(&mut rig, "drag_clipboard_changed_again");
    }

    /// Types "hb" after `rig`'s line, drags over it and asks: what was done, and the rule.
    fn drag_hb(rig: &mut Rig) -> (Vec<String>, &'static str) {
        rig.typed(&[SPACE, 4, 11]);
        dragged(rig);
        program_copies(rig, "hb", None);
        let done = run_selection(rig);
        (done, record(rig).1[3])
    }

    const CONVERTED: [&str; 3] = ["type 2 ри", "select 2", "release"];

    #[test]
    fn an_enter_on_an_unknown_line_does_not_make_it_known() {
        fn arrow_then(rig: &mut Rig, codes: &[u16]) {
            key_event(rig, 123, KeyClass::Unseen);
            rig.typed(codes);
            enter(rig);
        }
        // A suggestion, a question or a backslash takes the Enter.
        for codes in [&[5_u16, 4][..], &[], &[42]] {
            let mut rig = prompt(GHOSTTY);
            arrow_then(&mut rig, codes);
            assert_eq!(drag_hb(&mut rig).1, UNKNOWN, "{codes:?}");
            // The next Enter does, and so does Ctrl+C.
            enter(&mut rig);
            assert_eq!(drag_hb(&mut rig).0, CONVERTED, "{codes:?}");
            let mut rig = prompt(GHOSTTY);
            arrow_then(&mut rig, codes);
            interrupt(&mut rig);
            assert_eq!(drag_hb(&mut rig).0, CONVERTED, "{codes:?}");
        }
        // Back from another application: one Enter is not enough, and the log says why.
        let switched = "terminal_line_continued_after_switching_application";
        let mut rig = prompt(GHOSTTY);
        rig.engine.handle(&InputEvent::FocusChanged, false);
        assert_eq!(drag_hb(&mut rig).1, switched);
        enter(&mut rig);
        assert_eq!(drag_hb(&mut rig).1, switched);
        enter(&mut rig);
        assert_eq!(drag_hb(&mut rig).0, CONVERTED);
    }

    #[test]
    fn other_buttons_other_places_and_a_second_line_give_the_sound() {
        // A right click or a menu bar click: a paste may follow.
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        rig.engine.handle(&InputEvent::MouseEdit { t_ns: 0 }, false);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        sound(&mut rig, UNKNOWN);
        // Another tab: the focused element is not the one the word was typed in.
        let field = |element| {
            Some(FieldId {
                pid: 1,
                window: 1,
                element,
            })
        };
        for (there, refused) in [(2, true), (1, false)] {
            let mut rig = prompt(GHOSTTY);
            *rig.worker.screen.field.lock().unwrap() = field(1);
            rig.typed(&[SPACE, 5]);
            serve(&mut rig);
            *rig.worker.screen.field.lock().unwrap() = field(there);
            click(&mut rig);
            dragged(&mut rig);
            program_copies(&rig, "hb", None);
            if refused {
                sound(&mut rig, "terminal_typed_in_another_field");
            } else {
                assert_eq!(run_selection(&mut rig)[0], "LineEnd");
            }
        }
        // Two lines.
        let mut rig = prompt(GHOSTTY);
        key_event(&mut rig, 36, KeyClass::Reset);
        assert_eq!(
            drag_hb(&mut rig),
            (vec!["beep".into(), "release".into()], UNKNOWN)
        );
    }

    #[test]
    fn a_second_word_can_be_dragged_after_a_conversion_or_a_refusal() {
        // "gh hbgh": "hb" first, then "gh " that now stands once.
        let mut rig = prompt(GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        assert_eq!(run_selection(&mut rig), REPLACED);
        record(&rig);
        dragged(&mut rig);
        program_copies(&rig, "gh ", None);
        assert_eq!(
            run_selection(&mut rig),
            ["type 7 пр риgh", "select 2", "release"]
        );
        record(&rig);
        // What is no longer there is refused with the sound.
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        sound(&mut rig, "terminal_text_not_in_typed_command");
        dragged(&mut rig);
        program_copies(&rig, "пр", None);
        // Drags that were copied leave the cursor: still no line end.
        assert!(run_selection(&mut rig)[0].starts_with("type "));
    }

    #[test]
    fn a_plain_drag_on_the_terminals_own_selection_stays_one_after_a_conversion() {
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        selected(&rig, "hb");
        assert_eq!(run_selection(&mut rig)[0], "type 4 риgh");
        click(&mut rig);
        selected(&rig, "ри");
        assert_eq!(run_selection(&mut rig)[0], "type 4 hbgh");
    }

    #[test]
    fn a_panel_state_that_stuck_does_not_keep_esc() {
        let rig = Rig::new();
        let esc = InputEvent::Key {
            stroke: KeyStroke {
                code: ESCAPE_CODE,
                mods: Mods::default(),
                layout: EN,
            },
            class: KeyClass::Reset,
            t_ns: 0,
        };
        // One Esc only until the panel is seen again.
        rig.shared().set_panel_shown(true);
        assert!(rig.engine.closes_panel(&esc));
        assert!(!rig.engine.closes_panel(&esc));
        rig.shared().set_panel_shown(true);
        assert!(rig.engine.closes_panel(&esc));
        // Not confirmed for too long.
        *rig.shared().panel_seen() = Instant::now().checked_sub(PANEL_FRESH);
        assert!(!rig.shared().panel_shown());
        assert!(!rig.engine.closes_panel(&esc));
    }

    #[test]
    fn several_copied_lines_need_proof_of_a_selection() {
        for (id, proven, converted) in [
            ("com.google.Chrome", false, false),
            ("com.google.Chrome", true, true),
            (TEXTEDIT, false, true),
        ] {
            let mut rig = Rig::new();
            front(&rig, id);
            click(&mut rig);
            *rig.worker.screen.at.lock().unwrap() = AtCursor {
                selected: proven,
                ..AtCursor::default()
            };
            accessibility(&rig, Probe::Unavailable);
            copies(&rig, Probe::Text("gh\nhg".into()), None);
            let done = run_selection(&mut rig);
            assert_eq!(
                done.contains(&"beep".to_owned()),
                !converted,
                "{id} {done:?}"
            );
            if !converted {
                let (record, names) = record(&rig);
                assert_eq!(
                    names[1..],
                    [
                        "several_lines_not_on_allow_list",
                        "refused",
                        "several_lines_without_proof_of_selection"
                    ]
                );
                assert!(!record.to_string().contains("gh"));
            }
        }
    }

    /// Claude Code's screen with `field` as the rows of its input field.
    fn claude_screen(field: &str) -> String {
        let rule = "\u{2500}".repeat(40);
        format!(
            "\u{23fa} Done.\n\n{rule}\n{field}\n{rule}\n  \u{23f5}\u{23f5} auto mode on (shift+tab)"
        )
    }

    fn on_screen(rig: &Rig, texts: &[&str]) {
        *rig.worker.screen.texts.lock().unwrap() = texts
            .iter()
            .map(|field| claude_screen(&format!("\u{276f}\u{a0}{field}")))
            .collect();
    }

    fn at_field(rig: &Rig, element: u64) {
        *rig.worker.screen.field.lock().unwrap() = Some(FieldId {
            pid: 1,
            window: 2,
            element,
        });
    }

    /// Back in Ghostty, so the line is not known; "gh hb" typed there.
    fn switched() -> Rig {
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        rig.engine.handle(&InputEvent::FocusChanged, false);
        rig.typed(&[5, 4, SPACE, 4, 11]);
        serve(&mut rig);
        rig
    }

    /// Drags over `selected` and asks: what was done, and the rule.
    fn drag_over(rig: &mut Rig, selected: &str) -> (Vec<String>, &'static str) {
        dragged(rig);
        program_copies(rig, selected, None);
        let done = run_selection(rig);
        (done, record(rig).1[3])
    }

    const SCREEN_CONVERTED: [&str; 3] = CONVERTED;

    fn refused_on_screen(mut rig: Rig, rule: &str) {
        let (done, why) = drag_over(&mut rig, "hb");
        assert_eq!(why, rule);
        assert_eq!(done, ["beep", "release"], "{rule}");
    }

    #[test]
    fn after_a_switch_a_matching_screen_is_enough() {
        let mut rig = switched();
        on_screen(&rig, &["older words gh hb"]);
        let (done, why) = drag_over(&mut rig, "hb");
        assert_eq!(done, SCREEN_CONVERTED);
        assert_eq!(why, "accepted_by_screen_text");
        // Another word of it goes the ordinary way.
        on_screen(&rig, &["older words gh ри"]);
        let (done, why) = drag_over(&mut rig, "gh");
        assert_eq!(done, ["type 5 пр ри", "select 2", "release"]);
        assert_eq!(why, "accepted_by_screen_text");
    }

    #[test]
    fn a_screen_that_does_not_end_with_the_typed_keys_gives_the_sound() {
        let differs = "screen_text_does_not_end_with_typed_keys";
        for field in [
            "gh hb and more",
            "gh hb /Users/me/dropped.png",
            "Try \"fix lint errors\"",
            "",
        ] {
            let rig = switched();
            on_screen(&rig, &[field]);
            refused_on_screen(rig, differs);
        }
        let rig = switched();
        on_screen(&rig, &["hb gh hb"]);
        refused_on_screen(rig, "terminal_text_found_more_than_once");
    }

    #[test]
    fn a_screen_without_one_row_field_gives_the_sound() {
        let several = "screen_prompt_field_has_several_rows";
        // Ctrl+E is needed after a click, and reaches only the end of a first line.
        for field in ["older\n  gh hb", "gh\n  hb", "gh hb\n"] {
            let mut rig = switched();
            click(&mut rig);
            on_screen(&rig, &[field]);
            refused_on_screen(rig, several);
        }
        let absent = "screen_prompt_field_not_found";
        for screen in ["% gh hb", "\u{276f} 1. gh hb\n──────────────"] {
            let rig = switched();
            *rig.worker.screen.texts.lock().unwrap() = [screen.to_string()].into();
            refused_on_screen(rig, absent);
        }
        // Nothing can be read at all.
        refused_on_screen(switched(), absent);
        // The keys went into another tab.
        let rig = switched();
        on_screen(&rig, &["gh hb"]);
        at_field(&rig, 8);
        refused_on_screen(rig, "terminal_typed_in_another_field");
    }

    #[test]
    fn a_cyrillic_word_is_found_on_the_screen() {
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        rig.engine.handle(&InputEvent::FocusChanged, false);
        rig.engine.layouts.current.store(RU.0, Ordering::Release);
        rig.typed(&[4, 11]);
        serve(&mut rig);
        on_screen(&rig, &["слово ри"]);
        let (done, why) = drag_over(&mut rig, "ри");
        assert_eq!(done, ["type 2 hb", "select 1", "release"]);
        assert_eq!(why, "accepted_by_screen_text");
    }

    #[test]
    fn the_screen_is_waited_for_until_it_is_fresh_and_steady() {
        let settle = Duration::from_millis(60);
        let mut rig = switched();
        rig.worker.screen_settle = settle;
        let started = Instant::now();
        rig.typed(&[SPACE]);
        on_screen(&rig, &["gh h", "gh hb"]);
        assert_eq!(drag_over(&mut rig, "hb").1, "accepted_by_screen_text");
        assert!(started.elapsed() >= settle);

        let mut rig = switched();
        rig.worker.screen.flicker.store(true, Ordering::Release);
        let started = Instant::now();
        assert_eq!(drag_over(&mut rig, "hb").1, "screen_text_not_fresh_in_time");
        assert!(started.elapsed() >= SCREEN_WAIT);
        assert!(started.elapsed() < MAX_HOLD_FOR_TESTS);
    }

    const MAX_HOLD_FOR_TESTS: Duration = Duration::from_secs(3);

    /// A line that is taken for known is still not erased against what the screen shows.
    #[test]
    fn a_known_line_is_checked_against_a_screen_that_is_there() {
        let differs = "screen_text_does_not_end_with_typed_keys";
        for field in [
            // A file was dropped into the field.
            "gh hbgh bh /tmp/shot.png",
            // The cursor was inside older text.
            "gh hbgh bh older text",
            // A digit answered a question and is not in the field.
            "hbgh bh",
        ] {
            let mut rig = prompt(GHOSTTY);
            on_screen(&rig, &[field]);
            assert_eq!(drag_hb_once(&mut rig).1, differs, "{field}");
        }
        // Matching, wrapped, or not Claude Code: as before.
        for field in ["gh hbgh bh", "gh hbgh\n  bh"] {
            let mut rig = prompt(GHOSTTY);
            on_screen(&rig, &[field]);
            let (done, why) = drag_hb_once(&mut rig);
            let typed_over = ["type 2 ир", "select 2", "release"];
            assert_eq!((done, why), (vec_of(&typed_over), "-"), "{field}");
        }
        // Not fresh yet: no waiting, no check.
        let mut rig = prompt(GHOSTTY);
        rig.worker.screen_settle = Duration::from_secs(60);
        on_screen(&rig, &["something else"]);
        assert_eq!(drag_hb_once(&mut rig).1, "-");
    }

    fn vec_of(words: &[&str]) -> Vec<String> {
        words.iter().map(ToString::to_string).collect()
    }

    /// Types " bh" after `rig`'s line and drags over it.
    fn drag_hb_once(rig: &mut Rig) -> (Vec<String>, &'static str) {
        rig.typed(&[SPACE, 11, 4]);
        drag_over(rig, "bh")
    }

    #[test]
    fn the_input_source_shortcut_keeps_the_line() {
        let mut rig = prompt(GHOSTTY);
        source_keys(&rig, true, true);
        key_event(&mut rig, SPACE, KeyClass::InputSource);
        rig.typed(&[SPACE, 4, 11]);
        key_event(&mut rig, SPACE, KeyClass::InputSource);
        let line = rig.shared().line().typed.snapshot();
        assert!(line.known_from_start);
        assert_eq!(line.keys.len(), 10);
    }

    fn source_keys(rig: &Rig, control_space: bool, control_option_space: bool) {
        rig.shared().set_source_keys(SourceKeys {
            control_space,
            control_option_space,
        });
    }

    /// A shortcut the system does not take reaches the application, which may edit the line.
    #[test]
    fn control_space_keeps_the_line_only_where_the_system_takes_it() {
        for (control, option_held, kept) in [
            (true, false, true),
            (false, false, false),
            (true, true, false),
        ] {
            let mut rig = prompt(GHOSTTY);
            source_keys(&rig, control, false);
            let stroke = KeyStroke {
                code: SPACE,
                mods: Mods {
                    option: option_held,
                    ..Mods::default()
                },
                layout: EN,
            };
            let class = KeyClass::InputSource;
            rig.engine.handle(
                &InputEvent::Key {
                    stroke,
                    class,
                    t_ns: 0,
                },
                false,
            );
            let line = rig.shared().line().typed.snapshot();
            assert_eq!(!line.keys.is_empty(), kept, "{control} {option_held}");
        }
    }

    /// Known line, a click, more typing: the order of the keys is proven by the screen, and
    /// no Ctrl+E is sent since the cursor is still after them.
    #[test]
    fn a_click_before_the_last_keys_is_settled_by_the_screen() {
        let mut rig = prompt(GHOSTTY);
        at_field(&rig, 7);
        click(&mut rig);
        rig.typed(&[SPACE, 4, 11]);
        serve(&mut rig);
        on_screen(&rig, &["gh hbgh hb"]);
        // "hb" stands twice.
        let (_, why) = drag_over(&mut rig, "hb");
        assert_eq!(why, "terminal_text_found_more_than_once");
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        rig.typed(&[SPACE, 11, 4]);
        // The tab is noted at the start of a word.
        at_field(&rig, 7);
        rig.typed(&[SPACE, 5]);
        serve(&mut rig);
        on_screen(&rig, &["gh hbgh bh g"]);
        let (done, why) = drag_over(&mut rig, "bh");
        assert_eq!(done, ["type 4 ир g", "select 2", "release"]);
        assert_eq!(why, "accepted_by_screen_text");
        // Without the screen to show it, the sound.
        let mut rig = prompt(GHOSTTY);
        click(&mut rig);
        at_field(&rig, 7);
        rig.typed(&[SPACE, 11, 4]);
        serve(&mut rig);
        assert_eq!(drag_over(&mut rig, "bh").1, "screen_prompt_field_not_found");
    }

    /// Blanks at the end of the field are not on the screen, and Ctrl+E would go behind them.
    #[test]
    fn no_line_end_is_sent_where_a_blank_may_be_at_the_end() {
        let blank = "screen_cannot_exclude_blank_at_end";
        // Not known from its start, and a click after the last key.
        let mut rig = switched();
        on_screen(&rig, &["gh hb"]);
        click(&mut rig);
        assert_eq!(
            drag_over(&mut rig, "hb"),
            (vec_of(&["beep", "release"]), blank)
        );
        // Known, keys out of order, and a click after the last key: exact only if the field
        // holds nothing but the typed keys.
        for (field, expected) in [
            ("gh hbgh bh", "accepted_by_screen_text"),
            ("x gh hbgh bh", blank),
        ] {
            let mut rig = prompt(GHOSTTY);
            click(&mut rig);
            at_field(&rig, 7);
            rig.typed(&[SPACE, 11, 4]);
            serve(&mut rig);
            click(&mut rig);
            on_screen(&rig, &[field]);
            let (done, why) = drag_over(&mut rig, "bh");
            assert_eq!(why, expected, "{field}");
            assert_eq!(done[0] == "LineEnd", why != blank);
        }
    }

    #[test]
    fn several_rows_are_taken_while_the_cursor_is_after_the_keys() {
        for field in ["older words\n  gh hb", "older gh\n  hb", "gh hb\n"] {
            let mut rig = switched();
            on_screen(&rig, &[field]);
            let (done, why) = drag_over(&mut rig, "hb");
            assert_eq!(
                (done, why),
                (vec_of(&CONVERTED), "accepted_by_screen_text"),
                "{field}"
            );
        }
        // A second line made with Shift+Enter: what stands above it is not remembered.
        let mut rig = switched();
        key_event(&mut rig, 36, KeyClass::Reset);
        rig.typed(&[5, 5]);
        serve(&mut rig);
        on_screen(&rig, &["gh hb\n  gg"]);
        assert_eq!(
            drag_over(&mut rig, "hb").1,
            "terminal_text_not_in_typed_command"
        );
    }

    /// "gh hb" typed in Ghostty, another application, back with nothing typed.
    fn returned(by_keys: bool) -> Rig {
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        rig.typed(&[5, 4, SPACE, 4, 11]);
        serve(&mut rig);
        if by_keys {
            key_event(&mut rig, 48, KeyClass::Switch);
        } else {
            click(&mut rig);
        }
        front(&rig, "org.mozilla.firefox");
        rig.engine.handle(&InputEvent::FocusChanged, false);
        if by_keys {
            key_event(&mut rig, 48, KeyClass::Switch);
        } else {
            click(&mut rig);
        }
        front(&rig, GHOSTTY);
        rig.engine.handle(&InputEvent::FocusChanged, false);
        serve(&mut rig);
        rig.log.lock().unwrap().clear();
        rig
    }

    /// Drags, lets the worker take up what was kept, and asks.
    fn drag_back(rig: &mut Rig, selected: &str) -> (Vec<String>, &'static str) {
        dragged(rig);
        serve(rig);
        program_copies(rig, selected, None);
        rig.worker.follow_up();
        let done = run_selection(rig);
        (done, record(rig).1[3])
    }

    #[test]
    fn the_keys_of_a_terminal_line_are_kept_over_another_application() {
        let mut rig = returned(true);
        on_screen(&rig, &["gh hb"]);
        let (done, why) = drag_back(&mut rig, "hb");
        assert_eq!((done, why), (vec_of(&CONVERTED), "accepted_by_screen_text"));
        // The screen has the last word.
        let mut rig = returned(true);
        on_screen(&rig, &["Try \"fix lint errors\""]);
        assert_eq!(
            drag_back(&mut rig, "hb").1,
            "screen_text_does_not_end_with_typed_keys"
        );
        // Back by a click, which may have moved the cursor.
        let mut rig = returned(false);
        on_screen(&rig, &["gh hb"]);
        assert_eq!(
            drag_back(&mut rig, "hb").1,
            "screen_cannot_exclude_blank_at_end"
        );
        // Another tab has nothing kept: the sound, with its own name.
        let kept = "terminal_no_typed_keys_for_this_drag";
        let mut rig = returned(true);
        at_field(&rig, 8);
        assert_eq!(
            drag_back(&mut rig, "hb"),
            (vec_of(&["beep", "release"]), kept)
        );
        // A drag that copied nothing stays without the sound.
        let mut rig = returned(true);
        at_field(&rig, 8);
        dragged(&mut rig);
        assert!(!run_selection(&mut rig).contains(&"beep".to_owned()));
        // Secure input and the like drop what is kept.
        let mut rig = returned(true);
        rig.shared().forget();
        assert_eq!(drag_back(&mut rig, "hb").1, kept);
    }

    #[test]
    fn a_known_line_is_refused_for_a_second_equal_word_or_an_unanswered_element() {
        let mut rig = prompt(GHOSTTY);
        on_screen(&rig, &["bh gh hbgh bh"]);
        assert_eq!(
            drag_hb_once(&mut rig).1,
            "terminal_text_found_more_than_once"
        );
        let mut rig = prompt(GHOSTTY);
        at_field(&rig, 7);
        rig.typed(&[SPACE, 11, 4]);
        serve(&mut rig);
        *rig.worker.screen.field.lock().unwrap() = None;
        assert_eq!(
            drag_over(&mut rig, "bh").1,
            "terminal_typed_in_another_field"
        );
    }

    #[test]
    fn after_an_acceptance_turn_back_typing_and_the_next_prompt_work() {
        let mut rig = switched();
        on_screen(&rig, &["old gh hb"]);
        assert_eq!(drag_over(&mut rig, "hb").0, CONVERTED);
        // A second trigger turns it back.
        assert_eq!(
            run_selection(&mut rig),
            ["type 2 hb", "select 1", "release"]
        );
        record(&rig);
        // Typing on, and another word of the line.
        rig.typed(&[SPACE, 5, 5]);
        serve(&mut rig);
        on_screen(&rig, &["old gh hb gg"]);
        let (done, why) = drag_over(&mut rig, "gg");
        let typed_over = vec_of(&["type 2 пп", "select 2", "release"]);
        assert_eq!((done, why), (typed_over, "accepted_by_screen_text"));
        // Older text stays unseen: a click after the last key still refuses the line end.
        on_screen(&rig, &["old gh hb пп"]);
        click(&mut rig);
        assert_eq!(
            drag_over(&mut rig, "gh").1,
            "screen_cannot_exclude_blank_at_end"
        );
        // The next prompt is known from its start.
        rig.engine.layouts.current.store(EN.0, Ordering::Release);
        interrupt(&mut rig);
        assert!(rig.shared().line().typed.snapshot().known_from_start);
        rig.typed(&[4, 11]);
        serve(&mut rig);
        on_screen(&rig, &["hb"]);
        let (done, why) = drag_over(&mut rig, "hb");
        assert_eq!((done, why), (vec_of(&CONVERTED), "-"));
    }

    /// Keys that the screen cannot show leave the cursor at the click: nothing may be erased
    /// there without Ctrl+E.
    #[test]
    fn a_click_followed_by_nothing_visible_erases_nothing() {
        let mut rig = switched();
        click(&mut rig);
        rig.typed(&[SPACE]);
        serve(&mut rig);
        on_screen(&rig, &["older gh hb"]);
        assert_eq!(
            drag_over(&mut rig, "hb"),
            (
                vec_of(&["beep", "release"]),
                "screen_cannot_show_where_the_cursor_is"
            )
        );
        // A character typed and erased again: the line is forgotten.
        let mut rig = switched();
        click(&mut rig);
        rig.typed(&[5]);
        key_event(&mut rig, 51, KeyClass::Backspace);
        serve(&mut rig);
        on_screen(&rig, &["older gh hb"]);
        let (done, _) = drag_over(&mut rig, "hb");
        assert!(!done.iter().any(|act| act.starts_with("type")), "{done:?}");
    }

    /// Cmd+Tab to another application and back.
    fn away_and_back(rig: &mut Rig) {
        key_event(rig, 48, KeyClass::Switch);
        front(rig, "org.mozilla.firefox");
        rig.engine.handle(&InputEvent::FocusChanged, false);
        // Typing there, in another field, is none of the terminal's business.
        let terminal = *rig.worker.screen.field.lock().unwrap();
        at_field(rig, 99);
        rig.typed(&[5]);
        serve(rig);
        *rig.worker.screen.field.lock().unwrap() = terminal;
        key_event(rig, 48, KeyClass::Switch);
        front(rig, GHOSTTY);
        rig.engine.handle(&InputEvent::FocusChanged, false);
        serve(rig);
        rig.log.lock().unwrap().clear();
    }

    fn typed_over(done: &[String]) -> bool {
        done.iter().any(|act| act.starts_with("type"))
    }

    /// Nothing may be erased once the cursor may have moved since the keys were kept.
    #[test]
    fn kept_keys_are_not_used_once_the_cursor_may_have_moved() {
        type Happens = fn(&mut Rig);
        let cases: [(&str, bool, Happens); 8] = [
            ("left arrow after the return", true, |rig| {
                key_event(rig, 123, KeyClass::Unseen);
            }),
            ("Ctrl+A and a letter", true, |rig| {
                key_event(rig, 0, KeyClass::Unseen);
                rig.typed(&[5]);
            }),
            ("Ctrl+A and a letter, then away again", true, |rig| {
                key_event(rig, 0, KeyClass::Unseen);
                rig.typed(&[5]);
                away_and_back(rig);
            }),
            ("a click into the prompt, away and back", true, |rig| {
                click(rig);
                away_and_back(rig);
            }),
            ("back by a click, away and back", false, |rig| {
                away_and_back(rig);
            }),
            ("a click, then away and back twice", true, |rig| {
                click(rig);
                away_and_back(rig);
                away_and_back(rig);
            }),
            ("Backspace after the return", true, |rig| {
                key_event(rig, 51, KeyClass::Backspace);
            }),
            ("a paste from the menu", true, |rig| {
                rig.engine.handle(&InputEvent::MouseEdit { t_ns: 0 }, false);
            }),
        ];
        for (name, by_keys, happens) in cases {
            let mut rig = returned(by_keys);
            happens(&mut rig);
            serve(&mut rig);
            on_screen(&rig, &["older gh hb"]);
            let (done, why) = drag_back(&mut rig, "hb");
            assert!(!typed_over(&done), "{name}: {done:?} {why}");
        }
        // Clicked into the prompt before leaving.
        let mut rig = returned_after(click);
        on_screen(&rig, &["older gh hb"]);
        assert_eq!(
            drag_back(&mut rig, "hb").1,
            "screen_cannot_exclude_blank_at_end"
        );
        // A click and more typing before leaving: the order of the keys is not known.
        let mut rig = returned_after(|rig| {
            click(rig);
            rig.typed(&[SPACE, 5]);
        });
        on_screen(&rig, &["older gh hb g"]);
        assert_eq!(
            drag_back(&mut rig, "hb").1,
            "terminal_no_typed_keys_for_this_drag"
        );
    }

    /// As `returned` by keys, with `before` done in the terminal ahead of leaving.
    fn returned_after(before: fn(&mut Rig)) -> Rig {
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        rig.typed(&[5, 4, SPACE, 4, 11]);
        serve(&mut rig);
        before(&mut rig);
        serve(&mut rig);
        away_and_back(&mut rig);
        rig
    }

    #[test]
    fn kept_keys_are_converted_and_turned_back_after_cmd_tab() {
        let mut rig = returned_after(|_| {});
        away_and_back(&mut rig);
        on_screen(&rig, &["older gh hb"]);
        let (done, why) = drag_back(&mut rig, "hb");
        assert_eq!((done, why), (vec_of(&CONVERTED), "accepted_by_screen_text"));
        assert_eq!(
            run_selection(&mut rig),
            ["type 2 hb", "select 1", "release"]
        );
    }

    /// A return by click: Ctrl+E is safe only for a line that was typed there from its start.
    #[test]
    fn a_return_by_click_converts_a_line_that_was_whole() {
        for (field, converted) in [("gh hbgh", true), ("older gh hbgh", false)] {
            let mut rig = Rig::new();
            front(&rig, GHOSTTY);
            at_field(&rig, 7);
            interrupt(&mut rig);
            rig.typed(&[5, 4, SPACE, 4, 11, 5, 4]);
            serve(&mut rig);
            click(&mut rig);
            front(&rig, "org.mozilla.firefox");
            rig.engine.handle(&InputEvent::FocusChanged, false);
            click(&mut rig);
            front(&rig, GHOSTTY);
            rig.engine.handle(&InputEvent::FocusChanged, false);
            serve(&mut rig);
            rig.log.lock().unwrap().clear();
            on_screen(&rig, &[field]);
            let (done, why) = drag_back(&mut rig, "hb");
            if converted {
                assert_eq!(done[0], "LineEnd", "{why}");
                assert_eq!(why, "accepted_by_screen_text");
            } else {
                assert_eq!(why, "screen_cannot_exclude_blank_at_end");
                assert!(!typed_over(&done));
            }
        }
    }

    #[test]
    fn a_second_drag_is_taken_after_one_that_was_copied() {
        let mut rig = switched();
        on_screen(&rig, &["older gh hb"]);
        assert_eq!(
            drag_over(&mut rig, "bb").1,
            "terminal_text_not_in_typed_command"
        );
        assert_eq!(drag_over(&mut rig, "hb").0, CONVERTED);
        // A press that copied nothing may have been a click.
        let mut rig = switched();
        on_screen(&rig, &["older gh hb"]);
        dragged(&mut rig);
        serve(&mut rig);
        assert_eq!(
            drag_over(&mut rig, "hb").1,
            "screen_cannot_exclude_blank_at_end"
        );
    }

    #[test]
    fn a_letter_typed_beside_an_equal_one_hides_the_cursor() {
        for known in [false, true] {
            let mut rig = switched();
            if known {
                interrupt(&mut rig);
                rig.typed(&[5, 4, SPACE, 4, 11]);
                serve(&mut rig);
            }
            click(&mut rig);
            rig.typed(&[11]);
            serve(&mut rig);
            on_screen(&rig, &["gh hbb"]);
            let (done, why) = drag_over(&mut rig, "hbb");
            assert_eq!(why, "screen_cannot_show_where_the_cursor_is");
            assert!(!typed_over(&done));
        }
    }

    #[test]
    fn keys_are_kept_only_for_the_terminal_that_is_read_and_not_for_long() {
        fn kept(rig: &Rig) -> usize {
            let mut line = rig.shared().line();
            let mut count = 0;
            line.memory.for_each_mut(|content| {
                count += usize::from(matches!(content, Remembered::Terminal(_)));
            });
            count
        }
        for (id, expected) in [(GHOSTTY, 1), (TERMINAL, 0)] {
            let mut rig = Rig::new();
            front(&rig, id);
            at_field(&rig, 7);
            rig.typed(&[4, 11]);
            serve(&mut rig);
            key_event(&mut rig, 48, KeyClass::Switch);
            assert_eq!(kept(&rig), expected, "{id}");
        }
        // Secure input when leaving.
        let mut rig = Rig::with_secure(|| true);
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        rig.typed(&[4, 11]);
        serve(&mut rig);
        rig.engine.handle(&InputEvent::FocusChanged, false);
        assert_eq!(kept(&rig), 0);
        // Kept too long.
        let mut rig = returned(true);
        let old = Instant::now().checked_sub(TERMINAL_KEPT).unwrap();
        rig.shared().line().memory.for_each_mut(|content| {
            if let Remembered::Terminal(kept) = content {
                kept.at = old;
            }
        });
        assert_eq!(
            drag_back(&mut rig, "hb").1,
            "terminal_no_typed_keys_for_this_drag"
        );
    }

    /// The notice of the new front application can come after the first keys.
    #[test]
    fn a_key_before_the_notice_of_the_return_drops_the_kept_keys() {
        for (class, code) in [(KeyClass::Unseen, 123), (KeyClass::Character, 5)] {
            let mut rig = returned_after(|_| {});
            key_event(&mut rig, 48, KeyClass::Switch);
            front(&rig, "com.microsoft.VSCode");
            rig.engine.handle(&InputEvent::FocusChanged, false);
            key_event(&mut rig, 48, KeyClass::Switch);
            // Ghostty has the key, the application does not know yet.
            key_event(&mut rig, code, class);
            front(&rig, GHOSTTY);
            rig.engine.handle(&InputEvent::FocusChanged, false);
            serve(&mut rig);
            rig.log.lock().unwrap().clear();
            on_screen(&rig, &["gh hb"]);
            let (done, why) = drag_back(&mut rig, "hb");
            assert!(!typed_over(&done), "{class:?}: {done:?} {why}");
        }
    }

    #[test]
    fn what_was_typed_since_the_last_click_must_stand_once() {
        let unseen = "screen_cannot_show_where_the_cursor_is";
        // "gh", a click, " hb": the screen shows "hb" twice, so the text typed since the
        // click may stand at the other place, with the cursor there.
        let mut rig = switched();
        click(&mut rig);
        rig.typed(&[SPACE, 4, 11]);
        serve(&mut rig);
        on_screen(&rig, &["gh hb hb"]);
        assert_eq!(drag_over(&mut rig, "gh").1, unseen);
    }

    #[test]
    fn kept_keys_leave_memory_when_they_can_no_longer_be_used() {
        let rig = returned(true);
        rig.shared().expire();
        assert!(!rig.shared().line().memory.is_empty());
        let old = Instant::now().checked_sub(TERMINAL_KEPT).unwrap();
        rig.shared().line().memory.for_each_mut(|content| {
            if let Remembered::Terminal(kept) = content {
                kept.at = old;
            }
        });
        rig.shared().expire();
        assert!(rig.shared().line().memory.is_empty());
    }

    /// Rows do not show how many blanks a break hides: after a click only a selection from
    /// the text typed since then is taken.
    #[test]
    fn several_rows_after_a_click_take_only_what_was_typed_since() {
        for (selected, expected) in [
            ("gg", "accepted_by_screen_text"),
            ("hb", "screen_cannot_show_where_the_cursor_is"),
        ] {
            let mut rig = switched();
            click(&mut rig);
            rig.typed(&[5, 5]);
            serve(&mut rig);
            on_screen(&rig, &["older gh hb\n  gg"]);
            let (done, why) = drag_over(&mut rig, selected);
            assert_eq!(why, expected, "{selected}");
            assert_eq!(typed_over(&done), selected == "gg");
        }
    }

    const AREA: FieldId = FieldId {
        pid: 1,
        window: 2,
        element: 3,
    };

    /// VS Code with `selected` reported and copied without a note, in `area`.
    fn panel(selected: &str, copied: &str, area: Option<FieldId>) -> Rig {
        let mut rig = Rig::new();
        front(&rig, VSCODE);
        click(&mut rig);
        accessibility(&rig, Probe::Text(selected.into()));
        copies(&rig, Probe::Text(copied.into()), None);
        *rig.worker.screen.area.lock().unwrap() = area;
        rig
    }

    #[test]
    fn a_selection_in_a_text_area_of_vs_code_is_typed_over() {
        for (selected, converted, layout) in [("gh", "пр", 2), ("пр", "gh", 1)] {
            let mut rig = panel(selected, selected, Some(AREA));
            if layout == 1 {
                rig.engine.layouts.current.store(RU.0, Ordering::Release);
            }
            assert_eq!(
                run_selection(&mut rig),
                [
                    "Copy".into(),
                    format!("type 0 {converted}"),
                    format!("select {layout}"),
                    "release".into()
                ]
            );
            assert_eq!(
                record(&rig).1,
                [
                    "selection",
                    "copy_equal_to_selection_in_text_area",
                    "converted",
                    "-"
                ]
            );
        }
    }

    #[test]
    fn a_copy_that_is_not_proven_gives_the_sound() {
        let not_area = "vscode_focus_not_a_text_area_outside_the_terminal";
        for (selected, copied, area, rule) in [
            // The terminal, or a class list that cannot be read.
            ("gh", "gh", None, not_area),
            ("gh", "gh\n", Some(AREA), "selection_cannot_be_used"),
            ("g", "gh", Some(AREA), "vscode_copy_differs_from_selection"),
            ("gh\ngh", "gh\ngh", Some(AREA), "selection_cannot_be_used"),
        ] {
            let mut rig = panel(selected, copied, area);
            assert_eq!(
                run_selection(&mut rig),
                ["Copy", "beep", "release"],
                "{copied:?}"
            );
            assert_eq!(record(&rig).1[3], rule, "{copied:?}");
        }
        // Accessibility reports nothing: as before.
        let mut rig = panel("gh", "gh", Some(AREA));
        accessibility(&rig, Probe::Empty);
        assert_eq!(run_selection(&mut rig), ["Copy", "beep", "release"]);
    }

    #[test]
    fn a_text_area_is_turned_back_only_where_the_text_is_seen() {
        let converted = |rig: &mut Rig| {
            assert_eq!(run_selection(rig)[1], "type 0 пр");
            record(rig);
        };
        let mut rig = panel("gh", "gh", Some(AREA));
        converted(&mut rig);
        rig.shows("x пр", false);
        assert_eq!(
            run_selection(&mut rig),
            ["type 2 gh", "select 1", "release"]
        );
        // And forth again, still only by sight.
        rig.shows("x gh", false);
        assert_eq!(
            run_selection(&mut rig),
            ["type 2 пр", "select 2", "release"]
        );
        type Spoil = fn(&Rig);
        let spoils: [Spoil; 4] = [
            |rig| rig.shows("x пр and more", false),
            |rig| rig.shows("x пр", true),
            |rig| {
                *rig.worker.screen.at.lock().unwrap() = AtCursor::default();
            },
            |rig| {
                rig.shows("x пр", false);
                *rig.worker.screen.area.lock().unwrap() = None;
            },
        ];
        for spoil in spoils {
            let mut rig = panel("gh", "gh", Some(AREA));
            converted(&mut rig);
            spoil(&rig);
            assert_eq!(run_selection(&mut rig), ["beep", "release"]);
            assert_eq!(record(&rig).1[3], "turn_back_not_verified");
        }
    }
}
