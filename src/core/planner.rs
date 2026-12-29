//! Context to plan: what to erase, type or paste (slices S9 and S10).

use crate::core::layout_map::LayoutPair;
use crate::core::types::{
    AppKind, AtCursor, KeyStroke, LayoutId, LineSnapshot, OutChar, Plan, Probe, SPACE_CODE,
};

/// Decides what a trigger does. Selections are not handled yet (slice S10): with a selection,
/// or one that could not be read, nothing is changed.
pub fn plan(line: &LineSnapshot, _app: AppKind, selection: Probe, pair: &LayoutPair) -> Plan {
    match selection {
        Probe::NotAsked | Probe::Empty => last_word(line, pair),
        Probe::Text(_) | Probe::Unavailable => Plan::Nothing,
    }
}

/// Whether the text at the cursor is compared with the remembered word before erasing.
/// Terminals and code editors do not correct typed text, and what they report through
/// Accessibility is not the line being typed.
pub fn reads_screen(app: AppKind) -> bool {
    matches!(
        app,
        AppKind::Ordinary | AppKind::Browser | AppKind::WebBased
    )
}

/// Adjusts a plan of the last word to what the application reports at the cursor. The
/// application may have changed the typed text (correction, replacement) or added a selected
/// completion; when the number of characters to erase is in doubt, nothing is done.
pub fn check_screen(
    plan: Plan,
    line: &LineSnapshot,
    app: AppKind,
    at: &AtCursor,
    pair: &LayoutPair,
) -> Plan {
    if !reads_screen(app) {
        return plan;
    }
    let Plan::TypeOver { erase, out, to } = plan else {
        return plan;
    };
    let word = line.last_word();
    let extra = match at.before.as_deref().filter(|text| !text.is_empty()) {
        Some(before) => {
            let expected: String = word
                .iter()
                .map(|key| pair.render(std::slice::from_ref(key), key.layout))
                .collect();
            if !comparable(before).ends_with(&comparable(&expected)) {
                return Plan::Nothing;
            }
            match (at.selected, app) {
                (false, _) => 0,
                // The first Backspace removes only the completion of the address bar.
                (true, AppKind::Browser) => 1,
                (true, _) => return Plan::Nothing,
            }
        }
        // Text is corrected when a word is finished, so in a native application an
        // unchecked word with a space after it is not safe to erase. Browsers and
        // web-based applications often report nothing at all.
        None if at.selected
            || (app == AppKind::Ordinary && word.last().is_some_and(|k| k.code == SPACE_CODE)) =>
        {
            return Plan::Nothing;
        }
        None => 0,
    };
    Plan::TypeOver {
        erase: erase + extra,
        out,
        to,
    }
}

