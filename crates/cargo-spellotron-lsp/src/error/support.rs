// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared fixtures for the tests of both error types.

use lsp_server::ProtocolError;

#[cfg(test)]
pub(crate) fn broken_json() -> serde_json::Error {
    serde_json::from_str::<serde_json::Value>("{").expect_err("truncated JSON is invalid")
}

/// Drives a real handshake failure out of `lsp-server` rather than fabricating a `ProtocolError`,
/// whose constructors are private to that crate.
#[cfg(test)]
pub(crate) fn protocol_error() -> ProtocolError {
    use lsp_server::{Connection, Message, Request, RequestId};

    let (server, client) = Connection::memory();
    let request = Request::new(RequestId::from(1), String::from("shutdown"), serde_json::Value::Null);
    client
        .sender
        .send(Message::Request(request.clone()))
        .expect("the memory channel accepts the request");
    drop(client);

    server
        .handle_shutdown(&request)
        .expect_err("a disconnected client cannot answer the shutdown handshake")
}
