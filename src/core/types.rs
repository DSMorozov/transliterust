//! Types shared by the core and the platform layer.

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

/// One physical key press as typed by the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyStroke {
    pub code: u16,
    pub mods: Mods,
    pub layout: LayoutId,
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
    /// What the key did on screen is unknown and the word may go on: cursor keys, dead keys,
    /// key repeat, Fn combinations, text that is not what the key gives in the layout.
    /// Nothing is remembered again until a Space, a click or another reset.
    Unseen,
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
    /// Editors where Cmd+C with no selection copies the whole line.
    LineCopyEditor,
}

/// Copy of the remembered line at the moment of the trigger.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineSnapshot {
    pub state: EditState,
    pub keys: Vec<KeyStroke>,
    /// Index in `keys` of the first key after the last boundary; 0 if there is none.
    pub boundary: usize,
}

/// Answer to "is there a selection?".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    NotAsked,
    Text(String),
    Empty,
    Unavailable,
}

/// What is on screen at the cursor, as far as the application tells. The default means
/// that it tells nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AtCursor {
    /// Some text is selected.
    pub selected: bool,
    /// The text just before the cursor or the selection.
    pub before: Option<String>,
}

/// Result of converting a selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Converted {
    pub text: String,
    pub from: LayoutId,
    pub to: LayoutId,
}

/// One character to post.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutChar {
    pub ch: char,
    /// Physical key of the character in the target layout; `None` if the layout has no key for it.
    pub code: Option<u16>,
    pub mods: Mods,
}

/// Keyboard shortcut posted by the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chord {
    Copy,
    Paste,
}

/// What to do on a trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// State shown in the settings panel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub accessibility: bool,
    pub secure_input: bool,
    /// The event taps are in place.
    pub running: bool,
    /// Names of the two layouts in use.
    pub pair: Option<(String, String)>,
    pub login_item: bool,
}
