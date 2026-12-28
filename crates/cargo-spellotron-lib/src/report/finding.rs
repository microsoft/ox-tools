// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What a run found, and what it could not look at.

use core::fmt::{self, Display, Formatter};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Misspelling, SegmentKind, Span, SpellingReason};
use serde::{Deserialize, Serialize};

use super::location::LineIndex;
use crate::links::LinkFinding;
use crate::variants::VariantFinding;

/// The application domain that produced a finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DomainFinding {
    Spelling(Misspelling),
    Link(LinkFinding),
    Variant(VariantFinding),
}

/// The stable report rule for an application finding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindingReason {
    #[default]
    Unknown,
    Capitalization,
    #[serde(rename = "replace")]
    Replacement,
    Correction,
    Forbidden,
    Link,
    Anchor,
    Variant,
}

impl FindingReason {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "spelling",
            Self::Capitalization => "capitalization",
            Self::Replacement => "replace",
            Self::Correction => "typo",
            Self::Forbidden => "forbidden",
            Self::Link => "link",
            Self::Anchor => "anchor",
            Self::Variant => "variant",
        }
    }

    #[must_use]
    pub const fn is_certain(self) -> bool {
        matches!(self, Self::Capitalization | Self::Replacement | Self::Correction)
    }
}

impl Display for FindingReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One application finding, with its source-segment context when it came from token checking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    kind: Option<SegmentKind>,
    domain: DomainFinding,
}

impl Finding {
    #[must_use]
    pub const fn spelling(kind: SegmentKind, misspelling: Misspelling) -> Self {
        Self {
            kind: Some(kind),
            domain: DomainFinding::Spelling(misspelling),
        }
    }

    pub(crate) const fn link(finding: LinkFinding) -> Self {
        Self {
            kind: None,
            domain: DomainFinding::Link(finding),
        }
    }

    pub(crate) const fn variant(kind: SegmentKind, finding: VariantFinding) -> Self {
        Self {
            kind: Some(kind),
            domain: DomainFinding::Variant(finding),
        }
    }

    pub(crate) const fn segment_kind(&self) -> Option<SegmentKind> {
        self.kind
    }

    /// The segment label retained by the existing report schema.
    #[must_use]
    pub const fn kind(&self) -> SegmentKind {
        match self.kind {
            Some(kind) => kind,
            None => SegmentKind::Prose,
        }
    }

    #[must_use]
    pub fn written(&self) -> &str {
        match &self.domain {
            DomainFinding::Spelling(finding) => finding.word(),
            DomainFinding::Link(finding) => finding.target(),
            DomainFinding::Variant(finding) => finding.written(),
        }
    }

    #[must_use]
    pub fn word(&self) -> &str {
        self.written()
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        match &self.domain {
            DomainFinding::Spelling(finding) => finding.span(),
            DomainFinding::Link(finding) => finding.span(),
            DomainFinding::Variant(finding) => finding.span(),
        }
    }

    #[must_use = "the suggestions are only returned, not applied"]
    pub fn suggestions(&self) -> impl ExactSizeIterator<Item = &str> + '_ {
        (0..self.suggestion_count()).map(|index| {
            self.suggestion(index)
                .expect("the suggestion count and indexed access describe the same finding")
        })
    }

    #[must_use]
    pub fn expected(&self) -> Option<&str> {
        match &self.domain {
            DomainFinding::Spelling(finding) => finding.expected(),
            DomainFinding::Link(_) | DomainFinding::Variant(_) => None,
        }
    }

    #[must_use]
    pub fn note(&self) -> Option<&str> {
        match &self.domain {
            DomainFinding::Variant(finding) => Some(finding.note()),
            DomainFinding::Spelling(_) | DomainFinding::Link(_) => None,
        }
    }

    #[must_use]
    pub const fn reason(&self) -> FindingReason {
        match &self.domain {
            DomainFinding::Spelling(finding) => match finding.reason() {
                SpellingReason::Unknown => FindingReason::Unknown,
                SpellingReason::Capitalization => FindingReason::Capitalization,
                SpellingReason::Replacement => FindingReason::Replacement,
                SpellingReason::Correction => FindingReason::Correction,
                SpellingReason::Forbidden => FindingReason::Forbidden,
            },
            DomainFinding::Link(finding) => {
                if finding.is_missing_anchor() {
                    FindingReason::Anchor
                } else {
                    FindingReason::Link
                }
            }
            DomainFinding::Variant(_) => FindingReason::Variant,
        }
    }

    #[must_use]
    pub const fn is_certain(&self) -> bool {
        self.reason().is_certain()
    }

    pub(crate) const fn domain(&self) -> &DomainFinding {
        &self.domain
    }

    pub(crate) const fn from_domain(kind: Option<SegmentKind>, domain: DomainFinding) -> Self {
        Self { kind, domain }
    }

    fn suggestion_count(&self) -> usize {
        match &self.domain {
            DomainFinding::Spelling(finding) => finding.suggestions().len(),
            DomainFinding::Link(finding) => finding.suggestions().len(),
            DomainFinding::Variant(_) => 1,
        }
    }

    fn suggestion(&self, index: usize) -> Option<&str> {
        match &self.domain {
            DomainFinding::Spelling(finding) => finding.suggestions().nth(index),
            DomainFinding::Link(finding) => finding.suggestions().get(index).map(String::as_str),
            DomainFinding::Variant(finding) => (index == 0).then(|| finding.preferred()),
        }
    }
}

/// The findings for one file, with the source they refer to.
#[derive(Debug)]
pub struct FileFindings<'a> {
    /// The file the findings came from.
    pub path: &'a Utf8Path,

    /// The text the offsets in the findings index into.
    pub source: &'a str,

    /// What was found, in the order it appears in the file.
    pub findings: &'a [Finding],

    /// Pre-built line index, shared across filters and reporters.
    pub line_index: LineIndex<'a>,
}

impl<'a> FileFindings<'a> {
    /// Convenience constructor that builds the [`LineIndex`] from `source`.
    #[must_use]
    pub fn new(path: &'a Utf8Path, source: &'a str, findings: &'a [Finding]) -> Self {
        Self {
            path,
            source,
            findings,
            line_index: LineIndex::new(source),
        }
    }
}

/// A file that could not be checked, kept so the run can report it and carry on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The file in question.
    pub path: Utf8PathBuf,

    /// What went wrong with it.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use camino::Utf8Path;
    use cargo_spellotron_engine::{SegmentKind, Span};

    use super::{Finding, FindingReason};
    use crate::links::LinkFinding;

    #[test]
    fn reasons_display_their_stable_report_names() {
        for (reason, name) in [
            (FindingReason::Unknown, "spelling"),
            (FindingReason::Capitalization, "capitalization"),
            (FindingReason::Replacement, "replace"),
            (FindingReason::Correction, "typo"),
            (FindingReason::Link, "link"),
            (FindingReason::Anchor, "anchor"),
            (FindingReason::Variant, "variant"),
        ] {
            assert_eq!(reason.to_string(), name);
        }
    }

    #[test]
    fn link_findings_use_prose_as_the_legacy_segment_kind() {
        let finding = Finding::link(LinkFinding::missing_target("missing.md", Span::new(0, 10), Vec::new()));

        assert_eq!(finding.kind(), SegmentKind::Prose);
        assert_eq!(finding.expected(), None);
        assert_eq!(finding.word(), "missing.md");
        assert_eq!(finding.span(), Span::new(0, 10));

        let failure = super::Failure {
            path: Utf8Path::new("missing.md").to_owned(),
            message: String::from("not found"),
        };
        assert_eq!(failure.path, "missing.md");
    }
}
