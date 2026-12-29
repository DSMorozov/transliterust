//! What Claude Code's input field looks like in the text of a terminal screen.
//!
//! Everything that depends on the look of Claude Code is here: if it changes, the field is not
//! found and only the sound is given. Measured in Ghostty (artifacts/36): the first row of the
//! field is the prompt sign, a no-break space and the text; further rows (wrapped by Claude
//! Code itself, or a second line, which look the same) start with two spaces; a rule line
//! follows, and one stands above the first row. Blanks at the end of a row are not in the text,
//! and neither is the cursor. A session that has a name carries it in the line above the field
//! (artifacts/71); the line under the field stays plain.

/// U+276F and a no-break space: the start of the input field. Choices in a question have an
/// ordinary space after the sign.
const PROMPT: &str = "\u{276f}\u{a0}";
const RULE: char = '\u{2500}';
/// Shortest row of `RULE` that is taken for a line of the frame, and the shortest run of it in
/// front of a session name.
const MIN_RULE: usize = 10;
/// Columns of the screen that a row of the field does not use.
const MARGINS: usize = 4;
const INDENT: &str = "  ";

/// The rows of the input field, without the prompt sign and the indentation. `None` if the
/// field cannot be told for certain.
pub fn input_field(screen: &str) -> Option<Vec<String>> {
    let rows: Vec<&str> = screen.lines().collect();
    let prompt = rows.iter().rposition(|row| row.starts_with(PROMPT))?;
    // In a mode with another sign ("!", "#") the last prompt sign is that of an earlier
    // message, which has no rule line directly above it.
    let above = rows.get(prompt.checked_sub(1)?)?;
    let below = &rows[prompt + 1..];
    let end = below.iter().position(|row| is_rule(row))?;
    if !is_rule(above) && !is_named_rule(above, below[end].trim_end().chars().count()) {
        return None;
    }
    let mut field = vec![rows[prompt].strip_prefix(PROMPT)?.to_string()];
    for row in &below[..end] {
        // An empty row is a line of the field whose blanks were dropped.
        let text = if row.trim().is_empty() {
            ""
        } else {
            row.strip_prefix(INDENT)?
        };
        field.push(text.to_string());
    }
    Some(field)
}

/// Characters that a row of the field holds. Measured: a rule line of 112 and a full row of 108.
pub fn width(screen: &str) -> usize {
    screen
        .lines()
        .filter(|row| is_rule(row))
        .map(|row| row.trim_end().chars().count())
        .max()
        .unwrap_or(0)
        .saturating_sub(MARGINS)
}

/// Whether the screen shows that keys are taken as commands (vim mode). Only what is visible
/// can be told.
pub fn vim_commands(screen: &str) -> bool {
    screen.lines().any(|row| {
        let row = row.trim_start();
        row.starts_with("-- NORMAL --") || row.starts_with("-- VISUAL")
    })
}

fn is_rule(row: &str) -> bool {
    let row = row.trim_end();
    row.chars().count() >= MIN_RULE && row.chars().all(|c| c == RULE)
}

/// Whether `row` is the upper line of the frame with a session name in it, `width` being the
/// length of the plain line under the field: at least `MIN_RULE` of `RULE`, a blank, the name, a
/// blank and one `RULE` (measured; with more, a centred divider of other output would pass),
/// together as wide as that line. A character of the name counts as `one_column` says; how wide
/// any other is shown is not measured: none, one or two.
///
/// A name that leaves fewer than `MIN_RULE` in front of it is refused: what the program does
/// with a very long name has not been measured.
fn is_named_rule(row: &str, width: usize) -> bool {
    let row = row.trim_end();
    let after_lead = row.trim_start_matches(RULE);
    let before_tail = after_lead.trim_end_matches(RULE);
    let lead = row.chars().count() - after_lead.chars().count();
    let tail = after_lead.chars().count() - before_tail.chars().count();
    let Some(name) = before_tail
        .strip_prefix(' ')
        .and_then(|rest| rest.strip_suffix(' '))
    else {
        return false;
    };
    // The frame and the two blanks: the name has the columns that are left.
    let frame = lead + tail + 2;
    // A piece of the line between two blanks inside the name: a second label. A single
    // character is taken for a dash of the name.
    let mut words: Vec<&str> = name.split(' ').collect();
    words.pop();
    let second_label = words
        .iter()
        .skip(1)
        .any(|word| word.chars().count() > 1 && word.chars().all(|c| c == RULE));
    let narrow = name.chars().filter(|&c| one_column(c)).count();
    let other = name.chars().count() - narrow;
    lead >= MIN_RULE
        && tail == 1
        && !name.trim().is_empty()
        && !second_label
        && (frame + narrow..=frame + narrow + 2 * other).contains(&width)
}

