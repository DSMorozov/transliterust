//! Buffer of the keys typed on the current line and its edit state (slice S2).
//!
//! Typed keys are kept only in memory, at most one line, and are never logged.
//!
//! The buffer does not know about secure input or the layout pair: when either makes the
//! keys unusable, the producer of the events sends `InputEvent::Interrupted`.

use crate::core::types::{
    AppKind, EditState, InputEvent, KeyClass, KeyStroke, LineSnapshot, SPACE_CODE,
};

/// The key that in Claude Code turns the Enter after it into a line break.
const BACKSLASH_CODE: u16 = 42;
/// C: the `NewLine` of Ctrl+C, which unlike Enter is never taken by a suggestion or a question.
const INTERRUPT_CODE: u16 = 8;

/// Most keys remembered; the oldest are dropped first.
pub const CAPACITY: usize = 256;

#[derive(Clone, Debug, Default)]
pub struct TypedLine {
    state: EditState,
    keys: Vec<KeyStroke>,
    boundary: usize,
    /// The cursor may be inside a word whose start is not known: its keys are not kept,
    /// so that half a word is never converted.
    mid_word: bool,
    /// See `LineSnapshot::cursor_unsure`.
    cursor_unsure: bool,
    /// See `LineSnapshot::cursor_adrift`.
    cursor_adrift: bool,
    /// See `LineSnapshot::click_at`.
    click_at: Option<usize>,
    /// See `LineSnapshot::was_whole`.
    was_whole: bool,
    /// See `LineSnapshot::known_from_start`.
    known_from_start: bool,
    /// An Enter was pressed on a line that was not known: it may have been taken by something
    /// else, with the cursor inside older text, so only the next one makes the line known.
    enter_seen: bool,
    /// See `LineSnapshot::switched_away`.
    switched_away: bool,
}

impl TypedLine {
    /// Applies one input event made in an application of kind `app`.
    pub fn on_event(&mut self, event: &InputEvent, app: AppKind) {
        match *event {
            InputEvent::Key { stroke, class, .. } => match class {
                // In a terminal or a code editor Option may be the Meta key: the combination
                // is then a command that can move the cursor or erase text.
                KeyClass::Character | KeyClass::Space
                    if stroke.mods.option
                        && matches!(app, AppKind::Terminal | AppKind::LineCopyEditor) =>
                {
                    self.lose();
                }
                KeyClass::Character if self.mid_word => self.state = EditState::Typed,
                KeyClass::Character | KeyClass::Space => {
                    // Typed after a click: it may have gone into the middle of the line.
                    let clicked = self.state == EditState::Suspect && !self.keys.is_empty();
                    self.cursor_unsure |= clicked;
                    if clicked {
                        self.click_at = Some(self.keys.len());
                    }
                    self.was_whole = false;
                    // A space does not show where it went.
                    self.cursor_adrift =
                        class == KeyClass::Space && (self.cursor_adrift || clicked);
                    self.mid_word = false;
                    self.keys.push(stroke);
                    self.state = EditState::Typed;
                    self.trim();
                }
                KeyClass::Backspace => self.backspace(),
                KeyClass::Copy if app == AppKind::Terminal => {}
                KeyClass::Switch => {
                    self.restart();
                    self.switched_away = true;
                }
                // The system takes it to change the input source: a terminal never sees it.
                KeyClass::InputSource if app == AppKind::Terminal => {}
                // From here on the line is unknown for this reason, not because of a switch.
                KeyClass::Reset | KeyClass::Copy | KeyClass::InputSource => {
                    self.restart();
                    self.switched_away = false;
                }
                KeyClass::NewLine => self.new_line(stroke.code),
                KeyClass::Unseen => {
                    self.lose();
                    self.switched_away = false;
                }
            },
            // A terminal click usually leaves the cursor in place: the keys are kept to
            // locate a selection, but they are no longer part of the last word.
            InputEvent::MouseDown { .. } if app == AppKind::Terminal => {
                // With nothing remembered the click may go into text that was never seen.
                if self.keys.is_empty() {
                    self.known_from_start = false;
                    self.enter_seen = false;
                }
                self.boundary = self.keys.len();
                self.state = EditState::Suspect;
            }
            InputEvent::MouseDown { .. } => self.restart(),
            InputEvent::Interrupted => {
                self.restart();
                self.switched_away = false;
            }
            InputEvent::FocusChanged => {
                self.restart();
                self.switched_away = true;
            }
            InputEvent::MouseEdit { .. } => {
                self.was_whole = false;
                self.known_from_start = false;
                self.enter_seen = false;
                self.switched_away = false;
            }
            InputEvent::LeftShift { .. }
            | InputEvent::OtherModifier { .. }
            | InputEvent::Dragged { .. } => {}
        }
    }

