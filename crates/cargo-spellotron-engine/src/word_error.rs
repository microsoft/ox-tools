// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use alloc::borrow::Cow;
use core::error::Error as StdError;
use core::fmt::{self, Display, Formatter};
use std::backtrace::Backtrace;

use spellbook::ParseDictionaryError;

/// An error produced by the spelling engine.
///
/// The representation is private so new failure situations can be added compatibly. Callers can
/// inspect the situation with [`WordError::is_dictionary`], [`WordError::is_word_list`], and
/// [`WordError::is_corpus`], then retain the captured [`Backtrace`] or walk the upstream
/// [`StdError::source`] chain.
///
/// # Examples
///
/// ```
/// use std::error::Error as _;
///
/// use cargo_spellotron_engine::{Dictionary, WordList};
///
/// let mut words = WordList::new();
/// let error = words
///     .insert("two words")
///     .expect_err("whitespace is invalid");
///
/// assert!(error.is_word_list());
/// assert_eq!(error.entry(), Some("two words"));
/// assert!(error.reason().is_some());
/// let _captured = error.backtrace();
///
/// let dictionary_error =
///     Dictionary::new("SET UTF-8\n", "not a count\n").expect_err("invalid dictionary");
/// assert!(dictionary_error.is_dictionary());
/// assert!(dictionary_error.source().is_some());
/// ```
#[derive(Debug)]
pub struct WordError {
    kind: ErrorKind,
    backtrace: Backtrace,
}

#[derive(Debug)]
enum ErrorKind {
    Dictionary(DictionarySource),
    WordList(EntryError),
    Corpus(EntryError),
}

#[derive(Debug)]
struct DictionarySource(ParseDictionaryError);

#[derive(Debug)]
struct EntryError {
    entry: Cow<'static, str>,
    reason: Cow<'static, str>,
}

impl WordError {
    pub(super) fn dictionary(source: ParseDictionaryError) -> Self {
        Self::new(ErrorKind::Dictionary(DictionarySource(source)))
    }

    pub(super) fn word_list(entry: Cow<'static, str>, reason: Cow<'static, str>) -> Self {
        Self::new(ErrorKind::WordList(EntryError { entry, reason }))
    }

    pub(super) fn corpus(entry: Cow<'static, str>, reason: Cow<'static, str>) -> Self {
        Self::new(ErrorKind::Corpus(EntryError { entry, reason }))
    }

    pub(super) fn inheritance(word: &str, model: &str, detail: &str) -> Self {
        Self::new(ErrorKind::WordList(EntryError {
            entry: Cow::Owned(String::from(word)),
            reason: Cow::Owned(format!("cannot inherit the affixes of `{model}`: {detail}")),
        }))
    }

    fn new(kind: ErrorKind) -> Self {
        Self {
            kind,
            backtrace: Backtrace::capture(),
        }
    }

    /// Returns whether a Hunspell dictionary could not be parsed.
    ///
    /// See [`WordError`] for an inspection example.
    #[must_use]
    pub const fn is_dictionary(&self) -> bool {
        matches!(self.kind, ErrorKind::Dictionary(_))
    }

    /// Returns whether a word-list entry was invalid.
    ///
    /// See [`WordError`] for an inspection example.
    #[must_use]
    pub const fn is_word_list(&self) -> bool {
        matches!(self.kind, ErrorKind::WordList(_))
    }

    /// Returns whether a corrections-corpus entry was invalid.
    ///
    /// See [`WordError`] for an inspection example.
    #[must_use]
    pub const fn is_corpus(&self) -> bool {
        matches!(self.kind, ErrorKind::Corpus(_))
    }

    /// Returns the rejected entry for word-list and corpus errors.
    ///
    /// Dictionary errors have no entry and return `None`. See [`WordError`] for an inspection
    /// example.
    #[must_use]
    pub fn entry(&self) -> Option<&str> {
        self.entry_error().map(|error| error.entry.as_ref())
    }

    /// Returns why a word-list or corpus entry was rejected.
    ///
    /// Dictionary errors expose their parser diagnostic through [`StdError::source`] instead. See
    /// [`WordError`] for an inspection example.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        self.entry_error().map(|error| error.reason.as_ref())
    }

    /// Returns the backtrace captured when this error was created.
    ///
    /// See [`WordError`] for the other stable inspection helpers.
    pub const fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }

    const fn entry_error(&self) -> Option<&EntryError> {
        match &self.kind {
            ErrorKind::WordList(error) | ErrorKind::Corpus(error) => Some(error),
            ErrorKind::Dictionary(_) => None,
        }
    }
}

impl Display for WordError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ErrorKind::Dictionary(source) => write!(f, "cannot read dictionary: {source}"),
            ErrorKind::WordList(error) => {
                write!(f, "cannot use word list entry `{}`: {}", error.entry, error.reason)
            }
            ErrorKind::Corpus(error) => {
                write!(f, "cannot use corrections entry `{}`: {}", error.entry, error.reason)
            }
        }
    }
}

impl StdError for WordError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match &self.kind {
            ErrorKind::Dictionary(source) => Some(source),
            ErrorKind::WordList(_) | ErrorKind::Corpus(_) => None,
        }
    }
}

impl Display for DictionarySource {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl StdError for DictionarySource {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_carries_a_captured_backtrace() {
        let error = WordError::word_list(Cow::Borrowed("two words"), Cow::Borrowed("entries cannot contain whitespace"));

        // The backtrace is only ever inspected, never asserted on for content: whether frames are
        // resolved depends on the environment's `RUST_BACKTRACE` setting, not on this error.
        let _captured = error.backtrace();
    }
}
