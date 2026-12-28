//! Posting key events (slice S5).

use crate::core::types::{Chord, OutChar};
use crate::platform::Injector;

/// Stub until slice S5.
#[derive(Debug, Default)]
pub struct MacInjector {}

impl Injector for MacInjector {
    fn type_over(&self, _erase: usize, _out: &[OutChar]) {}

    fn chord(&self, _chord: Chord) {}
}