/// ASCII, and the letters of the Latin, Greek and Cyrillic scripts: one column each.
fn one_column(c: char) -> bool {
    c.is_ascii()
        || (c.is_alphabetic()
            && matches!(c, '\u{c0}'..='\u{24f}' | '\u{370}'..='\u{52f}' | '\u{1e00}'..='\u{1fff}'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(field: &str) -> String {
        let rule = RULE.to_string().repeat(40);
        format!(
            "\u{23fa} Done.\n\n\u{276f}\u{a0}an earlier message\n\n{rule}\n{field}\n{rule}\n  \
             \u{23f5}\u{23f5} auto mode on"
        )
    }

    fn rows(field: &str) -> Option<Vec<String>> {
        input_field(&screen(field))
    }

    #[test]
    fn a_row_holds_four_characters_less_than_the_rule_line() {
        let rule = RULE.to_string().repeat(112);
        assert_eq!(width(&format!("{rule}\n\u{276f}\u{a0}x\n{rule}")), 108);
    }

    #[test]
    fn the_last_prompt_with_a_rule_under_it_is_the_field() {
        assert_eq!(rows("\u{276f}\u{a0}ghbdtn vbh").unwrap(), ["ghbdtn vbh"]);
        assert_eq!(rows("\u{276f}\u{a0}привет мир").unwrap(), ["привет мир"]);
        assert_eq!(
            rows("\u{276f}\u{a0}Try \"fix lint errors\"").unwrap(),
            ["Try \"fix lint errors\""]
        );
    }

    #[test]
    fn wrapped_and_second_lines_are_further_rows() {
        assert_eq!(rows("\u{276f}\u{a0}one\n  two").unwrap(), ["one", "two"]);
        // A second line with nothing in it yet.
        assert_eq!(rows("\u{276f}\u{a0}one\n").unwrap(), ["one", ""]);
        assert_eq!(rows("\u{276f}\u{a0}one\n\n  three").unwrap().len(), 3);
    }

    fn line(length: usize) -> String {
        RULE.to_string().repeat(length)
    }

    /// The upper line with `name` in it, `lead` of the line before and `tail` after it.
    fn named(lead: usize, name: &str, tail: usize) -> String {
        format!("{} {name} {}", line(lead), line(tail))
    }

    fn found(upper: &str, width: usize) -> bool {
        let text = format!("{upper}\n{PROMPT}gh hb\n  bg\n{}", line(width));
        input_field(&text).is_some_and(|rows| rows == ["gh hb", "bg"])
    }

    #[test]
    fn a_session_name_in_the_upper_line_is_accepted() {
        // The sizes of the measured row: 12 letters, a mark, 4 letters.
        let upper = named(168, "abcdefghijkl-mnop", 1);
        assert_eq!(upper.chars().count(), 188);
        assert!(found(&upper, 188));
        assert!(found(&named(98, "tmp-s0-name", 1), 112));
        for name in [
            "two words, 42!",
            "проверка имени",
            "\u{1f680} start",
            "\u{2764}\u{fe0f}\u{1f468}\u{200d}\u{1f469}",
            "\u{2500}\u{2500}\u{2500}",
            "a \u{2500} b",
            "x",
        ] {
            // One column for each character.
            let cells = name.chars().count();
            assert!(found(&named(40, name, 1), 43 + cells), "{name}");
        }
        // Wide characters: more columns than characters.
        assert!(found(&named(40, "名前", 1), 47));
        assert_eq!(
            width(&format!(
                "{}\n{PROMPT}x\n{}",
                named(98, "tmp-s0-name", 1),
                line(112)
            )),
            108
        );
    }

    #[test]
    fn a_long_name_is_accepted_only_with_enough_of_the_line_left() {
        let name = "a-rather-long-invented-session-name";
        for (lead, accepted) in [(10, true), (9, false), (1, false), (0, false)] {
            let upper = named(lead, name, 1);
            assert_eq!(found(&upper, upper.chars().count()), accepted, "{lead}");
        }
        // Cut off without the closing part of the line.
        let cut = format!("{} {name}\u{2026}", line(10));
        assert!(!found(&cut, cut.chars().count()));
    }

    #[test]
    fn what_only_resembles_the_named_line_is_refused() {
        for upper in [
            // Not as wide as the line under the field, or wider than it.
            named(20, "name", 1),
            named(108, "name", 1),
            // Two labels.
            format!("{} one {} two {}", line(40), line(61), line(1)),
            // A centred divider of other output, as wide as the line under the field.
            format!("{} label {}", line(52), line(53)),
            format!("{} label {}", line(103), line(2)),
            // Output with a long run of the line character.
            format!("{} total", line(108)),
            format!("total {}", line(108)),
            format!("{}name{}", line(100), line(8)),
            format!("{} name", line(107)),
            named(108, " ", 1),
        ] {
            assert!(!found(&upper, 112), "{upper}");
        }
        // A name in the line under the field has not been seen.
        let text = format!(
            "{}\n{PROMPT}gh\n{}\n  auto mode on",
            line(112),
            named(105, "name", 1)
        );
        assert_eq!(input_field(&text), None);
    }

    #[test]
    fn latin_greek_and_cyrillic_letters_take_one_column_each() {
        for name in ["проверка имени", "Žluťoučký Ünï", "αβγ delta"] {
            let width = 43 + name.chars().count();
            for (columns, accepted) in [(width - 1, false), (width, true), (width + 1, false)] {
                assert_eq!(
                    found(&named(40, name, 1), columns),
                    accepted,
                    "{name} {columns}"
                );
            }
        }
    }

    #[test]
    fn a_wide_character_takes_from_none_to_two_columns() {
        for (columns, accepted) in [(42, false), (43, true), (47, true), (48, false)] {
            assert_eq!(found(&named(40, "名前", 1), columns), accepted, "{columns}");
        }
    }

    #[test]
    fn blanks_at_the_end_of_a_frame_line_do_not_count() {
        for upper in [line(40), named(30, "name", 1)] {
            let text = format!("{upper}   \n{PROMPT}x\n{}  ", line(37));
            assert_eq!(input_field(&text).unwrap(), ["x"], "{upper}");
            assert_eq!(width(&text), if upper == line(40) { 36 } else { 33 });
        }
    }

    #[test]
    fn anything_else_is_not_taken_for_the_field() {
        // A choice of a question, a shell prompt, no rule line, something between.
        for text in [
            "\u{276f} 1. Yes\n  2. No\n──────────────",
            "~/dev \u{276f} ls\n──────────────",
            // "!" mode: the last prompt sign is that of an earlier message.
            "\u{276f}\u{a0}earlier\n──────────────\n! ls\n──────────────",
            "\u{276f}\u{a0}ghbdtn\n  more",
            "\u{276f}\u{a0}ghbdtn\nother output\n──────────────",
            "",
        ] {
            assert_eq!(input_field(text), None, "{text:?}");
        }
    }
}
