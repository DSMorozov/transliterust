//! Settings kept in `NSUserDefaults` (slice S13).

use crate::core::settings::Settings;
use crate::platform::SettingsStore;

/// Stub until slice S13.
#[derive(Debug, Default)]
pub struct DefaultsStore {}

impl SettingsStore for DefaultsStore {
    fn load(&self) -> Settings {
        Settings::default()
    }

    fn save(&self, _settings: &Settings) {}
}
