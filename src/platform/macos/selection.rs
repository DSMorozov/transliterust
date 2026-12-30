//! Selection reading through Accessibility.
//!
//! An empty answer is reported as it is; some applications give it while text is selected
//! (`app_kind::trusts_empty_selection`). `AXValue` is read only by `screen_text`: in a
//! terminal it can be the whole scrollback.

use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2_application_services::{AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFHash, CFNumber, CFRange, CFRetained, CFString, CFType};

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

    fn text_area(&self, limit: Duration) -> Option<FieldId> {
        let focused = focused_element(limit)?;
        let role = attribute(&focused, "AXRole").ok()?;
        let role = role.downcast::<CFString>().ok()?.to_string();
        let classes = dom_classes(&focused);
        let editable = settable(&focused, "AXSelectedText") || settable(&focused, "AXValue");
        (editable && is_text_area_outside_terminal(&role, classes.as_deref()))
            .then(|| identify(&focused))
            .flatten()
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

    fn password_field(&self, limit: Duration) -> Option<bool> {
        let focused = focused_element(limit)?;
        password_of(attribute(&focused, "AXSubrole"))
    }

    fn screen_text(&self, limit: Duration) -> Option<String> {
        let focused = focused_element(limit)?;
        let value = attribute(&focused, "AXValue").ok()?;
        let text = value.downcast::<CFString>().ok()?;
        (text.length() <= MAX_SCREEN_UNITS).then(|| tail_of(&text.to_string(), SCREEN_CHARS))
    }

    fn field(&self, limit: Duration) -> Option<FieldId> {
        let focused = focused_element(limit)?;
        identify(&focused)
    }
}

fn tail_of(text: &str, chars: usize) -> String {
    let skip = text.chars().count().saturating_sub(chars);
    text.chars().skip(skip).collect()
}

fn identify(focused: &AXUIElement) -> Option<FieldId> {
    let mut pid = 0;
    // SAFETY: `pid` is a valid place for the result.
    let error = unsafe { focused.pid(NonNull::from(&mut pid)) };
    if error != AXError::Success {
        return None;
    }
    let window = attribute(focused, "AXWindow").map_or(0, |window| CFHash(Some(&window)) as u64);
    Some(FieldId {
        pid,
        window,
        element: CFHash(Some(focused)) as u64,
    })
}

/// The classes of the web element; `None` if they cannot all be read.
fn dom_classes(element: &AXUIElement) -> Option<Vec<String>> {
    let value = attribute(element, "AXDOMClassList").ok()?;
    let list = value.downcast::<CFArray>().ok()?;
    (0..list.count())
        .map(|index| {
            // SAFETY: the index is inside the array.
            let item = unsafe { list.value_at_index(index) };
            let item = NonNull::new(item.cast_mut())?.cast::<CFType>();
            // SAFETY: the items of an attribute value are objects that the array keeps
            // alive while it is borrowed here.
            let item = unsafe { item.as_ref() };
            Some(item.downcast_ref::<CFString>()?.to_string())
        })
        .collect()
}

/// The integrated terminal of VS Code takes its keys in an element with such a class
/// (measured). A list without any class proves
/// nothing.
fn is_text_area_outside_terminal(role: &str, classes: Option<&[String]>) -> bool {
    role == "AXTextArea"
        && classes.is_some_and(|classes| {
            !classes.is_empty() && !classes.iter().any(|class| class.starts_with("xterm"))
        })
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

/// Meaning of the answer to the `AXSubrole` request. An element without a subrole is not a
/// password field; any other failure says nothing.
fn password_of(answer: Result<CFRetained<CFType>, AXError>) -> Option<bool> {
    match answer {
        Ok(value) => value
            .downcast::<CFString>()
            .ok()
            .map(|subrole| subrole.to_string() == "AXSecureTextField"),
        Err(AXError::NoValue | AXError::AttributeUnsupported) => Some(false),
        Err(_) => None,
    }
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

    #[test]
    fn only_the_secure_subrole_is_a_password_field() {
        let answer = |subrole: &str| {
            let value: CFRetained<CFType> = CFString::from_str(subrole).into();
            password_of(Ok(value))
        };
        assert_eq!(answer("AXSecureTextField"), Some(true));
        assert_eq!(answer("AXSearchField"), Some(false));
        assert_eq!(password_of(Err(AXError::NoValue)), Some(false));
        assert_eq!(password_of(Err(AXError::AttributeUnsupported)), Some(false));
        assert_eq!(password_of(Err(AXError::CannotComplete)), None);
    }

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
    fn only_a_text_area_with_known_classes_is_not_the_terminal() {
        let classes = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        let panel = classes(&["messageInput_cKsPxg", "draft_oOQodA"]);
        let terminal = classes(&["xterm-helper-textarea"]);
        assert!(is_text_area_outside_terminal("AXTextArea", Some(&panel)));
        assert!(!is_text_area_outside_terminal("AXTextField", Some(&panel)));
        assert!(!is_text_area_outside_terminal(
            "AXTextArea",
            Some(&terminal)
        ));
        assert!(!is_text_area_outside_terminal(
            "AXTextField",
            Some(&terminal)
        ));
        assert!(!is_text_area_outside_terminal("AXTextArea", Some(&[])));
        assert!(!is_text_area_outside_terminal("AXTextArea", None));
    }

    #[test]
    fn oversized_selection_is_not_taken() {
        let big = "a".repeat(MAX_SELECTION_UNITS + 1);
        assert_eq!(probe_of(string(&big)), Probe::Unavailable);
    }
}
