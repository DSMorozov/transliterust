//! Word and selection conversion (slice S3).
//!
//! The conversion takes the source and the target layout as input and must not assume
//! particular languages. Choosing the direction belongs to `LayoutPair::convert_text`.

use std::collections::HashMap;

use crate::core::layout_map::{LayoutMap, LayoutPair};
use crate::core::types::{Converted, KeyStroke, LayoutId, Mods};

/// Converts text typed in layout `from` into layout `to`: each character is replaced by
/// what the same key gives in `to`.
///
/// Works word by word: a word without a letter that `from` can type is left alone. Characters
/// that `from` cannot type, keys without a character in `to`, and all whitespace are kept.
pub fn convert(text: &str, from: &LayoutMap, to: &LayoutMap) -> String {
    let keys = from.keys_by_char();
    text.split_inclusive(char::is_whitespace)
        .flat_map(|word| {
            let typed_in_from = word
                .chars()
                .any(|c| c.is_alphabetic() && keys.contains_key(&c));
            word.chars().map({
                let keys = &keys;
                move |c| {
                    if typed_in_from && !c.is_whitespace() {
                        same_key(c, keys, to)
                    } else {
                        c
                    }
                }
            })
        })
        .collect()
}

fn same_key(c: char, from: &HashMap<char, (u16, Mods)>, to: &LayoutMap) -> char {
    from.get(&c)
        .and_then(|&(code, mods)| to.char_for(code, mods))
        .unwrap_or(c)
}

impl LayoutPair {
    /// Characters the same keys, with the same modifiers, produce in layout `to`.
    ///
    /// A key without a character in `to` keeps the one it was typed with, so that the result
    /// stays as long as the input. Empty if `to` is not in the pair.
    pub fn render(&self, keys: &[KeyStroke], to: LayoutId) -> String {
        let Some(target) = self.get(to) else {
            return String::new();
        };
        keys.iter()
            .filter_map(|key| char_of(target, key).or_else(|| char_of(self.get(key.layout)?, key)))
            .collect()
    }

    /// Chooses the direction and converts; `None` if there is nothing to convert.
    ///
    /// The source is the layout with more letters that only it can type (for layouts of two
    /// scripts: the script with more letters). On a tie the source is `current`.
    pub fn convert_text(&self, text: &str, current: LayoutId) -> Option<Converted> {
        let first = self.first.keys_by_char();
        let second = self.second.keys_by_char();
        let only = |a: &HashMap<char, (u16, Mods)>, b: &HashMap<char, (u16, Mods)>| {
            text.chars()
                .filter(|c| c.is_alphabetic() && a.contains_key(c) && !b.contains_key(c))
                .count()
        };
        let source = match only(&first, &second).cmp(&only(&second, &first)) {
            std::cmp::Ordering::Greater => self.first.id,
            std::cmp::Ordering::Less => self.second.id,
            std::cmp::Ordering::Equal => current,
        };
        let from = self.get(source)?;
        let to = self.other(source)?;
        let converted = convert(text, from, to);
        (converted != text).then_some(Converted {
            text: converted,
            from: from.id,
            to: to.id,
        })
    }
}

