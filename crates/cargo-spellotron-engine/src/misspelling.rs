// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::cmp::Reverse;
use core::fmt::{self, Display, Formatter};
use std::sync::Arc;

use compact_str::CompactString;

use crate::Span;

/// Why a word was reported.
///
/// The distinction is what separates a guess from a fact. A word the dictionary has never seen
/// comes with near-misses computed on the spot, any of which may be nonsense; the other three
/// reasons each carry an answer somebody has already checked, which is what makes them safe to
/// write into a file unattended and what makes them worth saying differently in a report.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::SpellingReason;
///
/// let reason = SpellingReason::Correction;
///
/// assert_eq!(reason.name(), "typo");
/// assert_eq!(format!("{reason}"), "typo");
/// assert!(reason.is_certain());
/// assert!(reason.is_fixable());
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "kebab-case"))]
pub enum SpellingReason {
    /// The dictionary and the word lists do not hold the word, in any casing.
    ///
    /// The suggestions are near-misses from the dictionary, and may be empty or wrong.
    #[default]
    Unknown,

    /// The word is known, written with a capitalization the project did not choose.
    Capitalization,

    /// The project requires the word to be replaced with another.
    #[cfg_attr(feature = "serde", serde(rename = "replace"))]
    Replacement,

    /// The word is a known misspelling, and the corpus says what it is a misspelling of.
    Correction,

    /// The project forbids the word outright, and names no replacement for it.
    ///
    /// Unlike the other reasons this one is not a spelling verdict but a policy: the word may be
    /// spelled correctly and still be refused. It carries no suggestion, because a term is forbidden
    /// precisely when no single substitute is right, and it is never fixed unattended.
    Forbidden,
}

impl SpellingReason {
    /// The one-word name a report uses for this reason.
    ///
    /// See [`SpellingReason`] for naming and formatting examples.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "spelling",
            Self::Capitalization => "capitalization",
            Self::Replacement => "replace",
            Self::Correction => "typo",
            Self::Forbidden => "forbidden",
        }
    }

    /// Whether the correction behind the finding is a fact rather than a guess.
    ///
    /// True for a capitalization, a configured replacement, and a known misspelling, whose answers were each
    /// written down by somebody. This is what `spellotron fix --certain` filters on, and the
    /// question it answers is "did somebody check this answer, or did something compute it just
    /// now?".
    ///
    /// See [`SpellingReason`] for a certainty example.
    #[must_use]
    pub const fn is_certain(self) -> bool {
        matches!(self, Self::Capitalization | Self::Replacement | Self::Correction)
    }

    /// Whether a replacement may be offered for this kind of spelling finding.
    ///
    /// True for every reason except a forbidden term, which names no substitute by design. An
    /// individual finding of a fixable reason may still have no suggestions, so callers deciding
    /// whether a finding is actionable should check both.
    ///
    /// See [`SpellingReason`] for an example that checks whether a finding is fixable.
    #[must_use]
    pub const fn is_fixable(self) -> bool {
        match self {
            Self::Unknown | Self::Capitalization | Self::Replacement | Self::Correction => true,
            Self::Forbidden => false,
        }
    }

    /// Whether this is the reason a finding has when nothing more is known about it.
    ///
    /// Only `serde` asks: the ordinary case is left out of the serialized form so that adding this
    /// field did not change what a consumer of an ordinary finding sees.
    #[cfg(feature = "serde")]
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's `skip_serializing_if` hands the field by reference"
    )]
    const fn is_ordinary(&self) -> bool {
        matches!(*self, Self::Unknown)
    }
}

impl Display for SpellingReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A word the dictionary did not recognize, and what it might have been.
///
/// Constructors retain the source word and [`Span`], while methods expose report-ready spelling
/// evidence. Specialized constructors select the appropriate [`SpellingReason`] and certainty
/// semantics.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::{Misspelling, Span, SpellingReason};
///
/// let suggestions = ["world".to_string(), "word".to_string()];
/// let mut finding = Misspelling::new("wrold", Span::new(6, 11), &suggestions);
/// finding.rank_suggestions(|candidate| usize::from(candidate == "world"));
///
/// assert_eq!(finding.word(), "wrold");
/// assert_eq!(finding.span(), Span::new(6, 11));
/// assert_eq!(finding.reason(), SpellingReason::Unknown);
/// assert_eq!(finding.suggestions().next(), Some("world"));
/// assert_eq!(finding.expected(), None);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Misspelling {
    word: CompactString,
    span: Span,

    /// Shared with the suggestion cache and the corpus answer it came from, so a repeated word
    /// does not copy its suggestions into every finding.
    suggestions: Arc<[CompactString]>,

    /// Why the word was reported, which decides how a report words it.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "SpellingReason::is_ordinary"))]
    reason: SpellingReason,

    /// The form the word should have had, when it is known: the right capitalization of a word
    /// written in the wrong case, or a configured replacement.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    expected: Option<CompactString>,
}

impl Misspelling {
    /// Records `word` at `span`, with `suggestions` in the order they should be offered.
    ///
    /// See [`Misspelling`] for construction and inspection examples.
    #[must_use]
    pub fn new(word: &str, span: Span, suggestions: &[String]) -> Self {
        Self::suggested(word, span, suggestions.iter().map(CompactString::new).collect())
    }

