//! Types shared by the core and the platform layer.
//!
//! The types that hold typed, selected, copied or on-screen text have a `Debug` of their own
//! that gives lengths only: these types do not print their text. Plain strings taken out of
//! them still do.

use std::fmt;

/// Stands for text in `Debug` output: only how much there is of it.
pub(crate) struct Hidden(pub usize);

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} hidden>", self.0)
    }
}

/// Key code of the space bar.
pub const SPACE_CODE: u16 = 49;

/// Handle of an installed keyboard layout, assigned by the layout provider.
/// The system identifier string is kept in `LayoutMap::source_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LayoutId(pub u32);

/// Modifiers that change which character a key produces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Mods {
    pub shift: bool,
    pub caps: bool,
    pub option: bool,
}

/// Which of Control+Space and Control+Option+Space the system takes to change the input source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceKeys {
    pub control_space: bool,
    pub control_option_space: bool,
}

/// One physical key press as typed by the user.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    pub code: u16,
    pub mods: Mods,
    pub layout: LayoutId,
}

/// Nothing of the key: it tells what was typed.
impl fmt::Debug for KeyStroke {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyStroke").finish_non_exhaustive()
    }
}

/// Identity of an input field as far as Accessibility gives it. Web pages may recreate their
/// elements; the field then counts as another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldId {
    pub pid: i32,
    pub window: u64,
    pub element: u64,
}

/// Effect of a key press on the remembered line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyClass {
    /// A key that produces a character.
    Character,
    Space,
    /// Backspace without modifiers.
    Backspace,
    /// Enter, Tab, Esc, any Cmd or Ctrl combination, Option+Backspace: the line is over.
    Reset,
    /// A plain Enter or Ctrl+C: like `Reset`, and a new command line starts.
    NewLine,
    /// What the key did on screen is unknown and the word may go on: cursor keys, dead keys,
    /// key repeat, Fn combinations, text that is not what the key gives in the layout.
    /// Nothing is remembered again until a Space, a click or another reset.
    Unseen,
    /// A shortcut that switches to another window or application: the line is over here, and
    /// may be taken up again in its field.
    Switch,
    /// Cmd+C. It ends the line like `Reset`, except in a terminal, where it changes nothing.
    Copy,
    /// Ctrl+Space or Ctrl+Option+Space: the system's shortcuts that change the input source.
    InputSource,
}

/// Input seen by the event tap. Times are in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Key {
        stroke: KeyStroke,
        class: KeyClass,
        t_ns: u64,
    },
    LeftShift {
        down: bool,
        t_ns: u64,
    },
    OtherModifier {
        t_ns: u64,
    },
    MouseDown {
        t_ns: u64,
    },
    /// A button that may paste, move the cursor or change the place: any but the left one, or
    /// the left one in the menu bar. It follows the `MouseDown` of that button.
    MouseEdit {
        t_ns: u64,
    },
    /// The left button went up after it was dragged.
    Dragged {
        t_ns: u64,
    },
    FocusChanged,
    Interrupted,
}

/// How far the remembered line can be trusted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EditState {
    /// The last event was a character, Space or Backspace.
    Typed,
    /// A mouse click in a terminal: usable only to locate a selection.
    Suspect,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppKind {
    #[default]
    Ordinary,
    Terminal,
    Browser,
    /// Built on web technology: what Accessibility reports is often empty.
    WebBased,
    /// Editors where Cmd+C with no selection copies the whole line.
    LineCopyEditor,
}

/// Copy of the remembered line at the moment of the trigger.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LineSnapshot {
    pub state: EditState,
    pub keys: Vec<KeyStroke>,
    /// Index in `keys` of the first key after the last boundary; 0 if there is none.
    pub boundary: usize,
    /// Terminals only: keys were typed after a click and may not be in the order of `keys`.
    pub cursor_unsure: bool,
    /// Everything on the current input line was typed since a plain Enter or Ctrl+C, so
    /// `keys` is the whole line and reaches its end. Trusted in terminals only.
    pub known_from_start: bool,
    /// The user has been in another application since the line was last known.
    pub switched_away: bool,
}

impl fmt::Debug for LineSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LineSnapshot")
            .field("state", &self.state)
            .field("keys", &Hidden(self.keys.len()))
            .field("boundary", &self.boundary)
            .field("cursor_unsure", &self.cursor_unsure)
            .field("known_from_start", &self.known_from_start)
            .field("switched_away", &self.switched_away)
            .finish()
    }
}

