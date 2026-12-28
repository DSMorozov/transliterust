//! Buffer of the keys typed on the current line and its edit state (slice S2).
//!
//! Typed keys are kept only in memory, at most one line, and are never logged.
//!
//! The buffer does not know about secure input or the layout pair: when either makes the
//! keys unusable, the producer of the events sends `InputEvent::Interrupted`.

use crate::core::types::{AppKind, EditState, InputEvent, KeyClass, KeyStroke, LineSnapshot};

/// Most keys remembered; the oldest are dropped first.
pub const CAPACITY: usize = 256;

/// Key code of the space bar.
const SPACE_CODE: u16 = 49;

#[derive(Debug, Default)]
pub struct TypedLine {
    state: EditState,
    keys: Vec<KeyStroke>,
    boundary: usize,
}

impl TypedLine {
    /// Applies one input event made in an application of kind `app`.
    pub fn on_event(&mut self, event: &InputEvent, app: AppKind) {
        match *event {
            InputEvent::Key { stroke, class, .. } => match class {
                KeyClass::Character | KeyClass::Space => {
                    self.keys.push(stroke);
                    self.state = EditState::Typed;
                    self.trim();
                }
                KeyClass::Backspace => self.backspace(),
                KeyClass::Reset => self.clear(),
            },
            // A terminal click usually leaves the cursor in place: the keys are kept to
            // locate a selection, but they are no longer part of the last word.
            InputEvent::MouseDown { .. } if app == AppKind::Terminal => {
                self.boundary = self.keys.len();
                self.state = EditState::Suspect;
            }
            InputEvent::MouseDown { .. } | InputEvent::FocusChanged | InputEvent::Interrupted => {
                self.clear();
            }
            InputEvent::LeftShift { .. } | InputEvent::OtherModifier { .. } => {}
        }
    }

    /// Copy of the remembered line.
    pub fn snapshot(&self) -> LineSnapshot {
        LineSnapshot {
            state: self.state,
            keys: self.keys.clone(),
            boundary: self.boundary,
        }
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
        // Erasing across a boundary means the cursor position is not known well enough
        // to keep the older keys.
        if self.keys.len() == self.boundary {
            self.clear();
        } else {
            self.keys.pop();
        }
        self.state = EditState::Typed;
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.boundary = 0;
        self.state = EditState::Unknown;
    }

    fn trim(&mut self) {
        let excess = self.keys.len().saturating_sub(CAPACITY);
        self.keys.drain(..excess);
        self.boundary = self.boundary.saturating_sub(excess);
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
    fn reset_keys_clear() {
        let mut line = typed(&[1, 2]);
        line.on_event(&key(36, KeyClass::Reset), AppKind::Terminal);
        assert_eq!(line.snapshot(), LineSnapshot::default());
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
            assert_eq!(line.snapshot(), LineSnapshot::default(), "{event:?}");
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
}
