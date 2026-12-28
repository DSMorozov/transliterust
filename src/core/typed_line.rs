//! Buffer of the keys typed on the current line and its edit state (slice S2).

use crate::core::types::{AppKind, InputEvent, KeyStroke, LineSnapshot};

#[derive(Debug, Default)]
pub struct TypedLine {}

impl TypedLine {
    /// Stub until slice S2.
    pub fn on_event(&mut self, _event: &InputEvent, _app: AppKind) {}

    /// Stub until slice S2.
    pub fn snapshot(&self) -> LineSnapshot {
        LineSnapshot::default()
    }

    /// Records our own replacement of the last `erase` entries. Stub until slice S2.
    pub fn replace_tail(&mut self, _erase: usize, _new: &[KeyStroke]) {}
}
