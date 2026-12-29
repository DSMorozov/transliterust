//! Which letters stand on the two key caps of the menu bar icon.

use crate::core::layout_map::{LayoutMap, LayoutPair};
use crate::core::types::{LayoutId, Mods};

/// The key that types Z in Latin layouts.
const Z_KEY: u16 = 6;

/// Capital letters of the front cap and of the one behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub front: char,
    pub back: char,
}

/// Without a pair that shows two letters on the key.
impl Default for Caps {
    fn default() -> Self {
        Self {
            front: 'Z',
            back: 'Я',
        }
    }
}

fn letter(map: &LayoutMap) -> Option<char> {
    let ch = map.char_for(Z_KEY, Mods::default())?;
    ch.is_alphabetic().then(|| ch.to_uppercase().next())?
}

/// The letter of the layout `current` in front. For a layout outside the pair, or an unknown
/// one, the Latin letter is in front, or that of the first layout if neither is Latin.
pub fn caps(pair: Option<&LayoutPair>, current: LayoutId) -> Caps {
    let Some(pair) = pair else {
        return Caps::default();
    };
    let (Some(first), Some(second)) = (letter(&pair.first), letter(&pair.second)) else {
        return Caps::default();
    };
    let swapped = if current == pair.first.id {
        false
    } else if current == pair.second.id {
        true
    } else {
        second.is_ascii() && !first.is_ascii()
    };
    let (front, back) = if swapped {
        (second, first)
    } else {
        (first, second)
    };
    Caps { front, back }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EN: LayoutId = LayoutId(1);
    const RU: LayoutId = LayoutId(2);

    fn map(id: LayoutId, key: char) -> LayoutMap {
        let mut map = LayoutMap::new(id, "id", "name");
        map.insert(Z_KEY, Mods::default(), key);
        map
    }

    #[test]
    fn the_letter_of_the_active_layout_is_in_front() {
        let pair = LayoutPair {
            first: map(EN, 'z'),
            second: map(RU, 'я'),
        };
        let reversed = LayoutPair {
            first: pair.second.clone(),
            second: pair.first.clone(),
        };
        let latin = Caps::default();
        let cyrillic = Caps {
            front: 'Я',
            back: 'Z',
        };
        for pair in [&pair, &reversed] {
            assert_eq!(caps(Some(pair), EN), latin);
            assert_eq!(caps(Some(pair), RU), cyrillic);
            // Outside the pair, and unknown.
            assert_eq!(caps(Some(pair), LayoutId(3)), latin);
            assert_eq!(caps(Some(pair), LayoutId(0)), latin);
        }
        assert_eq!(caps(None, RU), latin);
    }

    #[test]
    fn letters_come_from_the_pair() {
        let pair = LayoutPair {
            first: map(EN, 'y'),
            second: map(RU, 'н'),
        };
        assert_eq!(
            caps(Some(&pair), RU),
            Caps {
                front: 'Н',
                back: 'Y'
            }
        );
        // A key without a letter: the default.
        let pair = LayoutPair {
            first: map(EN, '/'),
            second: map(RU, 'я'),
        };
        assert_eq!(caps(Some(&pair), RU), Caps::default());
    }
}
