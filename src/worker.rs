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
    AppKind, AtCursor, Chord, Converted, Copied, CopyMiss, EditState, FieldId, InputEvent,
    KeyClass, KeyStroke, LayoutId, LineSnapshot, Mods, OutChar, Pasted, Plan, Probe, SourceKeys,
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
/// Added to the screen's own delay before the field is read again after a replacement.
const CHECK_MARGIN: Duration = Duration::from_millis(50);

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
    /// Since the latest drag nothing was seen that ends a selection of the program in the
    /// terminal: no key but modifiers, Esc and the switching shortcuts, and no button.
    live: bool,
    /// Something did end it, after the program had copied it.
    ended: bool,
    /// The focused element at the latest drag.
    dragged_in: Option<FieldId>,
}

/// What is kept for a field that was left.
#[derive(Clone, Debug)]
enum Remembered {
    Word(LineSnapshot),
    Replaced(Replaced),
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
    /// The element where it replaced a selection of the program in the terminal.
    live: Option<FieldId>,
}

impl Replaced {
    /// The same replacement the other way round.
    fn swapped(&self) -> Self {
        Self {
            old: self.new.clone(),
            new: self.old.clone(),
            from: self.to,
            to: self.from,
            input: self.input,
            live: self.live,
        }
    }
}

impl Line {
    fn apply(&mut self, event: &InputEvent, app: AppKind) {
        match event {
            InputEvent::MouseDown { .. }
            | InputEvent::FocusChanged
            | InputEvent::Key {
                class: KeyClass::Switch,
                ..
            } => self.park(),
            // Keys were possibly missed, or must not be kept.
            InputEvent::Interrupted => self.memory.clear(),
            _ => {}
        }
        match event {
            InputEvent::MouseDown { .. } => self.clicks = self.clicks.saturating_add(1),
            InputEvent::Key { .. } => self.clicks = 0,
            _ => {}
        }
        self.note_selection(event);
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

    /// Follows the drag in a terminal and whether the selection it made in the program there
    /// can still be there: Esc and a change of application or window leave it (measured).
    fn note_selection(&mut self, event: &InputEvent) {
        let typed = matches!(
            event,
            InputEvent::Key {
                class: KeyClass::Character
                    | KeyClass::Space
                    | KeyClass::Backspace
                    | KeyClass::NewLine,
                ..
            }
        );
        let ends = match event {
            InputEvent::Key { stroke, class, .. } => {
                *class != KeyClass::Switch
                    && !(stroke.code == ESCAPE_CODE && stroke.mods == Mods::default())
            }
            InputEvent::MouseDown { .. }
            | InputEvent::MouseEdit { .. }
            | InputEvent::Interrupted => true,
            _ => false,
        };
        if ends {
            let copied = self.drag.is_some_and(|watch| watch.has_copy());
            self.ended |= std::mem::take(&mut self.live) && copied;
            self.drag = None;
        }
        // Typing is followed by a conversion of what was typed: nothing to say about a drag.
        if typed {
            self.ended = false;
        }
        if ends || matches!(event, InputEvent::FocusChanged) {
            self.count_at_press = None;
        }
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
    /// A replacement in the program's selection whose result is still to be read.
    check: Mutex<Option<Check>>,
    /// Such a result was wrong once: the method is not used until the application restarts.
    live_off: AtomicBool,
    /// Our text is on the clipboard, waiting for a paste that was not taken in time.
    awaited: Mutex<Option<Awaited>>,
    line: Mutex<Line>,
    /// See `set_source_keys`.
    source_keys: Mutex<SourceKeys>,
}

/// What the input field must show after a replacement of the program's selection.
#[derive(Debug)]
struct Check {
    app: String,
    area: FieldId,
    /// The rows of the field for each place the replaced text may have stood at.
    expected: Vec<Vec<String>>,
    /// `Line::events` at the replacement: a later one makes the field say nothing.
    events: u64,
    selected: usize,
    due: Instant,
    again: bool,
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
    fn check(&self) -> MutexGuard<'_, Option<Check>> {
        self.check.lock().unwrap_or_else(PoisonError::into_inner)
    }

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
        self.line().memory.expire(Instant::now());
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
    /// Cmd+C while the copy of a drag is remembered.
    CopyAgain,
    /// The mouse was dragged in a terminal: note where, and watch for the copy of the
    /// program.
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
    /// See `Line::live` and `Line::ended`.
    live: bool,
    ended: bool,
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
            // It ends a selection of the program, and there is nothing to erase any more.
            line.live = false;
            line.replaced.take_if(|(_, last)| last.live.is_some());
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
                    line.live = true;
                    line.ended = false;
                    line.dragged_in = None;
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
            live: line.live,
            ended: line.ended,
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

fn app_has_screen_text(job: &Operation) -> bool {
    job.app == AppKind::Terminal
        && planner::terminal_replaces(&job.app_id).is_some_and(|rule| rule.screen_text)
}

/// Rows of the input field as they are compared: the program draws some blanks as no-break
/// ones, and none at the end of a row.
fn shown(rows: &[String]) -> Vec<String> {
    rows.iter()
        .map(|row| row.replace('\u{a0}', " ").trim_end().to_owned())
        .collect()
}

/// The rows with `old` replaced by `new`, one candidate for each place where `old` stands.
fn replacements(rows: &[String], old: &str, new: &str) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        for (at, _) in row.char_indices() {
            let Some(rest) = row[at..].strip_prefix(old) else {
                continue;
            };
            let mut changed = rows.to_vec();
            changed[index] = format!("{}{new}{rest}", &row[..at]).trim_end().to_owned();
            all.push(changed);
        }
    }
    all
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

