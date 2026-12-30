//! Setting values, defaults and limits.

pub const DEFAULT_GAP_MS: u16 = 300;
pub const MIN_GAP_MS: u16 = 200;
pub const MAX_GAP_MS: u16 = 500;
pub const GAP_STEP_MS: u16 = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    /// Longest pause between the two Shift taps.
    pub gap_ms: u16,
    /// System identifiers of the two layouts; `None` means automatic selection.
    pub layout_pair: Option<(String, String)>,
    /// Application identifiers where the hot key is ignored.
    pub excluded_apps: Vec<String>,
    /// Troubleshooting: the line about each hot key is kept by macOS on disk. Off, it is
    /// kept in memory only.
    pub persist_outcome_log: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            gap_ms: DEFAULT_GAP_MS,
            layout_pair: None,
            excluded_apps: Vec::new(),
            persist_outcome_log: false,
        }
    }
}

impl Settings {
    /// Replaces invalid values with the defaults.
    pub fn sanitized(mut self) -> Self {
        if !(MIN_GAP_MS..=MAX_GAP_MS).contains(&self.gap_ms) {
            self.gap_ms = DEFAULT_GAP_MS;
        }
        self.layout_pair = self
            .layout_pair
            .filter(|(a, b)| !a.is_empty() && !b.is_empty() && a != b);
        self.excluded_apps.retain(|id| !id.is_empty());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(a: &str, b: &str) -> Settings {
        Settings {
            layout_pair: Some((a.into(), b.into())),
            ..Settings::default()
        }
    }

    #[test]
    fn defaults() {
        let s = Settings::default();
        assert!(s.enabled);
        assert_eq!(s.gap_ms, 300);
        assert_eq!(s.layout_pair, None);
        assert!(s.excluded_apps.is_empty());
    }

    #[test]
    fn gap_limits() {
        for (given, expected) in [(199, 300), (200, 200), (500, 500), (501, 300)] {
            let s = Settings {
                gap_ms: given,
                ..Settings::default()
            };
            assert_eq!(s.sanitized().gap_ms, expected, "gap {given}");
        }
    }

    #[test]
    fn malformed_hidden_values_are_ignored() {
        assert_eq!(pair("", "b").sanitized().layout_pair, None);
        assert_eq!(pair("a", "").sanitized().layout_pair, None);
        assert_eq!(pair("a", "a").sanitized().layout_pair, None);
        assert!(pair("a", "b").sanitized().layout_pair.is_some());

        let s = Settings {
            excluded_apps: vec![String::new(), "x".into()],
            ..Settings::default()
        };
        assert_eq!(s.sanitized().excluded_apps, ["x"]);
    }
}
