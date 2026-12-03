// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::error::Error;
use core::fmt;
use core::str::FromStr as _;
use std::collections::{HashMap, HashSet, VecDeque};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_text::Span;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response, ResponseError};
use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOptions, CodeActionOrCommand, CodeActionParams, CodeActionProviderCapability, CodeActionResponse,
    Command, Diagnostic, DiagnosticSeverity, DidChangeTextDocumentParams, DidChangeWatchedFilesParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, DocumentChanges, ExecuteCommandOptions, ExecuteCommandParams, Hover,
    HoverContents, HoverParams, HoverProviderCapability, InitializeParams, MarkupContent, MarkupKind, MessageType, NumberOrString, OneOf,
    OptionalVersionedTextDocumentIdentifier, Position, PublishDiagnosticsParams, Range, SaveOptions, ServerCapabilities, TextDocumentEdit,
    TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions, TextDocumentSyncSaveOptions, TextEdit, Uri, WorkspaceEdit,
};

use crate::analyzer::{Analyzer, ConfigExclusion, Insertion, Issue, IssueKind, IssueSeverity, RememberError};
use crate::documents::Documents;
use crate::error::{InitializeError, ServeError};
use crate::loader::{DocumentLoader, NativeDocumentLoader};
use crate::text_index::TextIndex;

/// The command an editor sends to have a word remembered in this project.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::REMEMBER_COMMAND;
///
/// assert_eq!(REMEMBER_COMMAND, "spellotron.remember");
/// ```
pub const REMEMBER_COMMAND: &str = "spellotron.remember";

/// The command for remembering a word in every project.
///
/// Two commands rather than one with an argument, because an editor shows a command's title and a
/// user choosing between "this project" and "everywhere" is choosing between two visible actions.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::REMEMBER_EVERYWHERE_COMMAND;
///
/// assert_eq!(REMEMBER_EVERYWHERE_COMMAND, "spellotron.rememberEverywhere");
/// ```
pub const REMEMBER_EVERYWHERE_COMMAND: &str = "spellotron.rememberEverywhere";

/// The command an editor sends to silence one finding for the current server session only.
///
/// The suppression lives in the running server and nowhere else: it is not written to any file,
/// and it is gone the moment the server exits. Its arguments are the document and the word, in
/// that order, because a session suppression belongs to the file the finding was in and not to
/// every file that happens to contain the same word.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::IGNORE_SESSION_COMMAND;
///
/// assert_eq!(IGNORE_SESSION_COMMAND, "spellotron.ignoreSession");
/// ```
pub const IGNORE_SESSION_COMMAND: &str = "spellotron.ignoreSession";

/// The `source` field on every diagnostic this server publishes.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::SOURCE;
///
/// assert_eq!(SOURCE, "spellotron");
/// ```
pub const SOURCE: &str = "spellotron";

/// A language server that reports misspellings and offers to fix them.
///
/// The server is deliberately synchronous and single-threaded. Checking a document is fast enough
/// that a request queue buys nothing, and a language server whose bugs are scheduling bugs is a
/// language server nobody can debug from a bug report.
///
/// # Example
///
/// ```
/// use camino::Utf8Path;
/// use cargo_spellotron_lsp::{Analyzer, Issue, Server};
///
/// #[derive(Debug)]
/// struct Clean;
///
/// impl Analyzer for Clean {
///     fn analyze(&mut self, _: &Utf8Path, _: &str, _: &mut Vec<Issue>) {}
/// }
///
/// let server = Server::new(Clean);
/// let capabilities = server.capabilities();
/// assert!(capabilities.code_action_provider.is_some());
/// ```
#[derive(Debug)]
pub struct Server<A, L = NativeDocumentLoader> {
    analyzer: A,
    documents: Documents,
    versions: HashMap<String, i32>,
    loader: L,

    /// Findings the user has asked to be left alone for this session, keyed by the document and
    /// the word. Held here rather than in the analyzer because it is a property of the running
    /// server and not of the checker: it never touches a file and does not survive a restart.
    session_ignores: SessionIgnores,

    /// The findings code actions last computed, reused while nothing they depend on has changed.
    last_analysis: Option<Analysis>,
}

/// One document's findings and the exact text they were found in.
///
/// Valid only until the next notification or command, either of which may change the analyzer,
/// its configuration, or the session's ignores.
#[derive(Debug)]
struct Analysis {
    uri: String,
    text: String,
    issues: Vec<Issue>,
}

impl<A> Server<A, NativeDocumentLoader> {
    /// A server that will check documents using `analyzer`.
    ///
    /// See the [`Server` example](Server#example).
    pub fn new(analyzer: A) -> Self {
        Self::with_loader(analyzer, NativeDocumentLoader)
    }
}

impl<A, L> Server<A, L> {
    /// A server using an injected saved-document loader.
    ///
    /// # Example
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use cargo_spellotron_lsp::{Analyzer, DocumentLoadError, DocumentLoader, Issue, Server};
    /// use lsp_types::Uri;
    ///
    /// #[derive(Debug)]
    /// struct Clean;
    ///
    /// impl Analyzer for Clean {
    ///     fn analyze(&mut self, _: &Utf8Path, _: &str, _: &mut Vec<Issue>) {}
    /// }
    ///
    /// #[derive(Debug)]
    /// struct Memory;
    ///
    /// impl DocumentLoader for Memory {
    ///     fn load(&mut self, _: &Uri) -> Result<Option<String>, DocumentLoadError> {
    ///         Ok(Some("// saved text".to_owned()))
    ///     }
    /// }
    ///
    /// let _server = Server::with_loader(Clean, Memory);
    /// ```
    pub fn with_loader(analyzer: A, loader: L) -> Self {
        Self {
            analyzer,
            documents: Documents::new(),
            versions: HashMap::new(),
            loader,
            session_ignores: SessionIgnores::default(),
            last_analysis: None,
        }
    }
}

impl<A: Analyzer, L> Server<A, L> {
    /// The capabilities this server advertises.
    ///
    /// Hover is offered only when the analyzer can explain a word, because an editor sends only
    /// what the server claims to support and a hover provider that answered nothing would be worse
    /// than none: the user would see an empty tooltip where they expected an explanation.
    ///
    /// See the [`Server` example](Server#example).
    #[must_use]
    pub fn capabilities(&self) -> ServerCapabilities {
        ServerCapabilities {
            // Whole documents rather than incremental updates: see `Documents::update`. Spelled
            // out as options rather than as a bare kind so that `save.include_text` can be asked
            // for: an editor that saves a document the server never saw opened is otherwise the
            // one case where there is no text to check.
            text_document_sync: Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::FULL),
                save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions { include_text: Some(true) })),
                ..TextDocumentSyncOptions::default()
            })),
            code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
                code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
                ..CodeActionOptions::default()
            })),
            execute_command_provider: Some(ExecuteCommandOptions {
                commands: vec![
                    String::from(REMEMBER_COMMAND),
                    String::from(REMEMBER_EVERYWHERE_COMMAND),
                    String::from(IGNORE_SESSION_COMMAND),
                ],
                ..ExecuteCommandOptions::default()
            }),
            hover_provider: self.analyzer.supports_hover().then_some(HoverProviderCapability::Simple(true)),
            ..ServerCapabilities::default()
        }
    }

    /// Performs the initialization handshake, advertising this server's capabilities.
    ///
    /// # Errors
    ///
    /// Fails if the client's initialization parameters cannot be understood, which is not
    /// something a session can continue past.
    ///
    /// See the [crate example](crate#example).
    pub fn initialize(&self, connection: &Connection) -> Result<InitializeParams, InitializeError> {
        initialize_with(connection, serde_json::to_value(self.capabilities()))
    }
}

fn send_all(connection: &Connection, messages: Vec<Message>) -> Result<(), ServeError> {
    for message in messages {
        connection.sender.send(message).map_err(ServeError::connection)?;
    }

    Ok(())
}

