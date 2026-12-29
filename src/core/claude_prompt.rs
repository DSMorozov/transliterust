//! What Claude Code's input field looks like in the text of a terminal screen.
//!
//! Everything that depends on the look of Claude Code is here: if it changes, the field is not
//! found and only the sound is given. Measured in Ghostty (artifacts/36): the first row of the
//! field is the prompt sign, a no-break space and the text; further rows (wrapped by Claude
//! Code itself, or a second line, which look the same) start with two spaces; a rule line
//! follows, and one stands above the first row. Blanks at the end of a row are not in the text, and neither is the cursor.

/// U+276F and a no-break space: the start of the input field. Choices in a question have an
/// ordinary space after the sign.
const PROMPT: &str = "\u{276f}\u{a0}";
const RULE: char = '\u{2500}';
/// Shortest row of `RULE` that is taken for the line under the field.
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
    if !is_rule(rows.get(prompt.checked_sub(1)?)?) {
        return None;
    }
    let below = &rows[prompt + 1..];
    let end = below.iter().position(|row| is_rule(row))?;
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
