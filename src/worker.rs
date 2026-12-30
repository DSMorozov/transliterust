//! The engine behind the event tap and the worker that carries out a plan.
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
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
use crate::core::live_field::{self, Removed, Slot};
use crate::core::outcome::{Ax, Details, Outcome, Path, Read, Record, Rule, log_level};
use crate::core::planner;
use crate::core::settings::Settings;
use crate::core::typed_line::TypedLine;
use crate::core::types::{
    AppKind, AtCursor, Chord, Converted, Copied, CopyMiss, EditState, FieldId, Hidden, InputEvent,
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
/// Ghostty serves its screen text from a copy that lives half a second from the read that
/// filled it (measured: 502 to 549 ms); a read this long after the previous one is new.
pub const SCREEN_SETTLE: Duration = Duration::from_millis(550);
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
/// Time the program in the terminal gets to draw what a key did before the screen is read. A
/// read made too early costs the whole lifetime of the screen text before the next one.
const AFTER_KEY: Duration = Duration::from_millis(80);
/// Typed at the end of the input to see where it ends, and erased again.
const MARKER: char = '.';
/// Most Left arrows sent to turn back; 142 were measured.
const MAX_STEPS: usize = 200;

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
    /// The focus was found in a password field and nothing has moved it since: the keys
    /// typed now are not recorded.
    secret: bool,
    /// A key was dropped or left out meanwhile, or the start of the word was already
    /// unknown: what follows is not to pass for a whole word.
    skipped: bool,
    memory: FieldMemory<Remembered>,
    /// The mouse was dragged in a terminal after the last typed key.
    drag: Option<drag::Watch>,
    /// `events` at the latest drag: tells a drag made during an operation.
    dragged_at: u64,
    /// The clipboard's change count at the start of the operation now running in a terminal.
    count_while_busy: Option<isize>,
    /// Numbers the button presses in terminals, and the clipboard's change count at the last
    /// one, taken by the worker.
    presses: u64,
    count_at_press: Option<isize>,
    /// Terminals: the focused element when the latest word was started.
    home: Option<FieldId>,
    /// Since the latest drag nothing was seen that ends a selection of the program in the
    /// terminal: no key but modifiers, Esc and the switching shortcuts, and no button.
    live: bool,
    /// Something did end it, after the program had copied it.
    ended: bool,
    /// The focused element at the latest drag.
    dragged_in: Option<FieldId>,
    /// Esc presses since the latest drag: a second one clears the program's input.
    escapes: u8,
    /// The program's input field as it was at the latest drag.
    before: Before,
}

/// The input field of the program in the terminal before anything is sent to it.
#[derive(Clone, Debug, Default)]
enum Before {
    /// No drag whose field is to be read.
    #[default]
    NotWanted,
    Wanted,
    /// `None`: the field was not found.
    Read(Option<Field>),
}

/// The field as read from the screen.
#[derive(Clone)]
struct Field {
    rows: Vec<String>,
    /// Characters in a row of it.
    width: usize,
    /// The program takes keys as commands.
    vim: bool,
}

impl fmt::Debug for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Field")
            .field("rows", &Hidden(self.rows.len()))
            .field("width", &self.width)
            .field("vim", &self.vim)
            .finish()
    }
}

/// How a replacement in the program's selection is turned back.
#[derive(Clone, Debug)]
struct Live {
    area: FieldId,
    /// Where the text stands, if that could be told.
    slot: Option<Slot>,
    /// Left arrow presses from the end of the input to the end of the text, if countable.
    steps: Option<usize>,
}

/// What is kept for a field that was left.
#[derive(Clone, Debug)]
enum Remembered {
    Word(LineSnapshot),
    Replaced(Replaced),
}

/// Text that was put in place of other text, the unit a second trigger turns back.
#[derive(Clone)]
struct Replaced {
    old: String,
    new: String,
    from: LayoutId,
    to: LayoutId,
    /// The text area of VS Code it was typed into: it is turned back only where the text
    /// is seen before the cursor there.
    input: Option<FieldId>,
    /// Set where it replaced a selection of the program in the terminal.
    live: Option<Live>,
}

