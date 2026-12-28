// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{Misspelling, SegmentKind, Span, SpellingReason};

/// One problem found in a document.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::{Checker, Dictionary, Language, SegmentKind, SpellingReason};
///
/// # fn main() -> Result<(), cargo_spellotron_engine::Error> {
/// let checker = Checker::from_dictionary("SET UTF-8\n", "2\nhello\nworld\n")?;
/// let diagnostics = checker.check_source(Language::Rust, "/// hello wrold");
///
/// assert_eq!(diagnostics.len(), 1);
/// let d = &diagnostics[0];
/// assert_eq!(d.word(), "wrold");
/// assert_eq!(d.kind(), SegmentKind::DocComment);
/// assert_eq!(d.reason(), SpellingReason::Unknown);
/// assert!(d.span().start < d.span().end);
/// assert!(d.is_fixable() == !d.suggestions().collect::<Vec<_>>().is_empty());
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    kind: SegmentKind,
    misspelling: Misspelling,
}

impl Diagnostic {
    pub(super) const fn new(kind: SegmentKind, misspelling: Misspelling) -> Self {
        Self { kind, misspelling }
    }

    /// The kind of source region containing the problem.
    ///
    /// See [`Diagnostic`] for a complete inspection example.
    #[must_use]
    pub const fn kind(&self) -> SegmentKind {
        self.kind
    }

    /// The text that was reported.
    ///
    /// See [`Diagnostic`] for a complete inspection example.
    #[must_use]
    pub fn word(&self) -> &str {
        self.misspelling.word()
    }

    /// The byte range in the original document.
    ///
    /// See [`Diagnostic`] for a complete inspection example.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.misspelling.span()
    }

    /// Why the text was reported.
    ///
    /// See [`Diagnostic`] for a complete inspection example.
    #[must_use]
    pub const fn reason(&self) -> SpellingReason {
        self.misspelling.reason()
    }

    /// The required replacement, when project policy defines one.
    ///
    /// See [`Diagnostic`] for a complete inspection example.
    #[must_use]
    pub fn expected(&self) -> Option<&str> {
        self.misspelling.expected()
    }

    /// Suggested replacements, best first.
    ///
    /// See [`Diagnostic`] for a complete inspection example.
    #[must_use = "the suggestions are only returned, not applied"]
    pub fn suggestions(&self) -> impl ExactSizeIterator<Item = &str> {
        self.misspelling.suggestions()
    }

    /// Whether at least one replacement may be offered to a user.
    ///
    /// See [`Diagnostic`] for a complete inspection example.
    #[must_use]
    pub fn is_fixable(&self) -> bool {
        self.reason().is_fixable() && self.suggestions().len() != 0
    }

    /// The lower-level engine finding.
    ///
    /// See [`Diagnostic`] for a complete inspection example.
    #[must_use]
    pub const fn misspelling(&self) -> &Misspelling {
        &self.misspelling
    }

    /// Converts this diagnostic into its lower-level engine finding.
    ///
    /// See [`Diagnostic`] for a complete inspection example.
    #[must_use]
    pub fn into_misspelling(self) -> Misspelling {
        self.misspelling
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn findings_without_a_replacement_cannot_offer_a_fix() {
        for finding in [
            Misspelling::new("unknown", Span::new(0, 7), &[]),
            Misspelling::flagged("banned", Span::new(0, 6), ""),
            Misspelling::forbidden("banned", Span::new(0, 6)),
        ] {
            assert!(!Diagnostic::new(SegmentKind::Comment, finding).is_fixable());
        }
        let finding = Misspelling::corrected("teh", Span::new(0, 3), &[String::from("the")]);
        assert!(Diagnostic::new(SegmentKind::Comment, finding).is_fixable());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn a_deserialized_forbidden_finding_cannot_offer_an_attached_suggestion_as_a_fix() {
        let finding: Misspelling =
            serde_json::from_str(r#"{"word":"banned","span":{"start":0,"end":6},"reason":"forbidden","suggestions":["replacement"]}"#)
                .expect("the public serialized form accepts suggestions independently of reason");
        let diagnostic = Diagnostic::new(SegmentKind::Comment, finding);
        assert_eq!(diagnostic.suggestions().collect::<Vec<_>>(), ["replacement"]);
        assert!(!diagnostic.is_fixable());
    }
}
