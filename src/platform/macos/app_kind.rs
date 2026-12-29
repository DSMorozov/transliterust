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

/// Whether an empty Accessibility answer from this application means "nothing selected".
/// If not, the caller has to ask through the clipboard as well.
pub fn trusts_empty_selection(bundle_id: &str) -> bool {
    !matches!(
        classify(bundle_id),
        AppKind::LineCopyEditor | AppKind::WebBased
    )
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
    fn empty_answer_is_inconclusive_in_web_based_applications() {
        assert!(!trusts_empty_selection("com.microsoft.VSCode"));
        assert!(!trusts_empty_selection("com.microsoft.teams2"));
        assert!(trusts_empty_selection("com.apple.TextEdit"));
        assert!(trusts_empty_selection("com.mitchellh.ghostty"));
    }
}
