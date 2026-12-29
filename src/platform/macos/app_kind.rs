//! Application identifiers: terminals, browsers, line-copy editors (slice S6).

use crate::core::types::AppKind;

const TERMINALS: &[&str] = &[
    "com.apple.Terminal",
    "com.mitchellh.ghostty",
    "com.googlecode.iterm2",
    "com.github.wez.wezterm",
    "net.kovidgoyal.kitty",
    "org.alacritty",
    "dev.warp.Warp-Stable",
    "co.zeit.hyper",
];

const BROWSERS: &[&str] = &[
    "com.apple.Safari",
    "com.google.Chrome",
    "org.mozilla.firefox",
    "com.microsoft.edgemac",
    "com.brave.Browser",
    "company.thebrowser.Browser",
    "com.operasoftware.Opera",
    "com.vivaldi.Vivaldi",
];

/// Cmd+C with nothing selected copies the whole line. The VS Code integrated terminal has the
/// same identifier as the editor.
const LINE_COPY_EDITORS: &[&str] = &[
    "com.microsoft.VSCode",
    "com.microsoft.VSCodeInsiders",
    "com.vscodium",
    "com.todesktop.230313mzl4w4u92", // Cursor
    "com.sublimetext.4",
    "dev.zed.Zed",
    "com.google.android.studio",
];

/// Prefix of the JetBrains editors, which also copy the whole line.
const JETBRAINS: &str = "com.jetbrains.";

/// Built on web technology: Accessibility may answer "empty" while text is selected.
const WEB_BASED: &[&str] = &[
    "com.microsoft.teams2",
    "com.microsoft.teams",
    "com.tinyspeck.slackmacgap",
    "com.hnc.Discord",
    "notion.id",
    "md.obsidian",
];

/// Kind of the application with this bundle identifier.
pub fn classify(bundle_id: &str) -> AppKind {
    if TERMINALS.contains(&bundle_id) {
        AppKind::Terminal
    } else if BROWSERS.contains(&bundle_id) {
        AppKind::Browser
    } else if LINE_COPY_EDITORS.contains(&bundle_id) || bundle_id.starts_with(JETBRAINS) {
        AppKind::LineCopyEditor
    } else if WEB_BASED.contains(&bundle_id) {
        AppKind::WebBased
    } else {
        AppKind::Ordinary
    }
}

const VSCODE_FAMILY: &[&str] = &[
    "com.microsoft.VSCode",
    "com.microsoft.VSCodeInsiders",
    "com.vscodium",
    "com.todesktop.230313mzl4w4u92", // Cursor
];

/// Their copies carry a note that tells an editor selection from everything else.
pub fn is_vscode_family(bundle_id: &str) -> bool {
    VSCODE_FAMILY.contains(&bundle_id)
}

/// Applications measured to copy nothing on Cmd+C when nothing is selected
/// (artifacts/03-s0-results.md). Only here may a single copied line count as a selection when
/// neither Accessibility nor the editor's own note proves one. Unknown applications are not
/// guessed about: add one only after measuring it.
const COPIES_NOTHING_WITHOUT_SELECTION: &[&str] = &[
    "com.apple.TextEdit",
    "com.apple.Terminal",
    "com.mitchellh.ghostty",
];

pub fn copies_nothing_without_selection(bundle_id: &str) -> bool {
    COPIES_NOTHING_WITHOUT_SELECTION.contains(&bundle_id)
}

/// Password managers, and remote desktops where Cmd+C reaches the other computer as an
/// interrupt: nothing is read or copied there.
const NEVER_COPY: &[&str] = &[
    "org.keepassxc.keepassxc",
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.bitwarden.desktop",
    "com.apple.Passwords",
    "com.apple.keychainaccess",
    "com.philandro.anydesk",
    "com.teamviewer.TeamViewer",
    "com.microsoft.rdc.macos",
    "com.realvnc.vncviewer",
    "com.parallels.desktop.console",
    "com.vmware.fusion",
    "com.apple.ScreenSharing",
];

pub fn never_copies(bundle_id: &str) -> bool {
    NEVER_COPY.contains(&bundle_id)
}

