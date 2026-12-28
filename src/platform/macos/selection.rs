//! Selection reading through Accessibility (slice S6).
//!
//! An empty answer is reported as it is; some applications give it while text is selected
//! (`app_kind::trusts_empty_selection`). `AXValue` is never read: in a terminal it is the
//! whole scrollback.

use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2_application_services::{AXError, AXUIElement};
use objc2_core_foundation::{CFRetained, CFString, CFType};

use crate::core::types::Probe;
use crate::platform::SelectionReader;

/// Longest selection, in UTF-16 units, that is worth converting. A select-all in a terminal
/// gives millions of characters.
pub(crate) const MAX_SELECTION_UNITS: usize = 100_000;

/// A timeout of zero would mean the system default of several seconds.
const MIN_TIMEOUT: Duration = Duration::from_millis(10);

/// Needs the Accessibility permission; without it every answer is `Unavailable`.
#[derive(Debug, Default)]
pub struct AxSelection {}

impl SelectionReader for AxSelection {
    fn read(&self, limit: Duration) -> Probe {
        let started = Instant::now();
        // SAFETY: creating the system-wide element has no preconditions.
        let system = unsafe { AXUIElement::new_system_wide() };
        set_timeout(&system, limit);
        let Ok(focused) = attribute(&system, "AXFocusedUIElement") else {
            return Probe::Unavailable;
        };
        let Ok(focused) = focused.downcast::<AXUIElement>() else {
            return Probe::Unavailable;
        };
        set_timeout(&focused, limit.saturating_sub(started.elapsed()));
        probe_of(attribute(&focused, "AXSelectedText"))
    }
}

fn set_timeout(element: &AXUIElement, limit: Duration) {
    // SAFETY: the element is alive and the value is a positive number of seconds.
    unsafe { element.set_messaging_timeout(limit.max(MIN_TIMEOUT).as_secs_f32()) };
}

fn attribute(element: &AXUIElement, name: &'static str) -> Result<CFRetained<CFType>, AXError> {
    let name = CFString::from_static_str(name);
    let mut value: *const CFType = std::ptr::null();
    // SAFETY: `value` is a valid place for the result.
    let error = unsafe { element.copy_attribute_value(&name, NonNull::from(&mut value)) };
    if error != AXError::Success {
        return Err(error);
    }
    let value = NonNull::new(value.cast_mut()).ok_or(AXError::NoValue)?;
    // SAFETY: a successful copy returns an object that the caller owns.
    Ok(unsafe { CFRetained::from_raw(value) })
}

/// Meaning of the answer to the `AXSelectedText` request.
fn probe_of(answer: Result<CFRetained<CFType>, AXError>) -> Probe {
    match answer {
        Ok(value) => match value.downcast::<CFString>() {
            Ok(text) => match text.length() as usize {
                0 => Probe::Empty,
                n if n > MAX_SELECTION_UNITS => Probe::Unavailable,
                _ => Probe::Text(text.to_string()),
            },
            Err(_) => Probe::Unavailable,
        },
        // Ghostty answers "no value" when nothing is selected.
        Err(AXError::NoValue) => Probe::Empty,
        Err(_) => Probe::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(text: &str) -> Result<CFRetained<CFType>, AXError> {
        Ok(CFString::from_str(text).into())
    }

    #[test]
    fn answers_are_interpreted() {
        assert_eq!(probe_of(string("ghbdtn")), Probe::Text("ghbdtn".into()));
        assert_eq!(probe_of(string("")), Probe::Empty);
        assert_eq!(probe_of(Err(AXError::NoValue)), Probe::Empty);
        assert_eq!(probe_of(Err(AXError(-25204))), Probe::Unavailable);
        assert_eq!(probe_of(Err(AXError(-25205))), Probe::Unavailable);
    }

    #[test]
    fn oversized_selection_is_not_taken() {
        let big = "a".repeat(MAX_SELECTION_UNITS + 1);
        assert_eq!(probe_of(string(&big)), Probe::Unavailable);
    }
}