impl<A: Analyzer, L: DocumentLoader> Server<A, L> {
    /// Serves until the client asks the server to stop.
    ///
    /// # Errors
    ///
    /// Fails if the connection does, or if the client sends something unintelligible during the
    /// handshake. A malformed message *after* the handshake is answered with an error and the
    /// session continues, because an editor that sends one bad request should not lose its
    /// diagnostics.
    ///
    /// See the [crate example](crate#example).
    pub fn serve(&mut self, connection: &Connection) -> Result<(), ServeError> {
        // Messages drained during change coalescing, in arrival order, ahead of the channel.
        let mut pending: VecDeque<Message> = VecDeque::new();

        loop {
            let message = if let Some(message) = pending.pop_front() {
                message
            } else {
                match connection.receiver.recv() {
                    Ok(message) => message,
                    Err(_) => return Ok(()),
                }
            };

            match message {
                Message::Request(request) => {
                    if connection.handle_shutdown(&request).map_err(ServeError::protocol)? {
                        return Ok(());
                    }

                    let messages = self.request(request);
                    send_all(connection, messages)?;
                }
                Message::Notification(notification) => {
                    if notification.method == "exit" {
                        return Err(ServeError::protocol_violation(
                            "received exit notification before a shutdown request",
                        ));
                    }

                    // Coalesce didChange bursts so that intermediate analyses are skipped when the
                    // editor types faster than the checker runs.
                    let notification = if notification.method == "textDocument/didChange" {
                        Self::coalesce_changes(notification, &connection.receiver, &mut pending)
                    } else {
                        notification
                    };

                    let messages = self.notification(notification);
                    send_all(connection, messages)?;
                }
                Message::Response(_) => {}
            }
        }
    }

    /// Replaces `latest` with any later `didChange` for the same document that can be applied
    /// without reordering it past something that observes the document.
    ///
    /// Messages already in `pending` arrived before anything still in the channel, so they are
    /// scanned first, and the channel is drained only as far as the scan reaches. A later change
    /// for the same document supersedes `latest`; other documents' changes, notifications that
    /// name no document, and responses are left in `pending` in arrival order. The scan stops at
    /// a barrier: any request, because its answer reflects the state at the time it was sent and
    /// because a shutdown request must leave its `exit` in the channel; an `exit`; and any other
    /// notification for the same document, such as a save or a close, which must see the text
    /// that preceded it. A change whose document cannot be read supersedes nothing.
    fn coalesce_changes(
        mut latest: Notification,
        receiver: &crossbeam_channel::Receiver<Message>,
        pending: &mut VecDeque<Message>,
    ) -> Notification {
        let Some(target) = document_uri(&latest.params).map(str::to_owned) else {
            return latest;
        };

        let mut index = 0;
        loop {
            if index == pending.len() {
                let Ok(queued) = receiver.try_recv() else {
                    return latest;
                };
                pending.push_back(queued);
            }

            let Message::Notification(queued) = &pending[index] else {
                if matches!(pending[index], Message::Request(_)) {
                    return latest;
                }
                // #[gamma::skip(literal.int_decrement, stmt.delete_assign, tag = "timeout", reason = "Removing the scan increment or reducing it to zero leaves a queued response at the same index forever.")]
                index += 1;
                continue;
            };

            if queued.method == "exit" {
                return latest;
            }

            if document_uri(&queued.params) != Some(target.as_str()) {
                // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not stepping past a notification for another document examines it again forever.")]
                index += 1;
                continue;
            }

            if queued.method != "textDocument/didChange" {
                return latest;
            }

            if let Some(Message::Notification(newer)) = pending.remove(index) {
                latest = newer;
            }
        }
    }

    /// Answers one request, and sends anything else the answer makes necessary.
    ///
    /// The response is always first. A request may have side effects the client cannot see — a
    /// word added to a word list changes what every open document should be reporting — and the
    /// notifications that put that right travel behind it.
    fn request(&mut self, request: Request) -> Vec<Message> {
        match request.method.as_str() {
            "textDocument/codeAction" => match cast::<CodeActionParams>(request) {
                Ok((id, params)) => {
                    let actions = self.code_actions(&params);

                    vec![Message::Response(result(id, &actions))]
                }
                Err((id, message)) => vec![Message::Response(error(id, ErrorCode::InvalidParams, &message))],
            },
            "textDocument/hover" => match cast::<HoverParams>(request) {
                Ok((id, params)) => {
                    let hover = self.hover(&params);

                    vec![Message::Response(result(id, &hover))]
                }
                Err((id, message)) => vec![Message::Response(error(id, ErrorCode::InvalidParams, &message))],
            },
            "workspace/executeCommand" => self.execute_command(request),
            method => vec![Message::Response(error(
                request.id,
                ErrorCode::MethodNotFound,
                &format!("this server does not handle `{method}`"),
            ))],
        }
    }

    /// Runs one `workspace/executeCommand`, and republishes the diagnostics it makes stale.
    ///
    /// A word added to a word list, or a finding silenced for the session, changes what every open
    /// document should be reporting; the response goes out first, then the fresh publications. A
    /// quick fix whose squiggle stays put reads as one that did not work, and the user's next move
    /// is to click it again.
    fn execute_command(&mut self, request: Request) -> Vec<Message> {
        self.last_analysis = None;
        let (id, params) = match cast::<ExecuteCommandParams>(request) {
            Ok(pair) => pair,
            Err((id, message)) => return vec![Message::Response(error(id, ErrorCode::InvalidParams, &message))],
        };

        if params.command == IGNORE_SESSION_COMMAND {
            return match session_ignore_target(&params) {
                Ok((uri, word)) => {
                    self.session_ignores.insert(&uri, &word);

                    let mut messages = vec![Message::Response(result(id, &serde_json::Value::Null))];
                    messages.extend(republish(
                        &mut self.analyzer,
                        &self.documents,
                        &self.versions,
                        &self.session_ignores,
                    ));

                    messages
                }
                Err(message) => vec![Message::Response(error(id, ErrorCode::InvalidParams, &message))],
            };
        }

        match execute(&mut self.analyzer, &params) {
            Ok(()) => {
                let mut messages = vec![Message::Response(result(id, &serde_json::Value::Null))];
                messages.extend(republish(
                    &mut self.analyzer,
                    &self.documents,
                    &self.versions,
                    &self.session_ignores,
                ));

                messages
            }
            Err(message) => vec![Message::Response(error(id, ErrorCode::InvalidParams, &message.to_string()))],
        }
    }

    /// The explanation for the word the editor is hovering, or nothing if no checked word is there.
    fn hover(&mut self, params: &HoverParams) -> Option<Hover> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let text = self.documents.text(uri)?;

        let index = TextIndex::new(text);
        let offset = index.offset(position);
        let path = document_path(uri);