/// Tables have no Caps+Option layer, so Caps is ignored if the exact combination is absent.
fn char_of(map: &LayoutMap, key: &KeyStroke) -> Option<char> {
    map.char_for(key.code, key.mods).or_else(|| {
        let without_caps = Mods {
            caps: false,
            ..key.mods
        };
        map.char_for(key.code, without_caps)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::layout_map::fixtures::{ABC, RUSSIAN, abc, pair, russian};

    const PLAIN: Mods = Mods {
        shift: false,
        caps: false,
        option: false,
    };
    const SHIFT: Mods = Mods {
        shift: true,
        ..PLAIN
    };
    const CAPS: Mods = Mods {
        caps: true,
        ..PLAIN
    };

    fn to_russian(text: &str) -> String {
        convert(text, &abc(), &russian())
    }

    fn to_abc(text: &str) -> String {
        convert(text, &russian(), &abc())
    }

    /// Strokes of `text` as typed in ABC, all with `mods`.
    fn strokes(text: &str, mods: Mods) -> Vec<KeyStroke> {
        let keys = abc().keys_by_char();
        text.chars()
            .map(|c| KeyStroke {
                code: keys[&c].0,
                mods,
                layout: ABC,
            })
            .collect()
    }

    #[test]
    fn words_typed_in_the_wrong_layout() {
        assert_eq!(to_russian("ghbdtn"), "привет");
        assert_eq!(to_russian("Ghbdtn"), "Привет");
        assert_eq!(to_russian("GHBDTN"), "ПРИВЕТ");
        assert_eq!(to_russian("[kt,"), "хлеб");
        assert_eq!(to_russian("ghbdtn&"), "привет.");
        assert_eq!(to_russian("\\krf"), "ёлка");
        assert_eq!(to_abc("руддщ"), "hello");
        assert_eq!(to_abc("Ёлка"), "|krf");
    }

    #[test]
    fn mixed_text_digits_emoji_and_line_breaks_are_kept() {
        assert_eq!(to_russian("ghbdtn мир"), "привет мир");
        assert_eq!(to_abc("hello, руддщ"), "hello, hello");
        assert_eq!(to_russian("123, 4.5 !?"), "123, 4.5 !?");
        assert_eq!(to_russian("ghbdtn 🙂 ₽"), "привет 🙂 ₽");
        assert_eq!(to_russian("ghbdtn\n\tvbh\r\n"), "привет\n\tмир\r\n");
        // `№` cannot be typed in ABC; a character that needs Option is not converted.
        assert_eq!(to_russian("yjvth№5"), "номер№5");
        assert_eq!(to_abc("руддщ@"), "hello@");
    }

    #[test]
    fn main_keys_win_over_keypad_keys() {
        // In Russian `,` is Shift+6 on the main block and also the keypad decimal key.
        assert_eq!(to_abc("а,"), "f^");
        assert_eq!(to_russian("f."), "аю");
    }

    #[test]
    fn every_key_of_the_plain_and_shift_layers_round_trips() {
        let (abc, russian) = (abc(), russian());
        let mut checked = 0;
        for code in (0..65).filter(|&c| c != 49) {
            for mods in [PLAIN, SHIFT] {
                let (Some(latin), Some(cyrillic)) =
                    (abc.char_for(code, mods), russian.char_for(code, mods))
                else {
                    continue;
                };
                let word = format!("f{latin}");
                let converted = format!("а{cyrillic}");
                assert_eq!(convert(&word, &abc, &russian), converted, "key {code}");
                assert_eq!(convert(&converted, &russian, &abc), word, "key {code}");
                checked += 1;
            }
        }
        assert!(checked >= 94, "only {checked} keys checked");
    }

    #[test]
    fn direction_follows_the_majority_and_then_the_current_layout() {
        let pair = pair();
        let result = |text: &str, current| pair.convert_text(text, current);

        let converted = result("ghbdtn мир", RUSSIAN).unwrap();
        assert_eq!(converted.text, "привет мир");
        assert_eq!((converted.from, converted.to), (ABC, RUSSIAN));

        let converted = result("руддщ ok", ABC).unwrap();
        assert_eq!(converted.text, "hello ok");
        assert_eq!((converted.from, converted.to), (RUSSIAN, ABC));

        // Two letters of each script.
        assert_eq!(result("ab ми", ABC).unwrap().text, "фи ми");
        assert_eq!(result("ab ми", RUSSIAN).unwrap().text, "ab vb");
    }

    #[test]
    fn nothing_to_convert() {
        let pair = pair();
        assert_eq!(pair.convert_text("", ABC), None);
        assert_eq!(pair.convert_text("123, 🙂\n", ABC), None);
        assert_eq!(
            pair.convert_text("ghbdtn", LayoutId(99)).unwrap().to,
            RUSSIAN
        );
        assert_eq!(pair.convert_text("ab ми", LayoutId(99)), None);
    }

    #[test]
    fn render_uses_the_same_keys_and_modifiers() {
        let pair = pair();
        assert_eq!(pair.render(&strokes("ghbdtn", PLAIN), RUSSIAN), "привет");
        assert_eq!(pair.render(&strokes("ghbdtn", SHIFT), RUSSIAN), "ПРИВЕТ");
        assert_eq!(pair.render(&strokes("ghbdtn", CAPS), RUSSIAN), "ПРИВЕТ");
        // Comma is a letter in Russian; the trailing space stays.
        assert_eq!(
            pair.render(&strokes("ghbdtn, ", PLAIN), RUSSIAN),
            "приветб "
        );
        assert_eq!(pair.render(&strokes("ghbdtn", PLAIN), ABC), "ghbdtn");
        assert_eq!(pair.render(&strokes("g", PLAIN), LayoutId(99)), "");
    }

    #[test]
    fn render_keeps_the_typed_character_if_the_target_has_none() {
        let pair = LayoutPair {
            first: abc(),
            second: LayoutMap::new(RUSSIAN, "layout.empty", "Empty"),
        };
        assert_eq!(pair.render(&strokes("ab", PLAIN), RUSSIAN), "ab");
    }
}
