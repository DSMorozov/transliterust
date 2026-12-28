//! Double left Shift state machine (slice S2).
//!
//! The trigger is two short taps of left Shift and it fires on the second release, so no
//! key is posted while Shift is physically held.
//!
//! Contract for the producer of the events: `LeftShift` is sent only while Cmd, Ctrl,
//! Option, Fn and right Shift are all up (Caps Lock may be on). A left Shift change made
//! while one of them is held must be sent as `OtherModifier`, because the events carry no
//! state of the other modifiers.

use crate::core::settings::DEFAULT_GAP_MS;
use crate::core::types::InputEvent;

/// Longest time Shift may stay down for the press to count as a tap.
pub const MAX_HOLD_MS: u16 = 250;

const NS_PER_MS: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, Default)]
enum State {
    #[default]
    Idle,
    FirstDown {
        since: u64,
    },
    FirstUp {
        since: u64,
    },
    SecondDown {
        since: u64,
    },
}

#[derive(Debug)]
pub struct DoubleTap {
    state: State,
    gap_ns: u64,
}

impl Default for DoubleTap {
    fn default() -> Self {
        Self {
            state: State::Idle,
            gap_ns: u64::from(DEFAULT_GAP_MS) * NS_PER_MS,
        }
    }
}

impl DoubleTap {
    /// Sets the longest pause between the first release and the second press.
    pub fn set_gap_ms(&mut self, gap_ms: u16) {
        self.gap_ns = u64::from(gap_ms) * NS_PER_MS;
    }

