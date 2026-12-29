//! Context to plan: what to erase, type or paste (slices S9 and S10).
//!
//! [`plan`] is the last word; the selection goes through [`selected_text`],
//! [`replace_selection`] and, for the turn back, [`turn_back`].

use std::time::Duration;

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

/// What the application and Accessibility say about a copy made with Cmd+C.
#[derive(Clone, Copy, Debug, Default)]
pub struct CopyFacts {
    /// An editor of the VS Code family: only its editor copies carry a note.
    pub vscode: bool,
    /// Measured to copy nothing when nothing is selected.
    pub copies_only_selections: bool,
    /// Accessibility reports a selected range, so the copy is that selection.
    pub selected: bool,
    /// VS Code family: the copy is one line, equals the selected text that Accessibility
    /// reported for a text area that is not the terminal.
    pub proven_input: bool,
}

/// Whether the text around the cursor shows that nothing is selected: a cursor without a range
/// in a field with visible text. Hidden input fields (web editors, canvas documents) report
/// nothing or only blanks, which proves nothing.
pub fn cursor_without_selection(at: &AtCursor) -> bool {
    let visible = |text: &Option<String>| {
        text.as_deref().is_some_and(|text| {
            text.chars()
                .any(|c| !c.is_whitespace() && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{feff}'))
        })
    };
    !at.selected && (visible(&at.before) || visible(&at.after))
}

/// What is really selected, from the copy made with Cmd+C. `Unavailable` asks for the sound.
///
/// Many editors copy the current line when nothing is selected, with or without its line break,
/// and where Cmd+C copies an object (a page element, an event, a shape) several lines come out.
/// Copied text is therefore a selection only with proof: the editor's note, a reported range,
/// or an application measured to copy nothing without a selection. In the VS Code family a copy
/// without the editor note may come from the terminal or another place where typing would not
/// replace it: it needs the proof of a text input.
pub fn selected_text(copied: Copied, facts: CopyFacts) -> Probe {
    let Probe::Text(text) = copied.probe else {
        return copied.probe;
    };
    match copied.from_empty_selection {
        Some(true) => return Probe::Empty,
        Some(false) => return Probe::Text(text),
        None => {}
    }
    if text.trim().is_empty() {
        return Probe::Empty;
    }
    if facts.vscode {
        return if facts.proven_input {
            Probe::Text(text)
        } else {
            Probe::Unavailable
        };
    }
    if !facts.selected && !facts.copies_only_selections {
        return Probe::Unavailable;
    }
    Probe::Text(text)
}

/// Whether the text has a line break inside it.
pub fn several_lines(text: &str) -> bool {
    text.trim_end_matches(['\n', '\r']).contains(['\n', '\r'])
}

/// Time a late paste is waited for in the same place, whatever the user does.
pub const PASTE_GRACE: Duration = Duration::from_secs(2);

/// Whether the wait for a late paste ends, and the user's clipboard comes back: at once in
/// another application or field, where our text must not arrive; otherwise at the first key or
/// click once `PASTE_GRACE` is over.
pub fn ends_paste_wait(age: Duration, moved: bool, acted: bool) -> bool {
    moved || (acted && age >= PASTE_GRACE)
}

/// How a selection is replaced in a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalRule {
    /// A click or double click may move the shell cursor away from the end of the line.
    pub clicks_move_cursor: bool,
    /// The screen after the selection must be the rest of the typed line, which rules out a
    /// selection in earlier output or in a full-screen program.
    pub screen_checked: bool,
    /// The screen text can be read, and shows Claude Code's input field.
    pub screen_text: bool,
}

/// The terminal rule, the one place to change after further measurements: in which terminals
/// a selection found in the typed line is replaced. Everywhere else it gives the sound.
///
/// Measured (artifacts/22-live-tests.md): in Terminal.app a mouse selection is readable and
/// drag, double click and single click leave the cursor at the end of the line. In Ghostty a
/// drag leaves it, a double or single click moves it.
pub fn terminal_replaces(bundle_id: &str) -> Option<TerminalRule> {
    match bundle_id {
        "com.apple.Terminal" => Some(TerminalRule {
            clicks_move_cursor: false,
            screen_checked: true,
            screen_text: false,
        }),
        "com.mitchellh.ghostty" => Some(TerminalRule {
            clicks_move_cursor: true,
            screen_checked: false,
            screen_text: true,
        }),
        _ => None,
    }
}