        let explanation = self.analyzer.explain(&path, text, offset)?;
        let range = Range {
            start: index.position(explanation.span.start),
            end: index.position(explanation.span.end),
        };

        Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: explanation.contents,
            }),
            range: Some(range),
        })
    }

    /// Reacts to one notification, returning whatever should be sent back.
    fn notification(&mut self, notification: Notification) -> Vec<Message> {
        self.last_analysis = None;
        match notification.method.as_str() {
            "textDocument/didOpen" => {
                let Ok(params) = serde_json::from_value::<DidOpenTextDocumentParams>(notification.params) else {
                    return Vec::new();
                };

                self.documents.open(params.text_document.uri.clone(), params.text_document.text);
                _ = self
                    .versions
                    .insert(params.text_document.uri.as_str().to_owned(), params.text_document.version);

                publish(
                    &mut self.analyzer,
                    &self.documents,
                    &self.versions,
                    &self.session_ignores,
                    &params.text_document.uri,
                )
            }
            "textDocument/didChange" => {
                let Ok(params) = serde_json::from_value::<DidChangeTextDocumentParams>(notification.params) else {
                    return Vec::new();
                };

                if params.content_changes.iter().any(|change| change.range.is_some()) {
                    return vec![show_message(
                        "spellotron requested full-document synchronization and ignored an incremental textDocument/didChange",
                    )];
                }

                // The last full-document change wins; with FULL synchronization there is normally
                // exactly one.
                let Some(change) = params.content_changes.into_iter().next_back() else {
                    return Vec::new();
                };

                self.documents.update(params.text_document.uri.clone(), change.text);
                _ = self
                    .versions
                    .insert(params.text_document.uri.as_str().to_owned(), params.text_document.version);

                publish(
                    &mut self.analyzer,
                    &self.documents,
                    &self.versions,
                    &self.session_ignores,
                    &params.text_document.uri,
                )
            }
            "textDocument/didSave" => {
                let Ok(params) = serde_json::from_value::<DidSaveTextDocumentParams>(notification.params) else {
                    return Vec::new();
                };

                // An editor may save a document it never announced as open — some send `didSave`
                // for a file changed outside the buffer — and the text it sends with the save is
                // then the only copy the server has.
                match params.text {
                    Some(text) if self.documents.text(&params.text_document.uri).is_none() => {
                        publish_text(&mut self.analyzer, &params.text_document.uri, &text, None, &self.session_ignores)
                    }
                    Some(text) => {
                        self.documents.update(params.text_document.uri.clone(), text);
                        publish(
                            &mut self.analyzer,
                            &self.documents,
                            &self.versions,
                            &self.session_ignores,
                            &params.text_document.uri,
                        )
                    }
                    None => publish_saved(
                        &mut self.analyzer,
                        &mut self.loader,
                        &self.documents,
                        &self.versions,
                        &self.session_ignores,
                        &params.text_document.uri,
                    ),
                }
            }
            "textDocument/didClose" => {
                let Ok(params) = serde_json::from_value::<DidCloseTextDocumentParams>(notification.params) else {
                    return Vec::new();
                };

                self.documents.close(&params.text_document.uri);
                let version = self.versions.remove(params.text_document.uri.as_str());

                // Diagnostics belong to the server until it says otherwise, so a closed document
                // has to be cleared explicitly or its squiggles outlive it in the problems panel.
                vec![clear(&params.text_document.uri, version)]
            }
            "workspace/didChangeWatchedFiles" => {
                let Ok(_params) = serde_json::from_value::<DidChangeWatchedFilesParams>(notification.params) else {
                    return Vec::new();
                };
                let paths: Vec<_> = self.documents.iter().map(|(uri, _text)| document_path(uri)).collect();

                match self.analyzer.reload(&paths) {
                    Ok(()) => republish(&mut self.analyzer, &self.documents, &self.versions, &self.session_ignores),
                    Err(message) => vec![show_message(&format!(
                        "spellotron could not reload the workspace; the previous configuration remains active: {message}"
                    ))],
                }
            }
            _ => Vec::new(),
        }
    }

    /// The fixes on offer for the range the editor is asking about.
    fn code_actions(&mut self, params: &CodeActionParams) -> CodeActionResponse {
        let uri = &params.text_document.uri;
        let Some(text) = self.documents.text(uri) else {
            return Vec::new();
        };

        let index = TextIndex::new(text);
        let start = index.offset(params.range.start);
        let end = index.offset(params.range.end);
        let version = self.versions.get(uri.as_str()).copied();
        let path = document_path(uri);

        // The client's diagnostics are not trusted: the editor may be asking about a version the
        // server has since replaced, and offering a fix computed against stale text is how a quick
        // fix corrupts a file. Findings are reused only for the identical text, and only until
        // anything else happens in the session.
        let found = match self.last_analysis.take() {
            Some(analysis) if analysis.uri == uri.as_str() && analysis.text == text => analysis,
            _ => Analysis {
                uri: String::from(uri.as_str()),
                text: text.to_owned(),
                issues: issues(&mut self.analyzer, uri, text, &self.session_ignores),
            },
        };

        let mut actions = Vec::new();
        let mut overlapped = false;

        for issue in &found.issues {
            if !touches(issue.span, start, end) {
                continue;
            }
            overlapped = true;

            let range = Range {
                start: index.position(issue.span.start),
                end: index.position(issue.span.end),
            };

            for suggestion in &issue.suggestions {
                actions.push(workspace_edit_action(
                    replace_title(issue.kind, suggestion),
                    uri,
                    version,
                    range,
                    suggestion,
                ));
            }

            // Silence just this finding, for this session, touching no file. The narrowest and
            // most temporary of the choices, offered first.
            actions.push(session_ignore_action(uri, &issue.word));

            // Accept the word for the rest of this file, durably, as a directive in the document —
            // narrower than a word list and deleted with the line it sits on. Offered only when
            // the document's format can carry the directive without becoming invalid.
            if let Some(insertion) = self.analyzer.ignore_directive(&path, text, Some(&issue.word)) {
                actions.push(insert_action(
                    format!("Accept `{}` in this file", issue.word),
                    uri,
                    version,
                    &index,
                    &insertion,
                ));
            }

            actions.push(remembering(
                format!("Add `{}` to the project word list", issue.word),
                REMEMBER_COMMAND,
                &issue.word,
            ));

            // The personal list is offered after the project's because the project's is the right
            // answer more often: a word this project uses is a word this project should accept,
            // whoever is reading it.
            actions.push(remembering(
                format!("Add `{}` to my personal word list", issue.word),
                REMEMBER_EVERYWHERE_COMMAND,
                &issue.word,
            ));
        }

        // Excluding the whole file is a property of the file, not of any one finding, so it is
        // offered once rather than repeated under every squiggle.
        if overlapped && let Some(action) = self.exclude_file_action(uri, version, text, &index) {
            actions.push(action);
        }

        self.last_analysis = Some(found);

        actions
    }

    /// The action that withdraws the whole document from checking, or nothing if none can be built.
    ///
    /// A bare `spellotron:ignore-file` directive written into the document is preferred: it takes
    /// effect the instant the editor applies the edit, and it touches no file but the one in front
    /// of the user. Only a format with no comment to carry it falls back to a configuration edit.
    fn exclude_file_action(&self, uri: &Uri, version: Option<i32>, text: &str, index: &TextIndex) -> Option<CodeActionOrCommand> {
        let path = document_path(uri);

        if let Some(insertion) = self.analyzer.ignore_directive(&path, text, None) {
            return Some(insert_action(
                String::from("Exclude this file from spellotron"),
                uri,
                version,
                index,
                &insertion,
            ));
        }

        let exclusion = self
            .analyzer
            .exclude_via_config(&path, &|config| self.open_document_at(config).map(|(_uri, text)| text))?;

        // A configuration file open in the editor is edited as the buffer the user sees, at the
        // version the editor holds, so that an unsaved edit can neither be lost nor misaddressed.
        // An analyzer that read the file from disk instead is caught here rather than trusted.
        match self.open_document_at(&exclusion.path) {
            Some((open, text)) if text == exclusion.source => {
                let version = self.versions.get(open.as_str()).copied();
                Some(config_insert_action(
                    String::from("Exclude this file from spellotron"),
                    open,
                    version,
                    &exclusion,
                ))
            }
            Some(_) => None,
            None => {
                let uri =
                // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "exclude_file_action propagates None from file_uri, but file_uri constructs file:// plus an absolute slash and percent-encodes bytes outside its URI-path allowlist. Supported UTF-8 filesystem configuration paths therefore parse as a URI; injecting None would require substituting the private constructor, not exercising a supported path.")]
                file_uri(&exclusion.path)?;
                Some(config_insert_action(
                    String::from("Exclude this file from spellotron"),
                    &uri,
                    None,
                    &exclusion,
                ))
            }
        }
    }

    /// The open document whose file is `path`, and its text.
    fn open_document_at(&self, path: &Utf8Path) -> Option<(&Uri, &str)> {
        self.documents
            .iter()
            .find(|(uri, _text)| path_of(uri).is_some_and(|open| same_file(&open, path)))
    }
}

