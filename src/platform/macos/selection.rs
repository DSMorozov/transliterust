//! Selection reading through Accessibility (slice S6).

use std::time::Duration;

use crate::core::types::Probe;
use crate::platform::SelectionReader;

/// Stub until slice S6.
#[derive(Debug, Default)]
pub struct AxSelection {}

impl SelectionReader for AxSelection {
    fn read(&self, _limit: Duration) -> Probe {
        Probe::Unavailable
    }
}
