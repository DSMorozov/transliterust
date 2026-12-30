//! Settings kept in `NSUserDefaults`.
//!
//! `enabled` and `doublePressGapMs` are written by the panel. `layoutPair`, `excludedApps`
//! and `persistOutcomeLog` are hidden keys that the user sets with `defaults write`; they
//! are only read, so saving never overwrites them.

use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSArray, NSNumber, NSString, NSUserDefaults, ns_string};

use crate::core::settings::Settings;
use crate::platform::SettingsStore;

#[derive(Debug)]
pub struct DefaultsStore {
    defaults: Retained<NSUserDefaults>,
}

impl Default for DefaultsStore {
    /// The preferences domain of the application (its bundle identifier).
    fn default() -> Self {
        Self {
            defaults: NSUserDefaults::standardUserDefaults(),
        }
    }
}

impl DefaultsStore {
    /// A separate preferences domain, used by tests. `None` if the system refuses the name.
    pub fn with_suite(name: &str) -> Option<Self> {
        NSUserDefaults::initWithSuiteName(NSUserDefaults::alloc(), Some(&NSString::from_str(name)))
            .map(|defaults| Self { defaults })
    }

    fn value(&self, key: &NSString) -> Option<Retained<AnyObject>> {
        self.defaults.objectForKey(key)
    }

    fn number(&self, key: &NSString) -> Option<Retained<NSNumber>> {
        self.value(key)?.downcast::<NSNumber>().ok()
    }

    /// Strings of an array value; elements of other types are skipped.
    fn strings(&self, key: &NSString) -> Option<Vec<String>> {
        let array = self.value(key)?.downcast::<NSArray>().ok()?;
        Some(
            array
                .iter()
                .filter_map(|item| item.downcast::<NSString>().ok())
                .map(|s| s.to_string())
                .collect(),
        )
    }

    fn layout_pair(&self) -> Option<(String, String)> {
        let [first, second]: [String; 2] =
            self.strings(ns_string!("layoutPair"))?.try_into().ok()?;
        Some((first, second))
    }
}

impl SettingsStore for DefaultsStore {
    fn load(&self) -> Settings {
        let fallback = Settings::default();
        Settings {
            enabled: self
                .number(ns_string!("enabled"))
                .map_or(fallback.enabled, |n| n.boolValue()),
            gap_ms: self
                .number(ns_string!("doublePressGapMs"))
                .and_then(|n| u16::try_from(n.integerValue()).ok())
                .unwrap_or(fallback.gap_ms),
            layout_pair: self.layout_pair(),
            excluded_apps: self.strings(ns_string!("excludedApps")).unwrap_or_default(),
            persist_outcome_log: self
                .number(ns_string!("persistOutcomeLog"))
                .map_or(fallback.persist_outcome_log, |n| n.boolValue()),
        }
        .sanitized()
    }

    fn save(&self, settings: &Settings) {
        self.defaults
            .setBool_forKey(settings.enabled, ns_string!("enabled"));
        self.defaults
            .setInteger_forKey(settings.gap_ms as isize, ns_string!("doublePressGapMs"));
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// A preferences domain given as a file path, so nothing is created in
    /// `~/Library/Preferences`. Removed on drop.
    struct TestDomain(PathBuf);

    impl TestDomain {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            Self(std::env::temp_dir().join(format!(
                "tmp_transliterust_settings_{}_{n}",
                std::process::id()
            )))
        }

        fn name(&self) -> &str {
            self.0.to_str().expect("UTF-8 temporary path")
        }

        fn store(&self) -> DefaultsStore {
            DefaultsStore::with_suite(self.name()).expect("test domain")
        }
    }

    impl Drop for TestDomain {
        fn drop(&mut self) {
            let store = self.store();
            store
                .defaults
                .removePersistentDomainForName(&NSString::from_str(self.name()));
            store.defaults.synchronize();
            let _ = std::fs::remove_file(self.0.with_extension("plist"));
        }
    }

    fn set(store: &DefaultsStore, key: &str, value: &AnyObject) {
        // SAFETY: only property list values are passed.
        unsafe {
            store
                .defaults
                .setObject_forKey(Some(value), &NSString::from_str(key))
        };
    }

    fn strings(values: &[&str]) -> Retained<NSArray<NSString>> {
        let values: Vec<_> = values.iter().map(|v| NSString::from_str(v)).collect();
        NSArray::from_retained_slice(&values)
    }

    #[test]
    fn missing_keys_give_defaults() {
        let domain = TestDomain::new();
        assert_eq!(domain.store().load(), Settings::default());
    }

    #[test]
    fn saved_values_are_read_back_by_a_new_store() {
        let domain = TestDomain::new();
        let settings = Settings {
            enabled: false,
            gap_ms: 450,
            ..Settings::default()
        };
        domain.store().save(&settings);
        assert_eq!(domain.store().load(), settings);
    }

    #[test]
    fn hidden_keys_are_read_and_survive_a_save() {
        let domain = TestDomain::new();
        let store = domain.store();
        set(&store, "layoutPair", &strings(&["one", "two"]));
        set(&store, "excludedApps", &strings(&["com.example.app", ""]));
        store.save(&Settings::default());
        let loaded = domain.store().load();
        assert_eq!(loaded.layout_pair, Some(("one".into(), "two".into())));
        assert_eq!(loaded.excluded_apps, ["com.example.app"]);
    }

    #[test]
    fn the_outcome_log_is_persisted_only_when_the_hidden_key_says_so() {
        let domain = TestDomain::new();
        let store = domain.store();
        assert!(!store.load().persist_outcome_log);
        set(&store, "persistOutcomeLog", &strings(&["yes"]));
        assert!(!domain.store().load().persist_outcome_log);
        set(&store, "persistOutcomeLog", &NSNumber::new_bool(true));
        store.save(&Settings::default());
        assert!(domain.store().load().persist_outcome_log);
    }

    #[test]
    fn invalid_values_fall_back_to_defaults() {
        let domain = TestDomain::new();
        let store = domain.store();
        for gap in [-1, 0, 199, 501, 70_000] {
            set(&store, "doublePressGapMs", &NSNumber::new_isize(gap));
            assert_eq!(store.load().gap_ms, 300, "gap {gap}");
        }
        set(&store, "doublePressGapMs", &NSString::from_str("400"));
        set(&store, "enabled", &NSString::from_str("sometimes"));
        set(&store, "excludedApps", &NSString::from_str("not a list"));
        for pair in [&["one"][..], &["one", "two", "three"], &["one", "one"]] {
            set(&store, "layoutPair", &strings(pair));
            assert_eq!(store.load(), Settings::default(), "pair {pair:?}");
        }
    }
}
