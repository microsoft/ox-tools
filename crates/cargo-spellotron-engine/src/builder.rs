// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::options::DEFAULT_SEGMENTS;
use crate::{Checker, Corpus, Dictionary, Policy, SegmentKind, Tokenizer, WordChecker};

/// Builds a document checker without exposing application configuration.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::{Checker, Dictionary, SegmentKind};
///
/// let dictionary = Dictionary::new("SET UTF-8\n", "3\nhello\nworld\nreads\n")?;
/// let checker = Checker::builder(dictionary)
///     .segments([SegmentKind::DocComment])
///     .replacement("wrold", "world")
///     .honor_suppressions(true)
///     .build();
///
/// let diagnostics = checker.check_source(
///     cargo_spellotron_engine::Language::Rust,
///     "/// hello wrold\nfn reads() {}",
/// );
/// assert_eq!(diagnostics.len(), 1);
/// assert_eq!(diagnostics[0].word(), "wrold");
/// # Ok::<(), cargo_spellotron_engine::Error>(())
/// ```
#[derive(Debug)]
pub struct CheckerBuilder {
    dictionary: Dictionary,
    policy: Policy,
    tokenizer: Tokenizer,
    corpus: Corpus,
    segments: Vec<SegmentKind>,
    replacements: BTreeMap<String, String>,
    honor_suppressions: bool,
}

impl CheckerBuilder {
    /// Starts with Spellotron's default checking policy.
    #[must_use]
    pub(super) fn new(dictionary: Dictionary) -> Self {
        Self {
            dictionary,
            policy: Policy::default(),
            tokenizer: Tokenizer::new(),
            corpus: Corpus::new(),
            segments: DEFAULT_SEGMENTS.to_vec(),
            replacements: BTreeMap::new(),
            honor_suppressions: true,
        }
    }

    /// Replaces the word-admission and suggestion policy.
    ///
    /// See [`CheckerBuilder`] for a complete builder example.
    #[must_use]
    pub fn policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    /// Replaces the tokenizer.
    ///
    /// See [`CheckerBuilder`] for a complete builder example.
    #[must_use]
    pub const fn tokenizer(mut self, tokenizer: Tokenizer) -> Self {
        self.tokenizer = tokenizer;
        self
    }

    /// Adds a corpus of known misspellings and corrections.
    ///
    /// See [`CheckerBuilder`] for a complete builder example.
    #[must_use]
    pub fn corpus(mut self, corpus: Corpus) -> Self {
        self.corpus = corpus;
        self
    }

    /// Checks exactly these kinds of extracted source text.
    ///
    /// See [`CheckerBuilder`] for a complete builder example.
    #[must_use]
    pub fn segments(mut self, segments: impl IntoIterator<Item = SegmentKind>) -> Self {
        self.segments = segments.into_iter().collect();
        self
    }

    /// Reports `word` even when it is in the dictionary.
    ///
    /// An empty replacement reports the word without proposing an edit.
    ///
    /// See [`CheckerBuilder`] for a complete builder example.
    #[must_use]
    pub fn replacement(mut self, word: impl Into<String>, replacement: impl Into<String>) -> Self {
        let _previous = self.replacements.insert(word.into(), replacement.into());
        self
    }

    /// Adds all supplied policy replacements.
    ///
    /// See [`CheckerBuilder`] for a complete builder example.
    #[must_use]
    pub fn replacements(mut self, replacements: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>) -> Self {
        self.replacements.extend(
            replacements
                .into_iter()
                .map(|(word, replacement)| (word.into(), replacement.into())),
        );
        self
    }

    /// Chooses whether `spellotron:ignore` directives are honored.
    ///
    /// See [`CheckerBuilder`] for a complete builder example.
    #[must_use]
    pub const fn honor_suppressions(mut self, honor: bool) -> Self {
        self.honor_suppressions = honor;
        self
    }

    /// Builds a cheap-to-clone checker.
    ///
    /// See [`CheckerBuilder`] for a complete builder example.
    #[must_use]
    pub fn build(self) -> Checker {
        let word_checker = WordChecker::new(self.dictionary, self.policy)
            .with_tokenizer(self.tokenizer)
            .with_corpus(self.corpus);

        Checker::from_parts(
            Arc::new(word_checker),
            self.segments.into(),
            Arc::new(self.replacements),
            self.honor_suppressions,
        )
    }
}