/// A copy of a clicked cell is not selected text.
const SPREADSHEETS: &[&str] = &[
    "com.microsoft.Excel",
    "com.apple.iWork.Numbers",
    "org.libreoffice.script",
    "com.kingsoft.wpsoffice.mac",
];

pub fn is_spreadsheet(bundle_id: &str) -> bool {
    SPREADSHEETS.contains(&bundle_id)
}

/// One Backspace may remove several characters of indentation here.
pub fn is_code_editor(bundle_id: &str) -> bool {
    classify(bundle_id) == AppKind::LineCopyEditor || OTHER_CODE_EDITORS.contains(&bundle_id)
}

/// Code editors that are otherwise like any native application.
const OTHER_CODE_EDITORS: &[&str] = &[
    "com.apple.dt.Xcode",
    "com.barebones.bbedit",
    "com.panic.Nova",
    "com.macromates.TextMate",
];

/// Whether the typed word is kept for a field that is left: only where the text before the
/// cursor can be read and is the text of the field, which excludes terminals and code editors.
pub fn keeps_memory(bundle_id: &str) -> bool {
    matches!(
        classify(bundle_id),
        AppKind::Ordinary | AppKind::Browser | AppKind::WebBased
    ) && !OTHER_CODE_EDITORS.contains(&bundle_id)
}

/// Browsers that correct and expand typed text by themselves: a word that may have been
/// changed is not erased without seeing it.
pub fn corrects_text(bundle_id: &str) -> bool {
    bundle_id == "com.apple.Safari"
}

/// Applications whose empty Accessibility answer means "nothing selected": native editors, and
/// Ghostty (measured). Everywhere else a selection may exist that Accessibility does not report
/// (measured in VS Code; canvas editors in browsers, unlisted web-based applications).
const TRUSTED_EMPTY: &[&str] = &[
    "com.apple.TextEdit",
    "com.apple.Notes",
    "com.apple.Stickies",
    "com.apple.dt.Xcode",
    "com.mitchellh.ghostty",
];

/// Whether an empty Accessibility answer from this application means "nothing selected".
/// If not, the caller has to ask through the clipboard as well.
pub fn trusts_empty_selection(bundle_id: &str) -> bool {
    TRUSTED_EMPTY.contains(&bundle_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_required_terminals() {
        assert_eq!(classify("com.apple.Terminal"), AppKind::Terminal);
        assert_eq!(classify("com.mitchellh.ghostty"), AppKind::Terminal);
        // The VS Code terminal cannot be told from the editor.
        assert_eq!(classify("com.microsoft.VSCode"), AppKind::LineCopyEditor);
    }

    #[test]
    fn browsers_editors_and_others() {
        assert_eq!(classify("com.google.Chrome"), AppKind::Browser);
        assert_eq!(classify("com.jetbrains.intellij"), AppKind::LineCopyEditor);
        assert_eq!(classify("com.apple.TextEdit"), AppKind::Ordinary);
        assert_eq!(classify("com.microsoft.teams2"), AppKind::WebBased);
        assert_eq!(classify(""), AppKind::Ordinary);
    }

    #[test]
    fn memory_is_kept_outside_terminals_and_code_editors() {
        for id in [
            "com.apple.TextEdit",
            "com.apple.Safari",
            "com.microsoft.teams2",
        ] {
            assert!(keeps_memory(id), "{id}");
        }
        for id in [
            "com.apple.Terminal",
            "com.mitchellh.ghostty",
            "com.microsoft.VSCode",
            "com.jetbrains.intellij",
            "com.apple.dt.Xcode",
        ] {
            assert!(!keeps_memory(id), "{id}");
        }
    }

    #[test]
    fn empty_answer_is_inconclusive_in_web_based_applications() {
        assert!(!trusts_empty_selection("com.microsoft.VSCode"));
        assert!(!trusts_empty_selection("com.microsoft.teams2"));
        assert!(!trusts_empty_selection("com.google.Chrome"));
        assert!(!trusts_empty_selection("com.apple.Terminal"));
        assert!(!trusts_empty_selection("org.example.unknown"));
        assert!(trusts_empty_selection("com.apple.TextEdit"));
        assert!(trusts_empty_selection("com.mitchellh.ghostty"));
    }
}
