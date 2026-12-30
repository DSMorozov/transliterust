//! One record per double press of left Shift: what was done, or which rule refused.
//!
//! The record holds names, numbers and the bundle identifier of the application in front.
//! Typed, selected and clipboard text never enters it, nor anything derived from its content.

use std::fmt;
use std::time::Duration;

use crate::core::types::AppKind;

macro_rules! names {
    ($(#[$doc:meta])* $name:ident { $($(#[$about:meta])* $variant:ident = $text:literal,)+ }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum $name {
            #[default]
            $($(#[$about])* $variant,)+
        }

        impl $name {
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }
        }
    };
}

names!(
    /// Which way the trigger went.
    Path {
        None = "none",
        LastWord = "last_word",
        Selection = "selection",
        TurnBack = "turn_back",
        DragClipboard = "drag_clipboard",
        RememberedWord = "remembered_word",
        RememberedSelection = "remembered_selection",
    }
);

names!(
    /// What Accessibility answered about the selection.
    Ax {
        NotAsked = "not_asked",
        Selected = "selected",
        Empty = "empty",
        Failed = "failed",
        TimedOut = "timed_out",
    }
);

names!(
    /// How the selection was found, or why none was.
    Read {
        NotRead = "not_read",
        Accessibility = "accessibility",
        Copy = "copy",
        TrustedEmpty = "trusted_empty",
        CursorProof = "cursor_without_selection",
        CopyNothing = "copy_nothing",
        Concealed = "concealed_content",
        NotText = "copied_file_or_cells",
        CopyUnusable = "copy_unusable",
        BlankCopy = "blank_copy",
        EditorNoteEmpty = "editor_note_nothing_selected",
        NoEditorNote = "no_editor_note",
        NotOnAllowList = "single_line_not_on_allow_list",
        LinesNotOnAllowList = "several_lines_not_on_allow_list",
        Spreadsheet = "spreadsheet",
        NotSent = "shortcut_not_sent",
        DragClipboard = "clipboard_after_drag",
        InputCopy = "copy_equal_to_selection_in_text_area",
    }
);

names!(
    Outcome {
        Nothing = "nothing",
        Converted = "converted",
        /// With the sound.
        Refused = "refused",
        /// The trigger was not acted on at all.
        Ignored = "ignored",
    }
);

/// The level of the line about a hot key. The line says which application was in front and
/// when: at `Debug`, which the system log takes as "info", macOS keeps it in memory only.
/// `Info`, which the system log takes as "default", it keeps on disk.
pub fn log_level(persist: bool) -> log::Level {
    if persist {
        log::Level::Info
    } else {
        log::Level::Debug
    }
}

names!(
    /// The rule that decided, when nothing was converted.
    Rule {
        None = "-",
        Disabled = "switched_off",
        PanelShown = "panel_open",
        ExcludedApp = "excluded_application",
        Busy = "operation_running",
        SecureInput = "secure_input",
        PasswordField = "password_field",
        Replayed = "replayed_trigger",
        NoPair = "no_layout_pair",
        OutsidePair = "layout_outside_pair",
        NothingRemembered = "nothing_remembered",
        NotStarted = "worker_not_running",
        Failed = "operation_failed",
        Delayed = "operation_delayed",
        Changed = "input_changed_or_keys_released",
        ScreenDiffers = "screen_differs_from_keys",
        NoPlan = "word_cannot_be_rendered",
        NeverCopy = "application_never_copied",
        PasteAwaited = "earlier_paste_awaited",
        NoSelection = "no_selection_found",
        Unreadable = "selection_cannot_be_used",
        LinesNotProven = "several_lines_without_proof_of_selection",
        NothingToConvert = "nothing_to_convert",
        NoTerminalRule = "terminal_not_supported",
        NothingTyped = "terminal_nothing_typed",
        NotInCommand = "terminal_text_not_in_typed_command",
        FoundTwice = "terminal_text_found_more_than_once",
        Clicks = "terminal_clicks_before_the_drag",
        AfterDiffers = "terminal_text_after_selection_differs",
        NoRange = "terminal_no_selected_range",
        Uncountable = "backspaces_cannot_be_counted",
        NotEditable = "not_editable",
        ClipboardUnusable = "clipboard_unusable",
        PasteNotTaken = "paste_not_taken",
        PasteCancelled = "paste_cancelled",
        TurnBackUnverified = "turn_back_not_verified",
        ClipboardUnchanged = "drag_clipboard_not_changed",
        ClipboardChangedAgain = "drag_clipboard_changed_again",
        ClipboardConcealed = "drag_clipboard_concealed",
        ClipboardNotText = "drag_clipboard_not_plain_text",
        SeveralLines = "drag_selection_several_lines",
        LineNotKnown = "terminal_line_not_typed_from_its_start",
        SwitchedAway = "terminal_line_continued_after_switching_application",
        TypedElsewhere = "terminal_typed_in_another_field",
        /// Converted: the program's own selection was removed by one Backspace.
        LiveReplaced = "replaced_in_live_selection",
        LiveNotConfirmed = "live_selection_not_confirmed_by_accessibility",
        LiveEnded = "live_selection_ended_by_key_or_click",
        LiveElsewhere = "live_selection_in_another_field",
        LiveNotInField = "live_selection_text_not_in_prompt",
        /// Converted: the blank behind the word went with it and was typed again.
        LiveReplacedBlank = "replaced_in_live_selection_with_blank_restored",
        LiveNotInPrompt = "live_selection_not_in_prompt_last_character_restored",
        LiveNothingRemoved = "live_selection_removed_nothing_visible_blank_restored",
        LiveAmbiguous = "live_selection_result_could_not_be_told",
        LiveVim = "live_selection_vim_command_mode",
        /// A click while turning back: the check mark is erased and nothing else is done.
        LiveInterrupted = "live_selection_interrupted_while_turning_back",
        /// Another application or element is in front: nothing is typed there.
        LiveMoved = "live_selection_focus_moved_after_backspace",
        LiveDiffers = "live_selection_result_differs",
        LiveDisabled = "live_selection_result_differs_twice_method_switched_off",
        /// The "." typed to check the field before turning back may still be in the input.
        MarkerLeft = "turn_back_not_verified_marker_left_in_prompt",
        ScreenTailDiffers = "screen_text_does_not_end_with_typed_keys",
        LiveOff = "live_selection_switched_off_after_failed_check",
        /// VS Code family, a copy without the editor's note.
        NotTextArea = "vscode_focus_not_a_text_area_outside_the_terminal",
        CopyDiffers = "vscode_copy_differs_from_selection",
        TooShort = "drag_selection_too_short",
        DoubleClick = "terminal_double_click_selection_not_readable",
        NoMemoryHere = "no_field_memory_in_this_application",
        MemoryEmpty = "field_memory_empty",
        FieldUnknown = "field_not_identified",
        OtherField = "nothing_kept_for_this_field",
        NotBeforeCursor = "kept_text_not_before_cursor",
    }
);

/// Everything about a trigger but the application: plain values only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Details {
    pub kind: AppKind,
    pub path: Path,
    pub ax: Ax,
    pub read: Read,
    pub outcome: Outcome,
    pub rule: Rule,
    /// Length of the selection, in characters.
    pub selected: usize,
    /// Keys of the remembered line.
    pub typed: usize,
    /// Mouse buttons pressed since the last key.
    pub clicks: u32,
    /// Times the selection stands in the typed line (terminals).
    pub matches: usize,
    pub elapsed: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// Bundle identifier of the application in front.
    pub app: String,
    pub details: Details,
}

impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = &self.details;
        write!(
            f,
            "hotkey app={} kind={:?} path={} ax={} read={} outcome={} rule={} selected={} \
             typed={} clicks={} matches={} ms={}",
            self.app,
            d.kind,
            d.path.name(),
            d.ax.name(),
            d.read.name(),
            d.outcome.name(),
            d.rule.name(),
            d.selected,
            d.typed,
            d.clicks,
            d.matches,
            d.elapsed.as_millis()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_is_kept_in_memory_unless_it_is_asked_for() {
        assert_eq!(log_level(false), log::Level::Debug);
        assert_eq!(log_level(true), log::Level::Info);
    }

    #[test]
    fn everything_but_the_application_is_a_plain_value() {
        // A `Copy + 'static` record cannot own or borrow any text of the user.
        fn plain<T: Copy + 'static>() {}
        plain::<Details>();
        let record = Record {
            app: "com.mitchellh.ghostty".into(),
            details: Details {
                kind: AppKind::Terminal,
                path: Path::Selection,
                ax: Ax::Empty,
                read: Read::TrustedEmpty,
                rule: Rule::NoMemoryHere,
                typed: 12,
                clicks: 1,
                ..Details::default()
            },
        };
        assert_eq!(
            record.to_string(),
            "hotkey app=com.mitchellh.ghostty kind=Terminal path=selection ax=empty \
             read=trusted_empty outcome=nothing rule=no_field_memory_in_this_application \
             selected=0 typed=12 clicks=1 matches=0 ms=0"
        );
    }
}
