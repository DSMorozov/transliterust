//! A selection made with the mouse in a terminal whose program owns it (Claude Code and the
//! like): the terminal reports no selection, the program copies it when the button goes up.
//!
//! What depends on how such a program behaves is kept here, to be adjusted after measurements.

use std::time::{Duration, Instant};

use crate::core::types::Chord;

/// Distance in points the pointer must travel with the button down to make a drag.
pub const THRESHOLD: f64 = 3.0;
/// Time after the button went up in which a change of the clipboard is the program's copy.
pub const COPY_WINDOW: Duration = Duration::from_millis(500);
/// Brings the cursor to the end of the typed line, before it is erased backwards.
pub const LINE_END: Chord = Chord::LineEnd;

/// Follows the left button to tell a drag from a click.
#[derive(Debug, Default)]
pub struct Tracker {
    down: Option<(f64, f64)>,
    moved: bool,
}

impl Tracker {
    pub fn press(&mut self, x: f64, y: f64) {
        self.down = Some((x, y));
        self.moved = false;
    }

    pub fn move_to(&mut self, x: f64, y: f64) {
        if let Some((from_x, from_y)) = self.down {
            self.moved |= (x - from_x).hypot(y - from_y) > THRESHOLD;
        }
    }

    /// True if the button that goes up was dragged.
    pub fn release(&mut self) -> bool {
        self.down.take().is_some() && self.moved
    }
}

/// What the clipboard did around one drag, by its change count.
#[derive(Clone, Copy, Debug)]
pub struct Watch {
    /// The count when the button went down; `None` if it was not taken in time.
    before: Option<isize>,
    until: Instant,
    /// The count after the copy, as last seen inside the window.
    copied: Option<isize>,
}

/// Why the clipboard does not hold the dragged selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stale {
    /// Nothing was copied after the drag.
    Unchanged,
    /// Something else was put there afterwards.
    ChangedAgain,
}

impl Watch {
    /// `before`: the count when the button went down; `now`: when it went up.
    pub fn new(before: Option<isize>, now: Instant) -> Self {
        Self {
            before,
            until: now + COPY_WINDOW,
            copied: None,
        }
    }

    /// The user copies the selection again: its change of the count is expected too.
    pub fn expect_again(&mut self, now: Instant) {
        self.until = now + COPY_WINDOW;
    }

    /// Takes note of the count; true while the window is open.
    pub fn observe(&mut self, count: isize, now: Instant) -> bool {
        let open = now <= self.until;
        if open && self.before.is_some_and(|before| before != count) {
            self.copied = Some(count);
        }
        open
    }

    /// Whether a copy was seen after the drag.
    pub fn has_copy(&self) -> bool {
        self.copied.is_some()
    }

    /// Whether the clipboard, now at `count`, holds what was copied after the drag.
    pub fn check(&self, count: isize) -> Result<(), Stale> {
        match self.copied {
            Some(copied) if copied == count => Ok(()),
            None if self.before.is_none_or(|before| before == count) => Err(Stale::Unchanged),
            _ => Err(Stale::ChangedAgain),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_is_a_press_that_travels() {
        let mut tracker = Tracker::default();
        assert!(!tracker.release());
        tracker.press(10.0, 10.0);
        tracker.move_to(11.0, 12.0);
        assert!(!tracker.release());
        tracker.press(10.0, 10.0);
        tracker.move_to(40.0, 10.0);
        // Coming back does not undo it.
        tracker.move_to(10.0, 10.0);
        assert!(tracker.release());
        tracker.move_to(90.0, 90.0);
        assert!(!tracker.release());
    }

    #[test]
    fn only_a_change_inside_the_window_that_stays_counts() {
        let start = Instant::now();
        let late = start + COPY_WINDOW + Duration::from_millis(1);
        let mut watch = Watch::new(Some(4), start);
        assert_eq!(watch.check(4), Err(Stale::Unchanged));
        assert!(watch.observe(5, start));
        assert!(watch.observe(6, start + COPY_WINDOW));
        assert!(!watch.observe(7, late));
        assert_eq!(watch.check(6), Ok(()));
        assert_eq!(watch.check(7), Err(Stale::ChangedAgain));
        // A change that comes too late is not the program's copy.
        let mut watch = Watch::new(Some(4), start);
        watch.observe(5, late);
        assert_eq!(watch.check(5), Err(Stale::ChangedAgain));
        watch.expect_again(late);
        watch.observe(6, late);
        assert_eq!(watch.check(6), Ok(()));
        // The count at the press is not known.
        let mut watch = Watch::new(None, start);
        watch.observe(5, start);
        assert_eq!(watch.check(5), Err(Stale::Unchanged));
    }
}
