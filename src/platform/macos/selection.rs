//! Selection reading through Accessibility (slice S6).
//!
//! An empty answer is reported as it is; some applications give it while text is selected
//! (`app_kind::trusts_empty_selection`). `AXValue` is read only by `screen_text`: in a
//! terminal it can be the whole scrollback.

use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2_application_services::{AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFHash, CFNumber, CFRange, CFRetained, CFString, CFType};

use crate::core::types::{AtCursor, FieldId, Probe};
use crate::platform::{ScreenReader, SelectionReader};

/// Longest selection, in UTF-16 units, that is worth converting. A select-all in a terminal
/// gives millions of characters.
pub(crate) const MAX_SELECTION_UNITS: usize = 100_000;

/// Roles that never take text. Others, such as a web area, may or may not.
const NOT_EDITABLE: [&str; 9] = [
    "AXStaticText",
    "AXList",
    "AXTable",
    "AXOutline",
    "AXRow",
    "AXCell",
    "AXButton",
    "AXImage",
    "AXLink",
];

/// Characters kept from the end of the screen text: more than any window shows.
const SCREEN_CHARS: usize = 20_000;
/// A longer text is not copied at all.
const MAX_SCREEN_UNITS: isize = 2_000_000;

/// A timeout of zero would mean the system default of several seconds.
const MIN_TIMEOUT: Duration = Duration::from_millis(10);

/// Needs the Accessibility permission; without it every answer is `Unavailable`.
#[derive(Debug, Default)]
pub struct AxSelection {}

impl SelectionReader for AxSelection {
    fn read(&self, limit: Duration) -> Probe {
        match focused_element(limit) {
            Some(focused) => probe_of(attribute(&focused, "AXSelectedText")),
            None => Probe::Unavailable,
        }
    }

    fn editable(&self, limit: Duration) -> Option<bool> {
        let focused = focused_element(limit)?;
        if settable(&focused, "AXSelectedText") || settable(&focused, "AXValue") {
            return Some(true);
        }
        let role = attribute(&focused, "AXRole").ok()?;
        let role = role.downcast::<CFString>().ok()?.to_string();
        NOT_EDITABLE.contains(&role.as_str()).then_some(false)
    }
}

impl ScreenReader for AxSelection {
    /// Reads only the range asked for, never the whole text of the element.
    fn at_cursor(&self, units: usize, limit: Duration) -> AtCursor {
        let started = Instant::now();
        let mut at = read_at_cursor(units, limit);
        at.unsure = at.before.is_none() && timed_out(started.elapsed(), limit);
        at
    }

    fn around_cursor(&self, units: usize, limit: Duration) -> AtCursor {
        let mut at = self.at_cursor(units, limit);
        at.after = focused_element(limit).and_then(|focused| text_after(&focused, units));
        at
    }

    fn screen_text(&self, limit: Duration) -> Option<String> {
        let focused = focused_element(limit)?;
        let value = attribute(&focused, "AXValue").ok()?;
        let text = value.downcast::<CFString>().ok()?;
        (text.length() <= MAX_SCREEN_UNITS).then(|| tail_of(&text.to_string(), SCREEN_CHARS))
    }

    fn field(&self, limit: Duration) -> Option<FieldId> {
        let focused = focused_element(limit)?;
        let mut pid = 0;
        // SAFETY: `pid` is a valid place for the result.
        let error = unsafe { focused.pid(NonNull::from(&mut pid)) };
        if error != AXError::Success {
            return None;
        }
        let window =
            attribute(&focused, "AXWindow").map_or(0, |window| CFHash(Some(&window)) as u64);
        Some(FieldId {
            pid,
            window,
            element: CFHash(Some(&focused)) as u64,
        })
    }
}

fn tail_of(text: &str, chars: usize) -> String {
    let skip = text.chars().count().saturating_sub(chars);
    text.chars().skip(skip).collect()
}

/// A request that took the whole limit was cut off (less a margin for the rounding of the
/// system timeout).
fn timed_out(elapsed: Duration, limit: Duration) -> bool {
    elapsed >= limit.saturating_sub(Duration::from_millis(5))
}

