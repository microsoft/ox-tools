// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

/// Makes repository-controlled text inert before it is written for a person or GitHub Actions.
///
/// Tabs can be retained for source snippets because the text reporter also uses them when placing
/// its underline. Other C0/C1 controls and bidirectional formatting controls are rendered as
/// visible Unicode escapes.
///
/// Delegates to the shared [`crate::sanitize::present`] implementation.
pub(super) fn text(value: &str, keep_tabs: bool) -> String {
    crate::sanitize::present(value, keep_tabs)
}

#[cfg(test)]
mod tests {
    use super::text;

    #[test]
    fn controls_are_visible_and_tabs_can_be_retained() {
        assert_eq!(text("\t\u{001B}\u{009B}\u{202E}", true), "\t\\u{001B}\\u{009B}\\u{202E}");
        assert_eq!(text("\t", false), "\\u{0009}");
    }
}