    /// Returns `true` when the event completes the trigger.
    pub fn on_event(&mut self, event: &InputEvent) -> bool {
        let InputEvent::LeftShift { down, t_ns } = *event else {
            // Any key, other modifier, mouse button or interruption cancels the sequence.
            self.state = State::Idle;
            return false;
        };
        let short = |since: u64| t_ns.saturating_sub(since) <= u64::from(MAX_HOLD_MS) * NS_PER_MS;
        let mut fired = false;
        self.state = match (self.state, down) {
            (State::FirstUp { since }, true) if t_ns.saturating_sub(since) <= self.gap_ns => {
                State::SecondDown { since: t_ns }
            }
            // A late press, or a press after a lost release, starts a new sequence.
            (_, true) => State::FirstDown { since: t_ns },
            (State::FirstDown { since }, false) if short(since) => State::FirstUp { since: t_ns },
            (State::SecondDown { since }, false) => {
                fired = short(since);
                State::Idle
            }
            (_, false) => State::Idle,
        };
        fired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{KeyClass, KeyStroke, LayoutId, Mods};

    fn down(ms: u64) -> InputEvent {
        InputEvent::LeftShift {
            down: true,
            t_ns: ms * NS_PER_MS,
        }
    }

    fn up(ms: u64) -> InputEvent {
        InputEvent::LeftShift {
            down: false,
            t_ns: ms * NS_PER_MS,
        }
    }

    fn key(ms: u64, shift: bool, caps: bool) -> InputEvent {
        InputEvent::Key {
            stroke: KeyStroke {
                code: 0,
                mods: Mods {
                    shift,
                    caps,
                    option: false,
                },
                layout: LayoutId(1),
            },
            class: KeyClass::Character,
            t_ns: ms * NS_PER_MS,
        }
    }

    /// Other modifier: right Shift (also what left Shift becomes while Cmd is held).
    fn other(ms: u64) -> InputEvent {
        InputEvent::OtherModifier {
            t_ns: ms * NS_PER_MS,
        }
    }

    fn click(ms: u64) -> InputEvent {
        InputEvent::MouseDown {
            t_ns: ms * NS_PER_MS,
        }
    }

    /// Number of times the events fire with the default pause.
    fn fires(events: &[InputEvent]) -> usize {
        let mut tap = DoubleTap::default();
        events.iter().filter(|e| tap.on_event(e)).count()
    }

    #[test]
    fn valid_double_tap_fires_on_the_second_release() {
        let mut tap = DoubleTap::default();
        assert!(!tap.on_event(&down(0)));
        assert!(!tap.on_event(&up(80)));
        assert!(!tap.on_event(&down(180)));
        assert!(tap.on_event(&up(260)));
    }

    #[test]
    fn hold_limit() {
        for (hold, expected) in [(249, 1), (250, 1), (251, 0)] {
            let first = [down(0), up(hold), down(hold + 100), up(hold + 150)];
            assert_eq!(fires(&first), expected, "first hold {hold}");
            let second = [down(0), up(50), down(100), up(100 + hold)];
            assert_eq!(fires(&second), expected, "second hold {hold}");
        }
    }

    #[test]
    fn pause_limit() {
        for (pause, expected) in [(299, 1), (300, 1), (301, 0)] {
            let events = [down(0), up(50), down(50 + pause), up(100 + pause)];
            assert_eq!(fires(&events), expected, "pause {pause}");
        }
    }

    #[test]
    fn pause_is_configurable() {
        for (gap, expected) in [(200, false), (500, true)] {
            let mut tap = DoubleTap::default();
            tap.set_gap_ms(gap);
            tap.on_event(&down(0));
            tap.on_event(&up(50));
            tap.on_event(&down(450));
            assert_eq!(tap.on_event(&up(500)), expected, "gap {gap}");
        }
    }

    #[test]
    fn a_late_second_press_starts_a_new_sequence() {
        let events = [down(0), up(50), down(1000), up(1050), down(1100), up(1150)];
        assert_eq!(fires(&events), 1);
    }

    #[test]
    fn right_shift() {
        assert_eq!(fires(&[other(0), other(50), other(100), other(150)]), 0);
        // Left then right, and right then left.
        assert_eq!(fires(&[down(0), up(50), other(100), other(150)]), 0);
        assert_eq!(fires(&[other(0), other(50), down(100), up(150)]), 0);
    }

    #[test]
    fn letter_between_taps() {
        let events = [down(0), up(50), key(80, false, false), down(100), up(150)];
        assert_eq!(fires(&events), 0);
    }

    #[test]
    fn tap_then_capital() {
        let events = [down(0), up(50), down(100), key(130, true, false), up(160)];
        assert_eq!(fires(&events), 0);
    }

    #[test]
    fn two_capitals_in_a_row() {
        let events = [
            down(0),
            key(30, true, false),
            up(60),
            down(100),
            key(130, true, false),
            up(160),
        ];
        assert_eq!(fires(&events), 0);
    }

    #[test]
    fn shift_click() {
        assert_eq!(fires(&[down(0), click(20), up(50), down(100), up(150)]), 0);
        assert_eq!(fires(&[down(0), up(50), down(100), click(120), up(150)]), 0);
    }

    #[test]
    fn command_with_shift() {
        // Cmd pressed during the first tap.
        assert_eq!(fires(&[down(0), other(20), up(50), down(100), up(150)]), 0);
        // Cmd held all the time: the producer reports Shift as another modifier.
        assert_eq!(
            fires(&[other(0), other(20), other(50), other(80), other(100)]),
            0
        );
    }

    #[test]
    fn caps_lock_on_does_not_matter() {
        let mut tap = DoubleTap::default();
        tap.on_event(&key(0, false, true));
        tap.on_event(&down(10));
        tap.on_event(&up(50));
        tap.on_event(&down(100));
        assert!(tap.on_event(&up(150)));
    }

    #[test]
    fn triple_tap_fires_once_and_four_taps_twice() {
        let taps: Vec<_> = (0..4u64)
            .flat_map(|i| [down(i * 100), up(i * 100 + 50)])
            .collect();
        assert_eq!(fires(&taps[..6]), 1);
        assert_eq!(fires(&taps), 2);
    }

    #[test]
    fn interruption_resets() {
        for event in [InputEvent::Interrupted, InputEvent::FocusChanged] {
            assert_eq!(fires(&[down(0), up(50), event, down(100), up(150)]), 0);
            assert_eq!(fires(&[down(0), up(50), down(100), event, up(150)]), 0);
        }
    }

    #[test]
    fn release_without_a_press_is_ignored() {
        assert_eq!(fires(&[up(0), down(100), up(150)]), 0);
    }
}
