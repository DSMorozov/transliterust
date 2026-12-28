//! Double left Shift state machine (slice S2).

use crate::core::types::InputEvent;

#[derive(Debug, Default)]
pub struct DoubleTap {}

impl DoubleTap {
    /// Returns `true` when the event completes the trigger. Stub until slice S2.
    pub fn on_event(&mut self, _event: &InputEvent) -> bool {
        false
    }
}
