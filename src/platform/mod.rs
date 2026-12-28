//! Interfaces between the core and the operating system.

use std::time::Duration;

use crate::core::layout_map::LayoutPair;
use crate::core::settings::Settings;
use crate::core::types::{Chord, LayoutId, OutChar, Probe, Status};

#[cfg(target_os = "macos")]
pub mod macos;

pub trait LayoutProvider {
    fn pair(&self) -> Option<LayoutPair>;
    fn current(&self) -> LayoutId;
    fn select(&self, id: LayoutId);
}

pub trait Injector {
    fn type_over(&self, erase: usize, out: &[OutChar]);
    fn chord(&self, chord: Chord);
}

pub trait SelectionReader {
    fn read(&self, limit: Duration) -> Probe;
}

pub trait Clipboard {
    fn copy_selection(&self, injector: &dyn Injector) -> Probe;
    fn paste(&self, text: &str, injector: &dyn Injector) -> bool;
}

pub trait SettingsStore {
    fn load(&self) -> Settings;
    fn save(&self, settings: &Settings);
}

/// What the settings panel can ask of the application (implemented in slice S9).
pub trait AppControl {
    fn status(&self) -> Status;
    fn apply(&self, settings: Settings);
    fn set_login_item(&self, on: bool) -> Result<(), String>;
    fn open_accessibility_settings(&self);
    fn quit(&self);
}