/// Whether two paths name the same file as an editor and the file system spell them.
///
/// An editor's URI and a path the analyzer built can disagree on separators, and on Windows on the
/// case of the drive letter (Visual Studio Code sends `c%3A`), neither of which names a different
/// file there.
fn same_file(left: &Utf8Path, right: &Utf8Path) -> bool {
    #[cfg(windows)]
    {
        let normal = |path: &Utf8Path| path.as_str().replace('\\', "/").to_lowercase();
        normal(left) == normal(right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Whether a finding is what an editor's selection from `start` to `end` is asking about.
///
/// A selection overlaps a finding when they share at least one byte. A bare cursor shares no byte
/// with anything, and is what an editor sends when the user asks for fixes without selecting, so
/// it touches a finding it sits inside or at either end of.
const fn touches(span: Span, start: usize, end: usize) -> bool {
    if start == end {
        span.start <= start && start <= span.end
    } else {
        span.start < end && start < span.end
    }
}

fn republish(
    analyzer: &mut dyn Analyzer,
    documents: &Documents,
    versions: &HashMap<String, i32>,
    ignores: &SessionIgnores,
) -> Vec<Message> {
    let mut messages = Vec::new();

    for (uri, text) in documents.iter() {
        messages.extend(publish_text(analyzer, uri, text, versions.get(uri.as_str()).copied(), ignores));
    }

    messages
}

fn publish(
    analyzer: &mut dyn Analyzer,
    documents: &Documents,
    versions: &HashMap<String, i32>,
    ignores: &SessionIgnores,
    uri: &Uri,
) -> Vec<Message> {
    let Some(text) = documents.text(uri) else {
        return Vec::new();
    };

    publish_text(analyzer, uri, text, versions.get(uri.as_str()).copied(), ignores)
}

fn publish_saved(
    analyzer: &mut dyn Analyzer,
    loader: &mut dyn DocumentLoader,
    documents: &Documents,
    versions: &HashMap<String, i32>,
    ignores: &SessionIgnores,
    uri: &Uri,
) -> Vec<Message> {
    if documents.text(uri).is_some() {
        return publish(analyzer, documents, versions, ignores, uri);
    }

    match loader.load(uri) {
        Ok(Some(text)) => publish_text(analyzer, uri, &text, None, ignores),
        Ok(None) => Vec::new(),
        Err(error) => vec![show_message(&error.to_string())],
    }
}

fn publish_text(analyzer: &mut dyn Analyzer, uri: &Uri, text: &str, version: Option<i32>, ignores: &SessionIgnores) -> Vec<Message> {
    let issues = issues(analyzer, uri, text, ignores);
    let index = TextIndex::new(text);

    let diagnostics = issues
        .into_iter()
        .map(|issue| Diagnostic {
            range: Range {
                start: index.position(issue.span.start),
                end: index.position(issue.span.end),
            },
            severity: Some(severity_for(issue.severity)),
            code: Some(NumberOrString::String(String::from(issue.kind.name()))),
            source: Some(String::from(SOURCE)),
            message: message_for(&issue),
            ..Diagnostic::default()
        })
        .collect();

    let mut messages = vec![Message::Notification(Notification {
        method: String::from("textDocument/publishDiagnostics"),
        params: serde_json::json!(PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics,
            version,
        }),
    })];

    if let Some(notice) = analyzer.take_notice() {
        messages.push(show_message(&notice));
    }

    messages
}

#[derive(Debug)]
enum ExecuteError {
    UnknownCommand(String),
    MissingWord(String),
    Remember(RememberError),
}

impl fmt::Display for ExecuteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownCommand(command) => write!(f, "this server does not know the command `{command}`"),
            Self::MissingWord(command) => write!(f, "`{command}` takes one word"),
            Self::Remember(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl Error for ExecuteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::UnknownCommand(_) | Self::MissingWord(_) => None,
            Self::Remember(source) => Some(source),
        }
    }
}

fn execute(analyzer: &mut dyn Analyzer, params: &ExecuteCommandParams) -> Result<(), ExecuteError> {
    let everywhere = match params.command.as_str() {
        REMEMBER_COMMAND => false,
        REMEMBER_EVERYWHERE_COMMAND => true,
        other => return Err(ExecuteError::UnknownCommand(String::from(other))),
    };

    let Some(serde_json::Value::String(word)) = params.arguments.first() else {
        return Err(ExecuteError::MissingWord(params.command.clone()));
    };

    if everywhere {
        analyzer.remember_everywhere(word).map_err(ExecuteError::Remember)
    } else {
        analyzer.remember(word).map_err(ExecuteError::Remember)
    }
}

fn issues(analyzer: &mut dyn Analyzer, uri: &Uri, text: &str, ignores: &SessionIgnores) -> Vec<Issue> {
    let path = document_path(uri);
    let mut issues = Vec::new();

    analyzer.analyze(&path, text, &mut issues);

    // A finding silenced for the session is dropped here, at the one point every publication and
    // code-action request draws its findings from, so that neither a diagnostic nor a fix for it
    // survives the request that silenced it.
    issues.retain(|issue| !ignores.contains(uri, &issue.word));

    issues
}

/// The document and word a `spellotron.ignoreSession` command names, in that order.
///
/// The document comes first because the suppression is scoped to it; a command that named only the
/// word would silence it in every open file, which is a word list by another name and not what was
/// asked for.
fn session_ignore_target(params: &ExecuteCommandParams) -> Result<(Uri, String), String> {
    let [serde_json::Value::String(uri), serde_json::Value::String(word)] = params.arguments.as_slice() else {
        return Err(format!("`{IGNORE_SESSION_COMMAND}` takes a document and a word"));
    };

    let uri = Uri::from_str(uri).map_err(|error| format!("`{IGNORE_SESSION_COMMAND}` was given an unusable document: {error}"))?;

    Ok((uri, word.clone()))
}

/// The `textDocument.uri` a message's parameters name, read without decoding the rest of them.
fn document_uri(params: &serde_json::Value) -> Option<&str> {
    params.pointer("/textDocument/uri").and_then(serde_json::Value::as_str)
}

fn document_path(uri: &Uri) -> Utf8PathBuf {
    path_of(uri).unwrap_or_else(|| Utf8PathBuf::from("untitled"))
}

/// The message shown for one finding.
///
/// Each reason is a different mistake, and the diagnostic has to name the right one: a
/// configured replacement is a project policy rather than a slip, and a known misspelling names the word it is
/// a misspelling of rather than sending the reader to a dictionary that was never consulted.
fn message_for(issue: &Issue) -> String {
    let word = &issue.word;

    match issue.kind {
        IssueKind::Spelling => {
            if issue.suggestions.is_empty() {
                format!("`{word}` is not in the dictionary")
            } else {
                format!("`{word}` is not in the dictionary; did you mean: {}", issue.suggestions.join(", "))
            }
        }
        IssueKind::Capitalization => format!("`{word}` is written `{}`", issue.expected.as_deref().unwrap_or_default()),
        IssueKind::Replacement => format!("use `{}` instead of `{word}`", issue.expected.as_deref().unwrap_or_default()),
        IssueKind::Correction => issue.expected.as_deref().map_or_else(
            || {
                format!(
                    "`{word}` is a known misspelling; did you mean one of: {}",
                    issue.suggestions.join(", ")
                )
            },
            |correction| format!("`{word}` is a known misspelling of `{correction}`"),
        ),
        IssueKind::Variant => format!(
            "`{word}` is the spelling this project uses less; it writes `{}` elsewhere",
            issue.suggestions.first().map_or("", String::as_str)
        ),
        IssueKind::Forbidden => format!("`{word}` is forbidden by this project"),
        IssueKind::Link => format!("`{word}` is a link to a file that does not exist"),
        IssueKind::Anchor => format!("`{word}` is a link to an anchor that file does not have"),
    }
}

/// How loudly a diagnostic asks to be looked at.
const fn severity_for(severity: IssueSeverity) -> DiagnosticSeverity {
    match severity {
        IssueSeverity::Ordinary => DiagnosticSeverity::INFORMATION,
    }
}

/// The title of the quick fix that writes `suggestion` in the word's place.
///
/// A known misspelling's correction is a fact the corpus checked, not one of several dictionary
/// guesses, and the title says so: an editor that presents "the known correction" differently from
/// "a suggestion" is telling the reader which they can apply without a second thought.
fn replace_title(kind: IssueKind, suggestion: &str) -> String {
    match kind {
        IssueKind::Correction => format!("Replace with the known correction `{suggestion}`"),
        _ => format!("Replace with `{suggestion}`"),
    }
}

