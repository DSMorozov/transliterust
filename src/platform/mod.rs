//! Interfaces between the core and the operating system.

use std::time::Duration;

use crate::core::layout_map::LayoutPair;
use crate::core::settings::Settings;
use crate::core::types::{
    AtCursor, Chord, Copied, FieldId, KeyStroke, LayoutId, OutChar, Pasted, Probe, Status,
};

#[cfg(target_os = "macos")]
pub mod macos;

pub trait LayoutProvider {
    fn pair(&self) -> Option<LayoutPair>;
    fn current(&self) -> LayoutId;
    fn select(&self, id: LayoutId);

    /// Asked for every key: implementations should answer without copying the tables.
    fn in_pair(&self, id: LayoutId) -> bool {
        self.pair().is_some_and(|pair| pair.get(id).is_some())
    }

    /// The other layout of the pair; `None` if `id` is not in it.
    fn other(&self, id: LayoutId) -> Option<LayoutId> {
        self.pair()?.other(id).map(|map| map.id)
    }

    /// What the key gives in its layout; `None` for a dead key or a layout outside the
    /// pair. Asked for every key, like `in_pair`.
    fn char_for(&self, stroke: &KeyStroke) -> Option<char> {
        self.pair()?
            .get(stroke.layout)?
            .char_for(stroke.code, stroke.mods)
    }
}

pub trait Injector {
    fn type_over(&self, erase: usize, out: &[OutChar]);
    /// False if the shortcut was not sent: the operation may no longer change anything.
    fn chord(&self, chord: Chord) -> bool;
}

pub trait SelectionReader {
    fn read(&self, limit: Duration) -> Probe;

    /// The focused element if it is positively a text area of a web interface that can be
    /// edited and is not a terminal. `None` if it is not, or if that cannot be read.
    fn text_area(&self, _limit: Duration) -> Option<FieldId> {
        None
    }

    /// Whether text can be put into the focused element; `None` if that cannot be told.
    fn editable(&self, _limit: Duration) -> Option<bool> {
        None
    }
}

pub trait ScreenReader {
    /// Reads at most `units` UTF-16 units before the cursor.
    fn at_cursor(&self, units: usize, limit: Duration) -> AtCursor;

    /// Like `at_cursor`, with the text after the cursor as well.
    fn around_cursor(&self, units: usize, limit: Duration) -> AtCursor {
        self.at_cursor(units, limit)
    }

    /// The focused input field; `None` if it cannot be identified in time.
    fn field(&self, _limit: Duration) -> Option<FieldId> {
        None
    }

    /// Whether the focused element is a password field; `None` if that cannot be read.
    /// Reads no text.
    fn password_field(&self, _limit: Duration) -> Option<bool> {
        None
    }

    /// The text that the focused terminal shows. May be up to half a second old.
    fn screen_text(&self, _limit: Duration) -> Option<String> {
        None
    }
}

pub trait Clipboard {
    fn copy_selection(&self, injector: &dyn Injector) -> Copied;
    fn paste(&self, text: &str, injector: &dyn Injector) -> Pasted;

    /// Rises with every change of the clipboard.
    fn change_count(&self) -> isize {
        0
    }

    /// The text on the clipboard, without sending a shortcut. `Empty` with a `miss` if it is
    /// not to be used.
    fn read_text(&self) -> Copied {
        Copied {
            probe: Probe::Unavailable,
            from_empty_selection: None,
            miss: None,
        }
    }

    /// Stops waiting for a late paste and puts the user's clipboard back.
    fn end_paste_wait(&self) {}

    /// Carries on a late copy or paste for a moment; true while something is still awaited.
    /// `user_acted`: the user has since clicked or used a shortcut, so a change of the
    /// clipboard may be the user's own.
    fn follow_up(&self, _user_acted: bool) -> bool {
        false
    }
}

/// A short system sound: the selection cannot be replaced.
pub trait Alert {
    fn beep(&self);
}

pub trait SettingsStore {
    fn load(&self) -> Settings;
    fn save(&self, settings: &Settings);
}

/// What the settings panel can ask of the application.
pub trait AppControl {
    fn status(&self) -> Status;
    fn apply(&self, settings: Settings);
    fn set_login_item(&self, on: bool) -> Result<(), String>;
    fn open_accessibility_settings(&self);
    fn quit(&self);
}
