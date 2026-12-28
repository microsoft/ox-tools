// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{Word, WordList};

/// Selects which words are checked and how many suggestions are produced.
///
/// Every setting exists to keep findings useful: short fragments, acronyms, and identifiers with
/// digits are usually code rather than prose, while the allow list records project vocabulary.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::{Policy, Span, Word, WordList};
///
/// let mut allowed = WordList::new();
/// allowed.insert("spellotron")?;
///
/// let policy = Policy::builder()
///     .minimum_word_length(2)
///     .skip_acronyms(false)
///     .skip_words_with_digits(true)
///     .maximum_suggestions(3)
///     .allowed_words(allowed)
///     .build();
///
/// assert_eq!(policy.minimum_word_length(), 2);
/// assert!(!policy.admits(&Word::new("spellotron", Span::new(0, 9))));
/// # Ok::<(), cargo_spellotron_engine::WordError>(())
/// ```
///
/// Fields are intentionally private; configuration goes through the builder:
///
/// ```compile_fail
/// use cargo_spellotron_engine::Policy;
///
/// let mut policy = Policy::default();
/// policy.min_length = 1;
/// ```
#[derive(Debug, Clone)]
pub struct Policy {
    min_length: usize,
    skip_all_caps: bool,
    skip_with_digits: bool,
    max_suggestions: usize,
    allowed: WordList,
}

/// Builds a [`Policy`] with domain-specific, chainable settings.
///
/// See [`Policy`] for a complete builder example.
#[derive(Debug, Clone, Default)]
pub struct PolicyBuilder {
    policy: Policy,
}

impl Policy {
    /// Creates a policy with the defaults.
    ///
    /// See [`Policy`] for customization through [`Policy::builder`].
    #[must_use]
    // #[gamma::skip(fn_value.default, tag = "equivalent", reason = "Self::default()/PolicyBuilder::default() and inferred Default::default() call the same trait implementation and have identical effects.")]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a policy builder with the defaults.
    ///
    /// See [`Policy`] for a complete builder example.
    #[must_use]
    // #[gamma::skip(fn_value.default, tag = "equivalent", reason = "Self::default()/PolicyBuilder::default() and inferred Default::default() call the same trait implementation and have identical effects.")]
    pub fn builder() -> PolicyBuilder {
        PolicyBuilder::default()
    }

    /// Returns the minimum character length checked.
    ///
    /// See [`Policy`] for configuration and admission examples.
    #[must_use]
    pub const fn minimum_word_length(&self) -> usize {
        self.min_length
    }

    /// Returns whether all-uppercase words are skipped.
    ///
    /// See [`Policy`] for configuration and admission examples.
    #[must_use]
    pub const fn skips_acronyms(&self) -> bool {
        self.skip_all_caps
    }

    /// Returns whether words containing digits are skipped.
    ///
    /// See [`Policy`] for configuration and admission examples.
    #[must_use]
    pub const fn skips_words_with_digits(&self) -> bool {
        self.skip_with_digits
    }

    /// Returns the maximum suggestions produced for one misspelling.
    ///
    /// See [`Policy`] for a complete builder example.
    #[must_use]
    pub const fn maximum_suggestions(&self) -> usize {
        self.max_suggestions
    }

    /// Returns the project words accepted without a dictionary lookup.
    ///
    /// See [`Policy`] for a complete allow-list example.
    #[must_use]
    pub const fn allowed_words(&self) -> &WordList {
        &self.allowed
    }

    /// Returns whether `word` should be looked up.
    ///
    /// See [`Policy`] for a complete admission example.
    #[must_use]
    pub fn admits(&self, word: &Word<'_>) -> bool {
        self.admits_shape(word) && !self.allowed.contains(word.text())
    }

    /// Returns whether `word` has a shape worth checking.
    ///
    /// Unlike [`Policy::admits`], this method does not consult the allow list. This distinction is
    /// useful when observing every selected token, including words the project explicitly allowed.
    ///
    /// See [`Policy`] for a complete admission example.
    #[must_use]
    pub fn admits_shape(&self, word: &Word<'_>) -> bool {
        let shape = word.shape();

        if shape.char_len < self.min_length {
            return false;
        }

        if self.skip_all_caps && shape.is_all_caps {
            return false;
        }

        !(self.skip_with_digits && shape.has_digit)
    }
}

impl PolicyBuilder {
    /// Sets the minimum number of characters a checked word must contain.
    ///
    /// See [`Policy`] for a complete builder example.
    #[must_use]
    pub const fn minimum_word_length(mut self, minimum: usize) -> Self {
        self.policy.min_length = minimum;
        self
    }

    /// Sets whether all-uppercase words are skipped as acronyms.
    ///
    /// See [`Policy`] for a complete builder example.
    #[must_use]
    pub const fn skip_acronyms(mut self, skip: bool) -> Self {
        self.policy.skip_all_caps = skip;
        self
    }

    /// Sets whether words containing digits are skipped.
    ///
    /// See [`Policy`] for a complete builder example.
    #[must_use]
    pub const fn skip_words_with_digits(mut self, skip: bool) -> Self {
        self.policy.skip_with_digits = skip;
        self
    }

    /// Sets the maximum suggestions produced for one misspelling.
    ///
    /// See [`Policy`] for a complete builder example.
    #[must_use]
    pub const fn maximum_suggestions(mut self, maximum: usize) -> Self {
        self.policy.max_suggestions = maximum;
        self
    }

    /// Sets the words accepted without a dictionary lookup.
    ///
    /// See [`Policy`] for a complete builder example.
    #[must_use]
    pub fn allowed_words(mut self, words: WordList) -> Self {
        self.policy.allowed = words;
        self
    }

    /// Builds the configured policy.
    ///
    /// See [`Policy`] for a complete builder example.
    #[must_use]
    pub fn build(self) -> Policy {
        self.policy
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            min_length: 3,
            skip_all_caps: true,
            skip_with_digits: true,
            max_suggestions: 5,
            allowed: WordList::new(),
        }
    }
}
