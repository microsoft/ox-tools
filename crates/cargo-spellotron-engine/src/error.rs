// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::{self, Display, Formatter};
use std::backtrace::Backtrace;
use std::error;
use std::path::{Path, PathBuf};

use crate::WordError;

/// An error constructing a checker or document.
///
/// The representation is private so new failure situations can be added compatibly. Callers can
/// inspect the situation with [`Error::is_dictionary`] and [`Error::is_unknown_language`], then
/// retrieve the path with [`Error::path`] or walk the upstream [`error::Error::source`] chain.
///
/// # Examples
///
/// ```
/// use std::error::Error as _;
///
/// use cargo_spellotron_engine::{Checker, Document};
///
/// let error = Checker::from_dictionary("not an affix file", "not a dictionary")
///     .expect_err("invalid dictionary");
/// assert!(error.is_dictionary());
/// assert!(error.source().is_some());
/// assert!(error.path().is_none());
/// let _captured = error.backtrace();
///
/// let error = Document::from_path("LICENSE", "hello").expect_err("unknown language");
/// assert!(error.is_unknown_language());
/// assert!(error.path().is_some());
/// ```
#[derive(Debug)]
pub struct Error {
    kind: Box<ErrorKind>,
    backtrace: Backtrace,
}

#[derive(Debug)]
enum ErrorKind {
    Dictionary(WordError),
    UnknownLanguage(PathBuf),
}

impl Error {
    pub(super) fn dictionary(source: WordError) -> Self {
        Self {
            kind: Box::new(ErrorKind::Dictionary(source)),
            backtrace: Backtrace::capture(),
        }
    }

    pub(super) fn unknown_language(path: PathBuf) -> Self {
        Self {
            kind: Box::new(ErrorKind::UnknownLanguage(path)),
            backtrace: Backtrace::capture(),
        }
    }

    /// Returns whether a Hunspell dictionary could not be parsed.
    ///
    /// See [`Error`] for an inspection example.
    #[must_use]
    pub const fn is_dictionary(&self) -> bool {
        matches!(*self.kind, ErrorKind::Dictionary(_))
    }

    /// Returns whether a path did not identify a supported source language.
    ///
    /// See [`Error`] for an inspection example.
    #[must_use]
    pub const fn is_unknown_language(&self) -> bool {
        matches!(*self.kind, ErrorKind::UnknownLanguage(_))
    }

    /// The path associated with this error, if any.
    ///
    /// Unknown-language errors carry the unrecognized path. Dictionary errors have no path and
    /// return `None`.
    ///
    /// See [`Error`] for an inspection example.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self.kind.as_ref() {
            ErrorKind::UnknownLanguage(path) => Some(path),
            ErrorKind::Dictionary(_) => None,
        }
    }

    /// Returns the backtrace captured when this error was created.
    ///
    /// See [`Error`] for the other stable inspection helpers.
    pub const fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.kind.as_ref() {
            ErrorKind::Dictionary(error) => Display::fmt(error, f),
            ErrorKind::UnknownLanguage(path) => {
                write!(f, "cannot determine the source language for `{}`", path.display())
            }
        }
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self.kind.as_ref() {
            ErrorKind::Dictionary(error) => Some(error),
            ErrorKind::UnknownLanguage(_) => None,
        }
    }
}

impl From<WordError> for Error {
    fn from(error: WordError) -> Self {
        Self::dictionary(error)
    }
}
