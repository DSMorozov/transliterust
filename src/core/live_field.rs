//! What one Backspace did to Claude Code's input field, told from the field before and after.
//!
//! The rows of the field are compared as one text. Where a row ends the screen does not say
//! what stood there: a blank that was dropped at the break (measured), or nothing, inside a
//! word longer than the row.

/// The field as one text; `None` is the break between two rows.
pub type Text = Vec<Option<char>>;

/// The rows of the field, each without the blanks at its end.
pub fn text(rows: &[String]) -> Text {
    let mut all = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            all.push(None);
        }
        all.extend(row.chars().map(Some));
    }
    all
}

/// Where the removed text stood: what is before and after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub prefix: Text,
    pub suffix: Text,
}

impl Slot {
    /// The field with `text_in_it` in this place.
    pub fn with(&self, text_in_it: &str) -> Text {
        let mut all = self.prefix.clone();
        all.extend(text_in_it.chars().map(Some));
        all.extend_from_slice(&self.suffix);
        all
    }

    /// Left arrow presses from the end of the text to the end of what stands in this place;
    /// `None` if a break may hide no blank and so cannot be counted.
    /// A break after a row filled to the `width` of the field may be inside a word, where it
    /// hides nothing: then they are not counted either.
    pub fn steps_back(&self, rows: &[String], width: usize) -> Option<usize> {
        let breaks = self.suffix.iter().filter(|c| c.is_none()).count();
        let before_them = rows.len().saturating_sub(breaks + 1)..rows.len().saturating_sub(1);
        // One short of the width: the program may keep the last column for the cursor.
        let full = rows[before_them]
            .iter()
            .any(|row| row.chars().count() + 1 >= width);
        (!full).then_some(self.suffix.len())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Removed {
    /// Exactly the copied text: the selection was live. No slot if it cannot be told which of
    /// its places it was.
    Selection(Option<Slot>),
    /// The copied text and the blank after it, which the copy does not show.
    SelectionAndBlank(Option<Slot>),
    /// Only the last character: the selection was not in the input field.
    LastCharacter(char),
    /// Nothing that shows.
    Nothing,
    /// Anything else, or it cannot be told.
    Other,
}

/// The places of `copied` in the rows of the field.
fn places(rows: &[String], copied: &str) -> Vec<Slot> {
    let mut found = Vec::new();
    let mut before = 0;
    let all = text(rows);
    for row in rows {
        for (at, _) in row.char_indices() {
            if !copied.is_empty() && row[at..].starts_with(copied) {
                let start = before + row[..at].chars().count();
                found.push(Slot {
                    prefix: all[..start].to_vec(),
                    suffix: all[start + copied.chars().count()..].to_vec(),
                });
            }
        }
        before += row.chars().count() + 1;
    }
    found
}

/// Whether `copied` stands in a row of the field, and how often.
pub fn count(rows: &[String], copied: &str) -> usize {
    places(rows, copied).len()
}

/// Whether two texts can be the same field: a break may stand for a blank or for nothing.
/// Blanks at the very end do not count, the screen does not show them.
fn same(a: &[Option<char>], b: &[Option<char>]) -> bool {
    fn trimmed(text: &[Option<char>]) -> &[Option<char>] {
        let end = text
            .iter()
            .rposition(|&c| c.is_some_and(|c| c != ' '))
            .map_or(0, |last| last + 1);
        &text[..end]
    }
    let (a, b) = (trimmed(a), trimmed(b));
    let width = b.len() + 1;
    let mut reached = vec![false; (a.len() + 1) * width];
    reached[0] = true;
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            if !reached[i * width + j] {
                continue;
            }
            let (x, y) = (a.get(i), b.get(j));
            let both = match (x, y) {
                (Some(Some(x)), Some(Some(y))) => x == y,
                (Some(None), Some(&y)) => y.is_none_or(|y| y == ' '),
                (Some(&x), Some(None)) => x.is_none_or(|x| x == ' '),
                _ => false,
            };
            if both {
                reached[(i + 1) * width + j + 1] = true;
            }
            if x == Some(&None) {
                reached[(i + 1) * width + j] = true;
            }
            if y == Some(&None) {
                reached[i * width + j + 1] = true;
            }
        }
    }
    reached[a.len() * width + b.len()]
}