    fn note_drag(&self) {
        let field = self.screen.field(SCREEN_LIMIT);
        let mut line = self.shared.line();
        if line.drag.is_some() {
            line.dragged_in = field;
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
        let checking = self.check_live();
        pending || watching || checking
    }

    /// Reads the input field some time after a replacement of the program's selection; the
    /// user's keys are not held for it. True while it is still to be done.
    fn check_live(&self) -> bool {
        let mut pending = self.shared.check();
        let Some(check) = pending.as_mut() else {
            return false;
        };
        if Instant::now() < check.due {
            return true;
        }
        let untouched = || self.shared.line().events == check.events;
        let rows =
            (untouched() && self.screen.field(SCREEN_LIMIT) == Some(check.area)).then(|| {
                self.screen
                    .screen_text(SCREEN_LIMIT)
                    .and_then(|text| claude_prompt::input_field(&text))
                    .map(|rows| shown(&rows))
            });
        // A key or a click meanwhile: the field may have changed for that reason.
        let Some(rows) = rows.filter(|_| untouched()) else {
            *pending = None;
            return false;
        };
        if rows
            .as_ref()
            .is_some_and(|rows| check.expected.contains(rows))
        {
            *pending = None;
            return false;
        }
        // The program may not have drawn the change yet.
        if !check.again {
            check.again = true;
            check.due = Instant::now() + self.screen_settle + CHECK_MARGIN;
            return true;
        }
        // Only blanks differ: the drag took a blank that the copy did not show.
        let squeezed = |rows: &[String]| rows.concat().replace(' ', "");
        let blanks_only = rows.is_some_and(|rows| {
            check
                .expected
                .iter()
                .any(|expected| squeezed(expected) == squeezed(&rows))
        });
        let rule = if blanks_only {
            Rule::LiveBlankLost
        } else {
            self.shared.live_off.store(true, Ordering::Release);
            Rule::LiveDiffers
        };
        self.alert.beep();
        (self.shared.journal.0)(&Record {
            app: check.app.clone(),
            details: Details {
                kind: AppKind::Terminal,
                path: Path::DragClipboard,
                outcome: Outcome::Refused,
                rule,
                selected: check.selected,
                ..Details::default()
            },
        });
        *pending = None;
        false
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
            Job::CopyAgain => self.expect_copy_again(),
            // The follow-up does the watching.
            Job::Watch => self.note_drag(),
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
            // The program's selection was ended by a key or a click after the drag.
            Probe::Empty if job.ended && app_has_screen_text(job) => {
                self.shared.line().ended = false;
                return self.refuse(job, Rule::LiveEnded);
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
            let program = from_drag && rule.screen_text;
            if program {
                match self.fresh_field(job) {
                    Ok(rows) => {
                        return self.replace_live(job, &selected, &converted, to, &rows);
                    }
                    // Not Claude Code, or not its ordinary input: the typed line is used, and
                    // Ctrl+E ends whatever is selected there before anything is erased.
                    Err(Rule::PromptNotFound) => {}
                    Err(Rule::Changed) => return job.left(Rule::Changed),
                    Err(why) => return self.refuse(job, why),
                }
            }
            // After a double click, or a click and a drag, the cursor may be anywhere in the
            // line; where the program owns the selection it is never known.
            let to_end = from_drag || (rule.clicks_move_cursor && job.details.get().clicks > 1);
            // Ctrl+E and Backspaces erase the right text only if the keys are the whole line,
            // in their order.
            if to_end && !job.line.known_from_start {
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
            if to_end && !self.injector.chord(drag::LINE_END) {
                return job.left(Rule::Changed);
            }
            self.injector
                .type_over(erase, &planner::typed_chars(&new, to));
            job.converted();
            let replaced = Replaced {
                old,
                new,
                from: converted.from,
                to: converted.to,
                input: None,
                live: None,
            };
            return self.finish(job, replaced);
        }
        let replaced = Replaced {
            old: selected,
            new: converted.text,
            from: converted.from,
            to: converted.to,
            input: job.input.get(),
            live: None,
        };
        if self.put(job, 0, &replaced.new, to) {
            self.finish(job, replaced);
        }
    }

    /// A selection that the program in the terminal made at a drag and still holds: one
    /// Backspace removes exactly it and leaves the cursor in its place, then the converted
    /// text is typed. Neither Ctrl+E nor the typed line is needed, and Ctrl+E would end the
    /// selection (measured: artifacts/50-live-selection-keys.md).
    fn replace_live(
        &self,
        job: &Operation,
        selected: &str,
        converted: &Converted,
        to: &LayoutMap,
        rows: &[String],
    ) {
        if self.shared.live_off.load(Ordering::Acquire) {
            return self.refuse(job, Rule::LiveOff);
        }
        // Without this answer it may be the terminal's own selection, which is only visual.
        if job.details.get().ax != Ax::Empty {
            return self.refuse(job, Rule::LiveNotConfirmed);
        }
        if !job.live {
            return self.refuse(job, Rule::LiveEnded);
        }
        let dragged_in = self.shared.line().dragged_in;
        let Some(area) = dragged_in.filter(|&area| self.screen.field(SCREEN_LIMIT) == Some(area))
        else {
            return self.refuse(job, Rule::LiveElsewhere);
        };
        let expected = replacements(&shown(rows), selected, &converted.text);
        if expected.is_empty() {
            return self.refuse(job, Rule::LiveNotInField);
        }
        if !self.may_go_on(job) {
            return job.left(Rule::Changed);
        }
        self.injector
            .type_over(1, &planner::typed_chars(&converted.text, to));
        job.converted();
        job.left(Rule::LiveReplaced);
        self.finish(
            job,
            Replaced {
                old: selected.to_owned(),
                new: converted.text.clone(),
                from: converted.from,
                to: converted.to,
                input: None,
                live: Some(area),
            },
        );
        *self.shared.check() = Some(Check {
            app: job.app_id.clone(),
            area,
            expected,
            events: job.events,
            selected: selected.chars().count(),
            due: Instant::now() + self.screen_settle + CHECK_MARGIN,
            again: false,
        });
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
                return match self.dragged_text() {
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
                    && !job.ended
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

    /// The clipboard text, only if it was copied right after the drag, is plain and is one
    /// line. It is never logged.
    fn dragged_text(&self) -> Result<String, Rule> {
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
        Ok(text)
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
        if let Some(area) = last.live {
            return self.turn_back_live(job, last, area, to);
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

    /// The cursor is right after the text that replaced the program's selection, and since
    /// then there was no key and no button (else the engine would not ask): as many
    /// Backspaces as it has characters, then the original (measured).
    fn turn_back_live(&self, job: &Operation, last: &Replaced, area: FieldId, to: &LayoutMap) {
        let here = self.screen.field(SCREEN_LIMIT) == Some(area);
        let Some(erase) = planner::backspaces(&last.new).filter(|_| here) else {
            return self.refuse(job, Rule::TurnBackUnverified);
        };
        if !self.may_go_on(job) {
            return job.left(Rule::Changed);
        }
        // What was expected of the replacement is no longer in the field.
        *self.shared.check() = None;
        self.injector
            .type_over(erase, &planner::typed_chars(&last.old, to));
        job.converted();
        self.finish(job, last.swapped());
    }

    fn swap_back(&self, job: &Operation, last: &Replaced, erase: usize, to: &LayoutMap) {
        if self.put(job, erase, &last.old, to) {
            self.finish(job, last.swapped());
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
            None => job.left(Rule::OtherField),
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
            // After a replaced selection of the program the cursor is inside the line.
            let terminal = job.app == AppKind::Terminal && unchanged && replaced.live.is_none();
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
            line.live = false;
            line.ended = false;
            if unchanged && replaced.live.is_some() {
                line.clicks = 0;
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
    use crate::core::types::KeyClass;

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

    const REPLACED: [&str; 4] = ["LineEnd", "type 4 риgh", "select 2", "release"];

    #[test]
    fn a_selection_the_program_copied_is_replaced_from_the_end_and_turned_back() {
        let mut rig = prompt(GHOSTTY);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        assert_eq!(run_selection(&mut rig), REPLACED);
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
            // The typed line is looked at only after the screen.
            let read = if rule.starts_with("terminal_") {
                "clipboard_after_drag"
            } else {
                "not_read"
            };
            assert_eq!(names, ["drag_clipboard", read, "refused", rule]);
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
        assert_eq!(run_selection(&mut rig), REPLACED);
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
        assert_eq!(run_selection(&mut rig), CONVERTED);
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
        assert_eq!(run_selection(&mut rig)[1], "type 5  риgh");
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

    const CONVERTED: [&str; 4] = ["LineEnd", "type 2 ри", "select 2", "release"];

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
            ["LineEnd", "type 7 пр риgh", "select 2", "release"]
        );
        record(&rig);
        // What is no longer there is refused with the sound.
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        sound(&mut rig, "terminal_text_not_in_typed_command");
        dragged(&mut rig);
        program_copies(&rig, "пр", None);
        assert_eq!(run_selection(&mut rig)[0], "LineEnd");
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

    /// Claude Code in Ghostty with `field` in its input, and a drag over `copied` that the
    /// program copied. Nothing was typed: the typed line is not needed.
    fn live(field: &str, copied: &str) -> Rig {
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        on_screen(&rig, &[field]);
        drag_again(&mut rig, copied);
        rig
    }

    fn drag_again(rig: &mut Rig, copied: &str) {
        dragged(rig);
        program_copies(rig, copied, None);
        // The worker notes the element and sees the copy.
        serve(rig);
        assert!(rig.worker.follow_up());
    }

    const LIVE: [&str; 3] = ["type 1 ри", "select 2", "release"];

    /// The field as it is read after a replacement; what the log then says, if anything.
    fn checked_field(rig: &mut Rig, field: &str) -> Vec<&'static str> {
        on_screen(rig, &[field]);
        rig.records.lock().unwrap().clear();
        for _ in 0..2 {
            thread::sleep(CHECK_MARGIN + Duration::from_millis(10));
            rig.worker.follow_up();
        }
        assert!(rig.shared().check().is_none());
        let done = std::mem::take(&mut *rig.log.lock().unwrap());
        let records = std::mem::take(&mut *rig.records.lock().unwrap());
        assert_eq!(
            done.len(),
            records.len(),
            "a sound with each line: {done:?}"
        );
        records
            .iter()
            .map(|record| record.details.rule.name())
            .collect()
    }

    #[test]
    fn a_live_selection_is_removed_by_one_backspace_and_typed_over() {
        let mut rig = live("alpha gh hb", "hb");
        assert_eq!(run_selection(&mut rig), LIVE);
        assert_eq!(
            record(&rig).1,
            [
                "drag_clipboard",
                "clipboard_after_drag",
                "converted",
                "replaced_in_live_selection"
            ]
        );
        assert!(checked_field(&mut rig, "alpha gh ри").is_empty());
        // A second trigger: as many Backspaces as were typed, then the original.
        assert_eq!(
            run_selection(&mut rig),
            ["type 2 hb", "select 1", "release"]
        );
        record(&rig);
        // And another word of the same input, whose text stands twice.
        rig.engine.layouts.current.store(EN.0, Ordering::Release);
        on_screen(&rig, &["gh gh hb"]);
        drag_again(&mut rig, "gh");
        assert_eq!(
            run_selection(&mut rig),
            ["type 1 пр", "select 2", "release"]
        );
        record(&rig);
        assert!(checked_field(&mut rig, "gh пр hb").is_empty());
        // Cyrillic, in the second row of a wrapped input.
        let mut rig = live("gh\n  пр ри", "пр");
        rig.engine.layouts.current.store(RU.0, Ordering::Release);
        assert_eq!(
            run_selection(&mut rig),
            ["type 1 gh", "select 1", "release"]
        );
        record(&rig);
        assert!(checked_field(&mut rig, "gh\n  gh ри").is_empty());
    }

    #[test]
    fn what_leaves_the_selection_alive_is_accepted() {
        type Happens = fn(&mut Rig);
        let cases: [(&str, Happens); 5] = [
            ("Esc", |rig| {
                key_event(rig, ESCAPE_CODE, KeyClass::Reset);
            }),
            ("a modifier", |rig| {
                rig.engine
                    .handle(&InputEvent::OtherModifier { t_ns: 0 }, false);
            }),
            ("Ctrl+Space", |rig| {
                source_keys(rig, true, false);
                key_event(rig, SPACE, KeyClass::InputSource);
            }),
            ("Cmd+Tab and back", |rig| {
                for _ in 0..2 {
                    key_event(rig, 48, KeyClass::Switch);
                    rig.engine.handle(&InputEvent::FocusChanged, false);
                }
            }),
            ("a window notice", |rig| {
                rig.engine.handle(&InputEvent::FocusChanged, false);
            }),
        ];
        for (name, happens) in cases {
            let mut rig = live("gh hb", "hb");
            happens(&mut rig);
            assert_eq!(run_selection(&mut rig), LIVE, "{name}");
        }
    }

    #[test]
    fn what_ends_the_selection_gives_the_sound() {
        type Happens = fn(&mut Rig);
        let cases: [(&str, Happens); 8] = [
            ("Cmd+C", |rig| key_event(rig, 8, KeyClass::Copy)),
            ("an arrow", |rig| key_event(rig, 123, KeyClass::Unseen)),
            ("Ctrl+E", |rig| key_event(rig, 14, KeyClass::Unseen)),
            ("Ctrl+W", |rig| key_event(rig, 13, KeyClass::Reset)),
            ("a click", click),
            ("another button", |rig| {
                click(rig);
                rig.engine.handle(&InputEvent::MouseEdit { t_ns: 0 }, false);
            }),
            ("lost keys", |rig| {
                rig.engine.handle(&InputEvent::Interrupted, false);
            }),
            ("Option click", |rig| {
                rig.engine.handle(&InputEvent::Interrupted, false);
                rig.engine.handle(&InputEvent::MouseEdit { t_ns: 0 }, false);
            }),
        ];
        for (name, happens) in cases {
            // With and without keys remembered.
            for typed in [false, true] {
                let mut rig = Rig::new();
                front(&rig, GHOSTTY);
                at_field(&rig, 7);
                on_screen(&rig, &["gh hb"]);
                if typed {
                    rig.typed(&[5, 4, SPACE, 4, 11]);
                }
                drag_again(&mut rig, "hb");
                happens(&mut rig);
                sound(&mut rig, "live_selection_ended_by_key_or_click");
                assert!(!rig.shared().line().ended, "{name}: one sound");
            }
        }
        // Typing ends it too; the typed word is then converted as usual.
        let mut rig = live("gh hbg", "hb");
        rig.typed(&[5]);
        assert!(rig.trigger());
        assert_eq!(rig.work()[0], "type 1 п");
        assert!(!rig.shared().line().ended);
    }

    #[test]
    fn a_live_selection_that_cannot_be_trusted_gives_the_sound() {
        for (field, copied, rule) in [
            ("gh hb", "hb\ngh", "drag_selection_several_lines"),
            ("gh hb", "h", "drag_selection_too_short"),
            ("gh hb", "bb", "live_selection_text_not_in_prompt"),
            // Across two rows.
            ("gh h\n  b", "hb", "live_selection_text_not_in_prompt"),
        ] {
            let mut rig = live(field, copied);
            sound(&mut rig, rule);
        }
        // Accessibility did not answer: it may be the terminal's own selection.
        let mut rig = live("gh hb", "hb");
        accessibility(&rig, Probe::Unavailable);
        sound(&mut rig, "live_selection_not_confirmed_by_accessibility");
        // Another element than the one of the drag, or none known.
        let mut rig = live("gh hb", "hb");
        at_field(&rig, 8);
        sound(&mut rig, "live_selection_in_another_field");
        let mut rig = live("gh hb", "hb");
        rig.shared().line().dragged_in = None;
        sound(&mut rig, "live_selection_in_another_field");
        // The screen is not new enough.
        let mut rig = live("gh hb", "hb");
        rig.worker.screen_settle = Duration::from_secs(60);
        rig.shared().line().changed = Some(Instant::now());
        sound(&mut rig, "screen_text_not_fresh_in_time");
    }

    #[test]
    fn the_field_is_read_again_after_a_live_replacement() {
        let replaced = |rig: &mut Rig| {
            assert_eq!(run_selection(rig), LIVE);
            record(rig);
        };
        let blank = "live_selection_blank_after_text_removed";
        let differs = "live_selection_result_differs_method_switched_off";
        // The drag took the blank behind the word too.
        let mut rig = live("gh hb gh", "hb");
        replaced(&mut rig);
        assert_eq!(checked_field(&mut rig, "gh ригh"), [differs]);
        let mut rig = live("gh hb gh", "hb");
        replaced(&mut rig);
        assert_eq!(checked_field(&mut rig, "gh риgh"), [blank]);
        assert!(!rig.shared().live_off.load(Ordering::Acquire));
        // No live selection after all: one character went, the text came at the end. Nothing
        // changed at all is as wrong.
        for field in ["gh hb gри", "gh hb gh", "Try something"] {
            let mut rig = live("gh hb gh", "hb");
            replaced(&mut rig);
            assert_eq!(checked_field(&mut rig, field), [differs], "{field}");
            // From now on only the sound.
            rig.engine.layouts.current.store(EN.0, Ordering::Release);
            on_screen(&rig, &["gh hb"]);
            drag_again(&mut rig, "hb");
            sound(&mut rig, "live_selection_switched_off_after_failed_check");
        }
        // After a key or a click, or in another element, the field says nothing.
        type Happens = fn(&mut Rig);
        let spoils: [Happens; 3] = [|rig| rig.typed(&[5]), click, |rig| at_field(rig, 8)];
        for spoil in spoils {
            let mut rig = live("gh hb", "hb");
            replaced(&mut rig);
            spoil(&mut rig);
            assert!(checked_field(&mut rig, "other").is_empty());
            assert!(!rig.shared().live_off.load(Ordering::Acquire));
        }
        // Drawn late: the second look finds it.
        let mut rig = live("gh hb", "hb");
        replaced(&mut rig);
        thread::sleep(CHECK_MARGIN + Duration::from_millis(10));
        assert!(rig.worker.follow_up());
        assert!(checked_field(&mut rig, "gh ри").is_empty());
    }

    #[test]
    fn a_live_replacement_is_turned_back_only_with_nothing_in_between() {
        type Happens = fn(&mut Rig);
        let spoils: [Happens; 4] = [
            |rig| key_event(rig, 8, KeyClass::Copy),
            |rig| key_event(rig, 123, KeyClass::Unseen),
            click,
            |rig| at_field(rig, 8),
        ];
        for spoil in spoils {
            let mut rig = live("gh hb", "hb");
            assert_eq!(run_selection(&mut rig), LIVE);
            record(&rig);
            spoil(&mut rig);
            let done = run_selection(&mut rig);
            assert!(!done.iter().any(|act| act.starts_with("type")), "{done:?}");
        }
    }

    /// No Backspaces into Ghostty while a selection of the program may be live, unless they
    /// are the one that removes it, or Ctrl+E has ended it first.
    #[test]
    fn a_terminal_never_gets_backspaces_before_ctrl_e_outside_the_live_method() {
        type Happens = fn(&mut Rig);
        let after_the_drag: [Happens; 6] = [
            |_| {},
            |rig| key_event(rig, 8, KeyClass::Copy),
            |rig| key_event(rig, ESCAPE_CODE, KeyClass::Reset),
            |rig| {
                source_keys(rig, true, false);
                key_event(rig, SPACE, KeyClass::InputSource);
            },
            // Shift+drag: the terminal's own selection over the live one.
            |rig| {
                click(rig);
                rig.engine.handle(&InputEvent::Dragged { t_ns: 0 }, false);
                selected(rig, "hb");
            },
            |rig| {
                click(rig);
                click(rig);
                selected(rig, "hb");
                screen_after(rig, "");
            },
        ];
        let mut erasing = 0;
        for (index, happens) in after_the_drag.iter().enumerate() {
            for field in [None, Some("gh hb"), Some("something else")] {
                let mut rig = prompt(GHOSTTY);
                at_field(&rig, 7);
                if let Some(field) = field {
                    on_screen(&rig, &[field]);
                }
                drag_again(&mut rig, "hb");
                happens(&mut rig);
                assert!(rig.trigger());
                let done = rig.work();
                let Some(first) = done.iter().find(|act| act.starts_with("type ")) else {
                    continue;
                };
                erasing += 1;
                let live = field == Some("gh hb") && first == "type 1 ри";
                assert!(live || done[0] == "LineEnd", "{index} {field:?} {done:?}");
            }
        }
        assert!(erasing >= 6, "{erasing}");
    }

    #[test]
    fn a_screen_without_the_field_leaves_the_typed_line_and_ctrl_e() {
        // "!" mode: the sign of the row is not the prompt sign.
        let mut rig = prompt(GHOSTTY);
        let rule = "\u{2500}".repeat(40);
        *rig.worker.screen.texts.lock().unwrap() =
            [format!("{rule}\n!\u{a0}gh hbgh\n{rule}")].into();
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        assert_eq!(run_selection(&mut rig), REPLACED);
    }

    #[test]
    fn a_live_replacement_waits_for_two_equal_reads_of_the_field() {
        let mut rig = live("gh", "hb");
        on_screen(&rig, &["gh", "gh h", "gh hb", "gh hb"]);
        assert_eq!(run_selection(&mut rig), LIVE);
        let mut rig = live("gh hb", "hb");
        rig.worker.screen.flicker.store(true, Ordering::Release);
        sound(&mut rig, "screen_text_not_fresh_in_time");
    }
}