impl fmt::Debug for Replaced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Replaced")
            .field("old", &Hidden(self.old.chars().count()))
            .field("new", &Hidden(self.new.chars().count()))
            .field("from", &self.from)
            .field("to", &self.to)
            .field("input", &self.input)
            .field("live", &self.live)
            .finish()
    }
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
            live: self.live.clone(),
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
        if self.secret {
            match event {
                InputEvent::Key {
                    class:
                        KeyClass::Character | KeyClass::Space | KeyClass::Backspace | KeyClass::Unseen,
                    ..
                } => {
                    self.skipped = true;
                    return;
                }
                // The focus may have left the field: recording goes on, and the worker
                // looks again.
                InputEvent::MouseDown { .. }
                | InputEvent::FocusChanged
                | InputEvent::Key {
                    class: KeyClass::Reset | KeyClass::NewLine | KeyClass::Switch,
                    ..
                } => {
                    self.secret = false;
                    self.skipped = false;
                }
                _ => {}
            }
        }
        self.typed.on_event(event, app);
    }

    /// The focus is in a password field: nothing typed there may stay.
    fn hide_secret(&mut self) {
        // Noted before the line is dropped, and never taken back by a further such answer:
        // the answer may be out of date, and the word then goes on in an ordinary field.
        self.skipped |= !self.typed.is_empty() || self.typed.is_mid_word();
        self.typed
            .on_event(&InputEvent::Interrupted, AppKind::Ordinary);
        self.field = None;
        self.home = None;
        self.replaced = None;
        self.drag = None;
        self.before = Before::NotWanted;
        self.live = false;
        self.secret = true;
    }

    /// The focus is not in a password field.
    fn end_secret(&mut self) {
        // What was left out may be the start of the word being typed now.
        if std::mem::take(&mut self.secret) && std::mem::take(&mut self.skipped) {
            self.typed.lose();
        }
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
            InputEvent::Key { stroke, class, .. }
                if stroke.code == ESCAPE_CODE && stroke.mods == Mods::default() =>
            {
                self.escapes = self.escapes.saturating_add(1);
                *class != KeyClass::Switch && self.escapes > 1
            }
            InputEvent::Key { class, .. } => *class != KeyClass::Switch,
            InputEvent::MouseDown { .. }
            | InputEvent::MouseEdit { .. }
            | InputEvent::Interrupted => true,
            _ => false,
        };
        if ends {
            let copied = self.drag.is_some_and(|watch| watch.has_copy());
            self.ended |= std::mem::take(&mut self.live) && copied;
            self.drag = None;
            self.before = Before::NotWanted;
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

impl Journal {
    pub fn system_log(level: log::Level) -> Self {
        Self(Box::new(move |record| log::log!(level, "{record}")))
    }
}

impl Default for Journal {
    fn default() -> Self {
        Self::system_log(log_level(false))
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
    /// When the screen text of a terminal was last read.
    screen_read: Mutex<Option<Instant>>,
    /// Results of the live method that were not recognised, in a row; at two it is not used
    /// until the application restarts.
    live_failures: AtomicU32,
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
    pub fn with_journal(journal: Journal) -> Self {
        Self {
            journal,
            ..Self::default()
        }
    }

    /// Whether there are keys that the focus may have left in the wrong place, or keys are
    /// left out: the worker is then to look at the focused element.
    pub fn holds_keys(&self) -> bool {
        let line = self.line();
        line.secret || !line.typed.is_empty()
    }

    /// The periodic look for a focus that has moved without a key or a click; nothing is
    /// asked while the application is switched off. False if the worker is gone.
    pub fn guard_periodically(&self, jobs: &Sender<Job>) -> bool {
        !(self.settings.load().enabled && self.holds_keys()) || jobs.send(Job::Guard).is_ok()
    }

    fn screen_read(&self) -> MutexGuard<'_, Option<Instant>> {
        self.screen_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn live_off(&self) -> bool {
        self.live_failures.load(Ordering::Acquire) >= 2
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
    /// Look whether the focus is in a password field.
    Guard,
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
        let serial = line.serial;
        // The one terminal whose screen is read.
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
                    line.count_at_press = None;
                    let _ = self.jobs.send(Job::Press(line.presses));
                }
                InputEvent::Dragged { .. } => {
                    // A busy worker takes the count at the press too late: the operation
                    // itself leaves the clipboard of a terminal as it is.
                    let before = line.count_at_press.take().or(line.count_while_busy);
                    line.dragged_at = line.events;
                    line.drag = Some(drag::Watch::new(before, Instant::now()));
                    line.live = true;
                    line.ended = false;
                    line.dragged_in = None;
                    line.escapes = 0;
                    line.before = if shows_screen {
                        Before::Wanted
                    } else {
                        Before::NotWanted
                    };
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
        // Whether the keys now go to a password field is asked of the worker: after whatever
        // may have moved the focus, at the first key of a word, and while keys are left out.
        let key = matches!(
            seen,
            InputEvent::Key {
                class: KeyClass::Character | KeyClass::Space,
                ..
            }
        );
        if line.serial != serial || (key && (line.secret || line.typed.starts_word())) {
            // A lost worker is noticed at the next trigger.
            let _ = self.jobs.send(Job::Guard);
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
/// ones, and those at the end of a row do not count.
fn shown(rows: &[String]) -> Vec<String> {
    rows.iter()
        .map(|row| row.replace('\u{a0}', " ").trim_end().to_owned())
        .collect()
}

/// The program's input field in a screen text; `None` if it is not there.
fn field_of(text: &str) -> Option<Field> {
    let rows = claude_prompt::input_field(text)?;
    Some(Field {
        rows: shown(&rows),
        width: claude_prompt::width(text),
        vim: claude_prompt::vim_commands(text),
    })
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
    let (mut forget, mut identify, mut guard) = (false, None, false);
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
            Job::Guard => guard = true,
            Job::Forget => forget = true,
        }
    }
    if forget {
        ordered.push_front(Job::Forget);
    }
    ordered.extend(guard.then_some(Job::Guard));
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
        let reading = self.read_dragged_field();
        pending || watching || reading
    }

    /// Reads the screen text of the terminal and notes when.
    fn read_screen(&self) -> Option<String> {
        let text = self.screen.screen_text(SCREEN_LIMIT);
        *self.shared.screen_read() = Some(Instant::now());
        text
    }

    /// Whether a read of the screen text made now would be a new one.
    fn screen_expired(&self) -> bool {
        self.shared
            .screen_read()
            .is_none_or(|at| at.elapsed() >= self.screen_settle)
    }

    /// The program's input field on the screen now.
    fn read_field(&self) -> Option<Field> {
        field_of(&self.read_screen()?)
    }

    /// Reads the field once the program has copied a drag, so that it is known what the field
    /// held before anything is sent. True while that is still to be done.
    fn read_dragged_field(&self) -> bool {
        let dragged_in = {
            let line = self.shared.line();
            // Also after Cmd+C: the typed line is then compared with it.
            let waiting = matches!(line.before, Before::Wanted);
            let copied = line.drag.is_some_and(|watch| watch.has_copy());
            if !(waiting && copied) {
                return false;
            }
            line.dragged_in
        };
        if !self.screen_expired() {
            return true;
        }
        let here = dragged_in.is_some() && self.screen.field(SCREEN_LIMIT) == dragged_in;
        let field = here.then(|| self.read_field()).flatten();
        let mut line = self.shared.line();
        if matches!(line.before, Before::Wanted) && line.dragged_in == dragged_in {
            line.before = Before::Read(field);
        }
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
            Job::Guard => {
                self.in_password_field();
            }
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

    /// Looks whether the focus is in a password field and drops or takes up the line
    /// accordingly. Where that cannot be read, things stay as they were.
    fn in_password_field(&self) -> bool {
        match self.screen.password_field(SCREEN_LIMIT) {
            Some(true) => {
                // Dropped before the field is asked for: that can take long.
                self.shared.line().hide_secret();
                if let Some(field) = self.screen.field(SCREEN_LIMIT) {
                    self.shared.line().memory.remove(field);
                }
                true
            }
            Some(false) => {
                self.shared.line().end_secret();
                false
            }
            None => self.shared.line().secret,
        }
    }

    fn identify(&self, serial: u64) {
        // Nothing of a password field is ever kept for it.
        if self.in_password_field() {
            return;
        }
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
        // Before any text is read and anything is sent.
        if self.in_password_field() {
            job.note(|d| d.typed = 0);
            return self.refuse(job, Rule::PasswordField);
        }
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
        if job.app == AppKind::Terminal {
            let count = self.clipboard.change_count();
            self.shared.line().count_while_busy = Some(count);
        }
        match &job.task {
            Task::LastWord => self.last_word(job),
            Task::Selection => self.selection(job),
            Task::TurnBack(replaced) => self.turn_back(job, replaced),
        }
        self.shared.line().count_while_busy = None;
    }

    /// Call right after keys were posted. They end a selection of the program that was made
    /// before them (measured: a typed letter does), so a drag made during the operation is no
    /// longer live. One that ends after this is.
    fn typed_over_drag(&self, job: &Operation) {
        // The copy of such a drag must be seen while its time window is open.
        self.watch_drag();
        let mut line = self.shared.line();
        if line.dragged_at > job.events {
            line.live = false;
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
            let mut before = None;
            if program {
                before = match self.dragged_field(job) {
                    Ok(field) => field,
                    Err(rule) => return job.left(rule),
                };
                let dragged_in = self.shared.line().dragged_in;
                let area = dragged_in.filter(|&area| self.screen.field(SCREEN_LIMIT) == Some(area));
                // Why the live method is not used, although something was copied.
                let why = if before.is_none() {
                    // Not Claude Code, not its ordinary input, or another element.
                    None
                } else if self.shared.live_off() {
                    Some(Rule::LiveDisabled)
                } else if job.details.get().ax != Ax::Empty {
                    // It may be the terminal's own selection, which is only visual.
                    Some(Rule::LiveNotConfirmed)
                } else if !job.live {
                    Some(Rule::LiveEnded)
                } else if area.is_none() {
                    Some(Rule::LiveElsewhere)
                } else {
                    match (&before, area) {
                        (Some(field), _) if field.vim => Some(Rule::LiveVim),
                        (Some(field), _) if live_field::count(&field.rows, &selected) == 0 => {
                            Some(Rule::LiveNotInField)
                        }
                        (Some(field), _) if !live_field::tellable(&field.rows, &selected) => {
                            Some(Rule::LiveAmbiguous)
                        }
                        (Some(field), Some(area)) => {
                            return self.replace_live(job, &selected, &converted, to, area, field);
                        }
                        _ => None,
                    }
                };
                // Otherwise the typed line is used, where it is known: Ctrl+E ends whatever is
                // selected in the program before anything is erased.
                if let Some(why) = why
                    && !job.line.known_from_start
                {
                    return self.refuse(job, why);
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
            // A dropped file, or a cursor that was inside older text: the field does not
            // end with the typed keys, or holds the selection twice.
            if let Some(field) = &before
                && let Some(typed) = planner::typed_text(&job.line.keys, &job.pair)
            {
                if !planner::field_ends_with(&field.rows, &typed) {
                    return self.refuse(job, Rule::ScreenTailDiffers);
                }
                match live_field::count(&field.rows, &selected) {
                    0 => return self.refuse(job, Rule::NotInCommand),
                    1 => {}
                    _ => return self.refuse(job, Rule::FoundTwice),
                }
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
                *self.shared.screen_read() = Some(Instant::now());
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

    /// The field as it was at the drag, read now if that is still to be done.
    fn dragged_field(&self, job: &Operation) -> Result<Option<Field>, Rule> {
        if matches!(self.shared.line().before, Before::Wanted) {
            if !self.wait_new_screen(job) {
                return Err(Rule::Changed);
            }
            self.read_dragged_field();
        }
        Ok(match &self.shared.line().before {
            Before::Read(field) => field.clone(),
            _ => None,
        })
    }

    /// Waits until a read of the screen text gives a new one; the user's keys stay held.
    /// False if nothing may be done any more.
    fn wait_new_screen(&self, job: &Operation) -> bool {
        while !self.screen_expired() {
            if !self.may_go_on(job) {
                return false;
            }
            thread::sleep(FOLLOW_STEP);
        }
        self.may_go_on(job)
    }

    /// Waits until a read gives a new screen text, whatever happens meanwhile: used after
    /// something was erased, when the operation has to be finished.
    fn outwait_screen(&self) {
        while !self.screen_expired() {
            self.keys.extend(SELECTION_HOLD);
            self.watch_drag();
            thread::sleep(FOLLOW_STEP);
        }
    }

    /// Whether what is typed now would go to another place than `area`. No answer is no
    /// sign of that.
    fn moved_away(&self, job: &Operation, area: FieldId) -> bool {
        self.shared.front.load().id != job.app_id
            || self.shared.panel_shown()
            || self
                .screen
                .field(SCREEN_LIMIT)
                .is_some_and(|field| field != area)
    }

    /// A selection that the program in the terminal made at a drag: one Backspace removes it
    /// (measured), and the field is read to see that it did, before the
    /// converted text is typed. Then Ctrl+E brings the cursor to the end of the line.
    ///
    /// Once the Backspace is sent the operation is not given up, which would leave the text
    /// erased; only where the keys would go elsewhere nothing is typed. A drag meanwhile does
    /// not move the cursor. A plain click does, and cannot be seen on the screen: the new text
    /// is then typed where the click was.
    fn replace_live(
        &self,
        job: &Operation,
        selected: &str,
        converted: &Converted,
        to: &LayoutMap,
        area: FieldId,
        field: &Field,
    ) {
        let before = field.rows.as_slice();
        if !self.wait_new_screen(job) {
            return job.left(Rule::Changed);
        }
        // `None`: the screen could not be read at all.
        let read = || {
            let text = self.read_screen()?;
            Some(field_of(&text))
        };
        let outcome = |after: &Option<Option<Field>>| match after {
            Some(Some(after)) => live_field::removed(before, selected, &after.rows),
            _ => Removed::Other,
        };
        self.injector.type_over(1, &[]);
        thread::sleep(AFTER_KEY);
        let mut after = read();
        // The program may not have drawn the change yet, or one read went wrong.
        if matches!(outcome(&after), Removed::Nothing | Removed::Other) {
            self.outwait_screen();
            after = read();
        }
        if self.moved_away(job, area) {
            self.typed_over_drag(job);
            self.drop_drag(job, true);
            return self.refuse(job, Rule::LiveMoved);
        }
        let put_back = |text: &str| {
            self.injector.type_over(0, &planner::typed_chars(text, to));
        };
        let (slot, blank, rule) = match outcome(&after) {
            Removed::Selection(slot) => (slot, "", Rule::LiveReplaced),
            Removed::SelectionAndBlank(slot) => (slot, " ", Rule::LiveReplacedBlank),
            // Not selected in the input: the Backspace took its last character.
            Removed::OneCharacter(c) => {
                put_back(&c.to_string());
                self.typed_over_drag(job);
                return self.live_refusal(job, Rule::LiveNotInPrompt);
            }
            // Most likely a blank at the end, which the screen does not show.
            Removed::Nothing => {
                put_back(" ");
                self.typed_over_drag(job);
                return self.live_refusal(job, Rule::LiveNothingRemoved);
            }
            Removed::Other => {
                // With the whole input selected nothing can have been damaged: not counted.
                let counted = u32::from(live_field::whole(before, selected).is_none());
                let failures = self
                    .shared
                    .live_failures
                    .fetch_add(counted, Ordering::AcqRel)
                    + counted;
                // What was erased is typed again where the field shows it gone, or cannot
                // be read. Where no field is shown, something else may take the keys.
                let gone = match &after {
                    Some(Some(after)) => {
                        live_field::count(&after.rows, selected)
                            < live_field::count(before, selected)
                    }
                    Some(None) => false,
                    None => true,
                };
                if gone {
                    put_back(selected);
                    self.line_end();
                }
                self.typed_over_drag(job);
                self.drop_drag(job, true);
                let rule = if failures < 2 {
                    Rule::LiveDiffers
                } else {
                    Rule::LiveDisabled
                };
                return self.refuse(job, rule);
            }
        };
        self.shared.live_failures.store(0, Ordering::Release);
        let new = format!("{}{blank}", converted.text);
        put_back(&new);
        self.line_end();
        self.typed_over_drag(job);
        job.converted();
        job.left(rule);
        // A word longer than a row hides nothing at its break, which cannot be counted then.
        let steps = slot
            .as_ref()
            .and_then(|slot| slot.steps_back(before, field.width));
        self.finish(
            job,
            Replaced {
                old: format!("{selected}{blank}"),
                new,
                from: converted.from,
                to: converted.to,
                input: None,
                live: Some(Live { area, slot, steps }),
            },
        );
    }

    fn line_end(&self) {
        if !self.injector.chord(drag::LINE_END) {
            log::warn!("could not send the line end");
        }
    }

    /// The field is as it was; the drag is used up.
    fn live_refusal(&self, job: &Operation, rule: Rule) {
        self.shared.live_failures.store(0, Ordering::Release);
        self.drop_drag(job, false);
        self.refuse(job, rule);
    }

    /// Nothing is selected in the program any more. A drag made meanwhile stays.
    fn drop_drag(&self, job: &Operation, line_unknown: bool) {
        let mut line = self.shared.line();
        if line.events == job.events {
            line.drag = None;
            line.before = Before::NotWanted;
            line.live = false;
            line.ended = false;
        }
        if line_unknown {
            line.typed.lose();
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
        if let Some(live) = &last.live {
            return self.turn_back_live(job, last, live, to);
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

    /// Turns back a replacement in the program's input. Since it there was no key and no
    /// button (else the engine would not ask), so the cursor is at the end of the line. A
    /// marker typed there shows that the field still holds the text, and how many blanks the
    /// screen does not show at its end. Then Left to the text, Backspaces, the original, and
    /// Ctrl+E (measured).
    fn turn_back_live(&self, job: &Operation, last: &Replaced, live: &Live, to: &LayoutMap) {
        let here = self.screen.field(SCREEN_LIMIT) == Some(live.area);
        let steps = live.steps.filter(|&steps| steps <= MAX_STEPS);
        let (Some(slot), Some(steps), Some(erase), true) =
            (&live.slot, steps, planner::backspaces(&last.new), here)
        else {
            return self.refuse(job, Rule::TurnBackUnverified);
        };
        if !self.may_go_on(job) {
            return job.left(Rule::Changed);
        }
        let marker = planner::typed_chars(&MARKER.to_string(), to);
        self.injector.type_over(0, &marker);
        thread::sleep(AFTER_KEY);
        let expected = slot.with(&last.new);
        let hidden = |field: &Option<Field>| {
            let rows = &field.as_ref()?.rows;
            live_field::hidden_blanks(rows, &expected, MARKER)
        };
        let read = || {
            self.outwait_screen();
            self.read_field()
        };
        let mut field = read();
        // The program may not have drawn the marker yet, or one read went wrong.
        if hidden(&field).is_none() {
            field = read();
        }
        if self.moved_away(job, live.area) {
            return self.refuse(job, Rule::MarkerLeft);
        }
        let marked = field
            .as_ref()
            .is_some_and(|field| live_field::shows_marker(&field.rows, &expected, MARKER));
        // A click may have moved the cursor: the converted text stays, and only the marker
        // is erased, from the end of the line, where Ctrl+E is safe to go.
        if !self.may_go_on(job) {
            // Over several rows Ctrl+E may end at another line than the marker's.
            let one_row = field.as_ref().is_some_and(|field| field.rows.len() == 1);
            if !(marked && one_row) {
                return self.refuse(job, Rule::MarkerLeft);
            }
            self.line_end();
            self.injector.type_over(1, &[]);
            self.typed_over_drag(job);
            return self.refuse(job, Rule::LiveInterrupted);
        }
        let Some(hidden) = hidden(&field) else {
            // Erased only where it is seen: anything else might take the user's text.
            if !marked {
                return self.refuse(job, Rule::MarkerLeft);
            }
            self.injector.type_over(1, &[]);
            return self.refuse(job, Rule::TurnBackUnverified);
        };
        self.injector.type_over(1, &[]);
        for _ in 0..steps + hidden {
            if !self.injector.chord(Chord::Left) {
                return job.left(Rule::Changed);
            }
        }
        self.injector
            .type_over(erase, &planner::typed_chars(&last.old, to));
        self.line_end();
        self.typed_over_drag(job);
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
            // A drag made during the operation stays as it is.
            if unchanged {
                line.drag = None;
                line.live = false;
                line.ended = false;
                line.before = Before::NotWanted;
            }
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
        field: Arc<Mutex<Option<FieldId>>>,
        at: Mutex<AtCursor>,
        selected: Mutex<Probe>,
        editable: Mutex<Option<bool>>,
        /// The screen texts of the next reads; the last one stays.
        texts: Mutex<VecDeque<String>>,
        /// When the screen text was read.
        reads: Mutex<Vec<Instant>>,
        /// Happens during the next read of the screen.
        at_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// The focused text area outside the terminal.
        area: Mutex<Option<FieldId>>,
        /// What the focused element is said to be.
        password: Arc<Mutex<Option<bool>>>,
        /// Happens during the next question which field has the focus.
        at_field: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl ScreenReader for Screen {
        fn password_field(&self, _limit: Duration) -> Option<bool> {
            *self.password.lock().unwrap()
        }

        fn screen_text(&self, _limit: Duration) -> Option<String> {
            self.reads.lock().unwrap().push(Instant::now());
            if let Some(happens) = self.at_read.lock().unwrap().take() {
                happens();
            }
            let mut texts = self.texts.lock().unwrap();
            if texts.len() > 1 {
                texts.pop_front()
            } else {
                texts.front().cloned()
            }
        }

        fn field(&self, _limit: Duration) -> Option<FieldId> {
            if let Some(happens) = self.at_field.lock().unwrap().take() {
                happens();
            }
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
                        field: Arc::default(),
                        at: Mutex::default(),
                        selected: Mutex::new(Probe::Empty),
                        editable: Mutex::new(Some(true)),
                        texts: Mutex::default(),
                        reads: Mutex::default(),
                        at_read: Mutex::default(),
                        area: Mutex::default(),
                        password: Arc::default(),
                        at_field: Mutex::default(),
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
        let operation = std::iter::from_fn(|| rig.jobs.try_recv().ok())
            .find(|job| matches!(job, Job::Operation(_)))
            .unwrap();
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
                Job::Guard => "guard".into(),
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
        drag_again(&mut rig, field, copied);
        rig
    }

    fn drag_again(rig: &mut Rig, field: &str, copied: &str) {
        on_screen(rig, &[field]);
        dragged(rig);
        program_copies(rig, copied, None);
        // The worker notes the element, sees the copy and reads the field.
        serve(rig);
        assert!(rig.worker.follow_up());
    }

    /// The trigger, with `after` on the screen once the Backspace is sent.
    fn leaves(rig: &mut Rig, after: &[&str]) -> (Vec<String>, &'static str) {
        on_screen(rig, after);
        let done = run_selection(rig);
        (done, record(rig).1[3])
    }

    const REPLACED_LIVE: &str = "replaced_in_live_selection";
    const WITH_BLANK: &str = "replaced_in_live_selection_with_blank_restored";
    const DIFFERS: &str = "live_selection_result_differs";
    const DISABLED: &str = "live_selection_result_differs_twice_method_switched_off";
    const ENDED: &str = "live_selection_ended_by_key_or_click";
    const UNVERIFIED: &str = "turn_back_not_verified";

    fn acts(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    /// One Backspace, `typed`, Ctrl+E.
    fn replacing(typed: &str) -> Vec<String> {
        acts(&["type 1 ", typed, "LineEnd", "select 2", "release"])
    }

    #[test]
    fn the_removal_of_the_selection_is_seen_before_the_text_is_typed() {
        for (field, copied, after, typed, rule) in [
            ("x gh y", "gh", "x  y", "type 0 пр", REPLACED_LIVE),
            // The drag took the blank behind the word.
            ("x gh y", "gh", "x y", "type 0 пр ", WITH_BLANK),
            // A blank before the word is in the copy.
            ("x gh y", " gh", "x y", "type 0  пр", REPLACED_LIVE),
            // The end of the input, where a blank does not show.
            ("x gh", "gh", "x", "type 0 пр", REPLACED_LIVE),
            // The word stands twice.
            ("gh x gh", "gh", "gh x", "type 0 пр", REPLACED_LIVE),
            // Two and three rows; the rows below may move up.
            (
                "x gh yy\n  zz",
                "gh",
                "x  yy\n  zz",
                "type 0 пр",
                REPLACED_LIVE,
            ),
            (
                "one two\n  gh four\n  five",
                "gh",
                "one two\n   four\n  five",
                "type 0 пр",
                REPLACED_LIVE,
            ),
            (
                "x gh yy\n  zz bb",
                "gh",
                "x yy zz\n  bb",
                "type 0 пр ",
                WITH_BLANK,
            ),
        ] {
            let mut rig = live(field, copied);
            assert_eq!(
                leaves(&mut rig, &[after]),
                (replacing(typed), rule),
                "{field:?} {after:?}"
            );
        }
        // Drawn late: the second, new read shows it.
        let mut rig = live("x gh y", "gh");
        assert_eq!(leaves(&mut rig, &["x gh y", "x  y"]).1, REPLACED_LIVE);
        // Cyrillic.
        let mut rig = live("x пр y", "пр");
        rig.engine.layouts.current.store(RU.0, Ordering::Release);
        assert_eq!(
            leaves(&mut rig, &["x  y"]).0,
            ["type 1 ", "type 0 gh", "LineEnd", "select 1", "release"]
        );
    }

    #[test]
    fn a_backspace_that_removed_something_else_is_made_good() {
        // Dragged in the output, or nothing selected any more: the last character went.
        let mut rig = live("x gh y", "gh");
        assert_eq!(
            leaves(&mut rig, &["x gh"]),
            (
                acts(&["type 1 ", "type 0 y", "beep", "release"]),
                "live_selection_not_in_prompt_last_character_restored"
            )
        );
        // The drag is used up: nothing more is erased.
        assert!(
            !run_selection(&mut rig)
                .iter()
                .any(|a| a.starts_with("type"))
        );
        // Nothing that shows was removed: a blank at the end.
        let mut rig = live("x gh y", "gh");
        assert_eq!(
            leaves(&mut rig, &["x gh y"]),
            (
                acts(&["type 1 ", "type 0  ", "beep", "release"]),
                "live_selection_removed_nothing_visible_blank_restored"
            )
        );
        assert!(!rig.shared().live_off());
    }

    #[test]
    fn what_is_not_recognised_twice_in_a_row_switches_the_method_off() {
        let put_back = acts(&["type 1 ", "type 0 gh", "LineEnd", "beep", "release"]);
        let mut rig = live("x gh y", "gh");
        assert_eq!(leaves(&mut rig, &["else"]), (put_back.clone(), DIFFERS));
        // A recognised result in between starts the count again.
        drag_again(&mut rig, "x gh y", "gh");
        assert_eq!(leaves(&mut rig, &["x  y"]).1, REPLACED_LIVE);
        rig.engine.layouts.current.store(EN.0, Ordering::Release);
        drag_again(&mut rig, "x gh y", "gh");
        assert_eq!(leaves(&mut rig, &["x g z"]).1, DIFFERS);
        // The field is covered or gone: the same.
        drag_again(&mut rig, "x gh y", "gh");
        rig.worker.screen.texts.lock().unwrap().clear();
        assert_eq!(run_selection(&mut rig), put_back);
        assert_eq!(record(&rig).1[3], DISABLED);
        drag_again(&mut rig, "x gh y", "gh");
        assert_eq!(
            leaves(&mut rig, &["x  y"]),
            (acts(&["beep", "release"]), DISABLED)
        );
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
            let mut rig = live("x gh y", "gh");
            happens(&mut rig);
            assert_eq!(leaves(&mut rig, &["x  y"]).1, REPLACED_LIVE, "{name}");
        }
    }

    #[test]
    fn what_ends_the_selection_gives_the_sound() {
        type Happens = fn(&mut Rig);
        let cases: [(&str, Happens); 9] = [
            ("Cmd+C", |rig| key_event(rig, 8, KeyClass::Copy)),
            ("two Esc", |rig| {
                key_event(rig, ESCAPE_CODE, KeyClass::Reset);
                key_event(rig, ESCAPE_CODE, KeyClass::Reset);
            }),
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
            let mut rig = live("x gh y", "gh");
            happens(&mut rig);
            assert_eq!(
                leaves(&mut rig, &["x  y"]),
                (acts(&["beep", "release"]), ENDED),
                "{name}"
            );
        }
        // Typing ends it too; the typed word is then converted as usual.
        let mut rig = live("gh hbg", "hb");
        rig.typed(&[5]);
        assert!(rig.trigger());
        assert_eq!(rig.work()[0], "type 1 п");
        assert!(!rig.shared().line().ended);
    }

    #[test]
    fn a_live_selection_that_cannot_be_trusted_sends_nothing() {
        for (field, copied, rule) in [
            ("gh hb", "hb\ngh", "drag_selection_several_lines"),
            ("gh hb", "h", "drag_selection_too_short"),
            ("gh hb", "bb", "live_selection_text_not_in_prompt"),
            // Across two rows.
            ("gh h\n  b", "hb", "live_selection_text_not_in_prompt"),
            // Removing " b" and removing the last character look the same.
            ("gh b", " b", "live_selection_result_could_not_be_told"),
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
        // Keys are commands there.
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        let screen = claude_screen("\u{276f}\u{a0}gh hb") + "\n  -- NORMAL --";
        *rig.worker.screen.texts.lock().unwrap() = [screen].into();
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        serve(&mut rig);
        assert!(rig.worker.follow_up());
        sound(&mut rig, "live_selection_vim_command_mode");
    }

    #[test]
    fn every_read_of_the_screen_around_the_backspace_is_a_new_one() {
        let settle = Duration::from_millis(80);
        let mut rig = Rig::new();
        rig.worker.screen_settle = settle;
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        drag_again(&mut rig, "x gh y", "gh");
        // Drawn late, so there are two reads after the Backspace.
        assert_eq!(leaves(&mut rig, &["x gh y", "x  y"]).1, REPLACED_LIVE);
        // Another drag at once, and the turn of the marker.
        rig.engine.layouts.current.store(EN.0, Ordering::Release);
        on_screen(&rig, &["x gh y"]);
        dragged(&mut rig);
        program_copies(&rig, "gh", None);
        serve(&mut rig);
        assert!(rig.worker.follow_up());
        thread::sleep(settle);
        rig.worker.follow_up();
        assert_eq!(leaves(&mut rig, &["x  y"]).1, REPLACED_LIVE);
        assert_eq!(leaves(&mut rig, &["x пр y."]).1, "-");
        let reads = rig.worker.screen.reads.lock().unwrap();
        assert!(reads.len() >= 6, "{}", reads.len());
        for pair in reads.windows(2) {
            assert!(pair[1] - pair[0] >= settle, "{:?}", pair[1] - pair[0]);
        }
    }

    fn at_next_read(rig: &Rig, happens: impl FnOnce() + Send + 'static) {
        *rig.worker.screen.at_read.lock().unwrap() = Some(Box::new(happens));
    }

    fn press_during_read(rig: &Rig) {
        let shared = rig.engine.shared.clone();
        at_next_read(rig, move || {
            let press = InputEvent::MouseDown { t_ns: 0 };
            let mut line = shared.line();
            line.apply(&press, AppKind::Terminal);
            // And the drag that follows the press.
            line.drag = Some(drag::Watch::new(None, Instant::now()));
            line.live = true;
        });
    }

    fn sound_after_backspace(rig: &mut Rig, done: &[&str], rule: &str) {
        assert_eq!(run_selection(rig), done);
        assert_eq!(record(rig).1[3], rule);
    }

    /// Seen in a live test: a new drag while the screen had not yet drawn the Backspace.
    #[test]
    fn a_new_drag_during_the_operation_does_not_leave_the_word_erased() {
        let mut rig = live("x gh y", "gh");
        press_during_read(&rig);
        assert_eq!(
            leaves(&mut rig, &["x gh y", "x  y"]),
            (replacing("type 0 пр"), REPLACED_LIVE)
        );
        // The new drag is not forgotten.
        let line = rig.shared().line();
        assert!(line.drag.is_some() && line.live);
    }

    #[test]
    fn once_the_backspace_is_sent_the_text_is_finished_or_put_back() {
        // The keys are no longer held: finished.
        let mut rig = live("x gh y", "gh");
        let gone = rig.worker.keys.gone.clone();
        at_next_read(&rig, move || gone.store(true, Ordering::Release));
        assert_eq!(leaves(&mut rig, &["x gh y", "x  y"]).1, REPLACED_LIVE);
        let restored = ["type 1 ", "type 0 gh", "LineEnd", "beep", "release"];
        // The screen cannot be read.
        let mut rig = live("x gh y", "gh");
        rig.worker.screen.texts.lock().unwrap().clear();
        sound_after_backspace(&mut rig, &restored, DIFFERS);
        // Something else changed too, and the word is gone.
        let mut rig = live("x gh y", "gh");
        on_screen(&rig, &["other"]);
        sound_after_backspace(&mut rig, &restored, DIFFERS);
        // The word is still there: nothing was erased of it.
        let mut rig = live("x gh y", "gh");
        on_screen(&rig, &["gh changed"]);
        sound_after_backspace(&mut rig, &["type 1 ", "beep", "release"], DIFFERS);
        // Something covers the field: keys would go to it.
        let mut rig = live("x gh y", "gh");
        *rig.worker.screen.texts.lock().unwrap() = ["a question".into()].into();
        sound_after_backspace(&mut rig, &["type 1 ", "beep", "release"], DIFFERS);
    }

    #[test]
    fn nothing_is_typed_where_the_focus_has_moved_after_the_backspace() {
        const MOVED: &str = "live_selection_focus_moved_after_backspace";
        for way in 0..3 {
            let mut rig = live("x gh y", "gh");
            let shared = rig.engine.shared.clone();
            // The element is read by the worker after the screen.
            match way {
                0 => at_next_read(&rig, move || {
                    shared.front.store(Arc::new(Front::default()));
                }),
                1 => at_next_read(&rig, move || shared.set_panel_shown(true)),
                _ => {
                    let field = rig.worker.screen.field.clone();
                    at_next_read(&rig, move || {
                        *field.lock().unwrap() = None.or(Some(OTHER_FIELD))
                    });
                }
            }
            on_screen(&rig, &["x  y"]);
            assert_eq!(
                run_selection(&mut rig),
                ["type 1 ", "beep", "release"],
                "{way}"
            );
            assert_eq!(record(&rig).1[3], MOVED, "{way}");
        }
    }

    const OTHER_FIELD: FieldId = FieldId {
        pid: 9,
        window: 9,
        element: 9,
    };

    #[test]
    fn what_happens_before_the_backspace_sends_nothing() {
        let mut rig = live("x gh y", "gh");
        rig.worker.keys.gone.store(true, Ordering::Release);
        assert_eq!(run_selection(&mut rig), ["release"]);
        let mut rig = live("x gh y", "gh");
        click(&mut rig);
        assert_eq!(run_selection(&mut rig), ["beep", "release"]);
    }

    const NOT_IN_PROMPT: &str = "live_selection_not_in_prompt_last_character_restored";

    /// Check 60, R3: a click put the cursor into a word of the prompt, the drag was elsewhere.
    #[test]
    fn one_character_taken_from_inside_a_word_is_typed_back() {
        for (field, after) in [("x ghbg y", "x gbg y"), ("ghbg", "gbg")] {
            let mut rig = live(field, "ghbg");
            assert_eq!(
                leaves(&mut rig, &[after]),
                (
                    acts(&["type 1 ", "type 0 h", "beep", "release"]),
                    NOT_IN_PROMPT
                )
            );
        }
    }

    /// Check 60, R1.
    #[test]
    fn turn_back_erases_its_marker_on_the_first_of_two_lines() {
        let mut rig = live("x gh y\n  b", "gh");
        assert_eq!(leaves(&mut rig, &["x  y\n  b"]).1, REPLACED_LIVE);
        assert_eq!(
            leaves(&mut rig, &["x пр y.\n  b"]),
            (
                acts(&["type 0 .", "type 1 ", "beep", "release"]),
                UNVERIFIED
            )
        );
        // After a press the cursor may be on the other line: the marker stays, with the sound.
        let mut rig = live("x gh y\n  b", "gh");
        leaves(&mut rig, &["x  y\n  b"]);
        press_during_read(&rig);
        assert_eq!(
            leaves(&mut rig, &["x пр y.\n  b"]),
            (
                acts(&["type 0 .", "beep", "release"]),
                "turn_back_not_verified_marker_left_in_prompt"
            )
        );
    }

    /// Check 60, R2: the sizes measured at 112 columns.
    #[test]
    fn a_break_after_a_row_of_the_measured_width_is_not_counted_back() {
        let screen = |first: &str, second: &str| {
            let rule = "\u{2500}".repeat(112);
            format!("{rule}\n\u{276f}\u{a0}{first}\n  {second}\n{rule}")
        };
        let show = |rig: &Rig, text: String| {
            *rig.worker.screen.texts.lock().unwrap() = [text].into();
        };
        let address = "h".repeat(108 - "x gh ".len());
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        show(&rig, screen(&format!("x gh {address}"), "tail"));
        dragged(&mut rig);
        program_copies(&rig, "gh", None);
        serve(&mut rig);
        assert!(rig.worker.follow_up());
        show(&rig, screen(&format!("x  {address}"), "tail"));
        run_selection(&mut rig);
        assert_eq!(record(&rig).1[3], REPLACED_LIVE);
        assert_eq!(run_selection(&mut rig), ["beep", "release"]);
        assert_eq!(record(&rig).1[3], UNVERIFIED);
    }

    /// A drag that starts and ends while the operation reads the screen, as the engine and the
    /// program in the terminal would do it.
    fn drag_during_read(rig: &Rig) {
        let shared = rig.engine.shared.clone();
        let count = rig.worker.clipboard.count.clone();
        at_next_read(rig, move || {
            let press = InputEvent::MouseDown { t_ns: 0 };
            let mut line = shared.line();
            line.apply(&press, AppKind::Terminal);
            let before = line.count_while_busy;
            assert!(before.is_some());
            line.events += 1;
            line.dragged_at = line.events;
            line.drag = Some(drag::Watch::new(before, Instant::now()));
            line.live = true;
            count.fetch_add(1, Ordering::AcqRel);
        });
    }

    #[test]
    fn a_drag_made_during_the_operation_is_seen_and_is_no_longer_live() {
        let mut rig = live("x gh y", "gh");
        drag_during_read(&rig);
        assert_eq!(leaves(&mut rig, &["x  y"]).1, REPLACED_LIVE);
        {
            let line = rig.shared().line();
            assert!(line.drag.is_some_and(|watch| watch.has_copy()));
            assert!(!line.live && line.count_while_busy.is_none());
        }
        // The next trigger gives the sound and sends no Backspace.
        rig.worker.follow_up();
        assert_eq!(leaves(&mut rig, &["x пр y"]).0, ["beep", "release"]);
        // One made afterwards is live.
        drag_again(&mut rig, "x gh y", "gh");
        assert!(rig.shared().line().live);
    }

    #[test]
    fn a_drag_without_a_count_at_the_press_takes_the_one_of_the_running_operation() {
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        rig.shared().line().count_while_busy = Some(5);
        click(&mut rig);
        rig.engine.handle(&InputEvent::Dragged { t_ns: 0 }, false);
        let line = rig.shared().line();
        assert_eq!(line.dragged_at, line.events);
        let mut watch = line.drag.unwrap();
        watch.observe(6, Instant::now());
        assert!(watch.has_copy());
    }

    #[test]
    fn a_press_while_turning_back_leaves_the_converted_text_without_the_marker() {
        let mut rig = live("x gh y", "gh");
        leaves(&mut rig, &["x  y"]);
        press_during_read(&rig);
        assert_eq!(
            leaves(&mut rig, &["x пр y."]),
            (
                acts(&["type 0 .", "LineEnd", "type 1 ", "beep", "release"]),
                "live_selection_interrupted_while_turning_back"
            )
        );
    }

    #[test]
    fn a_live_replacement_is_turned_back_from_the_end_of_the_line() {
        let mut rig = live("x gh y", "gh");
        leaves(&mut rig, &["x  y"]);
        let back = |typed: &str, layout: &str, lefts: usize| {
            let mut all = acts(&["type 0 .", "type 1 "]);
            all.extend(vec!["Left".to_owned(); lefts]);
            all.extend(acts(&[typed, "LineEnd", layout, "release"]));
            all
        };
        assert_eq!(
            leaves(&mut rig, &["x пр y."]).0,
            back("type 2 gh", "select 1", 2)
        );
        // And forth again.
        assert_eq!(
            leaves(&mut rig, &["x gh y."]).0,
            back("type 2 пр", "select 2", 2)
        );
        // The blank that went with the word is typed and erased with it.
        let mut rig = live("x gh y", "gh");
        leaves(&mut rig, &["x y"]);
        assert_eq!(
            leaves(&mut rig, &["x пр y."]).0,
            back("type 3 gh ", "select 1", 1)
        );
        // Blanks at the end, which only the marker shows.
        let mut rig = live("x gh", "gh");
        leaves(&mut rig, &["x"]);
        assert_eq!(
            leaves(&mut rig, &["x пр  ."]).0,
            back("type 2 gh", "select 1", 2)
        );
        // Over rows: a break is one step.
        let mut rig = live("x gh yy\n  zz", "gh");
        leaves(&mut rig, &["x  yy\n  zz"]);
        assert_eq!(
            leaves(&mut rig, &["x пр yy\n  zz."]).0,
            back("type 2 gh", "select 1", 6)
        );
    }

    #[test]
    fn a_live_replacement_is_not_turned_back_where_something_differs() {
        let replaced = || {
            let mut rig = live("x gh y", "gh");
            leaves(&mut rig, &["x  y"]);
            rig
        };
        let erased = acts(&["type 0 .", "type 1 ", "beep", "release"]);
        let left = acts(&["type 0 .", "beep", "release"]);
        const LEFT: &str = "turn_back_not_verified_marker_left_in_prompt";
        // The marker is at the end of other text: erased. Elsewhere or not seen: left.
        for (screen, done, rule) in [
            ("x other y.", &erased, UNVERIFIED),
            ("x пр y", &left, LEFT),
            ("x . пр y", &left, LEFT),
        ] {
            let mut rig = replaced();
            assert_eq!(
                leaves(&mut rig, &[screen]),
                (done.clone(), rule),
                "{screen}"
            );
        }
        // No field: it is not known where the marker went.
        let mut rig = replaced();
        rig.worker.screen.texts.lock().unwrap().clear();
        assert_eq!(run_selection(&mut rig), left);
        assert_eq!(record(&rig).1[3], LEFT);
        // One bad read, then a good one.
        let mut rig = replaced();
        let (done, _) = leaves(&mut rig, &["x пр y", "x пр y."]);
        assert_eq!(done[done.len() - 3], "LineEnd", "{done:?}");
        // The marker alone on a later row: a blank at the break would not be counted.
        let mut rig = replaced();
        assert_eq!(
            leaves(&mut rig, &["x пр y\n  ."]),
            (erased.clone(), UNVERIFIED)
        );
        // Another element: nothing at all.
        let mut rig = replaced();
        at_field(&rig, 8);
        sound(&mut rig, UNVERIFIED);
        // A key or a click since: it is no longer the unit to turn back.
        type Happens = fn(&mut Rig);
        let spoils: [Happens; 3] = [
            |rig| key_event(rig, 8, KeyClass::Copy),
            |rig| key_event(rig, 123, KeyClass::Unseen),
            click,
        ];
        for spoil in spoils {
            let mut rig = replaced();
            spoil(&mut rig);
            let done = run_selection(&mut rig);
            assert!(!done.iter().any(|act| act.starts_with("type")), "{done:?}");
        }
    }

    /// A drag on a known line followed by Cmd+C: Ctrl+E and the typed line, if the field on
    /// the screen agrees with it.
    #[test]
    fn where_the_live_method_does_not_apply_a_known_line_is_used() {
        for (field, expected, rule) in [
            ("gh hbgh", &REPLACED[..], "-"),
            (
                "gh hbgh /tmp/a",
                &["beep", "release"][..],
                "screen_text_does_not_end_with_typed_keys",
            ),
            (
                "hb gh hbgh",
                &["beep", "release"][..],
                "terminal_text_found_more_than_once",
            ),
        ] {
            let mut rig = prompt(GHOSTTY);
            at_field(&rig, 7);
            drag_again(&mut rig, field, "hb");
            key_event(&mut rig, 8, KeyClass::Copy);
            serve(&mut rig);
            program_copies(&rig, "hb", None);
            assert_eq!(run_selection(&mut rig), expected, "{field}");
            assert_eq!(record(&rig).1[3], rule, "{field}");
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
            for field in [None, Some("gh hbgh"), Some("something else")] {
                let mut rig = prompt(GHOSTTY);
                at_field(&rig, 7);
                drag_again(&mut rig, field.unwrap_or_default(), "hb");
                if field.is_none() {
                    rig.worker.screen.texts.lock().unwrap().clear();
                    rig.shared().line().before = Before::Read(None);
                }
                happens(&mut rig);
                assert!(rig.trigger());
                let done = rig.work();
                let Some(first) = done.iter().find(|act| act.starts_with("type ")) else {
                    continue;
                };
                erasing += 1;
                let live = field == Some("gh hbgh") && first == "type 1 ";
                assert!(live || done[0] == "LineEnd", "{index} {field:?} {done:?}");
            }
        }
        assert!(erasing >= 6, "{erasing}");
    }

    /// The name of the session stands in the line above the field.
    #[test]
    fn a_session_with_a_name_is_replaced_and_turned_back_like_any_other() {
        let screen = |field: &str| {
            let rule = "\u{2500}".repeat(112);
            let upper = "\u{2500}".repeat(98);
            format!("{upper} tmp-s0-name \u{2500}\n\u{276f}\u{a0}{field}\n{rule}")
        };
        let show = |rig: &Rig, field: &str| {
            *rig.worker.screen.texts.lock().unwrap() = [screen(field)].into();
        };
        // The typed line is not known from its start: only the live method can act.
        let mut rig = Rig::new();
        front(&rig, GHOSTTY);
        at_field(&rig, 7);
        show(&rig, "x gh y");
        dragged(&mut rig);
        program_copies(&rig, "gh", None);
        serve(&mut rig);
        assert!(rig.worker.follow_up());
        show(&rig, "x  y");
        assert_eq!(run_selection(&mut rig), replacing("type 0 пр"));
        assert_eq!(record(&rig).1[3], REPLACED_LIVE);
        show(&rig, "x пр y.");
        let done = run_selection(&mut rig);
        assert!(done.contains(&"type 2 gh".to_owned()), "{done:?}");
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
    fn the_whole_input_is_converted_and_turned_back() {
        for (field, converted, original) in [
            ("gh", "type 0 пр", "type 2 gh"),
            ("gh hb bg", "type 0 пр ри ип", "type 8 gh hb bg"),
        ] {
            for emptied in ["", "Try \"fix lint errors\""] {
                let mut rig = live(field, field);
                assert_eq!(
                    leaves(&mut rig, &[emptied]),
                    (replacing(converted), REPLACED_LIVE),
                    "{field} {emptied:?}"
                );
                let shown = format!("{}.", &converted["type 0 ".len()..]);
                assert_eq!(
                    leaves(&mut rig, &[&shown]).0,
                    [
                        "type 0 .", "type 1 ", original, "LineEnd", "select 1", "release"
                    ]
                );
            }
        }
        // No field at all: the sound, and never the latch.
        let mut rig = live("gh", "gh");
        for _ in 0..3 {
            rig.engine.layouts.current.store(EN.0, Ordering::Release);
            drag_again(&mut rig, "gh", "gh");
            rig.worker.screen.texts.lock().unwrap().clear();
            let restored = ["type 1 ", "type 0 gh", "LineEnd", "beep", "release"];
            sound_after_backspace(&mut rig, &restored, DIFFERS);
        }
        assert!(!rig.shared().live_off());
    }

    #[test]
    fn one_bad_read_after_the_backspace_is_read_again() {
        let mut rig = live("x gh y", "gh");
        assert_eq!(leaves(&mut rig, &["half drawn", "x  y"]).1, REPLACED_LIVE);
        // No field in the first frame.
        rig.engine.layouts.current.store(EN.0, Ordering::Release);
        drag_again(&mut rig, "x gh y", "gh");
        on_screen(&rig, &["x  y"]);
        rig.worker
            .screen
            .texts
            .lock()
            .unwrap()
            .push_front("half".into());
        assert_eq!(run_selection(&mut rig), replacing("type 0 пр"));
    }

    #[test]
    fn a_full_row_behind_the_word_refuses_turning_back() {
        // The rule line of the fake screen is 40 wide, so a row holds 38.
        let long = "b".repeat(37);
        let field = format!("x gh {long}\n  bb");
        let mut rig = live(&field, "gh");
        leaves(&mut rig, &[&format!("x  {long}\n  bb")]);
        sound(&mut rig, UNVERIFIED);
    }

    /// Cmd+C before the field could be read: it is still read, and compared.
    #[test]
    fn a_quick_cmd_c_does_not_skip_the_check_of_the_field() {
        let mut rig = prompt(GHOSTTY);
        at_field(&rig, 7);
        on_screen(&rig, &["gh hbgh /tmp/a"]);
        dragged(&mut rig);
        program_copies(&rig, "hb", None);
        serve(&mut rig);
        key_event(&mut rig, 8, KeyClass::Copy);
        serve(&mut rig);
        program_copies(&rig, "hb", None);
        sound(&mut rig, "screen_text_does_not_end_with_typed_keys");
    }

    /// Keys typed while the operation runs are held, and re-posted once it is done: they go
    /// to the end of the line, and end the turning back.
    #[test]
    fn keys_held_during_a_live_replacement_follow_it() {
        let mut rig = live("x gh y", "gh");
        assert_eq!(
            leaves(&mut rig, &["x  y"]).0.last().map(String::as_str),
            Some("release")
        );
        // What was before them is not kept: a word starts after the space.
        assert!(!rig.key(SPACE, true));
        assert!(!rig.key(5, true));
        assert!(rig.trigger());
        assert_eq!(rig.work()[0], "type 1 g");
        assert_eq!(record(&rig).1[0], "last_word");
    }

    #[test]
    fn debug_of_what_the_worker_keeps_gives_no_text() {
        let secret = "Zq7secret".to_owned();
        let replaced = Replaced {
            old: secret.clone(),
            new: secret.clone(),
            from: EN,
            to: EN,
            input: None,
            live: None,
        };
        let field = Field {
            rows: vec![secret],
            width: 80,
            vim: false,
        };
        let mut line = Line {
            replaced: Some((0, replaced.clone())),
            before: Before::Read(Some(field)),
            ..Line::default()
        };
        let id = FieldId {
            pid: 1,
            window: 1,
            element: 1,
        };
        line.memory
            .put(id, Remembered::Replaced(replaced), Instant::now());
        let shown = format!("{line:?}\n{line:#?}");
        assert!(!shown.contains("Zq7"), "text in Debug output");
        assert!(shown.contains("<9 hidden>"));
    }

    fn password(rig: &Rig, answer: Option<bool>) {
        *rig.worker.screen.password.lock().unwrap() = answer;
    }

    /// The keys typed, each followed by what the worker does about it.
    fn typed_and_served(rig: &mut Rig, codes: &[u16]) {
        for &code in codes {
            rig.typed(&[code]);
            serve(rig);
        }
    }

    const PASSWORD: &str = "password_field";

    fn remembered(rig: &Rig) -> usize {
        rig.shared().line().typed.snapshot().keys.len()
    }

    /// The word left unremembered ends at a Space; the one after it is whole.
    fn next_word_is_remembered(rig: &mut Rig) {
        typed_and_served(rig, &[SPACE, 5, 4]);
        assert_eq!(rig.shared().line().typed.snapshot().last_word().len(), 2);
    }

    /// The question asked at a click may be answered before the application has moved the
    /// focus out of the password field.
    #[test]
    fn a_word_that_lost_its_first_key_to_an_old_answer_is_not_remembered_in_part() {
        let mut rig = Rig::new();
        password(&rig, Some(true));
        click(&mut rig);
        serve(&mut rig);
        password(&rig, Some(false));
        typed_and_served(&mut rig, &[5, 4, 5, 4, 5, 4]);
        assert_eq!(remembered(&rig), 0);
        next_word_is_remembered(&mut rig);
    }

    #[test]
    fn a_word_that_lost_keys_to_two_old_answers_is_not_remembered_in_part() {
        let mut rig = Rig::new();
        password(&rig, Some(true));
        click(&mut rig);
        serve(&mut rig);
        typed_and_served(&mut rig, &[5, 4]);
        password(&rig, Some(false));
        rig.worker.perform(Job::Guard);
        typed_and_served(&mut rig, &[5, 4, 5, 4]);
        assert_eq!(remembered(&rig), 0);
        next_word_is_remembered(&mut rig);
    }

    /// One old answer is enough where a key comes before it and the periodic look before
    /// the next key.
    #[test]
    fn a_key_dropped_by_a_late_old_answer_leaves_the_rest_of_the_word_out() {
        let mut rig = Rig::new();
        click(&mut rig);
        rig.typed(&[5]);
        password(&rig, Some(true));
        serve(&mut rig);
        password(&rig, Some(false));
        rig.worker.perform(Job::Guard);
        typed_and_served(&mut rig, &[4, 5, 4, 5, 4]);
        assert_eq!(remembered(&rig), 0);
        next_word_is_remembered(&mut rig);
    }

    /// An old answer corrected before any key costs nothing.
    #[test]
    fn an_old_answer_put_right_before_the_first_key_loses_nothing() {
        let mut rig = Rig::new();
        password(&rig, Some(true));
        click(&mut rig);
        serve(&mut rig);
        password(&rig, Some(false));
        rig.worker.perform(Job::Guard);
        typed_and_served(&mut rig, &[5, 4, 5]);
        assert_eq!(remembered(&rig), 3);
    }

    /// A slow application answers after some of the keys, or never: the delay is given here
    /// as the number of keys typed before the answer.
    #[test]
    fn a_late_answer_after_an_ordinary_click_loses_nothing() {
        for answer in [Some(false), None] {
            for before in [5, 15, 40, 60] {
                let mut rig = Rig::new();
                password(&rig, answer);
                click(&mut rig);
                rig.typed(&[5; 60][..before]);
                serve(&mut rig);
                typed_and_served(&mut rig, &[5; 60][before..]);
                assert_eq!(remembered(&rig), 60, "{answer:?} after {before}");
            }
        }
    }

    /// Every order of keys, answers, clicks and periodic looks, up to seven of them.
    ///
    /// The invariant, checked after each step: let the run be all the letters typed since
    /// the latest word boundary (a Space or a click), in a password field or not. The letters
    /// of the remembered last word are either none, or exactly that run; after Spaces, the
    /// run that they ended. So a word that lost a letter is never remembered in part.
    #[test]
    fn no_order_of_keys_and_answers_leaves_part_of_a_word() {
        #[derive(Clone, Copy, Debug)]
        enum Step {
            Letter,
            Space,
            Click,
            Answer(Option<bool>),
            Look,
        }
        const STEPS: [Step; 7] = [
            Step::Letter,
            Step::Space,
            Step::Click,
            Step::Answer(Some(true)),
            Step::Answer(Some(false)),
            Step::Answer(None),
            Step::Look,
        ];
        let mut rig = Rig::new();
        let (looks, looked) = mpsc::channel();
        let (mut sequences, mut whole_words) = (0_u32, 0_u32);
        for length in 1..=7 {
            for number in 0..STEPS.len().pow(length) {
                *rig.shared().line() = Line::default();
                password(&rig, None);
                sequences += 1;
                let (mut run, mut ended): (Vec<u16>, bool) = (Vec::new(), false);
                let mut rest = number;
                for at in 0..length {
                    let step = STEPS[rest % STEPS.len()];
                    rest /= STEPS.len();
                    match step {
                        Step::Letter => {
                            if std::mem::take(&mut ended) {
                                run.clear();
                            }
                            // Each letter differs, so that a part cannot pass for the whole.
                            let code = 100 + u16::try_from(at).unwrap();
                            run.push(code);
                            rig.typed(&[code]);
                        }
                        Step::Space => {
                            ended = true;
                            rig.typed(&[SPACE]);
                        }
                        Step::Click => {
                            run.clear();
                            ended = false;
                            click(&mut rig);
                        }
                        Step::Answer(answer) => {
                            password(&rig, answer);
                            rig.worker.perform(Job::Guard);
                        }
                        Step::Look => {
                            assert!(rig.shared().guard_periodically(&looks));
                            while let Ok(job) = looked.try_recv() {
                                rig.worker.perform(job);
                            }
                        }
                    }
                    // The answers are given by the steps alone.
                    while rig.jobs.try_recv().is_ok() {}
                    let word: Vec<u16> = rig
                        .shared()
                        .line()
                        .typed
                        .snapshot()
                        .last_word()
                        .iter()
                        .map(|key| key.code)
                        .filter(|&code| code != SPACE)
                        .collect();
                    if !word.is_empty() {
                        whole_words += 1;
                        let taken: Vec<Step> = (0..=at)
                            .map(|i| STEPS[number / STEPS.len().pow(i) % STEPS.len()])
                            .collect();
                        assert_eq!(word, run, "{taken:?}");
                    }
                }
            }
        }
        assert_eq!(sequences, 960_799);
        assert!(whole_words > 0);
        println!("{sequences} sequences, a word remembered after {whole_words} steps");
    }

    #[test]
    fn keys_typed_in_a_password_field_are_not_recorded() {
        let mut rig = Rig::new();
        password(&rig, Some(true));
        focus(&rig, 1);
        // The first key is recorded until the worker answers, then dropped.
        rig.typed(&[5]);
        assert_eq!(rig.shared().line().typed.snapshot().keys.len(), 1);
        serve(&mut rig);
        for code in [5, 4, SPACE, 5] {
            // Not recorded at all: looked at before the worker could drop it.
            rig.typed(&[code]);
            assert!(rig.shared().line().typed.is_empty());
            serve(&mut rig);
            let line = rig.shared().line();
            assert!(line.typed.is_empty() && line.memory.is_empty() && line.secret);
        }
        assert!(rig.shared().holds_keys());
        // The hot key: the sound, nothing sent, nothing read.
        accessibility(&rig, Probe::Text("gh".into()));
        assert_eq!(run_selection(&mut rig), ["beep", "release"]);
        let (record, names) = record(&rig);
        assert_eq!(names[3], PASSWORD);
        assert_eq!(record.details.typed, 0);
        assert!(rig.worker.screen.reads.lock().unwrap().is_empty());
    }

    #[test]
    fn keys_typed_before_the_field_was_recognised_are_dropped() {
        let mut rig = Rig::new();
        password(&rig, Some(true));
        rig.typed(&[5, 4, 5]);
        assert_eq!(run_selection(&mut rig), ["beep", "release"]);
        assert!(rig.shared().line().typed.is_empty());
    }

    #[test]
    fn the_line_is_dropped_before_the_password_field_is_identified() {
        let mut rig = Rig::new();
        password(&rig, Some(true));
        rig.typed(&[5]);
        let dropped = Arc::new(AtomicBool::new(false));
        let (seen, shared) = (dropped.clone(), rig.worker.shared.clone());
        *rig.worker.screen.at_field.lock().unwrap() = Some(Box::new(move || {
            let line = shared.line();
            seen.store(line.typed.is_empty() && line.secret, Ordering::Release);
        }));
        serve(&mut rig);
        assert!(dropped.load(Ordering::Acquire));
    }

    #[test]
    fn a_password_field_is_not_identified_for_the_field_memory() {
        let mut rig = Rig::new();
        focus(&rig, 1);
        rig.typed(&[5]);
        password(&rig, Some(true));
        let serial = rig.shared().line().serial;
        // Without a `Guard` before it.
        rig.worker.perform(Job::Identify(serial));
        let line = rig.shared().line();
        assert!(line.secret && line.field.is_none() && line.typed.is_empty());
    }

    #[test]
    fn a_password_field_leaves_nothing_to_turn_back() {
        let mut rig = Rig::new();
        accessibility(&rig, Probe::Text("gh".into()));
        run_selection(&mut rig);
        assert!(rig.shared().line().replaced.is_some());
        // The focus moved without a key or a click.
        password(&rig, Some(true));
        rig.worker.perform(Job::Guard);
        assert!(rig.shared().line().replaced.is_none());
    }

    #[test]
    fn the_periodic_look_is_made_only_while_enabled_and_keys_are_held() {
        let rig = Rig::new();
        let (sender, jobs) = mpsc::channel();
        let asked = || matches!(jobs.try_recv(), Ok(Job::Guard));
        assert!(rig.shared().guard_periodically(&sender));
        assert!(!asked());
        rig.shared().line().secret = true;
        assert!(rig.shared().guard_periodically(&sender));
        assert!(asked());
        rig.shared().settings.store(Arc::new(Settings {
            enabled: false,
            ..Settings::default()
        }));
        assert!(rig.shared().guard_periodically(&sender));
        assert!(!asked());
    }

    #[test]
    fn leaving_the_password_field_resumes_with_an_empty_line() {
        let mut rig = Rig::new();
        password(&rig, Some(true));
        typed_and_served(&mut rig, &[5, 4]);
        // A click elsewhere: recorded from the first key on.
        password(&rig, Some(false));
        click(&mut rig);
        serve(&mut rig);
        typed_and_served(&mut rig, &[5, 4]);
        {
            let line = rig.shared().line();
            assert!(!line.secret);
            assert_eq!(line.typed.snapshot().keys.len(), 2);
        }
        assert_eq!(run_selection(&mut rig)[0], "type 2 пр");
    }

    #[test]
    fn a_word_whose_start_was_left_out_is_not_converted() {
        let mut rig = Rig::new();
        password(&rig, Some(true));
        typed_and_served(&mut rig, &[5]);
        // The focus moved without a key or a click: the next key is left out, and the answer
        // to it ends the secrecy.
        password(&rig, Some(false));
        typed_and_served(&mut rig, &[4, 5]);
        let line = rig.shared().line();
        assert!(!line.secret && line.typed.is_empty());
    }

    #[test]
    fn where_the_field_cannot_be_read_things_stay_as_they_were() {
        let mut rig = Rig::new();
        password(&rig, None);
        typed_and_served(&mut rig, &[5, 4]);
        assert_eq!(rig.shared().line().typed.snapshot().keys.len(), 2);
        assert_eq!(run_selection(&mut rig)[0], "type 2 пр");
        // Seen as a password field and not readable now: still refused.
        let mut rig = Rig::new();
        password(&rig, Some(true));
        typed_and_served(&mut rig, &[5]);
        password(&rig, None);
        assert_eq!(run_selection(&mut rig), ["beep", "release"]);
    }

    #[test]
    fn nothing_is_kept_for_the_memory_of_a_password_field() {
        let mut rig = Rig::new();
        focus(&rig, 1);
        typed_and_served(&mut rig, &[5, 4]);
        // Left, so that the word is kept for the field.
        click(&mut rig);
        serve(&mut rig);
        assert!(!rig.shared().line().memory.is_empty());
        // Back in it, and it is now a password field.
        password(&rig, Some(true));
        click(&mut rig);
        serve(&mut rig);
        assert!(rig.shared().line().memory.is_empty());
        // Typed there and left: nothing is parked.
        typed_and_served(&mut rig, &[5, 4]);
        password(&rig, Some(false));
        focus(&rig, 2);
        click(&mut rig);
        serve(&mut rig);
        assert!(rig.shared().line().memory.is_empty());
    }

    #[test]
    fn the_worker_is_asked_after_what_may_move_the_focus_and_at_a_new_word() {
        let mut rig = Rig::new();
        let asked = |rig: &mut Rig| {
            let mut guards = 0;
            while let Ok(job) = rig.jobs.try_recv() {
                guards += usize::from(matches!(job, Job::Guard));
            }
            guards
        };
        rig.typed(&[5]);
        assert_eq!(asked(&mut rig), 1);
        rig.typed(&[4]);
        assert_eq!(asked(&mut rig), 0);
        rig.typed(&[SPACE, 5]);
        assert_eq!(asked(&mut rig), 1);
        click(&mut rig);
        assert_eq!(asked(&mut rig), 1);
    }
}