    fn new_line(&mut self, code: u16) {
        // A backslash before Enter breaks the line inside the input.
        let continued = self
            .keys
            .last()
            .is_some_and(|key| key.code == BACKSLASH_CODE);
        let trusted = code == INTERRUPT_CODE || self.known_from_start || self.enter_seen;
        self.restart();
        if continued {
            return;
        }
        if trusted {
            self.known_from_start = true;
            self.switched_away = false;
        } else {
            self.enter_seen = true;
        }
    }

    /// Takes up the keys of a terminal line again after another application was in front. The
    /// line is not known: only the screen can show that they are still there.
    pub fn take_up(&mut self, keys: &[KeyStroke], was_whole: bool) {
        self.restart();
        self.replace_tail(0, keys);
        self.boundary = self.keys.len();
        self.state = EditState::Suspect;
        self.switched_away = true;
        self.was_whole = was_whole;
    }

    /// Copy of the remembered line.
    pub fn snapshot(&self) -> LineSnapshot {
        LineSnapshot {
            state: self.state,
            keys: self.keys.clone(),
            boundary: self.boundary,
            cursor_unsure: self.cursor_unsure,
            cursor_adrift: self.cursor_adrift,
            click_at: self.click_at,
            was_whole: self.was_whole,
            known_from_start: self.known_from_start,
            switched_away: self.switched_away,
        }
    }

    /// Whether the last key is the first of a word.
    pub fn starts_word(&self) -> bool {
        match self.keys.as_slice() {
            [only] => only.code != SPACE_CODE,
            [.., before, last] => before.code == SPACE_CODE && last.code != SPACE_CODE,
            [] => false,
        }
    }

