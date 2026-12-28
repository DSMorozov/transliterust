//! Key to character tables of the layouts in use (filled by S4, queried by S3).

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
}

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