/// The text of the remembered keys; `None` if a key has no character in the pair.
pub fn typed_text(keys: &[KeyStroke], pair: &LayoutPair) -> Option<String> {
    keys.iter()
        .map(|key| {
            pair.render(std::slice::from_ref(key), key.layout)
                .chars()
                .next()
        })
        .collect()
}

/// Whether the input field on the screen ends with what was typed. Blanks at the end of a row
/// are not shown, so those at the end of the keys and at a break between rows are not compared.
pub fn field_ends_with(rows: &[String], typed: &str) -> bool {
    let typed: Vec<char> = comparable(typed.trim_end()).chars().collect();
    let mut left = typed.as_slice();
    if left.is_empty() {
        return false;
    }
    for (index, row) in rows.iter().enumerate().rev() {
        let row: Vec<char> = comparable(row.trim_end()).chars().collect();
        if left.len() <= row.len() {
            return row.ends_with(left);
        }
        // The rest is on the rows above; the space at the break was dropped.
        let Some(head) = left.strip_suffix(row.as_slice()).filter(|_| index > 0) else {
            return false;
        };
        let end = head
            .iter()
            .rposition(|&c| c != ' ')
            .map_or(0, |last| last + 1);
        left = &head[..end];
        if left.is_empty() {
            return true;
        }
    }
    false
}

/// Whether Backspaces from the cursor erase exactly the typed keys from `selected` on, in a
/// field that ends with them.
///
/// Keys typed with no click between them stand together right before the cursor, so this holds
/// for any number of rows. After a click followed by typing, only the text typed since the last
/// click is known to stand there. In one row it is enough that this text, without blanks at its
/// end, stands once in the field: that puts the cursor at the end. Across rows the screen does
/// not show how many blanks a break hides, so the selection itself must be in that text.
pub fn cursor_shows(line: &LineSnapshot, typed: &str, rows: &[String], selected: &str) -> bool {
    if line.cursor_adrift {
        return false;
    }
    if !line.cursor_unsure {
        return true;
    }
    let click = line.click_at.unwrap_or(0);
    if rows.len() > 1 {
        let start = typed.find(selected).map(|at| typed[..at].chars().count());
        return start.is_some_and(|start| start >= click);
    }
    let since: String = typed.chars().skip(click).collect();
    times_in_field(rows, since.trim_end()) == 1
}

/// Whether the single row of the field holds exactly the typed text, blanks at its end aside.
pub fn field_is(row: &str, typed: &str) -> bool {
    comparable(row.trim_end()) == comparable(typed.trim_end())
}

/// At how many places `selected` may stand in the input field, blanks at its end aside: those
/// at the end of a row are not on the screen, so a break between rows may hide any number of
/// them, or none inside a long word. Never less than the number of places in the real text.
pub fn times_in_field(rows: &[String], selected: &str) -> usize {
    /// Whether `text`, where `None` is a break, goes on with `wanted`.
    fn goes_on(text: &[Option<char>], wanted: &[char]) -> bool {
        let Some((&next, more)) = wanted.split_first() else {
            return true;
        };
        match text.split_first() {
            None => false,
            Some((&Some(c), rest)) => c == next && goes_on(rest, more),
            // One of the hidden blanks, or past the break.
            Some((None, rest)) => (next == ' ' && goes_on(text, more)) || goes_on(rest, wanted),
        }
    }

    let wanted: Vec<char> = comparable(selected.trim_end()).chars().collect();
    let Some(blanks) = wanted.iter().position(|&c| c != ' ') else {
        return 0;
    };
    let (before, from) = wanted.split_at(blanks);
    let mut text = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            text.push(None);
        }
        text.extend(comparable(row).chars().map(Some));
    }
    // A place is told by where the first character that is not a blank stands. The blanks
    // before it are there, or may be hidden in a break.
    let room = |end: usize| {
        let mut blanks = 0;
        for token in text[..end].iter().rev() {
            match token {
                Some(' ') => blanks += 1,
                Some(_) => break,
                None => return usize::MAX,
            }
        }
        blanks
    };
    (0..text.len())
        .filter(|&at| {
            text[at] == Some(from[0]) && goes_on(&text[at..], from) && room(at) >= before.len()
        })
        .count()
}

