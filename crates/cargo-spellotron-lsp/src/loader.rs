// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::error::Error;
use core::fmt;
use std::backtrace::Backtrace;
use std::{fs, io};

use lsp_types::Uri;

use crate::path_of;

/// A failure to load a saved document.
///
/// The URI and original source remain available for logging or a user-facing notification.
///
/// # Example
///
/// ```
/// use core::error::Error as _;
/// use core::str::FromStr as _;
///
/// use cargo_spellotron_lsp::DocumentLoadError;
/// use lsp_types::Uri;
///
/// let uri = Uri::from_str("memory:///broken.rs")?;
/// let error = DocumentLoadError::new(uri.clone(), std::io::Error::other("offline"));
///
/// assert_eq!(error.uri(), &uri);
/// assert_eq!(
///     error.source().expect("the I/O cause").to_string(),
///     "offline"
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct DocumentLoadError {
    uri: Uri,
    source: Box<dyn Error + Send + Sync>,
    backtrace: Box<Backtrace>,
}

impl DocumentLoadError {
    /// Creates an error for `uri` while preserving its source.
    ///
    /// See the [`DocumentLoadError` example](DocumentLoadError#example).
    pub fn new(uri: Uri, source: impl Error + Send + Sync + 'static) -> Self {
        Self {
            uri,
            source: Box::new(source),
            backtrace: Box::new(Backtrace::capture()),
        }
    }

    /// The document that could not be loaded.
    ///
    /// See the [`DocumentLoadError` example](DocumentLoadError#example).
    #[must_use]
    pub const fn uri(&self) -> &Uri {
        &self.uri
    }

    /// The underlying loader failure.
    ///
    /// See the [`DocumentLoadError` example](DocumentLoadError#example).
    #[must_use]
    pub fn cause(&self) -> &(dyn Error + Send + Sync + 'static) {
        self.source.as_ref()
    }

    /// The backtrace captured when loading failed.
    ///
    /// See the [`DocumentLoadError` example](DocumentLoadError#example).
    pub const fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for DocumentLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "could not load saved document `{}`: {}", self.uri.as_str(), self.source)
    }
}

impl Error for DocumentLoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause())
    }
}

/// Loads saved documents that the editor has not opened.
///
/// Implementations may read a native filesystem, an editor-owned virtual filesystem, or an
/// in-memory test repository.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::{DocumentLoadError, DocumentLoader};
/// use lsp_types::Uri;
///
/// struct Memory(&'static str);
///
/// impl DocumentLoader for Memory {
///     fn load(&mut self, _uri: &Uri) -> Result<Option<String>, DocumentLoadError> {
///         Ok(Some(self.0.to_owned()))
///     }
/// }
/// ```
pub trait DocumentLoader: Send {
    /// Loads the latest saved text, or `None` when the URI has no readable document.
    ///
    /// See the [`DocumentLoader` example](DocumentLoader#example).
    ///
    /// # Errors
    ///
    /// Returns [`DocumentLoadError`] when the document exists but cannot be loaded.
    fn load(&mut self, uri: &Uri) -> Result<Option<String>, DocumentLoadError>;
}

/// The native filesystem loader used by [`crate::Server::new`].
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::NativeDocumentLoader;
///
/// let loader = NativeDocumentLoader;
/// assert_eq!(format!("{loader:?}"), "NativeDocumentLoader");
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeDocumentLoader;

impl DocumentLoader for NativeDocumentLoader {
    fn load(&mut self, uri: &Uri) -> Result<Option<String>, DocumentLoadError> {
        let Some(path) = path_of(uri) else {
            return Ok(None);
        };

        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(DocumentLoadError::new(uri.clone(), error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::error::Error as _;
    use core::str::FromStr as _;
    use std::io;

    use lsp_types::Uri;

    use super::{DocumentLoadError, DocumentLoader as _, NativeDocumentLoader};

    fn file_uri(path: &str) -> Uri {
        super::super::server::file_uri(camino::Utf8Path::new(path)).expect("the fixture path produces a valid file URI")
    }

    #[test]
    fn a_load_error_exposes_its_uri_cause_and_backtrace() {
        let uri = Uri::from_str("memory:///broken.rs").expect("a valid URI");
        let error = DocumentLoadError::new(uri.clone(), io::Error::other("offline"));

        assert_eq!(error.uri(), &uri);
        assert_eq!(error.cause().to_string(), "offline");
        assert_eq!(error.source().expect("the I/O cause").to_string(), "offline");
        let _ = error.backtrace();
    }

    #[test]
    fn the_native_loader_reads_an_existing_readable_file() {
        let uri = file_uri(&format!("{}/Cargo.toml", env!("CARGO_MANIFEST_DIR")));

        let text = NativeDocumentLoader
            .load(&uri)
            .expect("a readable file loads without error")
            .expect("the file exists");

        assert!(text.contains("cargo-spellotron-lsp"), "{text}");
    }

    #[test]
    fn the_native_loader_reports_a_missing_file_as_no_document() {
        let uri = file_uri(&format!("{}/this-file-does-not-exist-for-tests.rs", env!("CARGO_MANIFEST_DIR")));

        assert_eq!(NativeDocumentLoader.load(&uri).expect("a missing file is not an error"), None);
    }

    #[test]
    fn the_native_loader_reports_an_unreadable_path_as_a_load_error() {
        // A directory cannot be read as a string, which gives a real I/O error whose kind is not
        // `NotFound` — the branch a plain missing-file test cannot reach.
        let uri = file_uri(env!("CARGO_MANIFEST_DIR"));

        let error = NativeDocumentLoader.load(&uri).expect_err("a directory is not readable as text");

        assert_eq!(error.uri(), &uri);
    }
}
