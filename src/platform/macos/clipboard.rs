//! Clipboard save, copy, paste and restore (slice S6).

use crate::core::types::Probe;
use crate::platform::{Clipboard, Injector};

/// Stub until slice S6.
#[derive(Debug, Default)]
pub struct MacClipboard {}

impl Clipboard for MacClipboard {
    fn copy_selection(&self, _injector: &dyn Injector) -> Probe {
        Probe::Unavailable
    }

    fn paste(&self, _text: &str, _injector: &dyn Injector) -> bool {
        false
    }
}
