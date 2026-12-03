// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

/// Why one word was accepted or rejected.
///
/// A checker is a stack of rules, and a user who disagrees with it wants to know which rule
/// decided, not merely what the answer was. "Why is this word reported here and accepted one
/// directory over?" is answerable from the same walk the checker already performs, and this is
/// what that walk reports when it is asked to explain itself rather than to judge.
///
/// The variants are in the order the rules are applied, and the first one that applies is the
/// answer.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::Verdict;
///
/// let verdict = Verdict::TooShort { min_length: 3 };
///
/// assert!(verdict.is_accepted());
/// assert_eq!(verdict.setting(), Some("options.min-length"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Shorter than the configured floor, so it was never looked up.
    TooShort {
        /// The floor in force.
        min_length: usize,
    },

    /// Written in capitals, and acronyms are being skipped.
    AllCaps,

    /// Contains a digit, and such words are being skipped.
    HasDigit,

    /// Listed in the project's word list.
    Allowed,

    /// The dictionary knows it.
    Known,

    /// Known only in another casing.
    Miscapitalized {
        /// The casing the dictionary has.
        expected: String,
    },

    /// A known misspelling, from the corpus.
    KnownMisspelling {
        /// What it is a misspelling of.
        corrections: Vec<String>,
    },

    /// Unknown to everything, with whatever the dictionary could suggest.
    Unknown {
        /// The suggestions, best first.
        suggestions: Vec<String>,
    },
}

impl Verdict {
    /// Whether the word would pass a check unremarked.
    ///
    /// The three skip rules count as accepting: the word is not reported, which is what a caller
    /// asking this question means by accepted, even though nothing ever looked it up.
    ///
    /// See [`Verdict`] for an accepted-word example.
    #[must_use]
    pub const fn is_accepted(&self) -> bool {
        matches!(
            self,
            Self::TooShort { .. } | Self::AllCaps | Self::HasDigit | Self::Allowed | Self::Known
        )
    }

    /// The setting that decided, where one did.
    ///
    /// Written as it would be in a configuration file, so that the answer names the line to edit.
    ///
    /// See [`Verdict`] for a configuration-setting example.
    #[must_use]
    pub const fn setting(&self) -> Option<&'static str> {
        match *self {
            Self::TooShort { .. } => Some("options.min-length"),
            Self::AllCaps => Some("options.skip-acronyms"),
            Self::HasDigit => Some("options.skip-words-with-digits"),
            Self::Allowed => Some("vocabulary.word-files"),
            Self::KnownMisspelling { .. } => Some("vocabulary.use-builtin-english-corrections"),
            Self::Known | Self::Miscapitalized { .. } | Self::Unknown { .. } => None,
        }
    }
}
