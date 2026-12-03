// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::error::Error;
use core::fmt;
use std::backtrace::Backtrace;

use lsp_server::ProtocolError;

/// A failure while serving an LSP connection.
///
/// Inspection helpers distinguish a client disconnect from invalid shutdown traffic or an
/// internal serialization failure.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::ServeError;
///
/// fn connection_was_lost(error: &ServeError) -> bool {
///     error.is_connection_closed()
/// }
/// ```
#[derive(Debug)]
pub struct ServeError {
    kind: ServeErrorKind,
    backtrace: Backtrace,
}

#[derive(Debug)]
enum ServeErrorKind {
    Connection(Box<dyn Error + Send + Sync>),
    Protocol(Box<dyn Error + Send + Sync>),
    Serialization(serde_json::Error),
}

#[derive(Debug)]
struct ProtocolViolation(String);

impl fmt::Display for ProtocolViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for ProtocolViolation {}

impl ServeError {
    pub(crate) fn connection(source: impl Error + Send + Sync + 'static) -> Self {
        Self {
            kind: ServeErrorKind::Connection(Box::new(source)),
            backtrace: Backtrace::capture(),
        }
    }

    pub(crate) fn protocol(source: ProtocolError) -> Self {
        Self {
            kind: ServeErrorKind::Protocol(Box::new(source)),
            backtrace: Backtrace::capture(),
        }
    }

    pub(crate) fn protocol_violation(message: impl Into<String>) -> Self {
        Self {
            kind: ServeErrorKind::Protocol(Box::new(ProtocolViolation(message.into()))),
            backtrace: Backtrace::capture(),
        }
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "used to exercise the public error classification API"))]
    pub(crate) fn serialization(source: serde_json::Error) -> Self {
        Self {
            kind: ServeErrorKind::Serialization(source),
            backtrace: Backtrace::capture(),
        }
    }

    /// Whether the client connection closed while a message was being sent.
    ///
    /// See the [`ServeError` example](ServeError#example).
    #[must_use]
    pub const fn is_connection_closed(&self) -> bool {
        matches!(&self.kind, ServeErrorKind::Connection(_))
    }

    /// Whether shutdown traffic violated the LSP protocol.
    ///
    /// See the [`ServeError` example](ServeError#example).
    #[must_use]
    pub const fn is_protocol(&self) -> bool {
        matches!(&self.kind, ServeErrorKind::Protocol(_))
    }

    /// Whether an outgoing protocol value could not be serialized.
    ///
    /// See the [`ServeError` example](ServeError#example).
    #[must_use]
    pub const fn is_serialization(&self) -> bool {
        matches!(&self.kind, ServeErrorKind::Serialization(_))
    }

    /// The backtrace captured when serving failed.
    ///
    /// See the [`ServeError` example](ServeError#example).
    pub const fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ServeErrorKind::Connection(source) => write!(f, "the LSP client connection closed: {source}"),
            ServeErrorKind::Protocol(source) => write!(f, "the LSP shutdown handshake failed: {source}"),
            ServeErrorKind::Serialization(source) => {
                write!(f, "an outgoing LSP message could not be serialized: {source}")
            }
        }
    }
}

impl Error for ServeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            ServeErrorKind::Connection(source) | ServeErrorKind::Protocol(source) => Some(source.as_ref()),
            ServeErrorKind::Serialization(source) => Some(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::error::Error as _;

    use lsp_server::{Connection, Message, RequestId, Response};

    use super::ServeError;
    use crate::error::support::{broken_json, protocol_error};

    #[test]
    fn a_closed_connection_makes_sending_fail_and_is_reported_as_such() {
        let (server, client) = Connection::memory();
        drop(client);

        let send_error = server
            .sender
            .send(Message::Response(Response::new_ok(RequestId::from(1), serde_json::Value::Null)))
            .expect_err("a disconnected receiver rejects the message");
        let error = ServeError::connection(send_error);

        assert!(error.is_connection_closed());
        assert!(!error.is_protocol());
        assert!(!error.is_serialization());
        assert!(error.to_string().starts_with("the LSP client connection closed:"));
        assert!(error.source().is_some());
        let _ = error.backtrace();
    }

    #[test]
    fn a_protocol_failure_reports_its_message_and_cause() {
        let error = ServeError::protocol(protocol_error());

        assert!(error.is_protocol());
        assert!(!error.is_connection_closed());
        assert!(!error.is_serialization());
        assert!(error.to_string().starts_with("the LSP shutdown handshake failed:"));
        assert!(error.source().is_some());
        let _ = error.backtrace();
    }

    #[test]
    fn a_serialization_failure_reports_its_message_and_cause() {
        let error = ServeError::serialization(broken_json());

        assert!(error.is_serialization());
        assert!(!error.is_connection_closed());
        assert!(!error.is_protocol());
        assert!(error.to_string().starts_with("an outgoing LSP message could not be serialized:"));
        assert!(error.source().is_some());
        let _ = error.backtrace();
    }
}
