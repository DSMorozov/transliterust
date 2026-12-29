//! Posting key events (slice S5).
//!
//! Every posted event carries a marker in `kCGEventSourceUserData`, so that the event tap
//! can tell our own keys from the user's. Events are posted at the HID tap with no delay
//! between them (measured: nothing is lost or reordered).
//!
//! Posting needs the Accessibility permission; without it the system drops the events
//! silently. Nothing here is logged: the events carry what the user typed.

use std::fmt;

use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType,
};

use crate::core::types::{Chord, Hidden, OutChar};
use crate::platform::Injector;
use crate::platform::macos::event_tap::MAX_TEXT_UNITS;

/// Marker of the keys that replace text: the tap passes them through and ignores them.
pub const OWN_MARK: i64 = 0x5452_5301;
/// Marker of re-posted user keys: the tap records them but does not hold them again.
pub const REPLAY_MARK: i64 = 0x5452_5303;
/// Marker of a re-posted key that carries a string of its own, not the one of its layout.
pub const REPLAY_TEXT_MARK: i64 = 0x5452_5304;

const BACKSPACE_CODE: u16 = 51;
const C_CODE: u16 = 8;
const V_CODE: u16 = 9;
const E_CODE: u16 = 14;
const LEFT_CODE: u16 = 123;

/// One event of our own: a key going down or up.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Post {
    code: u16,
    down: bool,
    ch: Option<char>,
    flags: CGEventFlags,
}

/// Neither the key nor its character: they are what is typed.
impl fmt::Debug for Post {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Post")
            .field("down", &self.down)
            .finish_non_exhaustive()
    }
}

fn press(code: u16, ch: Option<char>, flags: CGEventFlags) -> [Post; 2] {
    [true, false].map(|down| Post {
        code,
        down,
        ch,
        flags,
    })
}

/// `erase` Backspaces, then one press per character with the real key code and an explicit
/// string. No modifier flags: the string alone decides the character.
fn type_over_posts(erase: usize, out: &[OutChar]) -> Vec<Post> {
    let none = CGEventFlags(0);
    let erased = (0..erase).flat_map(|_| press(BACKSPACE_CODE, None, none));
    let typed = out
        .iter()
        .flat_map(|c| press(c.code.unwrap_or(0), Some(c.ch), none));
    erased.chain(typed).collect()
}

fn chord_posts(chord: Chord) -> [Post; 2] {
    let (code, flags) = match chord {
        Chord::Copy => (C_CODE, CGEventFlags::MaskCommand),
        Chord::Paste => (V_CODE, CGEventFlags::MaskCommand),
        Chord::LineEnd => (E_CODE, CGEventFlags::MaskControl),
        Chord::Left => (LEFT_CODE, CGEventFlags(0)),
    };
    press(code, None, flags)
}

fn event_source() -> Option<CFRetained<CGEventSource>> {
    CGEventSource::new(CGEventSourceStateID::Private)
}

fn mark(event: &CGEvent, marker: i64) {
    CGEvent::set_integer_value_field(Some(event), CGEventField::EventSourceUserData, marker);
}

fn own_event(source: Option<&CGEventSource>, post: &Post) -> Option<CFRetained<CGEvent>> {
    let event = CGEvent::new_keyboard_event(source, post.code, post.down)?;
    CGEvent::set_flags(Some(&event), post.flags);
    if let Some(ch) = post.ch {
        let mut buffer = [0; 2];
        let units = ch.encode_utf16(&mut buffer);
        // SAFETY: the pointer and length describe `units`, which outlives the call.
        unsafe {
            CGEvent::keyboard_set_unicode_string(Some(&event), units.len() as _, units.as_ptr());
        }
    }
    mark(&event, OWN_MARK);
    Some(event)
}

fn post_own(posts: &[Post]) {
    let source = event_source();
    for post in posts {
        match own_event(source.as_deref(), post) {
            Some(event) => CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event)),
            None => log::warn!("could not create a key event"),
        }
    }
}

/// The string of a key event.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Text {
    units: [u16; MAX_TEXT_UNITS],
    length: u8,
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Text")
            .field(&Hidden(usize::from(self.length)))
            .finish()
    }
}