    pub(crate) fn suggested(word: &str, span: Span, suggestions: Arc<[CompactString]>) -> Self {
        Self {
            word: CompactString::new(word),
            span,
            suggestions,
            reason: SpellingReason::Unknown,
            expected: None,
        }
    }

    /// Records a known misspelling and its corpus corrections.
    ///
    /// Corrections are retained best first. A single correction is also the expected form, making
    /// it fixable without asking: the corpus is a list of checked answers rather than near-misses.
    /// Several corrections are offered and none is expected, because only the author can settle
    /// which of two different words was intended.
    ///
    /// See [`Misspelling`] for construction and inspection examples.
    #[must_use]
    pub fn corrected(word: &str, span: Span, corrections: &[String]) -> Self {
        Self::corrected_by(word, span, corrections.iter().map(CompactString::new).collect())
    }

    pub(crate) fn corrected_by(word: &str, span: Span, corrections: Arc<[CompactString]>) -> Self {
        let expected = match &*corrections {
            [only] => Some(only.clone()),
            _ => None,
        };

        Self {
            word: CompactString::new(word),
            span,
            suggestions: corrections,
            reason: SpellingReason::Correction,
            expected,
        }
    }

    /// Records a word with the wrong capitalization.
    ///
    /// The finding retains `word` and `span`. `expected` is both the correction and all the advice,
    /// so it is the sole suggestion. Offering dictionary near-misses alongside a known-right form
    /// would bury the answer among guesses.
    ///
    /// See [`Misspelling`] for construction and inspection examples.
    #[must_use]
    pub fn miscapitalized(word: &str, span: Span, expected: &str) -> Self {
        Self {
            word: CompactString::new(word),
            span,
            suggestions: Arc::new([CompactString::new(expected)]),
            reason: SpellingReason::Capitalization,
            expected: Some(CompactString::new(expected)),
        }
    }

    /// Records a word and its required replacement.
    ///
    /// The finding retains `word` and `span`. `replacement` is a form the project declared correct,
    /// so it is both the sole suggestion and the expected form. Setting `expected` makes the
    /// finding automatically fixable, while omitting dictionary guesses keeps the mandated answer
    /// prominent.
    ///
    /// See [`Misspelling`] for construction and inspection examples.
    #[must_use]
    pub fn flagged(word: &str, span: Span, replacement: &str) -> Self {
        let replacement = (!replacement.is_empty()).then(|| CompactString::new(replacement));

        Self {
            word: CompactString::new(word),
            span,
            suggestions: replacement.iter().cloned().collect(),
            reason: SpellingReason::Replacement,
            expected: replacement,
        }
    }

    /// Records a word the project forbids outright.
    ///
    /// The finding retains `word` and `span` and carries nothing else: no suggestion, because a
    /// forbidden term is refused precisely when no single replacement is right, and no expected
    /// form, so unattended fixing has nothing to write and leaves it alone. Correcting it is a
    /// separate, explicit decision the project records elsewhere.
    ///
    /// See [`Misspelling`] for construction and inspection examples.
    #[must_use]
    pub fn forbidden(word: &str, span: Span) -> Self {
        Self {
            word: CompactString::new(word),
            span,
            suggestions: Arc::new([]),
            reason: SpellingReason::Forbidden,
            expected: None,
        }
    }

    /// Reorders the suggestions, best first, by the score `rank` gives each of them.
    ///
    /// A stable sort, so suggestions the scorer cannot tell apart keep the order they arrived in:
    /// the dictionary's own notion of nearness is the tie-break rather than something thrown away.
    /// This is how a caller that knows something the dictionary does not — which of these words
    /// this project actually uses — puts that knowledge in front of the reader without the
    /// dictionary having to know about it.
    ///
    /// See [`Misspelling`] for a ranking example.
    pub fn rank_suggestions(&mut self, rank: impl Fn(&str) -> usize) {
        if !self.suggestions.is_sorted_by_key(|suggestion| Reverse(rank(suggestion.as_str()))) {
            Arc::make_mut(&mut self.suggestions).sort_by_key(|suggestion| Reverse(rank(suggestion.as_str())));
        }
    }

    /// Why the word was reported.
    ///
    /// See [`SpellingReason`] for interpretation and formatting examples.
    #[must_use]
    pub const fn reason(&self) -> SpellingReason {
        self.reason
    }

    /// The word as it appears in the source.
    ///
    /// See [`Misspelling`] for complete finding inspection.
    #[must_use]
    pub fn word(&self) -> &str {
        self.word.as_str()
    }

    /// Where the word sits in the file.
    ///
    /// See [`Misspelling`] for complete finding inspection.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    /// The form the word should have had, when the checker knows one.
    ///
    /// This is what separates "you spelled this wrongly" from "you wrote this in the wrong case"
    /// or "you may not use this word here", which are different mistakes with different fixes and
    /// deserve different messages. A word with no expected form has only guesses behind it.
    ///
    /// See [`Misspelling`] for complete finding inspection.
    #[must_use]
    pub fn expected(&self) -> Option<&str> {
        self.expected.as_deref()
    }

    /// What the word might have been, best first.
    ///
    /// May be empty. A word far enough from anything in the dictionary has no plausible
    /// correction, and inventing one would be worse than admitting it.
    ///
    /// See [`Misspelling`] for iteration and ranking examples.
    pub fn suggestions(&self) -> impl ExactSizeIterator<Item = &str> {
        self.suggestions.iter().map(CompactString::as_str)
    }
}