/// A notification withdrawing every diagnostic for a document.
fn clear(uri: &Uri, version: Option<i32>) -> Message {
    Message::Notification(Notification {
        method: String::from("textDocument/publishDiagnostics"),
        params: serde_json::json!(PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics: Vec::new(),
            version,
        }),
    })
}

/// A message for the user, shown by the editor in whatever way it shows those.
fn show_message(text: &str) -> Message {
    Message::Notification(Notification {
        method: String::from("window/showMessage"),
        params: serde_json::json!({
            "type": MessageType::WARNING,
            "message": text,
        }),
    })
}

/// The file a `file:` URI refers to.
///
/// Anything else — an untitled buffer, a document inside an archive, a remote workspace — has no
/// path, and the caller substitutes a name so that the language can still be guessed and the
/// document still checked.
///
/// # Example
///
/// ```
/// use core::str::FromStr as _;
///
/// use camino::Utf8Path;
/// use cargo_spellotron_lsp::path_of;
/// use lsp_types::Uri;
///
/// let uri = Uri::from_str("file:///src/lib.rs")?;
/// assert_eq!(path_of(&uri).as_deref(), Some(Utf8Path::new("/src/lib.rs")));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub fn path_of(uri: &Uri) -> Option<Utf8PathBuf> {
    if uri.scheme().map(|scheme| scheme.as_str().to_ascii_lowercase()) != Some(String::from("file")) {
        return None;
    }

    let decoded = percent_decode(uri.path().as_str());
    let authority = uri
        .authority()
        .map(|authority| percent_decode(authority.host().as_str()))
        .filter(|authority| !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost"));

    if let Some(authority) = authority {
        return Some(network_path(&authority, &decoded));
    }

    Some(Utf8Path::new(strip_drive_slash(&decoded)).to_path_buf())
}

/// Joins a file URI authority and path without losing the host.
#[cfg(not(windows))]
fn network_path(authority: &str, path: &str) -> Utf8PathBuf {
    Utf8PathBuf::from(format!("//{authority}/{}", path.trim_start_matches('/')))
}

/// Joins a file URI authority and path as a Windows UNC path.
#[cfg(windows)]
fn network_path(authority: &str, path: &str) -> Utf8PathBuf {
    Utf8PathBuf::from(format!(r"\\{authority}\{}", path.trim_start_matches('/').replace('/', r"\")))
}

/// Drops the slash a `file:` URI puts in front of a Windows drive letter.
///
/// `file:///C:/project/src/lib.rs` has the path component `/C:/project/src/lib.rs`, which is not a
/// path Windows accepts and which no prefix of the workspace root can be stripped from — so every
/// `[[overrides]]` block quietly stops matching. The conversion is pure, so it is done on every
/// platform and can be tested on any of them.
fn strip_drive_slash(path: &str) -> &str {
    let mut characters = path.chars();

    if characters.next() == Some('/')
        && characters.next().is_some_and(|letter| letter.is_ascii_alphabetic())
        && characters.next() == Some(':')
        && matches!(characters.next(), None | Some('/' | '\\'))
    {
        return path.get(1..).unwrap_or(path);
    }

    path
}

/// Undoes the percent-encoding in a URI path.
///
/// A path with a space in it arrives as `%20`, and a checker told to look at a file called
/// `My%20Documents` will not find it.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        let byte = bytes[index];

        if byte == b'%'
            && let Some(pair) = text.get(index + 1..index + 3)
            && let Ok(value) = u8::from_str_radix(pair, 16)
        {
            out.push(value);
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
            index +=
            // #[gamma::skip(literal.int_to_zero, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
            3;
            continue;
        }

        out.push(byte);
        // #[gamma::skip(stmt.delete_assign, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        index +=
        // #[gamma::skip(literal.int_decrement, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        1;
    }

    String::from_utf8_lossy(&out).into_owned()
}

/// Reads a request's parameters, saying which request failed if they do not fit.
fn cast<P: serde::de::DeserializeOwned>(request: Request) -> Result<(RequestId, P), (RequestId, String)> {
    let id = request.id.clone();
    let method = request.method.clone();

    // The method the request is extracted with is the one it carries, so a mismatch cannot happen
    // and is not worth a message of its own; what remains is parameters that do not fit.
    match request.extract::<P>(&method) {
        Ok(pair) => Ok(pair),
        Err(error) => Err((id, format!("`{method}` had unusable parameters: {error}"))),
    }
}

/// A successful response.
fn result<T: serde::Serialize>(id: RequestId, value: &T) -> Response {
    result_value(id, serde_json::to_value(value))
}

fn result_value(id: RequestId, value: Result<serde_json::Value, serde_json::Error>) -> Response {
    let response_result = value.map_err(|error| ResponseError {
        code: ErrorCode::InvalidRequest as i32,
        message: error.to_string(),
        data: None,
    });

    Response { id, response_result }
}

/// A failed response.
fn error(id: RequestId, code: ErrorCode, message: &str) -> Response {
    Response::new_err(id, code as i32, message.to_owned())
}

fn initialize_with(
    connection: &Connection,
    capabilities: Result<serde_json::Value, serde_json::Error>,
) -> Result<InitializeParams, InitializeError> {
    let capabilities = capabilities.map_err(InitializeError::capabilities)?;
    let params = connection.initialize(capabilities).map_err(InitializeError::handshake)?;

    serde_json::from_value(params).map_err(InitializeError::parameters)
}

/// The findings a user has silenced for the current session.
///
/// Keyed by document and word: the same word in another file keeps its finding, because a session
/// suppression answers "not this, here, now" and nothing wider. It is deliberately never written
/// anywhere — a restart clears it — which is the whole difference between this and a word list.
#[derive(Debug, Default)]
struct SessionIgnores {
    by_document: HashMap<String, HashSet<String>>,
}

impl SessionIgnores {
    /// Silences `word` in the document `uri` names for the rest of the session.
    fn insert(&mut self, uri: &Uri, word: &str) {
        let _inserted = self.by_document.entry(uri.as_str().to_owned()).or_default().insert(word.to_owned());
    }

    /// Whether a finding for `word` in `uri` has been silenced for the session.
    fn contains(&self, uri: &Uri, word: &str) -> bool {
        self.by_document.get(uri.as_str()).is_some_and(|words| words.contains(word))
    }
}

/// A code action that asks the server to record `word` by running `command`.
fn remembering(title: String, command: &str, word: &str) -> CodeActionOrCommand {
    CodeActionOrCommand::CodeAction(CodeAction {
        title: title.clone(),
        kind: Some(CodeActionKind::QUICKFIX),
        command: Some(Command {
            title,
            command: String::from(command),
            arguments: Some(vec![serde_json::Value::String(String::from(word))]),
        }),
        ..CodeAction::default()
    })
}

/// A code action that silences `word` in the document `uri` names for the current session.
fn session_ignore_action(uri: &Uri, word: &str) -> CodeActionOrCommand {
    let title = format!("Ignore `{word}` in this file for this session");

    CodeActionOrCommand::CodeAction(CodeAction {
        title: title.clone(),
        kind: Some(CodeActionKind::QUICKFIX),
        command: Some(Command {
            title,
            command: String::from(IGNORE_SESSION_COMMAND),
            arguments: Some(vec![
                serde_json::Value::String(uri.as_str().to_owned()),
                serde_json::Value::String(String::from(word)),
            ]),
        }),
        ..CodeAction::default()
    })
}

/// A code action whose edit inserts `insertion` into the document `uri` names.
fn insert_action(title: String, uri: &Uri, version: Option<i32>, index: &TextIndex, insertion: &Insertion) -> CodeActionOrCommand {
    let at = index.position(insertion.at);

    workspace_edit_action(title, uri, version, Range { start: at, end: at }, &insertion.text)
}

/// A code action whose edit replaces the whole of the configuration file `uri` names.
fn config_insert_action(title: String, uri: &Uri, version: Option<i32>, exclusion: &ConfigExclusion) -> CodeActionOrCommand {
    let index = TextIndex::new(&exclusion.source);
    let whole_file = Range {
        start: Position { line: 0, character: 0 },
        end: index.position(exclusion.source.len()),
    };

    workspace_edit_action(title, uri, version, whole_file, &exclusion.contents)
}

/// A quick fix whose whole effect is one edit the editor previews before applying.
fn workspace_edit_action(title: String, uri: &Uri, version: Option<i32>, range: Range, new_text: &str) -> CodeActionOrCommand {
    CodeActionOrCommand::CodeAction(CodeAction {
        title,
        kind: Some(CodeActionKind::QUICKFIX),
        edit: Some(WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
                text_document: OptionalVersionedTextDocumentIdentifier { uri: uri.clone(), version },
                edits: vec![OneOf::Left(TextEdit {
                    range,
                    new_text: String::from(new_text),
                })],
            }])),
            ..WorkspaceEdit::default()
        }),
        ..CodeAction::default()
    })
}