/// What the field can look like after the Backspace, in each way that is recognised.
struct Outcomes {
    selection: Vec<(Text, Slot)>,
    and_blank: Vec<(Text, Slot)>,
    last: Option<(Text, char)>,
}

fn outcomes(before: &[String], copied: &str) -> Outcomes {
    let (mut selection, mut and_blank) = (Vec::new(), Vec::new());
    for place in places(before, copied) {
        selection.push((place.with(""), place.clone()));
        if matches!(place.suffix.first(), Some(&(None | Some(' ')))) {
            let slot = Slot {
                prefix: place.prefix,
                suffix: place.suffix[1..].to_vec(),
            };
            and_blank.push((slot.with(""), slot));
        }
    }
    // An empty last row is a line of its own: what Backspace removes there is no character.
    let last = before.last().and_then(|row| row.chars().last()).map(|c| {
        let mut all = text(before);
        all.pop();
        (all, c)
    });
    Outcomes {
        selection,
        and_blank,
        last,
    }
}

/// Every break taken for the blank that the program dropped there.
fn blanks(text: &[Option<char>]) -> Text {
    text.iter().map(|c| c.or(Some(' '))).collect()
}

/// Where `copied` stands, if it is all that the field shows: blanks aside, removing it leaves
/// nothing, and the program then shows whatever it shows in an empty input.
pub fn whole(rows: &[String], copied: &str) -> Option<Slot> {
    let mut found = places(rows, copied);
    let slot = (found.len() == 1).then(|| found.remove(0))?;
    let blank = |text: &Text| text.iter().all(|c| c.is_none_or(|c| c == ' '));
    (blank(&slot.prefix) && blank(&slot.suffix)).then_some(slot)
}

/// Whether, for this field and copy, a removal of the selection can be told from the removal of
/// one character or of nothing, and with the blank behind it from without. If not, no
/// Backspace may be sent.
pub fn tellable(before: &[String], copied: &str) -> bool {
    let all = outcomes(before, copied);
    let now = text(before);
    let visible = all.selection.iter().chain(&all.and_blank).all(|(kept, _)| {
        !same(kept, &now) && all.last.as_ref().is_none_or(|(last, _)| !same(kept, last))
    });
    let apart = all.selection.iter().all(|(without, _)| {
        all.and_blank
            .iter()
            .all(|(with, _)| !same(&blanks(without), &blanks(with)))
    });
    // A drag may take two blanks behind the word, which is not one of the known results.
    let two_blanks = places(before, copied)
        .iter()
        .any(|place| place.suffix.starts_with(&[Some(' '), Some(' ')]));
    visible && apart && !two_blanks
}

/// `before` and `after`: the rows of the field around one Backspace; `copied` is what the drag
/// copied.
pub fn removed(before: &[String], copied: &str, after: &[String]) -> Removed {
    if before == after {
        return if before.last().is_some_and(|row| !row.is_empty()) {
            Removed::Nothing
        } else {
            Removed::Other
        };
    }
    let all = outcomes(before, copied);
    let after = text(after);
    // Nothing else is in the input: whatever it shows now, unless one character went.
    if let Some(slot) = whole(before, copied) {
        return match all.last {
            Some((kept, c)) if same(&kept, &after) => Removed::LastCharacter(c),
            _ => Removed::Selection(Some(slot)),
        };
    }
    // A break is first taken for the blank that the program dropped there (measured), in
    // both fields; then only in the field before; then nothing is assumed.
    for (exact_before, exact_after) in [(true, true), (true, false), (false, false)] {
        let fits = |kept: &Text| {
            let kept = if exact_before {
                blanks(kept)
            } else {
                kept.clone()
            };
            if exact_after {
                same(&kept, &blanks(&after))
            } else {
                same(&kept, &after)
            }
        };
        let slots = |candidates: &[(Text, Slot)]| -> Vec<Slot> {
            candidates
                .iter()
                .filter(|(kept, _)| fits(kept))
                .map(|(_, slot)| slot.clone())
                .collect()
        };
        let only = |mut slots: Vec<Slot>| (slots.len() == 1).then(|| slots.remove(0));
        let selection = slots(&all.selection);
        let and_blank = slots(&all.and_blank);
        let last = all.last.as_ref().filter(|(kept, _)| fits(kept));
        match (selection.is_empty(), and_blank.is_empty(), last) {
            (false, true, None) => return Removed::Selection(only(selection)),
            (true, false, None) => return Removed::SelectionAndBlank(only(and_blank)),
            (true, true, Some(&(_, c))) => return Removed::LastCharacter(c),
            (true, true, None) => {}
            _ => return Removed::Other,
        }
    }
    Removed::Other
}