impl Text {
    pub(crate) fn new(text: &[u16]) -> Self {
        let mut units = [0; MAX_TEXT_UNITS];
        let length = text.len().min(units.len());
        units[..length].copy_from_slice(&text[..length]);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "capped to MAX_TEXT_UNITS (64) above"
        )]
        let length = length as u8;
        Self { units, length }
    }
}

/// What is kept of a held user key, to build it anew later.
///
/// The original event is not re-posted: a marker set on a copy has no effect, and the copy
/// may carry the text of the previous layout.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct UserKey {
    pub kind: CGEventType,
    pub code: u16,
    pub flags: CGEventFlags,
    pub autorepeat: i64,
    pub t_ns: u64,
    /// Set when the string is not what the key gives in its layout (text expander,
    /// dictation): it is then re-posted as it is.
    pub foreign: Option<Text>,
}

/// Neither the key nor its modifiers: they tell what the user typed.
impl fmt::Debug for UserKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserKey")
            .field("kind", &self.kind)
            .field("autorepeat", &self.autorepeat)
            .field("t_ns", &self.t_ns)
            .field("foreign", &self.foreign)
            .finish_non_exhaustive()
    }
}

impl UserKey {
    pub(crate) fn read(kind: CGEventType, event: &CGEvent) -> Self {
        let field = |field| CGEvent::integer_value_field(Some(event), field);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the field holds a virtual key code, which is a 16-bit value"
        )]
        let code = field(CGEventField::KeyboardEventKeycode) as u16;
        Self {
            kind,
            code,
            flags: CGEvent::flags(Some(event)),
            autorepeat: field(CGEventField::KeyboardEventAutorepeat),
            t_ns: CGEvent::timestamp(Some(event)),
            foreign: None,
        }
    }

    fn rebuild(&self, source: Option<&CGEventSource>) -> Option<CFRetained<CGEvent>> {
        let down = self.kind != CGEventType::KeyUp;
        let event = CGEvent::new_keyboard_event(source, self.code, down)?;
        // A modifier is reported as FlagsChanged, not as a key going down or up.
        CGEvent::set_type(Some(&event), self.kind);
        CGEvent::set_flags(Some(&event), self.flags);
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::KeyboardEventAutorepeat,
            self.autorepeat,
        );
        // The time of the real press, which the double-tap detector measures.
        CGEvent::set_timestamp(Some(&event), self.t_ns);
        match &self.foreign {
            Some(text) => {
                // SAFETY: the pointer and length describe the units, which outlive the call.
                unsafe {
                    CGEvent::keyboard_set_unicode_string(
                        Some(&event),
                        text.length.into(),
                        text.units.as_ptr(),
                    );
                }
                mark(&event, REPLAY_TEXT_MARK);
            }
            None => mark(&event, REPLAY_MARK),
        }
        Some(event)
    }
}

/// Re-posts held user keys in order; returns how many could not be posted.
pub(crate) fn post_replay(keys: &[UserKey]) -> usize {
    let source = event_source();
    let mut lost = 0;
    for key in keys {
        match key.rebuild(source.as_deref()) {
            Some(event) => CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event)),
            None => {
                lost += 1;
                log::warn!("could not rebuild a held key");
            }
        }
    }
    lost
}

/// Types replacement text and shortcuts into the application in front.
#[derive(Debug, Default)]
pub struct MacInjector {}

impl Injector for MacInjector {
    fn type_over(&self, erase: usize, out: &[OutChar]) {
        post_own(&type_over_posts(erase, out));
    }

    fn chord(&self, chord: Chord) -> bool {
        post_own(&chord_posts(chord));
        true
    }
}