/// Whether the text after the selection is what follows it in the typed line `tail`, and
/// nothing else. Blanks and line breaks (wrapping, empty rows) do not count.
pub fn ends_the_screen(tail: &str, selected: &str, after: Option<&str>) -> bool {
    let visible = |text: &str| -> String { text.split_whitespace().collect() };
    match (tail.strip_prefix(selected), after) {
        (Some(rest), Some(after)) => visible(rest) == visible(after),
        _ => false,
    }
}

/// Text to put in place of a selection (or to insert), typed or pasted.
pub fn insert(text: String, app: AppKind, to: &LayoutMap, can_type: bool) -> Plan {
    // A typed line break could send a message, a typed bracket wraps the selection, and a
    // place that is not editable takes typed letters as commands.
    let paste = !can_type
        || app == AppKind::Browser
        || text.chars().count() > TYPE_LIMIT
        || !can_be_typed(&text);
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

/// Times `selected` stands in the typed line.
pub fn occurrences(line: &LineSnapshot, selected: &str, pair: &LayoutPair) -> usize {
    let typed: String = line
        .keys
        .iter()
        .filter_map(|key| {
            pair.render(std::slice::from_ref(key), key.layout)
                .chars()
                .next()
        })
        .collect();
    let wanted = selected.chars().count();
    if wanted == 0 {
        return 0;
    }
    let typed: Vec<char> = typed.chars().collect();
    let selected: Vec<char> = selected.chars().collect();
    typed
        .windows(wanted)
        .filter(|window| *window == selected.as_slice())
        .count()
}

/// The keys of a line whose end `old` was replaced with `new`: the same physical keys, each in
/// the layout that shows the new character. `None` if that cannot be told.
pub fn retyped(
    keys: &[KeyStroke],
    old: &str,
    new: &str,
    pair: &LayoutPair,
) -> Option<Vec<KeyStroke>> {
    let count = old.chars().count();
    if new.chars().count() != count {
        return None;
    }
    let shows = |key: KeyStroke, ch: char| {
        pair.render(std::slice::from_ref(&key), key.layout)
            .chars()
            .eq([ch])
    };
    keys.get(keys.len().checked_sub(count)?..)?
        .iter()
        .zip(old.chars().zip(new.chars()))
        .map(|(&key, (was, is))| {
            if !shows(key, was) {
                return None;
            }
            [key.layout, pair.first.id, pair.second.id]
                .into_iter()
                .map(|layout| KeyStroke { layout, ..key })
                .find(|&candidate| shows(candidate, is))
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
    rule: TerminalRule,
) -> Option<(String, String)> {
    if (rule.clicks_move_cursor && line.cursor_unsure) || selected.is_empty() {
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
///
/// The count is exact where the text is seen before the cursor. Where it is not seen, or one
/// Backspace may remove an indentation step (`code_editor`), only one line that does not start
/// with a blank is erased.
pub fn turn_back(new: &str, app: AppKind, code_editor: bool, at: &AtCursor) -> Option<usize> {
    let count = backspaces(new)?;
    let one_line = !new.contains(['\n', '\r']) && !new.starts_with(char::is_whitespace);
    if !reads_screen(app) {
        return one_line.then_some(count);
    }
    if at.selected {
        return None;
    }
    match at.before.as_deref().filter(|text| !text.is_empty()) {
        Some(before) => (comparable(before).ends_with(&comparable(new))
            && (one_line || !code_editor))
            .then_some(count),
        // Web-based applications reshape pasted text; with nothing to see, nothing is erased.
        None if app == AppKind::WebBased || (at.unsure && new.contains(char::is_whitespace)) => {
            None
        }
        None => (one_line && !new.ends_with(char::is_whitespace)).then_some(count),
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
    use crate::core::typed_line::TypedLine;
    use crate::core::types::{EditState, InputEvent, KeyClass, Mods};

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
            after: None,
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
            assert_eq!(turn_back("a b", app, false, &unknown), None);
            let expected = (app == AppKind::Browser).then_some(2);
            assert_eq!(turn_back("ab", app, false, &unknown), expected);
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
            miss: None,
        }
    }

    #[test]
    fn copied_text_needs_proof_of_a_selection() {
        let unknown = CopyFacts::default();
        let vscode = CopyFacts {
            vscode: true,
            ..unknown
        };
        let measured = CopyFacts {
            copies_only_selections: true,
            ..unknown
        };
        let proven = CopyFacts {
            selected: true,
            ..unknown
        };
        let is = |text: &str, note, facts| selected_text(copied(text, note), facts);
        let text = |t: &str| Probe::Text(t.into());
        for line in ["gh", "gh gh\n", "gh gh\r\n", "gh\ngh", "gh\r\nhg\r\n"] {
            assert_eq!(is(line, None, unknown), Probe::Unavailable, "{line:?}");
            assert_eq!(is(line, None, measured), text(line));
            assert_eq!(is(line, None, proven), text(line));
        }
        assert_eq!(is("\n", None, unknown), Probe::Empty);
        // VS Code: only an editor copy, which says so itself.
        assert_eq!(is("gh\n", Some(false), vscode), text("gh\n"));
        assert_eq!(is("a\nb\n", Some(true), vscode), Probe::Empty);
        assert_eq!(is("gh", None, vscode), Probe::Unavailable);
        assert_eq!(is("rm -rf x\nls", None, vscode), Probe::Unavailable);
        // An input of the interface, proven by the caller.
        let input = CopyFacts {
            proven_input: true,
            ..vscode
        };
        assert_eq!(is("gh", None, input), text("gh"));
        assert_eq!(is("gh", Some(true), input), Probe::Empty);
    }

    #[test]
    fn visible_text_on_either_side_of_a_cursor_proves_no_selection() {
        assert!(cursor_without_selection(&at(Some("ab "), false)));
        assert!(!cursor_without_selection(&at(Some("ab"), true)));
        for before in [None, Some(""), Some("        "), Some("\u{200b}")] {
            assert!(!cursor_without_selection(&at(before, false)), "{before:?}");
            // At the start of the text, or after blanks: the text behind the cursor tells.
            let mut behind = at(before, false);
            behind.after = Some("ab".into());
            assert!(cursor_without_selection(&behind), "{before:?}");
        }
    }

    #[test]
    fn a_late_paste_is_not_waited_for_elsewhere() {
        let soon = Duration::from_millis(100);
        assert!(ends_paste_wait(soon, true, false));
        assert!(!ends_paste_wait(soon, false, true));
        assert!(ends_paste_wait(PASTE_GRACE, false, true));
        assert!(!ends_paste_wait(PASTE_GRACE * 4, false, false));
    }

    #[test]
    fn long_multi_line_and_bracketed_results_are_pasted() {
        let pair = pair();
        let typed = |text: &str, app| {
            matches!(
                insert(text.into(), app, &pair.second, true),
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
        // Not known to be editable: pasted, never typed.
        assert!(matches!(
            insert("a".into(), AppKind::Ordinary, &pair.second, false),
            Plan::Paste { .. }
        ));
        // Keys of the target layout where it has them.
        let out = typed_chars("п🙂", &pair.second);
        assert_eq!((out[0].code, out[1].code), (Some(5), None));
    }

    #[test]
    fn a_terminal_selection_must_stand_exactly_once_in_the_typed_line() {
        let pair = pair();
        let ghostty = terminal_replaces("com.mitchellh.ghostty").unwrap();
        // "gh gh n"
        let mut typed = line(&[5, 4, SPACE_CODE, 5, 4, SPACE_CODE, 45], EN);
        let tail = |typed: &LineSnapshot, selected: &str| {
            terminal_tail(typed, selected, "X", &pair, ghostty)
        };
        assert_eq!(tail(&typed, "h n"), Some(("h n".into(), "X".into())));
        assert_eq!(tail(&typed, " gh "), Some((" gh n".into(), "Xn".into())));
        assert_eq!(tail(&typed, "gh"), None, "twice");
        assert_eq!(tail(&typed, "zz"), None, "not typed");
        assert_eq!(tail(&typed, ""), None);
        typed.cursor_unsure = true;
        assert_eq!(tail(&typed, "h n"), None);
        // Clicks do not move the cursor of Terminal.app.
        let terminal = terminal_replaces("com.apple.Terminal").unwrap();
        assert!(terminal_tail(&typed, "h n", "X", &pair, terminal).is_some());
    }

    #[test]
    fn two_terminals_replace_and_one_checks_the_screen() {
        assert!(terminal_replaces("com.apple.Terminal").is_some_and(|r| r.screen_checked));
        assert!(terminal_replaces("com.mitchellh.ghostty").is_some_and(|r| r.clicks_move_cursor));
        assert_eq!(terminal_replaces("com.googlecode.iterm2"), None);
        assert!(ends_the_screen("gh b", "gh", Some(" b\n\n")));
        assert!(ends_the_screen("gh", "gh", Some("")));
        assert!(!ends_the_screen("gh", "gh", Some("\n$ echo")));
        assert!(!ends_the_screen("gh b", "gh", Some("")));
        assert!(!ends_the_screen("gh", "gh", None));
    }

    #[test]
    fn replaced_text_is_turned_back_only_when_it_can_be_counted() {
        assert_eq!(backspaces("привет\r\nмир\n🙂"), Some(12));
        for joined in ["e\u{301}", "👍🏽", "👨\u{200d}👩", "❤\u{fe0f}", "🇶🇦"] {
            assert_eq!(backspaces(joined), None, "{joined}");
        }
        assert_eq!(backspaces(&"a".repeat(TURN_BACK_LIMIT + 1)), None);

        let app = AppKind::Ordinary;
        let back = |new: &str, app, code, before, selected| {
            turn_back(new, app, code, &at(before, selected))
        };
        assert_eq!(back("a\nb", app, false, Some("x a\nb"), false), Some(3));
        assert_eq!(back("ab", app, false, Some("a b"), false), None);
        assert_eq!(back("ab", app, false, Some("ab"), true), None);
        assert_eq!(back("ab", app, false, None, false), Some(2));
        assert_eq!(back("ab ", app, false, None, false), None);
        // Not seen: one line only, without leading blanks.
        for new in ["a\nb", "  ab"] {
            assert_eq!(back(new, app, false, None, false), None, "{new:?}");
            assert_eq!(
                back(new, AppKind::Browser, false, None, false),
                None,
                "{new:?}"
            );
        }
        assert_eq!(back("ab", AppKind::WebBased, false, None, false), None);
        // One Backspace may remove an indentation step in code editors.
        let indented = "a\n    b";
        let editor = AppKind::LineCopyEditor;
        assert_eq!(back(indented, editor, true, None, false), None);
        assert_eq!(back(indented, app, true, Some(indented), false), None);
        assert_eq!(back("a b", editor, true, None, false), Some(3));
        assert_eq!(
            back("ab ", AppKind::Terminal, false, Some("$"), false),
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

    #[test]
    fn a_break_between_rows_may_hide_blanks() {
        let rows = |rows: &[&str]| rows.iter().map(ToString::to_string).collect::<Vec<_>>();
        // "a  a a" wrapped after the second blank: "  a" stands twice.
        assert_eq!(times_in_field(&rows(&["a  a", "a"]), "  a"), 2);
        assert_eq!(times_in_field(&rows(&["a  a", "a"]), "a a"), 1);
        // A word broken in two, and a selection over a break.
        assert_eq!(times_in_field(&rows(&["x gh", "bdn y"]), "ghbdn"), 1);
        assert_eq!(times_in_field(&rows(&["one", "two"]), "one two"), 1);
        assert_eq!(times_in_field(&rows(&["one two"]), "  two"), 0);
        assert_eq!(times_in_field(&rows(&["one two"]), "two "), 1);
    }

    /// The rows that Claude Code shows for `text`: broken at a blank, which is dropped, or
    /// inside a word that is longer than a row. Blanks at the end of a row are kept here; they
    /// are not in the screen text.
    fn wrapped(text: &[char], width: usize) -> Vec<Vec<char>> {
        let mut rows = Vec::new();
        let mut rest = text;
        while rest.len() > width {
            match rest[..=width].iter().rposition(|&c| c == ' ') {
                Some(blank) if blank > 0 => {
                    rows.push(rest[..blank].to_vec());
                    rest = &rest[blank + 1..];
                }
                _ => {
                    rows.push(rest[..width].to_vec());
                    rest = &rest[width..];
                }
            }
        }
        rows.push(rest.to_vec());
        rows
    }

    /// Every short history of typing, erasing and clicking, over older text that was never
    /// seen or from a sent prompt on, shown in one row and wrapped: wherever a selection is
    /// accepted, with Ctrl+E or without, the Backspaces must do what the screen promises.
    #[test]
    fn no_accepted_history_erases_in_the_wrong_place() {
        explore(5);
    }

    #[test]
    #[ignore = "about a minute and a half; run after a change of the screen rules"]
    fn no_longer_accepted_history_erases_in_the_wrong_place() {
        explore(6);
    }

    fn explore(steps: usize) {
        const LETTERS: [(u16, char); 3] = [(0, 'a'), (1, 'b'), (SPACE_CODE, ' ')];
        const WIDTHS: [usize; 4] = [usize::MAX - 1, 3, 4, 6];

        #[derive(Clone)]
        struct World {
            line: TypedLine,
            field: Vec<char>,
            cursor: usize,
            /// A click that no key followed: Ctrl+E is needed.
            stirred: bool,
        }

        /// Right and wrong acceptances, in one row and in several.
        type Counts = [[usize; 2]; 2];

        fn key(code: u16, class: KeyClass) -> InputEvent {
            let stroke = KeyStroke {
                code,
                mods: Mods::default(),
                layout: LayoutId(1),
            };
            InputEvent::Key {
                stroke,
                class,
                t_ns: 0,
            }
        }

        /// The decision of the worker for a selection that the program copied.
        fn check(world: &World, pair: &LayoutPair, counts: &mut Counts) {
            let line = world.line.snapshot();
            if line.keys.is_empty() {
                return;
            }
            let typed = typed_text(&line.keys, pair).unwrap();
            let by_screen = !line.known_from_start || line.cursor_unsure;
            for width in WIDTHS {
                let real = wrapped(&world.field, width);
                let rows: Vec<String> = real
                    .iter()
                    .map(|row| row.iter().collect::<String>().trim_end().to_string())
                    .collect();
                if !field_ends_with(&rows, &typed) || (world.stirred && by_screen && rows.len() > 1)
                {
                    continue;
                }
                let mut selections: Vec<String> = real
                    .iter()
                    .flat_map(|row| {
                        (0..row.len()).flat_map(move |start| {
                            (start + 1..=row.len()).map(move |end| row[start..end].iter().collect())
                        })
                    })
                    .collect();
                selections.sort();
                selections.dedup();
                for selected in selections {
                    if times_in_field(&rows, &selected) != 1
                        || (by_screen
                            && !world.stirred
                            && !cursor_shows(&line, &typed, &rows, &selected))
                        || (by_screen
                            && world.stirred
                            && !(line.known_from_start && field_is(&rows[0], &typed)))
                    {
                        continue;
                    }
                    let converted = "X".repeat(selected.chars().count());
                    let rule = TerminalRule {
                        clicks_move_cursor: false,
                        screen_checked: false,
                        screen_text: true,
                    };
                    let Some((old, new)) = terminal_tail(&line, &selected, &converted, pair, rule)
                    else {
                        continue;
                    };
                    let shown: Vec<char> = selected.trim_end().chars().collect();
                    let Some(start) = world
                        .field
                        .windows(shown.len().max(1))
                        .position(|window| window == shown)
                    else {
                        continue;
                    };
                    let end = start + selected.chars().count();
                    let mut wanted = world.field.clone();
                    wanted.splice(start..end.min(wanted.len()), converted.chars());
                    let mut done = world.field.clone();
                    let cursor = if world.stirred {
                        done.len()
                    } else {
                        world.cursor
                    };
                    let from = cursor.saturating_sub(old.chars().count());
                    done.splice(from..cursor, new.chars());
                    // Blanks at the very end make no difference to what is read.
                    let read = |mut text: Vec<char>| {
                        while text.last() == Some(&' ') {
                            text.pop();
                        }
                        text
                    };
                    counts[usize::from(rows.len() > 1)][usize::from(read(done) != read(wanted))] +=
                        1;
                }
            }
        }

        fn walk(world: &World, steps: usize, pair: &LayoutPair, counts: &mut Counts) {
            check(world, pair, counts);
            if steps == 0 {
                return;
            }
            let app = AppKind::Terminal;
            for (code, ch) in LETTERS {
                let mut next = world.clone();
                let class = if code == SPACE_CODE {
                    KeyClass::Space
                } else {
                    KeyClass::Character
                };
                next.line.on_event(&key(code, class), app);
                next.field.insert(next.cursor, ch);
                next.cursor += 1;
                next.stirred = false;
                walk(&next, steps - 1, pair, counts);
            }
            if world.cursor > 0 {
                let mut next = world.clone();
                next.line.on_event(&key(51, KeyClass::Backspace), app);
                next.cursor -= 1;
                next.field.remove(next.cursor);
                next.stirred = false;
                walk(&next, steps - 1, pair, counts);
            }
            for place in 0..=world.field.len() {
                let mut next = world.clone();
                next.line.on_event(&InputEvent::MouseDown { t_ns: 0 }, app);
                next.cursor = place;
                next.stirred = true;
                walk(&next, steps - 1, pair, counts);
            }
        }

        let mut first = LayoutMap::new(LayoutId(1), "en", "English");
        let mut second = LayoutMap::new(LayoutId(2), "ru", "Russian");
        for (code, ch) in LETTERS {
            first.insert(code, Mods::default(), ch);
            second.insert(code, Mods::default(), ch);
        }
        let pair = LayoutPair { first, second };
        let mut counts = [[0, 0], [0, 0]];
        for older in ["", "a", "b", "ab", "a ", " a", "a  "] {
            for cursor in 0..=older.len() {
                let mut line = TypedLine::default();
                line.on_event(&InputEvent::FocusChanged, AppKind::Terminal);
                let world = World {
                    line,
                    field: older.chars().collect(),
                    cursor,
                    stirred: false,
                };
                walk(&world, steps, &pair, &mut counts);
            }
        }
        // A line known from its start: an empty prompt after Ctrl+C.
        let mut line = TypedLine::default();
        line.on_event(&key(8, KeyClass::NewLine), AppKind::Terminal);
        let world = World {
            line,
            field: Vec::new(),
            cursor: 0,
            stirred: false,
        };
        walk(&world, steps + 1, &pair, &mut counts);
        let [[one, one_wrong], [several, several_wrong]] = counts;
        println!("one row: {one} right, {one_wrong} wrong");
        println!("several rows: {several} right, {several_wrong} wrong");
        assert!(one > 1000 && several > 1000);
        assert_eq!((one_wrong, several_wrong), (0, 0));
    }
}