/// Whether the field ends with `marker` as something that is not part of `expected`.
pub fn shows_marker(rows: &[String], expected: &[Option<char>], marker: char) -> bool {
    rows.last().is_some_and(|row| row.ends_with(marker)) && !same(&text(rows), expected)
}

/// The rows of the field after `marker` was typed at its end: the number of blanks before it
/// that the screen does not show without it. `None` if the marker is not at the end, or the
/// rest is not `expected`.
pub fn hidden_blanks(rows: &[String], expected: &[Option<char>], marker: char) -> Option<usize> {
    let mut rows = rows.to_vec();
    // Alone on a later row: a blank before it may have been dropped at the break.
    if rows.len() > 1 && rows.last()?.chars().eq([marker]) {
        return None;
    }
    let last = rows.last_mut()?;
    let kept = last.strip_suffix(marker)?;
    let shown = kept.chars().rev().take_while(|&c| c == ' ').count();
    let written = expected
        .iter()
        .rev()
        .take_while(|&&c| c == Some(' '))
        .count();
    let end = kept.trim_end_matches(' ').len();
    last.truncate(end);
    let hidden = shown.checked_sub(written)?;
    same(&text(&rows), expected).then_some(hidden)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|row| row.to_string()).collect()
    }

    fn told(before: &[&str], copied: &str, after: &[&str]) -> (&'static str, Option<usize>) {
        let name = |slot: &Option<Slot>| slot.as_ref().map(|slot| slot.suffix.len());
        match removed(&rows(before), copied, &rows(after)) {
            Removed::Selection(slot) => ("selection", name(&slot)),
            Removed::SelectionAndBlank(slot) => ("and blank", name(&slot)),
            Removed::LastCharacter(_) => ("last", None),
            Removed::Nothing => ("nothing", None),
            Removed::Other => ("other", None),
        }
    }

    #[test]
    fn the_five_answers_on_one_row() {
        let before = &["alpha bravo charlie"];
        for (after, expected) in [
            ("alpha  charlie", ("selection", Some(8))),
            ("alpha charlie", ("and blank", Some(7))),
            ("alpha bravo charli", ("last", None)),
            ("alpha bravo charlie", ("nothing", None)),
            ("alpha bravo", ("other", None)),
            ("alpha brav charlie", ("other", None)),
        ] {
            assert_eq!(told(before, "bravo", &[after]), expected, "{after}");
        }
        // A blank before the word is in the copy; the end of the text shows no blank.
        assert_eq!(
            told(before, " bravo", &["alpha charlie"]),
            ("selection", Some(8))
        );
        assert_eq!(told(&["gh hb"], "hb", &["gh"]), ("selection", Some(0)));
        // Two places: the blanks tell them apart, or it cannot be told which it was.
        assert_eq!(told(&["hb x hb"], "hb", &["hb x"]), ("selection", Some(0)));
        assert_eq!(told(&["hbhbhb"], "hb", &["hbhb"]), ("selection", None));
    }

    #[test]
    fn a_wrapped_field_may_be_wrapped_anew() {
        let two = &["alpha bravo", "charlie delta"];
        for (after, expected) in [
            // Still two rows, or one: the break was a blank.
            (&["alpha", "charlie delta"][..], ("and blank", Some(13))),
            (&["alpha  charlie", "delta"], ("selection", Some(14))),
            (&["alpha charlie", "delta"], ("and blank", Some(13))),
        ] {
            assert_eq!(told(two, "bravo", after), expected, "{after:?}");
        }
        let three = &["one two", "three four", "five six"];
        // The word ended its row and nothing moved up: whether the blank at the break went
        // with it cannot be seen. It is taken to be gone: at worst one blank too many is typed.
        assert_eq!(
            told(three, "four", &["one two", "three", "five six"]),
            ("and blank", Some(8))
        );
        assert_eq!(
            told(three, "two", &["one  three", "four five six"]),
            ("selection", Some(20))
        );
        assert_eq!(
            told(three, "two", &["one three", "four five six"]),
            ("and blank", Some(19))
        );
        // A word longer than the row: the break hides nothing.
        assert_eq!(
            told(&["abcdef", "gh ij"], "ij", &["abcdef", "gh"]),
            ("selection", Some(0))
        );
    }

    #[test]
    fn what_cannot_be_told_apart_is_said_beforehand() {
        assert!(tellable(&rows(&["alpha bravo charlie"]), "bravo"));
        // Removing " b" and removing "b" show the same.
        assert!(!tellable(&rows(&["gh b"]), " b"));
        assert_eq!(told(&["gh b"], " b", &["gh"]), ("other", None));
        // An empty last line.
        assert_eq!(told(&["gh", ""], "gh", &["gh", ""]), ("other", None));
    }

    #[test]
    fn the_whole_input_is_removed_whatever_is_shown_then() {
        for after in [&[""][..], &["Try \"fix lint errors\""], &["x"]] {
            assert_eq!(
                told(&["gh hb bg"], "gh hb bg", after),
                ("selection", Some(0)),
                "{after:?}"
            );
        }
        assert_eq!(told(&["gh"], "gh", &["g"]), ("last", None));
        assert_eq!(told(&["gh"], "gh", &["gh"]), ("nothing", None));
        assert!(whole(&rows(&["x gh"]), "gh").is_none());
    }

    #[test]
    fn removals_that_look_alike_are_said_beforehand() {
        // With the blank behind the first, or the last one alone.
        assert!(!tellable(&rows(&["a hb hb"]), "hb"));
        assert!(!tellable(&rows(&["a hb  c"]), "hb"));
        assert!(tellable(&rows(&["a hb c hb d"]), "hb"));
    }

    #[test]
    fn a_marker_on_a_row_of_its_own_and_a_full_row_are_not_counted() {
        let expected = text(&rows(&["gh hb "]));
        assert_eq!(hidden_blanks(&rows(&["gh hb", "."]), &expected, '.'), None);
        assert!(shows_marker(&rows(&["gh hb", "."]), &expected, '.'));
        let ending = text(&rows(&["gh."]));
        assert!(!shows_marker(&rows(&["gh."]), &ending, '.'));
        let slot = Slot {
            prefix: Vec::new(),
            suffix: text(&rows(&[" abcdefg", "hij"])),
        };
        let field = rows(&["gh abcdefg", "hij"]);
        assert_eq!(slot.steps_back(&field, 40), Some(12));
        for width in [10, 11] {
            assert_eq!(slot.steps_back(&field, width), None, "{width}");
        }
    }

    #[test]
    fn the_marker_shows_the_blanks_at_the_end() {
        let expected = text(&rows(&["gh hb"]));
        let blanks = |shown: &str| hidden_blanks(&rows(&[shown]), &expected, '.');
        assert_eq!(blanks("gh hb."), Some(0));
        assert_eq!(blanks("gh hb  ."), Some(2));
        assert_eq!(blanks("gh hb x."), None);
        assert_eq!(blanks("gh. hb"), None);
        let ending_in_one = text(&rows(&["gh hb "]));
        assert_eq!(
            hidden_blanks(&rows(&["gh hb ."]), &ending_in_one, '.'),
            Some(0)
        );
        assert_eq!(hidden_blanks(&rows(&["gh hb."]), &ending_in_one, '.'), None);
    }
}
