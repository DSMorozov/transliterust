//! Context to plan: what to erase, type or paste (slices S9 and S10).
//!
//! [`plan`] is the last word; the selection goes through [`selected_text`],
//! [`replace_selection`] and, for the turn back, [`turn_back`].

use crate::core::layout_map::{LayoutMap, LayoutPair};
use crate::core::types::{
    AppKind, AtCursor, Copied, KeyStroke, LayoutId, LineSnapshot, OutChar, Plan, Probe, SPACE_CODE,
};

/// Longest result that is typed rather than pasted, in characters.
const TYPE_LIMIT: usize = 100;
/// Longest text that a second trigger turns back: it is erased with one Backspace per character.
pub const TURN_BACK_LIMIT: usize = 2000;
/// Typed over a selection, these make code editors wrap it instead of replacing it.
const WRAPPING: [char; 7] = ['(', '[', '{', '<', '"', '\'', '`'];

/// Decides what a trigger does with the last word. With a selection, or one that could not be
/// read, nothing is changed here.
pub fn plan(line: &LineSnapshot, _app: AppKind, selection: Probe, pair: &LayoutPair) -> Plan {
    match selection {
        Probe::NotAsked | Probe::Empty => last_word(line, pair),
        Probe::Text(_) | Probe::Unavailable => Plan::Nothing,
    }
}