// Events are created and read back, never posted.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::Mods;

    fn out(ch: char, code: Option<u16>) -> OutChar {
        OutChar {
            ch,
            code,
            mods: Mods {
                shift: true,
                ..Mods::default()
            },
        }
    }

    fn marker(event: &CGEvent) -> i64 {
        CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUserData)
    }

    fn text(event: &CGEvent) -> String {
        let mut units = [0u16; 8];
        let mut length = 0;
        // SAFETY: the buffer holds `units.len()` units and both pointers are valid.
        unsafe {
            CGEvent::keyboard_get_unicode_string(
                Some(event),
                units.len() as _,
                &raw mut length,
                units.as_mut_ptr(),
            );
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the length is at most the 8 units of the buffer"
        )]
        let length = length as usize;
        String::from_utf16_lossy(&units[..length])
    }

    #[test]
    fn erases_then_types_one_press_per_character() {
        let posts = type_over_posts(2, &[out('П', Some(5)), out('😀', None)]);
        let summary: Vec<_> = posts.iter().map(|p| (p.code, p.down, p.ch)).collect();
        assert_eq!(
            summary,
            [
                (51, true, None),
                (51, false, None),
                (51, true, None),
                (51, false, None),
                (5, true, Some('П')),
                (5, false, Some('П')),
                (0, true, Some('😀')),
                (0, false, Some('😀')),
            ]
        );
        assert!(posts.iter().all(|p| p.flags == CGEventFlags(0)));
    }

    #[test]
    fn chords_are_command_presses() {
        for (chord, code) in [(Chord::Copy, 8), (Chord::Paste, 9)] {
            let posts = chord_posts(chord);
            assert_eq!(
                posts.map(|p| (p.code, p.down)),
                [(code, true), (code, false)]
            );
            assert!(posts.iter().all(|p| p.flags == CGEventFlags::MaskCommand));
        }
        let end = chord_posts(Chord::LineEnd);
        assert!(
            end.iter()
                .all(|p| p.code == 14 && p.flags == CGEventFlags::MaskControl)
        );
    }

    #[test]
    fn own_events_carry_the_marker_and_the_string() {
        let source = event_source();
        for post in press(5, Some('😀'), CGEventFlags(0)) {
            let event = own_event(source.as_deref(), &post).expect("event");
            assert_eq!(marker(&event), OWN_MARK);
            assert_eq!(text(&event), "😀");
            assert_eq!(UserKey::read(CGEventType::KeyDown, &event).code, 5);
        }
    }

    #[test]
    fn a_rebuilt_key_keeps_a_foreign_string() {
        let source = event_source();
        let key = UserKey {
            kind: CGEventType::KeyDown,
            code: 0,
            flags: CGEventFlags(0),
            autorepeat: 0,
            t_ns: 1,
            foreign: Some(Text::new(&"жжжжж".encode_utf16().collect::<Vec<_>>())),
        };
        let event = key.rebuild(source.as_deref()).expect("event");
        assert_eq!(marker(&event), REPLAY_TEXT_MARK);
        assert_eq!(text(&event), "жжжжж");
    }

    #[test]
    fn rebuilt_keys_keep_the_key_and_get_the_replay_marker() {
        let source = event_source();
        for (kind, code, flags) in [
            (CGEventType::KeyDown, 4, CGEventFlags::MaskShift),
            (CGEventType::KeyUp, 4, CGEventFlags(0)),
            (CGEventType::FlagsChanged, 56, CGEventFlags(0x0002_0002)),
        ] {
            let key = UserKey {
                kind,
                code,
                flags,
                autorepeat: 1,
                t_ns: 12_345,
                foreign: None,
            };
            let event = key.rebuild(source.as_deref()).expect("event");
            assert_eq!(marker(&event), REPLAY_MARK);
            assert_eq!(CGEvent::r#type(Some(&event)), kind);
            assert_eq!(UserKey::read(kind, &event), key);
        }
    }

    #[test]
    fn debug_of_keys_gives_neither_code_nor_character() {
        let secret: Vec<u16> = "Zq7secret".encode_utf16().collect();
        let key = UserKey {
            kind: CGEventType::KeyDown,
            code: 4242,
            flags: CGEventFlags(0),
            autorepeat: 0,
            t_ns: 0,
            foreign: Some(Text::new(&secret)),
        };
        let shown_key = format!("{key:?}\n{key:#?}");
        assert!(!shown_key.contains("4242"));
        // The first units of the string, as a list of numbers would show them.
        assert!(!shown_key.contains("90,") && !shown_key.contains("113"));
        assert!(shown_key.contains("<9 hidden>"));
        let post = press(4242, Some('Z'), CGEventFlags(0));
        let shown_post = format!("{post:?}\n{post:#?}");
        assert!(!shown_post.contains("4242") && !shown_post.contains('Z'));
    }
}