/// Answer to "is there a selection?".
#[derive(Clone, PartialEq, Eq)]
pub enum Probe {
    NotAsked,
    Text(String),
    Empty,
    Unavailable,
}

impl fmt::Debug for Probe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAsked => f.write_str("NotAsked"),
            Self::Text(text) => f
                .debug_tuple("Text")
                .field(&Hidden(text.chars().count()))
                .finish(),
            Self::Empty => f.write_str("Empty"),
            Self::Unavailable => f.write_str("Unavailable"),
        }
    }
}

/// What Cmd+C gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Copied {
    /// `Empty`: no text was copied. `Unavailable`: the clipboard may not be used, or what was
    /// copied is not text or is too long.
    pub probe: Probe,
    /// Set by editors of the VS Code family only: whether the copy was made with nothing
    /// selected (they then copy the whole line).
    pub from_empty_selection: Option<bool>,
    /// Why `probe` is `Empty` although something may have been copied.
    pub miss: Option<CopyMiss>,
}

/// Content of a copy that does not count as selected text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyMiss {
    /// Passwords and other content marked as not to be reused.
    Concealed,
    /// A file or spreadsheet cells.
    NotText,
}

/// How a paste ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pasted {
    Done,
    /// The shortcut was sent, but the application did not ask for the text.
    NotFetched,
    /// The clipboard could not be saved or written; no shortcut was sent.
    NoClipboard,
    /// The shortcut was not to be sent any more; nothing was changed.
    Cancelled,
}

/// What is on screen at the cursor, as far as the application tells. The default means
/// that it tells nothing.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AtCursor {
    /// Some text is selected.
    pub selected: bool,
    /// The text just before the cursor or the selection.
    pub before: Option<String>,
    /// The text just after them; read only where nothing has to be erased.
    pub after: Option<String>,
    /// A missing text does not mean that the application reports none: the request ran out of
    /// time, or the application is one that changes typed text by itself.
    pub unsure: bool,
}

impl fmt::Debug for AtCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let length = |text: &Option<String>| text.as_ref().map(|t| Hidden(t.chars().count()));
        f.debug_struct("AtCursor")
            .field("selected", &self.selected)
            .field("before", &length(&self.before))
            .field("after", &length(&self.after))
            .field("unsure", &self.unsure)
            .finish()
    }
}

/// Result of converting a selection.
#[derive(Clone, PartialEq, Eq)]
pub struct Converted {
    pub text: String,
    pub from: LayoutId,
    pub to: LayoutId,
}

impl fmt::Debug for Converted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Converted")
            .field("text", &Hidden(self.text.chars().count()))
            .field("from", &self.from)
            .field("to", &self.to)
            .finish()
    }
}

/// One character to post.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OutChar {
    pub ch: char,
    /// Physical key of the character in the target layout; `None` if the layout has no key for it.
    pub code: Option<u16>,
    pub mods: Mods,
}

/// Nothing of the character or of its key.
impl fmt::Debug for OutChar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutChar").finish_non_exhaustive()
    }
}

/// Keyboard shortcut posted by the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chord {
    Copy,
    Paste,
    /// Ctrl+E.
    LineEnd,
    /// The Left arrow.
    Left,
}

/// What to do on a trigger.
#[derive(Clone, PartialEq, Eq)]
pub enum Plan {
    Nothing,
    /// Change nothing and give a short system sound.
    Refuse,
    TypeOver {
        erase: usize,
        out: Vec<OutChar>,
        to: LayoutId,
    },
    Paste {
        text: String,
        to: LayoutId,
    },
}

impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nothing => f.write_str("Nothing"),
            Self::Refuse => f.write_str("Refuse"),
            Self::TypeOver { erase, out, to } => f
                .debug_struct("TypeOver")
                .field("erase", erase)
                .field("out", &Hidden(out.len()))
                .field("to", to)
                .finish(),
            Self::Paste { text, to } => f
                .debug_struct("Paste")
                .field("text", &Hidden(text.chars().count()))
                .field("to", to)
                .finish(),
        }
    }
}

/// Whether the application may watch and change the input of every application.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Access {
    Granted,
    /// Allowed to control some applications only, which is not enough for the event taps.
    Limited,
    #[default]
    Missing,
    /// The system reports full access, but the event taps could not be created.
    TapFailed,
}

