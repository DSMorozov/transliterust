//! Context to plan: what to erase, type or paste (slices S9 and S10).

use crate::core::layout_map::LayoutPair;
use crate::core::types::{AppKind, KeyStroke, LayoutId, LineSnapshot, OutChar, Plan, Probe};

/// Key code of the space bar.
const SPACE_CODE: u16 = 49;

/// Decides what a trigger does. Selections are not handled yet (slice S10): with a selection,
/// or one that could not be read, nothing is changed.
pub fn plan(line: &LineSnapshot, _app: AppKind, selection: Probe, pair: &LayoutPair) -> Plan {
    match selection {
        Probe::NotAsked | Probe::Empty => last_word(line, pair),
        Probe::Text(_) | Probe::Unavailable => Plan::Nothing,
    }
}

/// Erases the last word and types the same keys in the other layout of the pair.
///
/// The target is the layout opposite to the one the word was typed in, so that a second
/// trigger turns it back. One remembered key is one character on screen: if any key cannot
/// be rendered, nothing is done, because erasing and typing would not match.
fn last_word(line: &LineSnapshot, pair: &LayoutPair) -> Plan {
    let word = line.last_word();
    let Some(typed_in) = word.iter().rev().find(|k| k.code != SPACE_CODE) else {
        return Plan::Nothing;
    };
    let Some(to) = pair.other(typed_in.layout).map(|map| map.id) else {
        return Plan::Nothing;
    };
    let out: Option<Vec<OutChar>> = word.iter().map(|key| out_char(pair, key, to)).collect();
    out.map_or(Plan::Nothing, |out| Plan::TypeOver {
        erase: word.len(),
        out,
        to,
    })
}

fn out_char(pair: &LayoutPair, key: &KeyStroke, to: LayoutId) -> Option<OutChar> {
    let ch = pair.render(std::slice::from_ref(key), to).chars().next()?;
    Some(OutChar {
        ch,
        code: Some(key.code),
        mods: key.mods,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::layout_map::LayoutMap;
    use crate::core::types::{EditState, Mods};

    const EN: LayoutId = LayoutId(1);
    const RU: LayoutId = LayoutId(2);
    /// Key codes of "ghbdtn" and the space bar.
    const KEYS: [(u16, char, char); 7] = [
        (5, 'g', 'п'),
        (4, 'h', 'р'),
        (11, 'b', 'и'),
        (2, 'd', 'в'),
        (17, 't', 'е'),
        (45, 'n', 'т'),
        (SPACE_CODE, ' ', ' '),
    ];

    fn pair() -> LayoutPair {
        let mut first = LayoutMap::new(EN, "en", "English");
        let mut second = LayoutMap::new(RU, "ru", "Russian");
        for (code, latin, cyrillic) in KEYS {
            first.insert(code, Mods::default(), latin);
            second.insert(code, Mods::default(), cyrillic);
        }
        LayoutPair { first, second }
    }

    fn line(codes: &[u16], layout: LayoutId) -> LineSnapshot {
        LineSnapshot {
            state: EditState::Typed,
            keys: codes
                .iter()
                .map(|&code| KeyStroke {
                    code,
                    mods: Mods::default(),
                    layout,
                })
                .collect(),
            boundary: 0,
        }
    }

    fn typed(plan: Plan) -> (usize, String, LayoutId) {
        match plan {
            Plan::TypeOver { erase, out, to } => (erase, out.iter().map(|c| c.ch).collect(), to),
            other => panic!("expected TypeOver, got {other:?}"),
        }
    }

    fn run(line: &LineSnapshot, probe: Probe) -> Plan {
        plan(line, AppKind::Ordinary, probe, &pair())
    }

    #[test]
    fn last_word_in_either_direction_with_trailing_spaces() {
        let codes = [5, SPACE_CODE, 5, 4, 11, 2, 17, 45, SPACE_CODE];
        let en = typed(run(&line(&codes, EN), Probe::NotAsked));
        assert_eq!(en, (7, "привет ".into(), RU));
        let ru = typed(run(&line(&codes, RU), Probe::NotAsked));
        assert_eq!(ru, (7, "ghbdtn ".into(), EN));
    }

    #[test]
    fn nothing_to_do() {
        for codes in [&[][..], &[SPACE_CODE]] {
            assert_eq!(run(&line(codes, EN), Probe::NotAsked), Plan::Nothing);
        }
        // A layout outside the pair, and a key that neither layout can render.
        let outside = line(&[5], LayoutId(9));
        assert_eq!(run(&outside, Probe::NotAsked), Plan::Nothing);
        assert_eq!(run(&line(&[5, 99], EN), Probe::NotAsked), Plan::Nothing);
    }

    #[test]
    fn a_selection_is_left_alone_until_it_is_supported() {
        let line = line(&[5], EN);
        assert_eq!(run(&line, Probe::Text("x".into())), Plan::Nothing);
        assert_eq!(run(&line, Probe::Unavailable), Plan::Nothing);
        assert_ne!(run(&line, Probe::Empty), Plan::Nothing);
    }
}
