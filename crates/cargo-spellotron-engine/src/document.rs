// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::path::Path;

use crate::{Error, Language};

/// Source text and the language used to extract its checkable regions.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::{Document, Language};
///
/// let document = Document::new(Language::Rust, "/// hello world\nfn main() {}");
/// assert_eq!(document.language(), Language::Rust);
/// assert!(document.source().contains("hello"));
///
/// let inferred = Document::from_path("lib.rs", "fn main() {}").unwrap();
/// assert_eq!(inferred.language(), Language::Rust);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Document<'a> {
    language: Language,
    source: &'a str,
}

impl<'a> Document<'a> {
    /// Creates a document whose language is already known.
    ///
    /// See [`Document`] for construction examples.
    #[must_use]
    pub const fn new(language: Language, source: &'a str) -> Self {
        Self { language, source }
    }

    /// Creates a document by inferring its language from `path`.
    ///
    /// This does not read the path. The caller remains responsible for obtaining the source text.
    ///
    /// # Errors
    ///
    /// Returns an error when the path has no recognized extension or file name.
    pub fn from_path(path: impl AsRef<Path>, source: &'a str) -> Result<Self, Error> {
        let path = path.as_ref();
        let language = Language::from_path(path).ok_or_else(|| Error::unknown_language(path.to_owned()))?;

        Ok(Self::new(language, source))
    }

    /// The source language.
    ///
    /// See [`Document`] for construction examples.
    #[must_use]
    pub const fn language(self) -> Language {
        self.language
    }

    /// The complete source text.
    ///
    /// See [`Document`] for construction examples.
    #[must_use]
    pub const fn source(self) -> &'a str {
        self.source
    }
}