/// The `file:` URI for `path`, percent-encoding the bytes a URI cannot carry raw.
///
/// The inverse of [`path_of`]; kept small because it exists only to name a configuration file a
/// workspace edit changes, which is an ordinary project path rather than anything exotic.
pub(crate) fn file_uri(path: &Utf8Path) -> Option<Uri> {
    use core::fmt::Write as _;

    let mut encoded = String::from("file://");
    #[cfg(windows)]
    let path_text = path.as_str().replace('\\', "/");
    #[cfg(not(windows))]
    let path_text = path.as_str();
    if !path_text.starts_with('/') {
        encoded.push('/');
    }

    for byte in path_text.bytes() {
        match byte {
            b'/' | b':' | b'-' | b'.' | b'_' | b'~' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => encoded.push(char::from(byte)),
            other => {
                let _ignored = write!(encoded, "%{other:02X}");
            }
        }
    }

    Uri::from_str(&encoded).ok()
}

#[cfg(test)]
mod tests {
    use core::error::Error as _;
    use core::str::FromStr as _;
    use std::collections::{HashMap, VecDeque};

    use camino::{Utf8Path, Utf8PathBuf};
    use lsp_server::{Connection, Notification, Request, RequestId, Response};
    use lsp_types::{
        CodeActionContext, CodeActionParams, DidChangeTextDocumentParams, DidChangeWatchedFilesParams, ExecuteCommandParams,
        PartialResultParams, Position, Range, TextDocumentContentChangeEvent, TextDocumentIdentifier, Uri, VersionedTextDocumentIdentifier,
        WorkDoneProgressParams,
    };

    use super::{
        DiagnosticSeverity, ExecuteError, Message, REMEMBER_COMMAND, Server, SessionIgnores, Span, document_path, execute, initialize_with,
        issues, message_for, publish, replace_title, result, result_value, send_all, severity_for,
    };
    use crate::analyzer::{Analyzer as _, Issue, IssueKind, IssueSeverity};
    use crate::documents::Documents;
    use crate::loader::{DocumentLoader as _, NativeDocumentLoader};

    fn issue(word: &str, kind: IssueKind, suggestions: &[&str], expected: Option<&str>) -> Issue {
        Issue {
            word: String::from(word),
            span: Span::new(0, word.len()),
            kind,
            suggestions: suggestions.iter().map(|text| String::from(*text)).collect(),
            expected: expected.map(String::from),
            note: None,
            severity: IssueSeverity::Ordinary,
        }
    }

    #[derive(Debug)]
    struct SilentAnalyzer;

    impl crate::Analyzer for SilentAnalyzer {
        fn analyze(&mut self, _path: &Utf8Path, _source: &str, _out: &mut Vec<Issue>) {}
    }

    #[derive(Debug, Default)]
    struct SourceAddress {
        expected: usize,
        calls: usize,
    }

    impl crate::Analyzer for SourceAddress {
        fn analyze(&mut self, _path: &Utf8Path, source: &str, _out: &mut Vec<Issue>) {
            assert_eq!(
                source.as_ptr() as usize,
                self.expected,
                "analysis did not borrow the document's stored buffer"
            );
            self.calls += 1;
        }
    }