/// Removes the differences that do not change the number of characters: capitalisation,
/// no-break spaces of web pages, typographic quotes and a hyphen turned into a dash.
/// Substitutions that change the length (two hyphens to a dash, three dots to an ellipsis)
/// still do not match.
fn comparable(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{a0}' => ' ',
            '‘' | '’' | '‚' | '‛' | '‹' | '›' => '\'',
            '“' | '”' | '„' | '‟' | '«' | '»' => '"',
            '‐' | '‑' | '‒' | '–' | '—' | '−' => '-',
            other => other,
        })
        .collect::<String>()
        .to_lowercase()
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

    fn at(before: Option<&str>, selected: bool) -> AtCursor {
        AtCursor {
            selected,
            before: before.map(str::to_owned),
        }
    }

    fn checked(codes: &[u16], app: AppKind, at: &AtCursor) -> Option<usize> {
        let line = line(codes, EN);
        let planned = run(&line, Probe::NotAsked);
        match check_screen(planned, &line, app, at, &pair()) {
            Plan::TypeOver { erase, .. } => Some(erase),
            Plan::Nothing => None,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn text_changed_by_the_application_is_not_erased() {
        let codes = [5, 4, SPACE_CODE];
        {
            let app = AppKind::Ordinary;
            assert_eq!(checked(&codes, app, &at(Some("gh "), false)), Some(3));
            assert_eq!(checked(&codes, app, &at(Some("Gh\u{a0}"), false)), Some(3));
            assert_eq!(checked(&codes, app, &at(Some("ay!"), false)), None);
            assert_eq!(checked(&codes, app, &at(Some("h "), false)), None);
            // Nothing to compare with: only a word without a space after it is safe.
            for unknown in [at(None, false), at(Some(""), false)] {
                assert_eq!(checked(&codes, app, &unknown), None);
                assert_eq!(checked(&[5, 4], app, &unknown), Some(2));
            }
        }
    }

    #[test]
    fn typographic_quotes_and_dashes_of_the_same_length_match() {
        use crate::core::layout_map::fixtures;
        let pair = fixtures::pair();
        // The key of the Russian "э" (39) and N, J; then the hyphen key (27).
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        let plain = Mods::default();
        let checked = |keys: &[(u16, Mods)], before: &str| {
            let line = LineSnapshot {
                state: EditState::Typed,
                keys: keys
                    .iter()
                    .map(|&(code, mods)| KeyStroke {
                        code,
                        mods,
                        layout: fixtures::ABC,
                    })
                    .collect(),
                boundary: 0,
            };
            let planned = plan(&line, AppKind::Ordinary, Probe::NotAsked, &pair);
            let shown = at(Some(before), false);
            check_screen(planned, &line, AppKind::Ordinary, &shown, &pair) != Plan::Nothing
        };
        let word = [(39, plain), (45, plain), (38, plain)];
        assert!(checked(&word, "‘nj"));
        assert!(checked(&word, "’nj"));
        let quoted = [(39, shift), (45, plain), (38, plain)];
        for before in ["“nj", "”nj", "«nj", "„nj"] {
            assert!(checked(&quoted, before), "{before}");
        }
        assert!(checked(&[(27, plain)], "–"));
        assert!(!checked(&[(27, plain), (27, plain)], " —"));
        assert!(!checked(&[(47, plain), (47, plain), (47, plain)], "  …"));
    }

    #[test]
    fn browsers_and_web_based_applications_may_report_nothing() {
        let codes = [5, 4, SPACE_CODE];
        for app in [AppKind::Browser, AppKind::WebBased] {
            for unknown in [at(None, false), at(Some(""), false)] {
                assert_eq!(checked(&codes, app, &unknown), Some(3), "{app:?}");
            }
            assert_eq!(checked(&codes, app, &at(Some("ay!"), false)), None);
            assert_eq!(checked(&codes, app, &at(None, true)), None);
        }
    }

    #[test]
    fn a_completion_in_a_browser_takes_one_more_backspace() {
        let selected = at(Some("gh"), true);
        assert_eq!(checked(&[5, 4], AppKind::Browser, &selected), Some(3));
        assert_eq!(checked(&[5, 4], AppKind::Ordinary, &selected), None);
        assert_eq!(checked(&[5, 4], AppKind::Browser, &at(None, true)), None);
    }

    #[test]
    fn terminals_and_code_editors_are_not_compared() {
        for app in [AppKind::Terminal, AppKind::LineCopyEditor] {
            let shown = at(Some("$ "), false);
            assert_eq!(checked(&[5, SPACE_CODE], app, &shown), Some(2));
        }
    }

    #[test]
    fn real_layouts_caps_option_keypad_and_a_key_of_one_layout_only() {
        use crate::core::layout_map::fixtures;
        let russian = fixtures::RUSSIAN;
        let mut pair = fixtures::pair();
        let line_of = |code, mods| LineSnapshot {
            state: EditState::Typed,
            keys: vec![KeyStroke {
                code,
                mods,
                layout: fixtures::ABC,
            }],
            boundary: 0,
        };
        let caps = Mods {
            caps: true,
            ..Mods::default()
        };
        let option = Mods {
            option: true,
            ..Mods::default()
        };
        // Caps Lock, the Option layer and the keypad decimal key.
        for line in [
            line_of(5, caps),
            line_of(5, option),
            line_of(65, Mods::default()),
        ] {
            let expected = pair.render(&line.keys, russian);
            let planned = plan(&line, AppKind::Ordinary, Probe::NotAsked, &pair);
            assert_eq!(typed(planned), (1, expected, russian), "{line:?}");
        }
        let planned = plan(&line_of(5, caps), AppKind::Ordinary, Probe::NotAsked, &pair);
        assert_eq!(typed(planned).1, "П");
        // A key that only one layout has keeps the character it was typed with.
        pair.first.insert(200, Mods::default(), 'x');
        let line = line_of(200, Mods::default());
        let only = plan(&line, AppKind::Ordinary, Probe::NotAsked, &pair);
        assert_eq!(typed(only), (1, "x".into(), russian));
    }

    #[test]
    fn a_selection_is_left_alone_until_it_is_supported() {
        let line = line(&[5], EN);
        assert_eq!(run(&line, Probe::Text("x".into())), Plan::Nothing);
        assert_eq!(run(&line, Probe::Unavailable), Plan::Nothing);
        assert_ne!(run(&line, Probe::Empty), Plan::Nothing);
    }
}