impl Access {
    /// `any`: trusted for at least one application. `all`: trusted for all of them, or
    /// `None` on systems without that distinction (before macOS 27.3).
    pub fn of(any: bool, all: Option<bool>) -> Self {
        match (any, all) {
            (_, Some(true)) | (true, None) => Self::Granted,
            (true, Some(false)) => Self::Limited,
            (false, _) => Self::Missing,
        }
    }

    /// A tap that cannot be created means the access is not really there.
    pub fn with_tap(self, failed: bool) -> Self {
        match self {
            Self::Granted if failed => Self::TapFailed,
            other => other,
        }
    }
}

/// State shown in the settings panel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub access: Access,
    pub secure_input: bool,
    /// Names of the two layouts in use.
    pub pair: Option<(String, String)>,
    /// Names of the enabled layouts outside the pair: words typed in them are not converted.
    pub ignored: Vec<String>,
    pub login_item: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_access_to_all_applications_is_granted() {
        assert_eq!(Access::of(true, Some(true)), Access::Granted);
        assert_eq!(Access::of(true, Some(false)), Access::Limited);
        assert_eq!(Access::of(false, Some(false)), Access::Missing);
        // Before macOS 27.3 there is one answer only.
        assert_eq!(Access::of(true, None), Access::Granted);
        assert_eq!(Access::of(false, None), Access::Missing);
    }

    #[test]
    fn a_failed_tap_withdraws_granted_only() {
        assert_eq!(Access::Granted.with_tap(true), Access::TapFailed);
        assert_eq!(Access::Granted.with_tap(false), Access::Granted);
        assert_eq!(Access::Limited.with_tap(true), Access::Limited);
        assert_eq!(Access::Missing.with_tap(true), Access::Missing);
    }

    const SECRET: &str = "Zq7secret";

    /// Both `Debug` forms, which must give neither the text nor its letters as characters.
    fn shown(value: &impl fmt::Debug) -> String {
        let shown = format!("{value:?}\n{value:#?}");
        assert!(!shown.contains(SECRET), "text in Debug output");
        assert!(!shown.contains("'Z'"), "a character in Debug output");
        shown
    }

    fn key() -> KeyStroke {
        KeyStroke {
            code: 4242,
            mods: Mods::default(),
            layout: LayoutId(1),
        }
    }

    #[test]
    fn debug_of_a_key_stroke_hides_the_key() {
        assert!(!shown(&key()).contains("4242"));
        let event = InputEvent::Key {
            stroke: key(),
            class: KeyClass::Character,
            t_ns: 0,
        };
        assert!(!shown(&event).contains("4242"));
    }

    #[test]
    fn debug_of_a_line_snapshot_hides_the_keys() {
        let line = LineSnapshot {
            keys: vec![key(); 3],
            ..LineSnapshot::default()
        };
        let shown = shown(&line);
        assert!(!shown.contains("4242"));
        assert!(shown.contains("keys: <3 hidden>"));
    }

    #[test]
    fn debug_of_selected_and_copied_text_gives_its_length_only() {
        let probe = Probe::Text(SECRET.to_owned());
        assert!(shown(&probe).contains("<9 hidden>"));
        let copied = Copied {
            probe,
            from_empty_selection: None,
            miss: None,
        };
        assert!(shown(&copied).contains("<9 hidden>"));
    }

    #[test]
    fn debug_of_the_text_at_the_cursor_gives_its_length_only() {
        let at = AtCursor {
            before: Some(SECRET.to_owned()),
            after: Some(SECRET.to_owned()),
            ..AtCursor::default()
        };
        assert!(shown(&at).contains("<9 hidden>"));
    }

    #[test]
    fn debug_of_converted_and_planned_text_gives_its_length_only() {
        let converted = Converted {
            text: SECRET.to_owned(),
            from: LayoutId(1),
            to: LayoutId(2),
        };
        assert!(shown(&converted).contains("<9 hidden>"));
        let out = OutChar {
            ch: 'Z',
            code: Some(4242),
            mods: Mods::default(),
        };
        assert!(!shown(&out).contains("4242"));
        let typed = Plan::TypeOver {
            erase: 1,
            out: vec![out; 9],
            to: LayoutId(2),
        };
        assert!(shown(&typed).contains("<9 hidden>"));
        let pasted = Plan::Paste {
            text: SECRET.to_owned(),
            to: LayoutId(2),
        };
        assert!(shown(&pasted).contains("<9 hidden>"));
    }
}