/// What is really selected, from the copy made with Cmd+C. `answered_empty`: Accessibility had
/// said that nothing is selected.
///
/// Code editors copy the whole line when nothing is selected. Their own note about it decides
/// where there is one; without it a single line ending in a line break counts as "nothing
/// selected", in the listed editors and in unlisted native applications that contradict
/// Accessibility.
pub fn selected_text(copied: Copied, app: AppKind, answered_empty: bool) -> Probe {
    let Probe::Text(text) = copied.probe else {
        return copied.probe;
    };
    let whole_line = text
        .strip_suffix('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .is_some_and(|line| !line.contains(['\n', '\r']));
    let line_copy = app == AppKind::LineCopyEditor || (app == AppKind::Ordinary && answered_empty);
    match copied.from_empty_selection {
        Some(true) => Probe::Empty,
        None if whole_line && line_copy => Probe::Empty,
        _ => Probe::Text(text),
    }
}

/// The terminal rule, the one place to change after further measurements: in which terminals
/// a selection found in the typed line is replaced. Everywhere else it gives the sound.
///
/// Ghostty: measured that a drag selection does not move the cursor. Terminal.app: reading a
/// mouse selection and the cursor position afterwards are not measured.
pub fn terminal_replaces(bundle_id: &str) -> bool {
    bundle_id == "com.mitchellh.ghostty"
}

/// The integrated terminal of an editor of the VS Code family cannot be told from the editor by
/// the application. Its copies carry no editor note and its input is described as a terminal.
/// A selection there is visual only: pasting would insert at the cursor, so it is refused.
/// Not measured: if the description differs, the text is pasted at the cursor.
pub fn is_editor_terminal(app: AppKind, note: Option<bool>, focus_label: Option<&str>) -> bool {
    app == AppKind::LineCopyEditor
        && note.is_none()
        && focus_label.is_some_and(|label| label.starts_with("Terminal"))
}

/// Text to put in place of a selection (or to insert), typed or pasted.
pub fn insert(text: String, app: AppKind, to: &LayoutMap) -> Plan {
    // A typed line break could send a message, a typed bracket wraps the selection, and a
    // page that is not editable takes typed letters as shortcuts.
    let paste =
        app == AppKind::Browser || text.chars().count() > TYPE_LIMIT || !can_be_typed(&text);
    if paste {
        Plan::Paste { text, to: to.id }
    } else {
        Plan::TypeOver {
            erase: 0,
            out: typed_chars(&text, to),
            to: to.id,
        }
    }
}

/// One line without anything that typing would treat differently from pasting.
pub fn can_be_typed(text: &str) -> bool {
    !text
        .chars()
        .any(|c| c.is_control() || WRAPPING.contains(&c))
}

/// The characters of `text` with the keys that `to` has for them.
pub fn typed_chars(text: &str, to: &LayoutMap) -> Vec<OutChar> {
    let keys = to.keys_by_char();
    text.chars()
        .map(|ch| {
            let key = keys.get(&ch);
            OutChar {
                ch,
                code: key.map(|&(code, _)| code),
                mods: key.map(|&(_, mods)| mods).unwrap_or_default(),
            }
        })
        .collect()
}

/// A terminal selection is visual only: it can be replaced only if it stands exactly once in
/// the line being typed. Returns the end of the line from the selection on, before and after.
pub fn terminal_tail(
    line: &LineSnapshot,
    selected: &str,
    converted: &str,
    pair: &LayoutPair,
) -> Option<(String, String)> {
    if line.cursor_unsure || selected.is_empty() {
        return None;
    }
    let typed: Vec<char> = line
        .keys
        .iter()
        .map(|key| {
            pair.render(std::slice::from_ref(key), key.layout)
                .chars()
                .next()
        })
        .collect::<Option<_>>()?;
    let wanted: Vec<char> = selected.chars().collect();
    let mut found = typed
        .windows(wanted.len())
        .enumerate()
        .filter(|(_, window)| *window == wanted.as_slice());
    let (start, _) = found.next()?;
    if found.next().is_some() {
        return None;
    }
    let rest: String = typed[start + wanted.len()..].iter().collect();
    let old = typed[start..].iter().collect();
    Some((old, format!("{converted}{rest}")))
}

/// Number of Backspaces that erase `text`; `None` if that cannot be told (characters that
/// join with their neighbours) or if it is too long.
pub fn backspaces(text: &str) -> Option<usize> {
    let joins = |c: char| {
        matches!(u32::from(c),
            0x0300..=0x036F | 0x0483..=0x0489 | 0x0590..=0x1FFF | 0x200B..=0x200F
            | 0x20D0..=0x20FF | 0x302A..=0x309A | 0xA66F..=0xABFF | 0xFE00..=0xFE2F
            | 0x1F1E6..=0x1F1FF | 0x1F3FB..=0x1F3FF | 0xE0000..=0xE01EF)
    };
    if text.chars().any(joins) {
        return None;
    }
    // A carriage return with its line feed is erased as one.
    let count = text.chars().count() - text.matches("\r\n").count();
    (count <= TURN_BACK_LIMIT).then_some(count)
}

/// Whether the replaced text `new` may be erased, given what stands at the cursor. Returns the
/// number of Backspaces.
pub fn turn_back(new: &str, app: AppKind, at: &AtCursor) -> Option<usize> {
    let count = backspaces(new)?;
    if !reads_screen(app) {
        return Some(count);
    }
    if at.selected {
        return None;
    }
    match at.before.as_deref().filter(|text| !text.is_empty()) {
        Some(before) => comparable(before)
            .ends_with(&comparable(new))
            .then_some(count),
        None if app == AppKind::Ordinary && new.ends_with(char::is_whitespace) => None,
        None if at.unsure && new.contains(char::is_whitespace) => None,
        None => Some(count),
    }
}

/// Whether `word`, remembered for a field that was left, stands right before the cursor as a
/// word of its own. Nothing but a positive match counts.
pub fn recalls(word: &str, at: &AtCursor) -> bool {
    if at.selected || word.is_empty() {
        return false;
    }
    let Some(before) = at.before.as_deref() else {
        return false;
    };
    let word = comparable(word);
    comparable(before).strip_suffix(&word).is_some_and(|rest| {
        word.starts_with(char::is_whitespace)
            || rest.chars().next_back().is_none_or(char::is_whitespace)
    })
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
        // Text is corrected when a word is finished, so an unchecked word with a space
        // after it is not safe to erase in a native application, in a browser that corrects
        // text, or after a request that ran out of time. Other browsers and web-based
        // applications often report nothing at all.
        None if at.selected
            || ((app == AppKind::Ordinary || at.unsure)
                && word.last().is_some_and(|k| k.code == SPACE_CODE)) =>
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
            ..LineSnapshot::default()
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
            unsure: false,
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
                ..LineSnapshot::default()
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
    fn without_an_answer_a_finished_word_is_not_erased() {
        for app in [AppKind::Browser, AppKind::WebBased] {
            let mut unknown = at(None, false);
            unknown.unsure = true;
            assert_eq!(checked(&[5, 4, SPACE_CODE], app, &unknown), None, "{app:?}");
            // A word without a space after it cannot have been corrected yet.
            assert_eq!(checked(&[5, 4], app, &unknown), Some(2));
            assert_eq!(turn_back("a b", app, &unknown), None);
            assert_eq!(turn_back("ab", app, &unknown), Some(2));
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
            ..LineSnapshot::default()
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
    fn the_last_word_is_not_touched_when_there_is_a_selection() {
        let line = line(&[5], EN);
        assert_eq!(run(&line, Probe::Text("x".into())), Plan::Nothing);
        assert_eq!(run(&line, Probe::Unavailable), Plan::Nothing);
        assert_ne!(run(&line, Probe::Empty), Plan::Nothing);
    }

    fn copied(text: &str, note: Option<bool>) -> Copied {
        Copied {
            probe: Probe::Text(text.into()),
            from_empty_selection: note,
        }
    }

    #[test]
    fn a_copied_whole_line_is_not_a_selection_in_code_editors() {
        use AppKind::{Browser, LineCopyEditor, Ordinary, WebBased};
        let is = |text: &str, note, app, empty| {
            selected_text(copied(text, note), app, empty) != Probe::Empty
        };
        assert!(!is("let a = 1;\n", None, LineCopyEditor, true));
        assert!(!is("let a = 1;\r\n", None, LineCopyEditor, false));
        assert!(!is("\n", None, LineCopyEditor, true));
        assert!(is("ghbdtn", None, LineCopyEditor, true));
        assert!(is("a\nb\n", None, LineCopyEditor, true));
        // The note of the editor decides, whatever the text looks like.
        assert!(is("ghbdtn\n", Some(false), LineCopyEditor, true));
        assert!(!is("a\nb\n", Some(true), LineCopyEditor, true));
        // A whole line selected elsewhere is a selection.
        assert!(is("ghbdtn\n", None, Browser, true));
        assert!(is("ghbdtn\n", None, WebBased, true));
        assert!(is("ghbdtn\n", None, Ordinary, false));
        assert!(!is("ghbdtn\n", None, Ordinary, true));
    }

    #[test]
    fn long_multi_line_and_bracketed_results_are_pasted() {
        let pair = pair();
        let typed = |text: &str, app| {
            matches!(
                insert(text.into(), app, &pair.second),
                Plan::TypeOver { erase: 0, .. }
            )
        };
        assert!(typed("привет мир", AppKind::Ordinary));
        assert!(typed(&"п".repeat(TYPE_LIMIT), AppKind::LineCopyEditor));
        assert!(!typed(&"п".repeat(TYPE_LIMIT + 1), AppKind::Ordinary));
        for text in [
            "a\nb", "a\tb", "a\r", "(a)", "[a", "{a", "<a", "\"a", "'a", "`a",
        ] {
            assert!(!typed(text, AppKind::Ordinary), "{text:?}");
        }
        assert!(!typed("привет", AppKind::Browser));
        // Keys of the target layout where it has them.
        let out = typed_chars("п🙂", &pair.second);
        assert_eq!((out[0].code, out[1].code), (Some(5), None));
    }

    #[test]
    fn a_terminal_selection_must_stand_exactly_once_in_the_typed_line() {
        let pair = pair();
        // "gh gh n"
        let mut typed = line(&[5, 4, SPACE_CODE, 5, 4, SPACE_CODE, 45], EN);
        let tail =
            |typed: &LineSnapshot, selected: &str| terminal_tail(typed, selected, "X", &pair);
        assert_eq!(tail(&typed, "h n"), Some(("h n".into(), "X".into())));
        assert_eq!(tail(&typed, " gh "), Some((" gh n".into(), "Xn".into())));
        assert_eq!(tail(&typed, "gh"), None, "twice");
        assert_eq!(tail(&typed, "zz"), None, "not typed");
        assert_eq!(tail(&typed, ""), None);
        typed.cursor_unsure = true;
        assert_eq!(tail(&typed, "h n"), None);
    }

    #[test]
    fn only_ghostty_replaces_a_terminal_selection() {
        assert!(terminal_replaces("com.mitchellh.ghostty"));
        assert!(!terminal_replaces("com.apple.Terminal"));
        let editor = AppKind::LineCopyEditor;
        let label = Some("Terminal 1, zsh");
        assert!(is_editor_terminal(editor, None, label));
        assert!(!is_editor_terminal(editor, Some(false), label));
        assert!(!is_editor_terminal(editor, None, Some("notes.md")));
        assert!(!is_editor_terminal(editor, None, None));
        assert!(!is_editor_terminal(AppKind::Ordinary, None, label));
    }

    #[test]
    fn replaced_text_is_turned_back_only_when_it_can_be_counted() {
        assert_eq!(backspaces("привет\r\nмир\n🙂"), Some(12));
        for joined in ["e\u{301}", "👍🏽", "👨\u{200d}👩", "❤\u{fe0f}", "🇶🇦"] {
            assert_eq!(backspaces(joined), None, "{joined}");
        }
        assert_eq!(backspaces(&"a".repeat(TURN_BACK_LIMIT + 1)), None);

        let app = AppKind::Ordinary;
        assert_eq!(turn_back("a\nb", app, &at(Some("x a\nb"), false)), Some(3));
        assert_eq!(turn_back("ab", app, &at(Some("a b"), false)), None);
        assert_eq!(turn_back("ab", app, &at(Some("ab"), true)), None);
        assert_eq!(turn_back("ab", app, &at(None, false)), Some(2));
        assert_eq!(turn_back("ab ", app, &at(None, false)), None);
        assert_eq!(
            turn_back("ab ", AppKind::Terminal, &at(Some("$"), false)),
            Some(3)
        );
    }

    #[test]
    fn a_word_is_recalled_only_when_it_stands_before_the_cursor() {
        for before in ["gh", "x gh", "x\nGh"] {
            assert!(recalls("gh", &at(Some(before), false)), "{before:?}");
        }
        for before in ["", "g", "gh ", "laugh", "(gh", "gh."] {
            assert!(!recalls("gh", &at(Some(before), false)), "{before:?}");
        }
        assert!(recalls("“a ", &at(Some("b \"a\u{a0}"), false)));
        assert!(!recalls("gh", &at(None, false)));
        assert!(!recalls("gh", &at(Some("gh"), true)));
        assert!(!recalls("", &at(Some("gh"), false)));
    }
}
