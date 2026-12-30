//! Key to character tables of the layouts in use (filled from the system layouts, queried by the conversion).

use std::collections::HashMap;

use crate::core::types::{LayoutId, Mods};

/// Table of one installed layout.
#[derive(Clone, Debug)]
pub struct LayoutMap {
    pub id: LayoutId,
    /// System identifier, for example `com.apple.keylayout.ABC`.
    pub source_id: String,
    /// Name shown to the user.
    pub name: String,
    chars: HashMap<(u16, Mods), char>,
}

impl LayoutMap {
    pub fn new(id: LayoutId, source_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id,
            source_id: source_id.into(),
            name: name.into(),
            chars: HashMap::new(),
        }
    }

    pub fn insert(&mut self, code: u16, mods: Mods, ch: char) {
        self.chars.insert((code, mods), ch);
    }

    pub fn char_for(&self, code: u16, mods: Mods) -> Option<char> {
        self.chars.get(&(code, mods)).copied()
    }

    /// Reverse table of the plain and Shift layers: the key that types each character.
    ///
    /// If several keys give the same character, a key of the main block wins over a keypad
    /// or JIS key, then the plain layer over Shift, then the lower key code. Characters that
    /// need Option are left out: they are not what a wrong layout produces.
    pub fn keys_by_char(&self) -> HashMap<char, (u16, Mods)> {
        let rank = |code: u16, mods: Mods| (code >= FIRST_SECONDARY_KEY, mods.shift, code);
        let mut keys: HashMap<char, (u16, Mods)> = HashMap::new();
        for (&(code, mods), &ch) in &self.chars {
            if mods.caps || mods.option {
                continue;
            }
            let best = keys.entry(ch).or_insert((code, mods));
            if rank(code, mods) < rank(best.0, best.1) {
                *best = (code, mods);
            }
        }
        keys
    }
}

/// Key codes from the keypad decimal key (65) upwards are keypad and JIS keys.
const FIRST_SECONDARY_KEY: u16 = 65;

/// The two layouts between which text is converted. Any two layouts can form a pair.
#[derive(Clone, Debug)]
pub struct LayoutPair {
    pub first: LayoutMap,
    pub second: LayoutMap,
}

impl LayoutPair {
    pub fn get(&self, id: LayoutId) -> Option<&LayoutMap> {
        [&self.first, &self.second].into_iter().find(|m| m.id == id)
    }

    /// The layout of the pair that is not `id`; `None` if `id` is not in the pair.
    pub fn other(&self, id: LayoutId) -> Option<&LayoutMap> {
        if id == self.first.id {
            Some(&self.second)
        } else if id == self.second.id {
            Some(&self.first)
        } else {
            None
        }
    }
}

/// The real tables of this Mac's ABC and Russian layouts, stored in `tests/fixtures/`.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub const ABC: LayoutId = LayoutId(1);
    pub const RUSSIAN: LayoutId = LayoutId(2);

    pub fn abc() -> LayoutMap {
        parse(
            ABC,
            "com.apple.keylayout.ABC",
            "ABC",
            include_str!("../../tests/fixtures/abc.tsv"),
        )
    }

    pub fn russian() -> LayoutMap {
        parse(
            RUSSIAN,
            "com.apple.keylayout.Russian",
            "Russian",
            include_str!("../../tests/fixtures/russian.tsv"),
        )
    }

    pub fn pair() -> LayoutPair {
        LayoutPair {
            first: abc(),
            second: russian(),
        }
    }

    /// Lines are `key code<TAB>layer<TAB>code point in hex`; `#` starts a comment line.
    fn parse(id: LayoutId, source_id: &str, name: &str, table: &str) -> LayoutMap {
        let mut map = LayoutMap::new(id, source_id, name);
        for line in table.lines().filter(|l| !l.starts_with('#')) {
            let mut fields = line.split('\t');
            let code = fields.next().unwrap().parse().unwrap();
            let layer = fields.next().unwrap();
            let point = u32::from_str_radix(fields.next().unwrap(), 16).unwrap();
            let (shift, caps, option) = match layer {
                "plain" => (false, false, false),
                "shift" => (true, false, false),
                "caps" => (false, true, false),
                "caps_shift" => (true, true, false),
                "option" => (false, false, true),
                "option_shift" => (true, false, true),
                other => panic!("unknown layer {other}"),
            };
            let mods = Mods {
                shift,
                caps,
                option,
            };
            map.insert(code, mods, char::from_u32(point).unwrap());
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_is_a_value_of_any_two_layouts() {
        let mut first = LayoutMap::new(LayoutId(7), "layout.a", "A");
        first.insert(0, Mods::default(), 'a');
        let pair = LayoutPair {
            first,
            second: LayoutMap::new(LayoutId(9), "layout.b", "B"),
        };

        assert_eq!(pair.other(LayoutId(7)).map(|m| m.id), Some(LayoutId(9)));
        assert_eq!(pair.other(LayoutId(9)).map(|m| m.id), Some(LayoutId(7)));
        assert!(pair.other(LayoutId(1)).is_none());
        assert!(pair.get(LayoutId(1)).is_none());
        assert_eq!(
            pair.get(LayoutId(7))
                .and_then(|m| m.char_for(0, Mods::default())),
            Some('a')
        );
    }
}