    /// Takes up a line again after its text was found at the cursor.
    pub fn restore(&mut self, keys: &[KeyStroke]) {
        self.restart();
        self.replace_tail(0, keys);
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Forgets the line after text was replaced as a whole: the next keys may continue the
    /// last word of that text, so nothing is remembered until a Space or a reset.
    pub fn lose(&mut self) {
        self.clear();
        self.mid_word = true;
    }

    /// Records our own replacement of the last `erase` entries.
    pub fn replace_tail(&mut self, erase: usize, new: &[KeyStroke]) {
        self.keys.truncate(self.keys.len().saturating_sub(erase));
        self.boundary = self.boundary.min(self.keys.len());
        self.keys.extend_from_slice(new);
        self.state = EditState::Typed;
        self.trim();
    }

    fn backspace(&mut self) {
        self.was_whole = false;
        // Erasing across a boundary means the cursor position is not known well enough
        // to keep the older keys.
        if self.keys.len() == self.boundary {
            self.lose();
        } else if self.keys.pop().is_some_and(|key| key.code == SPACE_CODE) && self.keys.is_empty()
        {
            // What stands before that space was never seen.
            self.lose();
        } else if self.cursor_unsure && self.keys.len() == self.boundary {
            // Everything typed since the click is erased again: the cursor is where the
            // click put it, not after the keys that are left.
            self.cursor_adrift = true;
        }
        self.state = EditState::Typed;
    }

    /// Forgets the line; the next key starts a word.
    fn restart(&mut self) {
        self.clear();
        self.mid_word = false;
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.boundary = 0;
        self.cursor_unsure = false;
        self.cursor_adrift = false;
        self.click_at = None;
        self.was_whole = false;
        self.known_from_start = false;
        self.enter_seen = false;
        self.state = EditState::Unknown;
    }

    fn trim(&mut self) {
        let excess = self.keys.len().saturating_sub(CAPACITY);
        self.known_from_start &= excess == 0;
        self.keys.drain(..excess);
        self.boundary = self.boundary.saturating_sub(excess);
        self.click_at = self.click_at.map(|at| at.saturating_sub(excess));
    }
}

impl LineSnapshot {
    /// The last run of non-space keys after the boundary, with any trailing spaces.
    /// Empty if there is no such run.
    pub fn last_word(&self) -> &[KeyStroke] {
        let tail = self.keys.get(self.boundary..).unwrap_or_default();
        let Some(last) = tail.iter().rposition(|k| k.code != SPACE_CODE) else {
            return &[];
        };
        let start = tail[..last]
            .iter()
            .rposition(|k| k.code == SPACE_CODE)
            .map_or(0, |space| space + 1);
        &tail[start..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{LayoutId, Mods};

    const CLICK: InputEvent = InputEvent::MouseDown { t_ns: 0 };

    fn stroke(code: u16) -> KeyStroke {
        KeyStroke {
            code,
            mods: Mods::default(),
            layout: LayoutId(1),
        }
    }

    fn key(code: u16, class: KeyClass) -> InputEvent {
        InputEvent::Key {
            stroke: stroke(code),
            class,
            t_ns: 0,
        }
    }

    fn feed(line: &mut TypedLine, app: AppKind, codes: &[u16]) {
        for &code in codes {
            let class = if code == SPACE_CODE {
                KeyClass::Space
            } else {
                KeyClass::Character
            };
            line.on_event(&key(code, class), app);
        }
    }

    fn typed(codes: &[u16]) -> TypedLine {
        let mut line = TypedLine::default();
        feed(&mut line, AppKind::Ordinary, codes);
        line
    }

    fn codes(keys: &[KeyStroke]) -> Vec<u16> {
        keys.iter().map(|k| k.code).collect()
    }

    fn backspace(line: &mut TypedLine) {
        line.on_event(&key(51, KeyClass::Backspace), AppKind::Ordinary);
    }

    #[test]
    fn starts_unknown_and_empty() {
        assert_eq!(TypedLine::default().snapshot(), LineSnapshot::default());
    }

    #[test]
    fn characters_and_spaces_are_appended() {
        let s = typed(&[1, SPACE_CODE, 2]).snapshot();
        assert_eq!(s.state, EditState::Typed);
        assert_eq!(codes(&s.keys), [1, SPACE_CODE, 2]);
        assert_eq!(s.boundary, 0);
    }

    #[test]
    fn backspace_removes_the_last_key() {
        let mut line = typed(&[1, 2]);
        backspace(&mut line);
        assert_eq!(codes(&line.snapshot().keys), [1]);
        assert_eq!(line.snapshot().state, EditState::Typed);
    }

    #[test]
    fn backspace_past_the_start() {
        let mut line = typed(&[1]);
        backspace(&mut line);
        backspace(&mut line);
        let s = line.snapshot();
        assert_eq!(s.state, EditState::Typed);
        assert!(s.keys.is_empty());
        assert_eq!(s.boundary, 0);
    }

    #[test]
    fn after_erasing_past_the_remembered_keys_the_word_start_is_unknown() {
        for codes_typed in [&[][..], &[SPACE_CODE]] {
            let mut line = typed(codes_typed);
            backspace(&mut line);
            feed(&mut line, AppKind::Ordinary, &[1, 2]);
            assert!(line.snapshot().keys.is_empty(), "{codes_typed:?}");
        }
        // Erasing a word completely and typing it again is not affected.
        let mut line = typed(&[1]);
        backspace(&mut line);
        feed(&mut line, AppKind::Ordinary, &[2]);
        assert_eq!(codes(&line.snapshot().keys), [2]);
    }

    #[test]
    fn reset_keys_clear() {
        let mut line = typed(&[1, 2]);
        line.on_event(&key(36, KeyClass::Reset), AppKind::Terminal);
        assert_eq!(line.snapshot(), LineSnapshot::default());
    }

    #[test]
    fn after_an_unseen_key_nothing_is_kept_until_a_space_or_a_reset() {
        let mut line = typed(&[1, 2]);
        line.on_event(&key(123, KeyClass::Unseen), AppKind::Ordinary);
        feed(&mut line, AppKind::Ordinary, &[3, 4]);
        assert!(line.snapshot().last_word().is_empty());
        backspace(&mut line);
        feed(&mut line, AppKind::Ordinary, &[5]);
        assert!(line.snapshot().keys.is_empty());
        feed(&mut line, AppKind::Ordinary, &[SPACE_CODE, 6]);
        assert_eq!(codes(line.snapshot().last_word()), [6]);

        for end in [key(36, KeyClass::Reset), CLICK, InputEvent::FocusChanged] {
            line.on_event(&key(123, KeyClass::Unseen), AppKind::Ordinary);
            line.on_event(&end, AppKind::Ordinary);
            feed(&mut line, AppKind::Ordinary, &[7]);
            assert_eq!(codes(&line.snapshot().keys), [7], "{end:?}");
        }
    }

    #[test]
    fn option_with_a_character_is_a_command_in_terminals_and_code_editors() {
        let option = InputEvent::Key {
            stroke: KeyStroke {
                mods: Mods {
                    option: true,
                    ..Mods::default()
                },
                ..stroke(11)
            },
            class: KeyClass::Character,
            t_ns: 0,
        };
        for app in [AppKind::Terminal, AppKind::LineCopyEditor] {
            let mut line = typed(&[1, 2]);
            line.on_event(&option, app);
            feed(&mut line, app, &[3]);
            assert!(line.snapshot().keys.is_empty(), "{app:?}");
        }
        for app in [AppKind::Ordinary, AppKind::Browser] {
            let mut line = typed(&[1, 2]);
            line.on_event(&option, app);
            assert_eq!(codes(&line.snapshot().keys), [1, 2, 11], "{app:?}");
        }
    }

    #[test]
    fn click_outside_a_terminal_clears() {
        for app in [AppKind::Ordinary, AppKind::Browser, AppKind::LineCopyEditor] {
            let mut line = typed(&[1, 2]);
            line.on_event(&CLICK, app);
            assert_eq!(line.snapshot(), LineSnapshot::default(), "{app:?}");
        }
    }

    #[test]
    fn application_switch_and_interruption_clear() {
        for event in [InputEvent::FocusChanged, InputEvent::Interrupted] {
            let mut line = typed(&[1, 2]);
            line.on_event(&event, AppKind::Terminal);
            let cleared = LineSnapshot {
                // Only the switch is noted, for the log.
                switched_away: event == InputEvent::FocusChanged,
                ..LineSnapshot::default()
            };
            assert_eq!(line.snapshot(), cleared, "{event:?}");
        }
    }

    #[test]
    fn modifiers_change_nothing() {
        let mut line = typed(&[1, 2]);
        let before = line.snapshot();
        for event in [
            InputEvent::LeftShift {
                down: true,
                t_ns: 0,
            },
            InputEvent::OtherModifier { t_ns: 0 },
        ] {
            line.on_event(&event, AppKind::Ordinary);
        }
        assert_eq!(line.snapshot(), before);
    }

    #[test]
    fn click_in_a_terminal_keeps_keys_as_suspect() {
        let mut line = typed(&[1, 2]);
        line.on_event(&CLICK, AppKind::Terminal);
        let s = line.snapshot();
        assert_eq!(s.state, EditState::Suspect);
        assert_eq!(codes(&s.keys), [1, 2]);
        assert_eq!(s.boundary, 2);
        assert!(s.last_word().is_empty());
    }

    #[test]
    fn typing_after_a_terminal_click_starts_after_a_boundary() {
        let mut line = typed(&[1, 2]);
        line.on_event(&CLICK, AppKind::Terminal);
        feed(&mut line, AppKind::Terminal, &[3, 4]);
        let s = line.snapshot();
        assert_eq!(s.state, EditState::Typed);
        assert_eq!(codes(&s.keys), [1, 2, 3, 4]);
        assert_eq!(s.boundary, 2);
        assert_eq!(codes(s.last_word()), [3, 4]);
    }

    #[test]
    fn backspace_across_the_boundary_forgets_the_older_keys() {
        let mut line = typed(&[1, 2]);
        line.on_event(&CLICK, AppKind::Terminal);
        feed(&mut line, AppKind::Terminal, &[3]);
        backspace(&mut line);
        assert_eq!(codes(&line.snapshot().keys), [1, 2]);
        backspace(&mut line);
        assert!(line.snapshot().keys.is_empty());
        assert_eq!(line.snapshot().boundary, 0);
    }

    #[test]
    fn overflow_drops_the_oldest_keys() {
        let mut line = typed(&[1, 2]);
        line.on_event(&CLICK, AppKind::Terminal);
        feed(&mut line, AppKind::Terminal, &[3; CAPACITY - 1]);
        let s = line.snapshot();
        assert_eq!(s.keys.len(), CAPACITY);
        assert_eq!(codes(&s.keys[..2]), [2, 3]);
        assert_eq!(s.boundary, 1);

        feed(&mut line, AppKind::Terminal, &[4; CAPACITY]);
        let s = line.snapshot();
        assert_eq!(s.keys, vec![stroke(4); CAPACITY]);
        assert_eq!(s.boundary, 0);
    }

    #[test]
    fn last_word_keeps_trailing_spaces() {
        let s = typed(&[1, SPACE_CODE, 2, 3, SPACE_CODE, SPACE_CODE]).snapshot();
        assert_eq!(codes(s.last_word()), [2, 3, SPACE_CODE, SPACE_CODE]);
        assert_eq!(codes(typed(&[1, 2]).snapshot().last_word()), [1, 2]);
        assert!(typed(&[SPACE_CODE]).snapshot().last_word().is_empty());
        assert!(LineSnapshot::default().last_word().is_empty());
    }

    #[test]
    fn replace_tail_then_snapshot() {
        let mut line = typed(&[1, SPACE_CODE, 2, 3]);
        line.replace_tail(2, &[stroke(4), stroke(5)]);
        let s = line.snapshot();
        assert_eq!(s.state, EditState::Typed);
        assert_eq!(codes(&s.keys), [1, SPACE_CODE, 4, 5]);
        assert_eq!(codes(s.last_word()), [4, 5]);
    }

    #[test]
    fn replace_tail_across_the_boundary_and_past_the_start() {
        let mut line = typed(&[1, 2]);
        line.on_event(&CLICK, AppKind::Terminal);
        line.replace_tail(1, &[stroke(3)]);
        let s = line.snapshot();
        assert_eq!(s.state, EditState::Typed);
        assert_eq!(codes(&s.keys), [1, 3]);
        assert_eq!(s.boundary, 1);

        line.replace_tail(10, &[stroke(4)]);
        assert_eq!(codes(&line.snapshot().keys), [4]);
        assert_eq!(line.snapshot().boundary, 0);
    }

    #[test]
    fn replace_tail_respects_the_capacity() {
        let mut line = typed(&[1]);
        line.replace_tail(0, &[stroke(2); CAPACITY + 1]);
        assert_eq!(line.snapshot().keys, vec![stroke(2); CAPACITY]);
    }

    #[test]
    fn cmd_c_changes_nothing_in_a_terminal_only() {
        for (app, kept) in [(AppKind::Terminal, 2), (AppKind::Ordinary, 0)] {
            let mut line = TypedLine::default();
            feed(&mut line, app, &[1, 2]);
            let copy = InputEvent::Key {
                stroke: stroke(8),
                class: KeyClass::Copy,
                t_ns: 0,
            };
            line.on_event(&copy, app);
            assert_eq!(line.snapshot().keys.len(), kept);
        }
    }

    #[test]
    fn only_typing_after_a_click_in_a_terminal_leaves_the_keys_unsure() {
        let app = AppKind::Terminal;
        let mut line = TypedLine::default();
        feed(&mut line, app, &[1, 2]);
        line.on_event(&CLICK, app);
        assert!(!line.snapshot().cursor_unsure, "one drag");
        line.on_event(&CLICK, app);
        // The line end is sent first in that case, so the keys can still be used.
        assert!(!line.snapshot().cursor_unsure, "double click or two clicks");

        let mut line = TypedLine::default();
        feed(&mut line, app, &[1]);
        line.on_event(&CLICK, app);
        feed(&mut line, app, &[2]);
        assert!(line.snapshot().cursor_unsure, "typed after a click");
        line.on_event(&InputEvent::Interrupted, app);
        assert!(!line.snapshot().cursor_unsure);
        // A click into an empty line says nothing about what is typed afterwards.
        line.on_event(&CLICK, app);
        feed(&mut line, app, &[1]);
        assert!(!line.snapshot().cursor_unsure);
    }

    #[test]
    fn the_input_source_shortcut_clears_nothing_in_a_terminal_only() {
        let source = key(SPACE_CODE, KeyClass::InputSource);
        for (app, kept) in [(AppKind::Terminal, 2), (AppKind::Ordinary, 0)] {
            let mut line = typed(&[1, 2]);
            line.on_event(&source, app);
            assert_eq!(line.snapshot().keys.len(), kept);
        }
    }

    #[test]
    fn a_later_loss_of_the_line_is_not_blamed_on_the_switch() {
        let app = AppKind::Terminal;
        for event in [
            key(0, KeyClass::Reset),
            key(123, KeyClass::Unseen),
            InputEvent::Interrupted,
            InputEvent::MouseEdit { t_ns: 0 },
        ] {
            let mut line = TypedLine::default();
            line.on_event(&InputEvent::FocusChanged, app);
            assert!(line.snapshot().switched_away);
            line.on_event(&event, app);
            assert!(!line.snapshot().switched_away, "{event:?}");
        }
    }

    #[test]
    fn a_space_or_erased_typing_after_a_click_leaves_the_cursor_adrift() {
        let app = AppKind::Terminal;
        let mut line = TypedLine::default();
        feed(&mut line, app, &[1, 2]);
        line.on_event(&CLICK, app);
        feed(&mut line, app, &[SPACE_CODE]);
        assert!(line.snapshot().cursor_adrift);
        feed(&mut line, app, &[3]);
        assert!(
            !line.snapshot().cursor_adrift,
            "a visible key shows the place"
        );
        feed(&mut line, app, &[SPACE_CODE]);
        assert!(!line.snapshot().cursor_adrift);

        let mut line = TypedLine::default();
        feed(&mut line, app, &[1, 2]);
        line.on_event(&CLICK, app);
        feed(&mut line, app, &[3]);
        backspace(&mut line);
        assert!(line.snapshot().cursor_adrift);
    }
}