fn read_at_cursor(units: usize, limit: Duration) -> AtCursor {
    let Some(focused) = focused_element(limit) else {
        return AtCursor::default();
    };
    let Some(range) = selected_range(&focused) else {
        let answer = probe_of(attribute(&focused, "AXSelectedText"));
        return AtCursor {
            selected: matches!(answer, Probe::Text(_)),
            ..AtCursor::default()
        };
    };
    AtCursor {
        selected: range.length > 0,
        before: text_before(&focused, range.location, units),
        ..AtCursor::default()
    }
}

fn settable(element: &AXUIElement, name: &'static str) -> bool {
    let name = CFString::from_static_str(name);
    let mut answer = 0;
    // SAFETY: `answer` is a valid place for the result.
    let error = unsafe { element.is_attribute_settable(&name, NonNull::from(&mut answer)) };
    error == AXError::Success && answer != 0
}

/// The focused element, with the rest of `limit` as its timeout.
fn focused_element(limit: Duration) -> Option<CFRetained<AXUIElement>> {
    let started = Instant::now();
    // SAFETY: creating the system-wide element has no preconditions.
    let system = unsafe { AXUIElement::new_system_wide() };
    set_timeout(&system, limit);
    let focused = attribute(&system, "AXFocusedUIElement").ok()?;
    let focused = focused.downcast::<AXUIElement>().ok()?;
    set_timeout(&focused, limit.saturating_sub(started.elapsed()));
    Some(focused)
}

fn selected_range(element: &AXUIElement) -> Option<CFRange> {
    let value = attribute(element, "AXSelectedTextRange").ok()?;
    let value = value.downcast::<AXValue>().ok()?;
    let mut range = CFRange {
        location: 0,
        length: 0,
    };
    // SAFETY: `range` is the structure that belongs to the requested type.
    let read = unsafe { value.value(AXValueType::CFRange, NonNull::from(&mut range).cast()) };
    (read && range.location >= 0 && range.length >= 0).then_some(range)
}

fn text_before(element: &AXUIElement, location: isize, units: usize) -> Option<String> {
    let take = location.min(isize::try_from(units).ok()?);
    text_in(
        element,
        CFRange {
            location: location - take,
            length: take,
        },
    )
}

fn text_after(element: &AXUIElement, units: usize) -> Option<String> {
    let range = selected_range(element)?;
    let count = attribute(element, "AXNumberOfCharacters").ok()?;
    let count = count.downcast::<CFNumber>().ok()?.as_isize()?;
    let location = range.location + range.length;
    let length = (count - location).min(isize::try_from(units).ok()?);
    match length {
        // At the end of the text: known to be empty.
        0 => Some(String::new()),
        1.. => text_in(element, CFRange { location, length }),
        _ => None,
    }
}

fn text_in(element: &AXUIElement, mut range: CFRange) -> Option<String> {
    // SAFETY: `range` is the structure that belongs to the type.
    let range = unsafe { AXValue::new(AXValueType::CFRange, NonNull::from(&mut range).cast()) }?;
    let name = CFString::from_static_str("AXStringForRange");
    let mut value: *const CFType = std::ptr::null();
    // SAFETY: the parameter is a range, as the attribute requires, and `value` is a valid
    // place for the result.
    let error = unsafe {
        element.copy_parameterized_attribute_value(&name, &range, NonNull::from(&mut value))
    };
    if error != AXError::Success {
        return None;
    }
    // SAFETY: a successful copy returns an object that the caller owns.
    let value = unsafe { CFRetained::from_raw(NonNull::new(value.cast_mut())?) };
    Some(value.downcast::<CFString>().ok()?.to_string())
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
    fn a_request_that_took_the_whole_limit_timed_out() {
        let ms = Duration::from_millis;
        assert!(timed_out(ms(100), ms(100)));
        assert!(timed_out(ms(96), ms(100)));
        assert!(!timed_out(ms(30), ms(100)));
    }

    #[test]
    fn oversized_selection_is_not_taken() {
        let big = "a".repeat(MAX_SELECTION_UNITS + 1);
        assert_eq!(probe_of(string(&big)), Probe::Unavailable);
    }
}