    #[test]
    fn repeated_change_coalescing_preserves_older_pending_message_order() {
        let (connection, client) = Connection::memory();
        let uri = Uri::from_str("file:///src/lib.rs").expect("URI");
        let latest = Notification::new(
            String::from("textDocument/didChange"),
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri, version: 1 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from("latest"),
                }],
            },
        );
        let message = |method: &str| Message::Notification(Notification::new(String::from(method), serde_json::Value::Null));
        let mut pending = VecDeque::from([message("next-old"), message("later-old")]);
        client.sender.send(message("new")).expect("queued");

        let _latest = Server::<SilentAnalyzer>::coalesce_changes(latest, &connection.receiver, &mut pending);
        let methods: Vec<String> = pending
            .into_iter()
            .map(|message| match message {
                Message::Notification(notification) => notification.method,
                _ => panic!("notification"),
            })
            .collect();

        assert_eq!(methods, ["next-old", "later-old", "new"]);
    }

    fn change(uri: &str, version: i32) -> Notification {
        Notification::new(
            "textDocument/didChange".into(),
            serde_json::json!({"textDocument":{"uri":uri,"version":version},"contentChanges":[{"text":version.to_string()}]}),
        )
    }

    fn serialized(messages: impl IntoIterator<Item = Message>) -> serde_json::Value {
        serde_json::to_value(messages.into_iter().collect::<Vec<_>>()).expect("messages serialize")
    }

    #[test]
    fn a_pending_change_for_the_same_document_supersedes_before_the_channel_is_read() {
        let (connection, client) = Connection::memory();
        let other = Message::Notification(Notification::new("custom".into(), serde_json::Value::Null));
        let mut pending = VecDeque::from([other.clone(), Message::Notification(change("file:///a", 2))]);
        client.sender.send(Message::Notification(change("file:///a", 3))).expect("queue");

        let latest = Server::<SilentAnalyzer>::coalesce_changes(change("file:///a", 1), &connection.receiver, &mut pending);

        assert_eq!(latest.params, change("file:///a", 3).params);
        assert_eq!(serialized(pending), serialized([other]));
    }

    #[test]
    fn coalescing_stops_at_a_request_and_at_exit_leaving_the_rest_in_the_channel() {
        for barrier in [
            Message::Request(Request::new(RequestId::from(1), "shutdown".into(), serde_json::Value::Null)),
            Message::Notification(Notification::new("exit".into(), serde_json::Value::Null)),
        ] {
            let (connection, client) = Connection::memory();
            client.sender.send(barrier.clone()).expect("queue");
            client.sender.send(Message::Notification(change("file:///a", 2))).expect("queue");
            let mut pending = VecDeque::new();

            let latest = Server::<SilentAnalyzer>::coalesce_changes(change("file:///a", 1), &connection.receiver, &mut pending);

            assert_eq!(latest.params, change("file:///a", 1).params);
            assert_eq!(serialized(pending), serialized([barrier]));
            assert_eq!(connection.receiver.len(), 1, "the change after the barrier stays queued");
        }
    }

    #[test]
    fn coalescing_replaces_only_valid_changes_for_the_same_uri_up_to_a_notification_for_it() {
        let first = change("file:///a", 1_i32);
        let second = change("file:///a", 2);
        let third = change("file:///a", 3);
        let other = change("file:///b", 9);
        let invalid = Notification::new("textDocument/didChange".into(), serde_json::Value::Null);
        let different_method = Notification::new("custom".into(), second.params.clone());
        let response = Message::Response(Response::new_ok(RequestId::from(4), serde_json::Value::Null));
        let (connection, client) = Connection::memory();
        let queued = [
            Message::Notification(other.clone()),
            Message::Notification(second),
            Message::Notification(invalid.clone()),
            Message::Notification(different_method),
            response,
            Message::Notification(third.clone()),
        ];
        for message in &queued {
            client.sender.send(message.clone()).expect("queue");
        }
        let mut pending = VecDeque::new();
        let latest = Server::<SilentAnalyzer>::coalesce_changes(first, &connection.receiver, &mut pending);
        assert_eq!(latest.params, change("file:///a", 2).params);
        let expected = [queued[0].clone(), queued[2].clone(), queued[3].clone()];
        assert_eq!(serialized(pending), serialized(expected));
        assert_eq!(
            serialized(connection.receiver.try_iter()),
            serialized([queued[4].clone(), Message::Notification(third)]),
            "messages after the barrier stay in the channel"
        );
        let (connection, client) = Connection::memory();
        client.sender.send(Message::Notification(invalid.clone())).expect("queue");
        client.sender.send(Message::Notification(other)).expect("queue");
        let mut pending = VecDeque::new();
        let latest = Server::<SilentAnalyzer>::coalesce_changes(invalid, &connection.receiver, &mut pending);
        assert_eq!(latest.params, serde_json::Value::Null);
        assert!(pending.is_empty(), "a malformed change supersedes nothing, so nothing is drained");
        assert_eq!(connection.receiver.len(), 2);
    }

    #[test]
    fn coalescing_passes_over_a_response_to_a_later_change_for_the_same_document() {
        let (connection, _client) = Connection::memory();
        let response = Message::Response(Response::new_ok(RequestId::from(1), serde_json::Value::Null));
        let mut pending = VecDeque::from([response.clone(), Message::Notification(change("file:///a", 2))]);

        let latest = Server::<SilentAnalyzer>::coalesce_changes(change("file:///a", 1), &connection.receiver, &mut pending);

        assert_eq!(latest.params, change("file:///a", 2).params);
        assert_eq!(serialized(pending), serialized([response]));
    }

    /// Flags every `teh` in the one file named `file`, and moves on to `b.rs` when reloaded.
    #[derive(Debug)]
    struct FlagsOneFile {
        file: &'static str,
    }

    impl crate::Analyzer for FlagsOneFile {
        fn analyze(&mut self, path: &Utf8Path, source: &str, out: &mut Vec<Issue>) {
            if path.file_name() == Some(self.file) {
                out.extend(source.match_indices("teh").map(|(start, word)| Issue {
                    span: Span::new(start, start + word.len()),
                    ..issue(word, IssueKind::Spelling, &["the"], None)
                }));
            }
        }

        fn reload(&mut self, _paths: &[Utf8PathBuf]) -> Result<(), String> {
            self.file = "b.rs";
            Ok(())
        }
    }

    fn actions_at_start(server: &mut Server<FlagsOneFile>, uri: &Uri) -> usize {
        server
            .code_actions(&CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::default(),
                context: CodeActionContext::default(),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .len()
    }

    #[test]
    fn code_actions_reuse_findings_only_for_the_same_document_and_text() {
        let a = Uri::from_str("file:///src/a.rs").expect("URI");
        let b = Uri::from_str("file:///src/b.rs").expect("URI");
        let mut server = Server::new(FlagsOneFile { file: "a.rs" });
        server.documents.open(a.clone(), String::from("teh"));
        server.documents.open(b.clone(), String::from("teh"));

        assert_ne!(actions_at_start(&mut server, &a), 0);
        assert_eq!(
            actions_at_start(&mut server, &b),
            0,
            "identical text in another document does not inherit its findings"
        );
        assert_ne!(actions_at_start(&mut server, &a), 0);

        server.documents.update(a.clone(), String::from("the"));

        assert_eq!(
            actions_at_start(&mut server, &a),
            0,
            "changed text in the same document is analyzed afresh"
        );
    }

    #[test]
    fn a_notification_discards_the_findings_code_actions_reuse() {
        let a = Uri::from_str("file:///src/a.rs").expect("URI");
        let mut server = Server::new(FlagsOneFile { file: "a.rs" });
        server.documents.open(a.clone(), String::from("teh"));
        assert_ne!(actions_at_start(&mut server, &a), 0);

        let messages = server.notification(Notification::new(
            String::from("workspace/didChangeWatchedFiles"),
            DidChangeWatchedFilesParams { changes: Vec::new() },
        ));

        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(
            actions_at_start(&mut server, &a),
            0,
            "the reloaded analyzer no longer flags the unchanged text"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_name_the_same_file_across_separators_and_letter_case_only() {
        assert!(super::same_file(
            Utf8Path::new(r"C:\Project\spellotron.toml"),
            Utf8Path::new("c:/project/Spellotron.toml")
        ));
        assert!(
            !super::same_file(Utf8Path::new("C:/a/\u{df}.toml"), Utf8Path::new("C:/a/ss.toml")),
            "a sharp s and a double s are different file names"
        );
    }

    #[test]
    fn configuration_paths_are_encoded_as_absolute_file_uris() {
        assert_eq!(
            super::file_uri(Utf8Path::new("/project/a b#é.toml")).expect("encoded URI").as_str(),
            "file:///project/a%20b%23%C3%A9.toml"
        );
        #[cfg(windows)]
        assert_eq!(
            super::file_uri(Utf8Path::new(r"C:\project\a b.toml")).expect("drive URI").as_str(),
            "file:///C:/project/a%20b.toml"
        );
    }

    #[test]
    fn spelling_findings_are_informational() {
        assert_eq!(severity_for(IssueSeverity::Ordinary), DiagnosticSeverity::INFORMATION);
    }

    #[test]
    fn a_misspelling_is_blamed_on_the_dictionary_and_offers_what_it_has() {
        let message = message_for(&issue("mispelled", IssueKind::Spelling, &["misspelled", "dispelled"], None));

        assert_eq!(message, "`mispelled` is not in the dictionary; did you mean: misspelled, dispelled");
    }

    #[test]
    fn a_misspelling_with_nothing_to_offer_says_only_that() {
        let message = message_for(&issue("xyzzy", IssueKind::Spelling, &[], None));

        assert_eq!(message, "`xyzzy` is not in the dictionary");
    }

    #[test]
    fn a_capitalization_names_the_form_rather_than_calling_the_word_unknown() {
        let message = message_for(&issue("github", IssueKind::Capitalization, &["GitHub"], Some("GitHub")));

        assert_eq!(message, "`github` is written `GitHub`");
    }

    #[test]
    fn a_replacement_names_what_to_use_instead() {
        let message = message_for(&issue("whitelist", IssueKind::Replacement, &["allowlist"], Some("allowlist")));

        assert_eq!(message, "use `allowlist` instead of `whitelist`");
    }

    #[test]
    fn a_forbidden_term_says_it_is_forbidden_and_offers_no_replacement() {
        let message = message_for(&issue("master", IssueKind::Forbidden, &[], None));

        assert_eq!(message, "`master` is forbidden by this project");
    }

    #[test]
    fn a_known_misspelling_names_the_word_it_is_a_misspelling_of() {
        let message = message_for(&issue("recieve", IssueKind::Correction, &["receive"], Some("receive")));

        assert_eq!(message, "`recieve` is a known misspelling of `receive`");
    }

    #[test]
    fn a_known_misspelling_of_two_words_offers_both_and_chooses_neither() {
        let message = message_for(&issue("aache", IssueKind::Correction, &["ache", "cache"], None));

        assert_eq!(message, "`aache` is a known misspelling; did you mean one of: ache, cache");
    }

    #[test]
    fn a_word_spelled_two_ways_names_the_spelling_the_project_uses_more() {
        let message = message_for(&issue("catalogue", IssueKind::Variant, &["catalog"], None));

        assert_eq!(
            message,
            "`catalogue` is the spelling this project uses less; it writes `catalog` elsewhere"
        );

        let message = message_for(&issue("catalogue", IssueKind::Variant, &[], None));

        assert_eq!(
            message, "`catalogue` is the spelling this project uses less; it writes `` elsewhere",
            "no suggestion, no word"
        );
    }

    #[test]
    fn a_broken_link_and_a_dangling_anchor_are_each_named_as_what_they_are() {
        let message = message_for(&issue("docs/MANUAL.md", IssueKind::Link, &[], None));

        assert_eq!(message, "`docs/MANUAL.md` is a link to a file that does not exist");

        let message = message_for(&issue("a.md#gone", IssueKind::Anchor, &[], None));

        assert_eq!(message, "`a.md#gone` is a link to an anchor that file does not have");
    }

    #[test]
    fn a_dictionary_guess_is_offered_as_a_suggestion_a_known_correction_as_a_fact() {
        assert_eq!(replace_title(IssueKind::Spelling, "misspelled"), "Replace with `misspelled`");
        assert_eq!(
            replace_title(IssueKind::Correction, "receive"),
            "Replace with the known correction `receive`"
        );
    }

    #[test]
    fn the_stand_in_analyzer_finds_nothing_because_it_exists_only_to_name_the_capabilities() {
        // It is handed to no session; anything it reported would be a finding no editor asked
        // for and no document backs.
        let mut found = Vec::new();

        SilentAnalyzer.analyze(Utf8Path::new("a.rs"), "// a mispelled word", &mut found);

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_non_file_document_is_analyzed_as_untitled() {
        let uri = Uri::from_str("untitled:buffer").expect("URI");
        let mut analyzer = SilentAnalyzer;

        assert_eq!(issues(&mut analyzer, &uri, "text", &SessionIgnores::default()).len(), 0);
        assert_eq!(document_path(&uri), Utf8Path::new("untitled"));
        assert_eq!(NativeDocumentLoader.load(&uri).expect("a non-file URI is not an I/O failure"), None);
    }

    #[test]
    fn publishing_an_open_document_borrows_its_stored_buffer() {
        let uri = Uri::from_str("file:///src/lib.rs").expect("URI");
        let mut documents = Documents::new();
        documents.open(uri.clone(), String::from("// document text"));
        let expected = documents.text(&uri).expect("the document is open").as_ptr() as usize;
        let mut analyzer = SourceAddress { expected, calls: 0 };
        let versions = HashMap::from([(uri.as_str().to_owned(), 3)]);

        let messages = publish(&mut analyzer, &documents, &versions, &SessionIgnores::default(), &uri);

        assert_eq!(analyzer.calls, 1);
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn code_actions_analyze_the_current_stored_buffer_in_place() {
        let uri = Uri::from_str("file:///src/lib.rs").expect("URI");
        let mut server = Server::new(SourceAddress::default());
        server.documents.open(uri.clone(), String::from("// current document text"));
        server.analyzer.expected = server.documents.text(&uri).expect("the document is open").as_ptr() as usize;
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::default(),
            context: CodeActionContext::default(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };

        let actions = server.code_actions(&params);

        assert_eq!(server.analyzer.calls, 1);
        assert_eq!(actions.len(), 0);
    }

    #[test]
    fn an_answer_that_cannot_be_written_out_becomes_a_refusal_carrying_the_same_identifier() {
        // A client that is never told what became of a request waits on it forever, so even a
        // payload the server cannot write has to leave the client with an answer.
        let no_json_for_this = HashMap::from([((1_u8, 2_u8), 3_u8)]);

        let response = result(RequestId::from(7), &no_json_for_this);

        assert_eq!(response.id, RequestId::from(7));

        let error = response.response_result.expect_err("a refusal");
        assert!(error.message.contains("key must be a string"), "{}", error.message);

        let serialization_error = serde_json::to_value(&no_json_for_this).expect_err("map keys are not strings");
        let response = result_value(RequestId::from(8), Err(serialization_error));
        let _error = response.response_result.expect_err("a refusal");
    }

    #[test]
    fn capability_serialization_failures_end_initialization_before_the_handshake() {
        let (server, _client) = Connection::memory();
        let error = serde_json::from_str::<serde_json::Value>("{").expect_err("invalid JSON");

        let error = initialize_with(&server, Err(error)).expect_err("initialization fails");

        assert!(error.is_capability_serialization());
        assert!(error.source().is_some());
    }

    #[test]
    fn a_disconnected_client_makes_sending_fail() {
        let (server, client) = Connection::memory();
        drop(client);

        let error = send_all(
            &server,
            vec![Message::Response(Response::new_ok(RequestId::from(1), serde_json::Value::Null))],
        )
        .expect_err("a disconnected client rejects outgoing messages");

        assert!(error.is_connection_closed());
        assert!(error.source().is_some());
    }

    #[test]
    fn an_incremental_change_is_refused_before_the_document_is_touched() {
        let mut server = Server::new(SilentAnalyzer);
        let uri = Uri::from_str("file:///src/lib.rs").expect("URI");
        server.documents.open(uri.clone(), String::from("original text"));

        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version: 2,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: Some(Range {
                    start: Position { line: 0, character: 0 },
                    end: Position { line: 0, character: 8 },
                }),
                range_length: None,
                text: String::from("changed"),
            }],
        };
        let notification = Notification::new(String::from("textDocument/didChange"), params);

        let messages = server.notification(notification);

        assert_eq!(messages.len(), 1, "{messages:?}");
        let rendered = format!("{:?}", messages[0]);
        assert!(rendered.contains("window/showMessage"), "{rendered}");
        assert!(rendered.contains("incremental"), "{rendered}");
        assert_eq!(server.documents.text(&uri), Some("original text"), "the stored buffer is untouched");
    }

    #[test]
    fn generated_debug_output_names_server_and_execution_errors() {
        let server = Server::new(SilentAnalyzer);
        let error = ExecuteError::UnknownCommand(String::from("unknown"));

        assert!(format!("{server:?}").contains("Server"));
        assert!(format!("{error:?}").contains("UnknownCommand"));
    }

    #[test]
    fn a_watched_files_notification_with_unreadable_parameters_is_ignored() {
        let mut server = Server::new(SilentAnalyzer);
        let notification = Notification::new(String::from("workspace/didChangeWatchedFiles"), serde_json::Value::Null);

        let messages = server.notification(notification);

        assert!(messages.is_empty(), "{messages:?}");
    }

    #[test]
    fn publishing_a_document_that_is_not_open_reports_nothing() {
        let uri = Uri::from_str("file:///src/lib.rs").expect("URI");
        let documents = Documents::new();
        let versions = HashMap::new();
        let mut analyzer = SilentAnalyzer;

        let messages = publish(&mut analyzer, &documents, &versions, &SessionIgnores::default(), &uri);

        assert!(messages.is_empty(), "{messages:?}");
    }

    #[test]
    fn an_unknown_command_and_a_missing_word_are_refused_without_a_cause() {
        let mut analyzer = SilentAnalyzer;

        let unknown = execute(
            &mut analyzer,
            &ExecuteCommandParams {
                command: String::from("spellotron.doesNotExist"),
                ..ExecuteCommandParams::default()
            },
        )
        .expect_err("an unrecognized command is refused");
        assert_eq!(
            unknown.to_string(),
            "this server does not know the command `spellotron.doesNotExist`"
        );
        assert!(unknown.source().is_none());

        let missing_word = execute(
            &mut analyzer,
            &ExecuteCommandParams {
                command: String::from(REMEMBER_COMMAND),
                ..ExecuteCommandParams::default()
            },
        )
        .expect_err("a command with no word argument is refused");
        assert_eq!(missing_word.to_string(), format!("`{REMEMBER_COMMAND}` takes one word"));
        assert!(missing_word.source().is_none());
    }

    #[test]
    fn a_failed_remember_command_is_reported_with_its_cause() {
        // The stand-in analyzer accepts no words, so this drives `ExecuteError::Remember` and lets
        // the test observe that its `source` carries the underlying `RememberError`.
        let mut analyzer = SilentAnalyzer;

        let failure = execute(
            &mut analyzer,
            &ExecuteCommandParams {
                command: String::from(REMEMBER_COMMAND),
                arguments: vec![serde_json::Value::String(String::from("spellotron"))],
                ..ExecuteCommandParams::default()
            },
        )
        .expect_err("the stand-in analyzer has no project word list");

        assert!(failure.source().is_some());
        assert!(failure.to_string().contains("spellotron"), "{failure}");
    }
}
