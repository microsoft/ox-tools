// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::error::Error;
use core::fmt;
use std::backtrace::Backtrace;

use lsp_server::ProtocolError;

/// A failure while initializing an LSP connection.
///
/// The stage helpers let a host decide whether to retry the connection or report incompatible
/// client parameters without depending on the underlying protocol and JSON error types.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::InitializeError;
///
/// fn report(error: &InitializeError) {
///     if error.is_handshake() {
///         eprintln!("the client disconnected during initialization");
///     }
///
///     eprintln!("{error}\n{}", error.backtrace());
/// }
/// ```
#[derive(Debug)]
pub struct InitializeError {
    kind: InitializeErrorKind,
    backtrace: Backtrace,
}

#[derive(Debug)]
enum InitializeErrorKind {
    Capabilities(serde_json::Error),
    Handshake(ProtocolError),
    Parameters(serde_json::Error),
}

impl InitializeError {
    pub(crate) fn capabilities(source: serde_json::Error) -> Self {
        Self {
            kind: InitializeErrorKind::Capabilities(source),
            backtrace: Backtrace::capture(),
        }
    }

    pub(crate) fn handshake(source: ProtocolError) -> Self {
        Self {
            kind: InitializeErrorKind::Handshake(source),
            backtrace: Backtrace::capture(),
        }
    }

    pub(crate) fn parameters(source: serde_json::Error) -> Self {
        Self {
            kind: InitializeErrorKind::Parameters(source),
            backtrace: Backtrace::capture(),
        }
    }

    /// Whether server capabilities could not be serialized.
    ///
    /// See the [`InitializeError` example](InitializeError#example).
    #[must_use]
    pub const fn is_capability_serialization(&self) -> bool {
        matches!(&self.kind, InitializeErrorKind::Capabilities(_))
    }

    /// Whether the protocol handshake with the client failed.
    ///
    /// See the [`InitializeError` example](InitializeError#example).
    #[must_use]
    pub const fn is_handshake(&self) -> bool {
        matches!(&self.kind, InitializeErrorKind::Handshake(_))
    }

    /// Whether the client's initialization parameters were invalid.
    ///
    /// See the [`InitializeError` example](InitializeError#example).
    #[must_use]
    pub const fn is_invalid_parameters(&self) -> bool {
        matches!(&self.kind, InitializeErrorKind::Parameters(_))
    }

    /// The backtrace captured when initialization failed.
    ///
    /// See the [`InitializeError` example](InitializeError#example).
    pub const fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for InitializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            InitializeErrorKind::Capabilities(source) => {
                write!(f, "could not serialize server capabilities: {source}")
            }
            InitializeErrorKind::Handshake(source) => {
                write!(f, "the LSP initialization handshake failed: {source}")
            }
            InitializeErrorKind::Parameters(source) => {
                write!(f, "the client sent invalid initialization parameters: {source}")
            }
        }
    }
}

impl Error for InitializeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            InitializeErrorKind::Capabilities(source) | InitializeErrorKind::Parameters(source) => Some(source),
            InitializeErrorKind::Handshake(source) => Some(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::error::Error as _;

    use super::InitializeError;
    use crate::error::support::{broken_json, protocol_error};

    #[test]
    fn a_capability_serialization_failure_reports_its_stage_and_cause() {
        let error = InitializeError::capabilities(broken_json());

        assert!(error.is_capability_serialization());
        assert!(!error.is_handshake());
        assert!(!error.is_invalid_parameters());
        assert!(error.to_string().starts_with("could not serialize server capabilities:"));
        assert!(error.source().is_some());
        let _ = error.backtrace();
    }

    #[test]
    fn a_handshake_failure_reports_its_stage_and_cause() {
        let error = InitializeError::handshake(protocol_error());

        assert!(error.is_handshake());
        assert!(!error.is_capability_serialization());
        assert!(!error.is_invalid_parameters());
        assert!(error.to_string().starts_with("the LSP initialization handshake failed:"));
        assert!(error.source().is_some());
        let _ = error.backtrace();
    }

    #[test]
    fn an_invalid_parameters_failure_reports_its_stage_and_cause() {
        let error = InitializeError::parameters(broken_json());

        assert!(error.is_invalid_parameters());
        assert!(!error.is_capability_serialization());
        assert!(!error.is_handshake());
        assert!(error.to_string().starts_with("the client sent invalid initialization parameters:"));
        assert!(error.source().is_some());
        let _ = error.backtrace();
    }
}
