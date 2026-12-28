// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The server driven the way an editor drives it: over a connection, with real messages.
//!
//! These tests use an in-memory connection rather than a child process, so they exercise the real
//! dispatch and serialization while still running in milliseconds. The analyzer is a stub that
//! flags one fixed word, because what is under test here is protocol behavior, not spelling.
//!
//! The server runs on the test's own thread. Each step queues its messages, hangs up, and serves
//! until the server has read them all, so everything the server sends in answer is already waiting
//! when the test looks, and a message it should have sent and did not fails the test at once rather
//! than leaving it waiting on a channel.

use core::cell::RefCell;
use core::error::Error;
use core::fmt;
use core::str::FromStr as _;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::thread;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_lsp::{
    Analyzer, ConfigExclusion, DocumentLoadError, DocumentLoader, HoverExplanation, Insertion, Issue, IssueKind, IssueSeverity,
    NativeDocumentLoader, RememberError, ServeError, Server,
};
use cargo_spellotron_text::Span;
use lsp_server::{Connection, Message, Notification, Request, RequestId};
use lsp_types::{Diagnostic, DidOpenTextDocumentParams, PublishDiagnosticsParams, TextDocumentItem, Uri};

#[derive(Debug)]
struct StubError(&'static str);

impl fmt::Display for StubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Error for StubError {}

#[derive(Debug)]
enum MemoryDocument {
    Text(String),
    Missing,
    Failure(&'static str),
}

#[derive(Debug)]
struct MemoryLoader(MemoryDocument);

impl DocumentLoader for MemoryLoader {
    fn load(&mut self, uri: &Uri) -> Result<Option<String>, DocumentLoadError> {
        match &self.0 {
            MemoryDocument::Text(text) => Ok(Some(text.clone())),
            MemoryDocument::Missing => Ok(None),
            MemoryDocument::Failure(message) => Err(DocumentLoadError::new(uri.clone(), StubError(message))),
        }
    }
}

/// The loader a session reads saved documents through.
#[derive(Debug)]
enum Loader {
    Native(NativeDocumentLoader),
    Memory(MemoryLoader),
}

impl DocumentLoader for Loader {
    fn load(&mut self, uri: &Uri) -> Result<Option<String>, DocumentLoadError> {
        match self {
            Self::Native(loader) => loader.load(uri),
            Self::Memory(loader) => loader.load(uri),
        }
    }
}

/// Where the stub's configuration exclusion reads the configuration from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exclusion {
    /// Nowhere: it offers no exclusion, as an analyzer without a configuration does.
    Unsupported,

    /// The editor's buffer when the configuration is open there, as an analyzer should.
    ThroughOpen,

    /// The file on disk, whatever the editor holds.
    FromDisk,
}

/// The configuration file the stub's exclusions edit.
const CONFIG_PATH: &str = "/project/spellotron.toml";

/// The URI an editor names that configuration file by.
const CONFIG_URI: &str = "file:///project/spellotron.toml";

/// The text that configuration file holds on disk.
const CONFIG_ON_DISK: &str = "[files]\nexclude = []\n";

/// What the stub has been asked and told, shared with the test that owns its session.
#[derive(Debug, Default)]
struct Record {
    remembered: Mutex<Vec<String>>,
    configured: Mutex<Vec<String>>,
    reload_error: Mutex<Option<String>>,
    analyzed: Mutex<Vec<(Utf8PathBuf, String)>>,
    reloaded: Mutex<Vec<Vec<Utf8PathBuf>>>,
}

/// An analyzer that flags one fixed word and records what it was asked to do.
#[derive(Debug)]
struct Stub {
    record: Arc<Record>,
    active: Vec<String>,
    can_remember: bool,
    kind: IssueKind,

    /// Whether this analyzer offers hovers, so a test can watch the capability follow it.
    hover: bool,

    /// Whether this analyzer can write an in-file directive; when it cannot, the server has to
    /// route exclusion to the configuration instead.
    directive: bool,

    exclusion: Exclusion,

    /// A problem to report once, as a workspace with no dictionary would.
    notice: Option<String>,
}

impl Default for Stub {
    fn default() -> Self {
        Self {
            record: Arc::default(),
            active: Vec::new(),
            can_remember: true,
            kind: IssueKind::Spelling,
            hover: true,
            directive: true,
            exclusion: Exclusion::ThroughOpen,
            notice: None,
        }
    }
}

impl Analyzer for Stub {
    fn analyze(&mut self, path: &Utf8Path, source: &str, out: &mut Vec<Issue>) {
        self.record
            .analyzed
            .lock()
            .expect("no test panics while holding the analysis record")
            .push((path.to_owned(), source.to_owned()));

        // A word that has been remembered stops being flagged, so that a test can tell a stale
        // publication from a fresh one rather than merely counting messages.
        if self
            .record
            .remembered
            .lock()
            .is_ok_and(|remembered| remembered.iter().any(|word| word == "mispelled"))
            || self.active.iter().any(|word| word == "mispelled")
        {
            return;
        }

        let mut from = 0;

        while let Some(offset) = source.get(from..).and_then(|rest| rest.find("mispelled")) {
            let start = from + offset;

            out.push(Issue {
                word: String::from("mispelled"),
                span: Span::new(start, start + "mispelled".len()),
                kind: self.kind,
                suggestions: if self.kind == IssueKind::Replacement {
                    Vec::new()
                } else {
                    vec![String::from("misspelled"), String::from("dispelled")]
                },
                expected: None,
                note: None,
                severity: IssueSeverity::Ordinary,
            });

            from = start + "mispelled".len();
        }
    }

    fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    fn remember(&mut self, word: &str) -> Result<(), RememberError> {
        if !self.can_remember {
            return Err(RememberError::project(word, StubError("nowhere to record it")));
        }

        {
            let mut remembered = self
                .record
                .remembered
                .lock()
                .map_err(|_ignored| RememberError::project(word, StubError("the lock was poisoned")))?;
            remembered.push(word.to_owned());
        }

        Ok(())
    }

    fn remember_everywhere(&mut self, word: &str) -> Result<(), RememberError> {
        // Recorded with a marker rather than in a second list, so that a test can tell which of
        // the two destinations the server chose.
        if !self.can_remember {
            return Err(RememberError::user(word, StubError("nowhere to record it")));
        }

        self.record
            .remembered
            .lock()
            .map_err(|_ignored| RememberError::user(word, StubError("the lock was poisoned")))?
            .push(format!("everywhere:{word}"));

        Ok(())
    }

    fn reload(&mut self, paths: &[Utf8PathBuf]) -> Result<(), String> {
        self.record
            .reloaded
            .lock()
            .map_err(|_ignored| String::from("the reload lock was poisoned"))?
            .push(paths.to_vec());

        let reload_error = self
            .record
            .reload_error
            .lock()
            .map_err(|_ignored| String::from("the reload-error lock was poisoned"))?
            .clone();

        if let Some(message) = reload_error {
            return Err(message);
        }

        let configured = self
            .record
            .configured
            .lock()
            .map_err(|_ignored| String::from("the configuration lock was poisoned"))?
            .clone();
        self.active = configured;

        Ok(())
    }

    fn supports_hover(&self) -> bool {
        self.hover
    }

    fn explain(&mut self, _path: &Utf8Path, source: &str, offset: usize) -> Option<HoverExplanation> {
        if !self.hover {
            return None;
        }

        let mut from = 0;
        while let Some(relative) = source.get(from..).and_then(|rest| rest.find("mispelled")) {
            let start = from + relative;
            let end = start + "mispelled".len();

            if (start..end).contains(&offset) {
                return Some(HoverExplanation {
                    span: Span::new(start, end),
                    contents: String::from("`mispelled` would be reported: nothing knows it"),
                });
            }

            from = end;
        }

        None
    }

    fn ignore_directive(&self, _path: &Utf8Path, _source: &str, word: Option<&str>) -> Option<Insertion> {
        if !self.directive {
            return None;
        }

        let body = word.map_or_else(
            || String::from("spellotron:ignore-file"),
            |word| format!("spellotron:ignore-file {word}"),
        );

        Some(Insertion {
            at: 0,
            text: format!("// {body}\n"),
        })
    }

    fn exclude_via_config<'open>(&self, _path: &Utf8Path, open: &dyn Fn(&Utf8Path) -> Option<&'open str>) -> Option<ConfigExclusion> {
        let path = Utf8PathBuf::from(CONFIG_PATH);
        let source = match self.exclusion {
            Exclusion::Unsupported => return None,
            Exclusion::ThroughOpen => open(&path).unwrap_or(CONFIG_ON_DISK),
            Exclusion::FromDisk => CONFIG_ON_DISK,
        };

        Some(ConfigExclusion {
            path,
            source: String::from(source),
            contents: source.replace("exclude = []", "exclude = [\"src/x.bin\"]"),
        })
    }
}

#[test]
fn a_poisoned_remembered_word_lock_is_reported() {
    let record = Arc::new(Record::default());
    let poison = Arc::clone(&record);
    let _ignored = thread::spawn(move || {
        let _guard = poison.remembered.lock().expect("lock");
        panic!("poison the lock");
    })
    .join();
    let mut stub = Stub { record, ..Stub::default() };

    let error = stub.remember("word").expect_err("the poisoned lock is unusable");

    assert_eq!(error.source().expect("the cause").to_string(), "the lock was poisoned");
}

#[test]
fn a_bare_exit_terminates_immediately_with_a_protocol_error() {
    let session = Session::start(true);
    let exit = Message::Notification(Notification::new(String::from("exit"), serde_json::Value::Null));
    let later = Message::Request(Request::new(RequestId::from(1), String::from("unknown"), serde_json::Value::Null));

    let error = session
        .try_deliver([exit, later])
        .expect_err("exit before shutdown violates the protocol");

    assert!(error.is_protocol());
    assert!(error.to_string().contains("before a shutdown request"), "{error}");
    session.assert_quiet("nothing after a bare exit is served");
}

/// A server, the analyzer's record, and everything the server has sent that the test has not read.
struct Session {
    server: RefCell<Server<Stub, Loader>>,
    outbox: RefCell<VecDeque<Message>>,
    record: Arc<Record>,
}

impl Session {
    /// A server over the stub analyzer, reading saved documents from disk.
    fn start(can_remember: bool) -> Self {
        Self::with(Stub {
            can_remember,
            ..Stub::default()
        })
    }

    /// A custom analyzer returning a finding for the given reason.
    fn with_kind(kind: IssueKind) -> Self {
        Self::with(Stub { kind, ..Stub::default() })
    }

    /// The same, over an analyzer that has a problem to report before it can check anything.
    fn troubled(notice: &str) -> Self {
        Self::with(Stub {
            notice: Some(String::from(notice)),
            ..Stub::default()
        })
    }

    /// An analyzer that cannot explain a word, so hover is neither advertised nor answered.
    fn without_hover() -> Self {
        Self::with(Stub {
            hover: false,
            ..Stub::default()
        })
    }

    /// An analyzer whose documents have nowhere to hold a directive, so exclusion has to go
    /// through a configuration edit.
    fn excludes_through_config() -> Self {
        Self::with(Stub {
            directive: false,
            ..Stub::default()
        })
    }

    /// A server over `analyzer`, reading saved documents from disk.
    fn with(analyzer: Stub) -> Self {
        Self::serving(analyzer, Loader::Native(NativeDocumentLoader))
    }

    /// A server over the stub analyzer, reading saved documents through `loader`.
    fn loading(loader: MemoryLoader) -> Self {
        Self::serving(Stub::default(), Loader::Memory(loader))
    }

    fn serving(analyzer: Stub, loader: Loader) -> Self {
        let record = Arc::clone(&analyzer.record);

        Self {
            server: RefCell::new(Server::with_loader(analyzer, loader)),
            outbox: RefCell::new(VecDeque::new()),
            record,
        }
    }

    /// Delivers `messages` as one burst the server finds already queued, serves until it has read
    /// them all, and keeps whatever it sent for the test to read.
    fn try_deliver(&self, messages: impl IntoIterator<Item = Message>) -> Result<(), ServeError> {
        let (server_end, client) = Connection::memory();

        for message in messages {
            client
                .sender
                .send(message)
                .expect("an in-memory channel accepts messages while its receiver is held");
        }

        // Hanging up is what ends the server's loop once the queue is empty.
        drop(client.sender);
        let served = self.server.borrow_mut().serve(&server_end);
        self.outbox.borrow_mut().extend(client.receiver.try_iter());

        served
    }

    fn deliver(&self, messages: impl IntoIterator<Item = Message>) {
        self.try_deliver(messages)
            .expect("the server serves every message and returns when the client hangs up");
    }

    fn notify<P: serde::Serialize>(&self, method: &str, params: P) {
        self.send(Message::Notification(Notification {
            method: String::from(method),
            params: serde_json::to_value(params).expect("the parameters serialize"),
        }));
    }

    /// Sends whatever the test wants the server to receive, answer or no answer.
    fn send(&self, message: Message) {
        self.deliver([message]);
    }

    fn request<P: serde::Serialize>(&self, id: i32, method: &str, params: P) -> Message {
        self.send(Message::Request(Request {
            id: RequestId::from(id),
            method: String::from(method),
            params: serde_json::to_value(params).expect("the parameters serialize"),
        }));

        self.receive()
    }

    /// The next message the server sent.
    fn receive(&self) -> Message {
        self.outbox
            .borrow_mut()
            .pop_front()
            .expect("the server sent the message this test expected next")
    }

    /// Fails unless every message the server sent has been read.
    fn assert_quiet(&self, why: &str) {
        let outbox = self.outbox.borrow();

        assert!(outbox.is_empty(), "{why}: {outbox:?}");
    }

    /// The diagnostics carried by the next publication.
    fn diagnostics(&self) -> Vec<Diagnostic> {
        self.publication().1
    }

    /// The document and diagnostics carried by the next publication.
    fn publication(&self) -> (String, Vec<Diagnostic>) {
        let (uri, _version, diagnostics) = self.versioned_publication();

        (uri, diagnostics)
    }

    /// The document, version, and diagnostics carried by the next publication.
    fn versioned_publication(&self) -> (String, Option<i32>, Vec<Diagnostic>) {
        let Message::Notification(notification) = self.receive() else {
            unreachable!("the server answers a document event with a notification");
        };

        assert_eq!(notification.method, "textDocument/publishDiagnostics");

        let params: PublishDiagnosticsParams = serde_json::from_value(notification.params).expect("diagnostics parameters");

        (params.uri.as_str().to_owned(), params.version, params.diagnostics)
    }

    /// What the analyzer was asked to remember.
    fn remembered(&self) -> Vec<String> {
        self.record.remembered.lock().expect("the lock is not poisoned").clone()
    }

    /// The texts the analyzer was asked to check, in order.
    fn analyzed_sources(&self) -> Vec<String> {
        self.record
            .analyzed
            .lock()
            .expect("the lock is not poisoned")
            .iter()
            .map(|(_path, source)| source.clone())
            .collect()
    }

    /// The paths the analyzer was asked to check, in order.
    fn analyzed_paths(&self) -> Vec<Utf8PathBuf> {
        self.record
            .analyzed
            .lock()
            .expect("the lock is not poisoned")
            .iter()
            .map(|(path, _source)| path.clone())
            .collect()
    }

    /// The paths each reload was given, in order.
    fn reloaded(&self) -> Vec<Vec<Utf8PathBuf>> {
        self.record.reloaded.lock().expect("the lock is not poisoned").clone()
    }

    fn configure_word(&self, word: &str) {
        self.record
            .configured
            .lock()
            .expect("the configuration lock is not poisoned")
            .push(String::from(word));
    }

    fn fail_reloads_with(&self, message: &str) {
        *self.record.reload_error.lock().expect("the reload-error lock is not poisoned") = Some(String::from(message));
    }
}

/// The document every test works on.
fn uri() -> Uri {
    Uri::from_str("file:///src/lib.rs").expect("a valid URI")
}

/// A second document, for the tests that need more than one open at a time.
fn second_uri() -> Uri {
    Uri::from_str("file:///src/other.rs").expect("a valid URI")
}

/// Opens a document with the given contents.
fn open(session: &Session, text: &str) {
    open_named(session, &uri(), text);
}

/// Opens a named document with the given contents.
fn open_named(session: &Session, uri: &Uri, text: &str) {
    session.notify(
        "textDocument/didOpen",
        DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: String::from("rust"),
                version: 1,
                text: String::from(text),
            },
        },
    );
}

mod diagnostics {
    use cargo_spellotron_lsp::IssueKind;
    use lsp_server::Message;
    use lsp_types::{
        DidChangeTextDocumentParams, DidCloseTextDocumentParams, Position, TextDocumentContentChangeEvent, TextDocumentIdentifier,
        VersionedTextDocumentIdentifier,
    };

    use super::{Session, open, open_named, second_uri, uri};

    #[test]
    fn opening_a_document_publishes_diagnostics_for_it() {
        // Diagnostics on open, not on save: someone who opens a file should see its problems
        // without having to touch it first.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");

        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("mispelled"), "{}", diagnostics[0].message);
    }

    #[test]
    fn diagnostic_publications_name_the_document_version_they_describe() {
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        let (_uri, version, diagnostics) = session.versioned_publication();

        assert_eq!(version, Some(1));
        assert_eq!(diagnostics.len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 7 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from("// clean\n"),
                }],
            },
        );

        let (_uri, version, diagnostics) = session.versioned_publication();
        assert_eq!(version, Some(7));
        assert_eq!(diagnostics, [] as [lsp_types::Diagnostic; 0]);
    }

    #[test]
    fn an_analyzer_that_cannot_check_anything_says_why_rather_than_going_quiet() {
        // A server that reports no misspellings and gives no reason is read as a broken
        // extension, not as a missing dictionary, and the user uninstalls it rather than
        // installing one. The message is shown once — the analyzer hands it over, and has
        // nothing further to say on the next document.
        let session = Session::troubled("no dictionary for `xx_YY` was found");

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let Message::Notification(notification) = session.receive() else {
            unreachable!("a notice is a notification");
        };

        assert_eq!(notification.method, "window/showMessage");
        assert!(notification.params.to_string().contains("xx_YY"), "{}", notification.params);

        // The second document produces its diagnostics and no second complaint.
        open_named(&session, &second_uri(), "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
    }

    #[test]
    fn a_diagnostic_covers_exactly_the_word() {
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");

        let range = session.diagnostics()[0].range;
        assert_eq!(range.start, Position { line: 0, character: 5 });
        assert_eq!(range.end, Position { line: 0, character: 14 });
    }

    #[test]
    fn a_diagnostic_says_where_it_came_from_and_what_to_write_instead() {
        // The `source` field is what lets someone filter this tool out of a busy problems panel,
        // and what tells them which tool to configure.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");

        let diagnostic = session.diagnostics().remove(0);
        assert_eq!(diagnostic.source.as_deref(), Some("spellotron"));
        assert!(diagnostic.message.contains("misspelled"), "{}", diagnostic.message);
    }

    #[test]
    fn a_known_correction_without_one_certain_answer_lists_the_choices() {
        let session = Session::with_kind(IssueKind::Correction);

        open(&session, "// a mispelled word\n");

        let diagnostic = session.diagnostics().remove(0);
        assert!(diagnostic.message.contains("known misspelling"), "{}", diagnostic.message);
        assert!(diagnostic.message.contains("misspelled, dispelled"), "{}", diagnostic.message);
    }

    #[test]
    fn a_diagnostic_names_its_reason_in_the_code_an_editor_can_filter_on() {
        // The stub flags a dictionary miss, so the code an editor groups or hides by is
        // `spelling`; a configured replacement or a known misspelling would carry its own.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");

        let code = session.diagnostics().remove(0).code;
        assert_eq!(code, Some(lsp_types::NumberOrString::String(String::from("spelling"))));
    }

    #[test]
    fn every_spelling_reason_can_be_rendered_by_the_running_server() {
        for kind in [
            IssueKind::Capitalization,
            IssueKind::Replacement,
            IssueKind::Variant,
            IssueKind::Link,
            IssueKind::Anchor,
        ] {
            let session = Session::with_kind(kind);
            open(&session, "// a mispelled word\n");

            assert_eq!(session.diagnostics().len(), 1, "{kind:?}");
        }
    }

    #[test]
    fn editing_a_document_republishes_against_the_new_text() {
        // The editor's copy is the one that matters; a server answering from disk would keep
        // reporting a word that has already been fixed.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from("// a correct word\n"),
                }],
            },
        );

        assert_eq!(session.diagnostics(), [] as [lsp_types::Diagnostic; 0]);
    }

    #[test]
    fn closing_a_document_withdraws_its_diagnostics() {
        // Diagnostics belong to the server until it says otherwise, so a closed file whose
        // squiggles are never cleared haunts the problems panel for the rest of the session.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didClose",
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
            },
        );

        assert_eq!(session.diagnostics(), [] as [lsp_types::Diagnostic; 0]);
    }

    #[test]
    fn a_clean_document_publishes_an_empty_list_rather_than_nothing() {
        // Saying nothing would leave whatever the editor drew last time on the screen.
        let session = Session::start(true);

        open(&session, "// a correct word\n");

        assert_eq!(session.diagnostics(), [] as [lsp_types::Diagnostic; 0]);
    }

    #[test]
    fn several_misspellings_are_all_reported() {
        let session = Session::start(true);

        open(&session, "// a mispelled and mispelled word\n");

        assert_eq!(session.diagnostics().len(), 2);
    }
}

mod code_actions {
    use core::str::FromStr as _;

    use cargo_spellotron_lsp::{IGNORE_SESSION_COMMAND, IssueKind, REMEMBER_COMMAND, REMEMBER_EVERYWHERE_COMMAND};
    use lsp_server::Message;
    use lsp_types::{
        CodeActionContext, CodeActionOrCommand, CodeActionParams, CodeActionResponse, DidChangeTextDocumentParams, DocumentChanges, OneOf,
        PartialResultParams, Position, Range, TextDocumentContentChangeEvent, TextDocumentIdentifier, Uri, VersionedTextDocumentIdentifier,
        WorkDoneProgressParams, WorkspaceEdit,
    };

    use super::{Session, open, open_named, uri};

    /// Whether any of `edit`'s changes replace existing text rather than insert at a point.
    fn edit_replaces_text(edit: &WorkspaceEdit) -> bool {
        let Some(DocumentChanges::Edits(documents)) = &edit.document_changes else {
            return false;
        };

        documents.iter().flat_map(|document| &document.edits).any(|edit| match edit {
            OneOf::Left(edit) => edit.range.start != edit.range.end,
            OneOf::Right(_) => false,
        })
    }

    /// The single text edit an action carries, whatever file it targets.
    fn sole_edit(action: &CodeActionOrCommand) -> Option<lsp_types::TextEdit> {
        let CodeActionOrCommand::CodeAction(action) = action else {
            return None;
        };
        let DocumentChanges::Edits(documents) = action.edit.as_ref()?.document_changes.as_ref()? else {
            return None;
        };
        let OneOf::Left(edit) = documents.first()?.edits.first()? else {
            return None;
        };

        Some(edit.clone())
    }

    fn actions(session: &Session, range: Range) -> CodeActionResponse {
        let message = session.request(
            1,
            "textDocument/codeAction",
            CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                range,
                context: CodeActionContext::default(),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            },
        );

        let Message::Response(response) = message else {
            unreachable!("the server answers a request with a response");
        };

        serde_json::from_value(response.response_result.expect("a successful response")).expect("code actions")
    }

    const fn over_the_word() -> Range {
        Range {
            start: Position { line: 0, character: 5 },
            end: Position { line: 0, character: 14 },
        }
    }

    #[test]
    fn a_misspelling_offers_each_suggestion_as_a_fix() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let offered: Vec<String> = actions(&session, over_the_word())
            .into_iter()
            .filter_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.title.starts_with("Replace with") => Some(action.title),
                _ => None,
            })
            .collect();

        assert_eq!(
            offered,
            vec![String::from("Replace with `misspelled`"), String::from("Replace with `dispelled`")]
        );
    }

    #[test]
    fn non_ascii_text_uses_utf16_positions_for_diagnostics_and_fixes() {
        let session = Session::start(true);
        open(&session, "// 😀 a mispelled word\n");

        let diagnostic = session.diagnostics().remove(0);
        let expected = Range {
            start: Position { line: 0, character: 8 },
            end: Position { line: 0, character: 17 },
        };
        assert_eq!(diagnostic.range, expected);

        let action = actions(&session, expected)
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.edit.is_some() => Some(action),
                CodeActionOrCommand::CodeAction(_) | CodeActionOrCommand::Command(_) => None,
            })
            .expect("a replacement is offered");
        let changes = action.edit.expect("an edit").document_changes.expect("versioned changes");
        let DocumentChanges::Edits(documents) = changes else {
            panic!("the fix uses text document edits");
        };
        let OneOf::Left(edit) = documents[0].edits[0].clone() else {
            panic!("the edit needs no annotation");
        };

        assert_eq!(edit.range, expected);
    }

    #[test]
    fn a_replacement_less_ban_offers_no_text_edit() {
        let session = Session::with_kind(IssueKind::Replacement);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let offered = actions(&session, over_the_word());

        // The session, accept, and exclude actions may still insert a directive; what a
        // report-only ban must never do is replace or delete the word's own text, which is the
        // only edit with a non-empty range over it.
        assert!(
            !offered.iter().any(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.edit.as_ref().is_some_and(edit_replaces_text),
                CodeActionOrCommand::Command(_) => false,
            }),
            "a report-only ban must not become a deletion"
        );
    }

    #[test]
    fn a_fix_replaces_exactly_the_misspelled_word_at_its_current_version() {
        // An edit whose range is even slightly wrong silently corrupts the file it was meant to
        // fix, which is the worst thing a quick fix can do.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let action = actions(&session, over_the_word())
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.edit.is_some() => Some(action),
                CodeActionOrCommand::CodeAction(_) | CodeActionOrCommand::Command(_) => None,
            })
            .expect("a fix is offered");

        let changes = action.edit.expect("an edit").document_changes.expect("versioned changes to a file");
        let DocumentChanges::Edits(documents) = changes else {
            panic!("the fix uses text document edits");
        };
        let document = documents.first().expect("one edited document");
        let OneOf::Left(edit) = document.edits.first().expect("one text edit") else {
            panic!("the edit needs no annotation");
        };

        assert_eq!(document.text_document.uri, uri());
        assert_eq!(document.text_document.version, Some(1));
        assert_eq!(edit.range, over_the_word());
        assert_eq!(edit.new_text, "misspelled");
    }

    #[test]
    fn a_fix_after_a_change_uses_the_fresh_text_and_version() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from("// now a mispelled word\n"),
                }],
            },
        );
        let (_uri, version, diagnostics) = session.versioned_publication();
        assert_eq!(version, Some(2));
        assert_eq!(diagnostics.len(), 1);

        let current_range = Range {
            start: Position { line: 0, character: 9 },
            end: Position { line: 0, character: 18 },
        };
        let action = actions(&session, current_range)
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.edit.is_some() => Some(action),
                CodeActionOrCommand::CodeAction(_) | CodeActionOrCommand::Command(_) => None,
            })
            .expect("a current fix is offered");
        let changes = action.edit.expect("an edit").document_changes.expect("versioned changes");
        let DocumentChanges::Edits(documents) = changes else {
            panic!("the fix uses text document edits");
        };
        let document = documents.first().expect("one edited document");
        let OneOf::Left(edit) = document.edits.first().expect("one text edit") else {
            panic!("the edit needs no annotation");
        };

        assert_eq!(document.text_document.version, Some(2));
        assert_eq!(edit.range, current_range);
    }

    #[test]
    fn a_misspelling_offers_to_be_remembered() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let commands: Vec<String> = actions(&session, over_the_word())
            .into_iter()
            .filter_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.command.map(|command| command.command),
                CodeActionOrCommand::Command(command) => Some(command.command),
            })
            .collect();

        assert!(commands.contains(&String::from(REMEMBER_COMMAND)), "{commands:?}");
        assert!(commands.contains(&String::from(REMEMBER_EVERYWHERE_COMMAND)), "{commands:?}");
    }

    #[test]
    fn the_two_ways_to_remember_a_word_are_told_apart_by_their_titles() {
        // An editor shows the title and nothing else, so two actions that read the same are two
        // actions a user has to guess between.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let titles: Vec<String> = actions(&session, over_the_word())
            .into_iter()
            .filter_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.command.map(|_command| action.title),
                CodeActionOrCommand::Command(command) => Some(command.title),
            })
            .collect();

        assert!(titles.iter().any(|title| title.contains("project word list")), "{titles:?}");
        assert!(titles.iter().any(|title| title.contains("personal word list")), "{titles:?}");
    }

    #[test]
    fn a_range_away_from_any_misspelling_offers_nothing() {
        // Offering every fix in the file whenever the cursor moves makes the light bulb useless.
        let session = Session::start(true);
        open(&session, "// a mispelled word\nlet x = 1;\n");
        assert_eq!(session.diagnostics().len(), 1);

        let range = Range {
            start: Position { line: 1, character: 0 },
            end: Position { line: 1, character: 1 },
        };

        assert_eq!(actions(&session, range), [] as [lsp_types::CodeActionOrCommand; 0]);
    }

    #[test]
    fn a_range_ending_where_a_misspelling_starts_does_not_overlap_it() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let range = Range {
            start: Position { line: 0, character: 0 },
            end: Position { line: 0, character: 5 },
        };

        assert_eq!(actions(&session, range), [] as [lsp_types::CodeActionOrCommand; 0]);
    }

    #[test]
    fn a_range_starting_where_a_misspelling_ends_does_not_overlap_it() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let range = Range {
            start: Position { line: 0, character: 14 },
            end: Position { line: 0, character: 15 },
        };

        assert_eq!(actions(&session, range), [] as [lsp_types::CodeActionOrCommand; 0]);
    }

    fn titles(offered: CodeActionResponse) -> Vec<String> {
        offered
            .into_iter()
            .map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.title,
                CodeActionOrCommand::Command(command) => command.title,
            })
            .collect()
    }

    #[test]
    fn a_cursor_inside_or_at_either_end_of_a_misspelling_is_offered_its_fixes() {
        // An editor asking for fixes without a selection sends an empty range at the cursor, and
        // a cursor just after a word is where it lands once the word has been typed.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
        let expected = titles(actions(&session, over_the_word()));
        assert_eq!(expected.len(), 7);

        for character in [5, 9, 14] {
            let cursor = Position { line: 0, character };
            assert_eq!(
                titles(actions(
                    &session,
                    Range {
                        start: cursor,
                        end: cursor
                    }
                )),
                expected,
                "cursor at {character}"
            );
        }

        for character in [4, 15] {
            let cursor = Position { line: 0, character };
            assert_eq!(
                titles(actions(
                    &session,
                    Range {
                        start: cursor,
                        end: cursor
                    }
                )),
                [] as [String; 0],
                "cursor at {character}"
            );
        }
    }

    #[test]
    fn a_configuration_open_in_the_editor_is_edited_as_its_buffer_at_its_version() {
        let session = Session::excludes_through_config();
        let config = Uri::from_str(super::CONFIG_URI).expect("a valid URI");
        let buffer = "[files]\nexclude = []\n# unsaved\nlonger = true\n";
        open_named(&session, &config, super::CONFIG_ON_DISK);
        let _opened = session.diagnostics();
        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: config.clone(),
                    version: 4,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from(buffer),
                }],
            },
        );
        let _changed = session.diagnostics();
        open(&session, "// a mispelled word\n");
        let _diagnostics = session.diagnostics();

        let exclusion = actions(&session, over_the_word())
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.title == "Exclude this file from spellotron" => action.edit,
                _ => None,
            })
            .expect("the exclusion is offered against the open buffer");
        let Some(DocumentChanges::Edits(documents)) = exclusion.document_changes else {
            panic!("document edits");
        };
        let OneOf::Left(edit) = &documents[0].edits[0] else {
            panic!("a plain text edit");
        };

        assert_eq!(documents[0].text_document.uri, config);
        assert_eq!(documents[0].text_document.version, Some(4));
        assert_eq!(
            edit.range,
            Range {
                start: Position { line: 0, character: 0 },
                end: Position { line: 4, character: 0 },
            },
            "the whole buffer is replaced, not the shorter file on disk"
        );
        assert_eq!(edit.new_text, "[files]\nexclude = [\"src/x.bin\"]\n# unsaved\nlonger = true\n");
    }

    #[test]
    fn an_exclusion_read_past_the_open_configuration_is_offered_only_when_the_buffer_matches_it() {
        let session = Session::with(super::Stub {
            directive: false,
            exclusion: super::Exclusion::FromDisk,
            ..super::Stub::default()
        });
        let config = Uri::from_str(super::CONFIG_URI).expect("a valid URI");
        open_named(&session, &config, "[files]\nexclude = []\n# unsaved\n");
        let _opened = session.diagnostics();
        open(&session, "// a mispelled word\n");
        let _diagnostics = session.diagnostics();

        let offered = titles(actions(&session, over_the_word()));
        assert!(
            !offered.iter().any(|title| title == "Exclude this file from spellotron"),
            "{offered:?}"
        );

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: config, version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from(super::CONFIG_ON_DISK),
                }],
            },
        );
        let _changed = session.diagnostics();

        let offered = titles(actions(&session, over_the_word()));
        assert!(
            offered.iter().any(|title| title == "Exclude this file from spellotron"),
            "{offered:?}"
        );
    }

    #[test]
    fn findings_are_reused_only_for_the_same_buffer_until_the_session_changes() {
        let session = Session::start(true);
        let first = "// a mispelled word\n";
        let second = "// one mispelled word\n";
        open(&session, first);
        let _opened = session.diagnostics();

        let offered = titles(actions(&session, over_the_word()));
        assert_eq!(titles(actions(&session, over_the_word())), offered);
        assert_eq!(
            session.analyzed_sources(),
            [first, first],
            "the second request reuses the first's findings"
        );

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from(second),
                }],
            },
        );
        let _changed = session.diagnostics();
        let moved = Range {
            start: Position { line: 0, character: 7 },
            end: Position { line: 0, character: 16 },
        };
        assert_eq!(titles(actions(&session, moved)).len(), offered.len());
        assert_eq!(
            session.analyzed_sources(),
            [first, first, second, second],
            "a changed buffer is analyzed again"
        );

        let Message::Response(response) = session.request(
            2,
            "workspace/executeCommand",
            serde_json::json!({"command": IGNORE_SESSION_COMMAND, "arguments": [uri().as_str(), "mispelled"]}),
        ) else {
            unreachable!("the server answers a request with a response");
        };
        let _granted = response.response_result.expect("the word is ignored for the session");
        let _republished = session.diagnostics();

        assert_eq!(
            actions(&session, moved),
            [] as [CodeActionOrCommand; 0],
            "a command invalidates the reused findings"
        );
    }

    #[test]
    fn asking_about_a_document_that_was_never_opened_is_answered_not_refused() {
        // A stale request from an editor that has moved on must not take the session down.
        let session = Session::start(true);

        assert_eq!(actions(&session, over_the_word()), [] as [lsp_types::CodeActionOrCommand; 0]);
    }

    #[test]
    fn a_finding_can_be_silenced_for_the_session_by_a_command_naming_the_document_and_word() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let action = actions(&session, over_the_word())
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.command.filter(|command| command.command == IGNORE_SESSION_COMMAND),
                CodeActionOrCommand::Command(_) => None,
            })
            .expect("a session-suppression action is offered");

        // The document comes first so the suppression cannot leak into another file, and the word
        // second so it names exactly what to leave alone.
        assert_eq!(
            action.arguments,
            Some(vec![
                serde_json::Value::String(uri().as_str().to_owned()),
                serde_json::Value::String(String::from("mispelled")),
            ])
        );
    }

    #[test]
    fn a_finding_can_be_accepted_for_the_file_as_a_word_specific_directive() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let action = actions(&session, over_the_word())
            .into_iter()
            .find(|action| matches!(action, CodeActionOrCommand::CodeAction(action) if action.title == "Accept `mispelled` in this file"))
            .expect("a file-local acceptance is offered");

        let edit = sole_edit(&action).expect("the acceptance is a workspace edit");

        // An insertion, never a replacement, and it names the word so a real typo beside it stays
        // reported.
        assert_eq!(edit.range.start, edit.range.end);
        assert_eq!(edit.new_text, "// spellotron:ignore-file mispelled\n");
    }

    #[test]
    fn the_whole_file_can_be_excluded_by_a_bare_directive_written_into_it() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let excludes: Vec<_> = actions(&session, over_the_word())
            .into_iter()
            .filter(
                |action| matches!(action, CodeActionOrCommand::CodeAction(action) if action.title == "Exclude this file from spellotron"),
            )
            .collect();

        // One exclusion action, because excluding is a property of the file and not of any single
        // finding.
        assert_eq!(excludes.len(), 1);

        let edit = sole_edit(&excludes[0]).expect("the exclusion is a workspace edit");
        assert_eq!(edit.range.start, edit.range.end);
        assert_eq!(edit.new_text, "// spellotron:ignore-file\n");
    }

    #[test]
    fn a_file_with_nowhere_to_hold_a_directive_is_excluded_through_a_configuration_edit() {
        let session = Session::excludes_through_config();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let action = actions(&session, over_the_word())
            .into_iter()
            .find(|action| matches!(action, CodeActionOrCommand::CodeAction(action) if action.title == "Exclude this file from spellotron"))
            .expect("an exclusion is still offered");

        // The one edit targets the configuration file, not the document, because the document
        // cannot carry the directive; there is no accept-in-file action for the same reason.
        let CodeActionOrCommand::CodeAction(code_action) = &action else {
            unreachable!("the exclusion is a code action");
        };
        let DocumentChanges::Edits(documents) = code_action
            .edit
            .as_ref()
            .expect("an edit")
            .document_changes
            .as_ref()
            .expect("document changes")
        else {
            panic!("the edit targets a document");
        };
        assert_eq!(documents[0].text_document.uri.as_str(), "file:///project/spellotron.toml");

        // The edit rewrites the configuration file with the excluded path added.
        let edit = sole_edit(&action).expect("the exclusion is a workspace edit");
        assert_eq!(edit.range.start, Position { line: 0, character: 0 });
        assert!(edit.new_text.contains("src/x.bin"), "{}", edit.new_text);
    }

    #[test]
    fn a_document_that_cannot_carry_a_directive_offers_no_file_local_acceptance() {
        let session = Session::excludes_through_config();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let accepts = actions(&session, over_the_word())
            .into_iter()
            .any(|action| matches!(action, CodeActionOrCommand::CodeAction(action) if action.title.starts_with("Accept `")));

        assert!(!accepts, "a format with no comment cannot accept a single word in the file");
    }

    #[test]
    fn every_offered_action_has_a_title_kind_and_usable_payload() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics[0].severity, Some(lsp_types::DiagnosticSeverity::INFORMATION));
        assert_eq!(diagnostics[0].source.as_deref(), Some("spellotron"));
        let offered = actions(&session, over_the_word());
        assert_eq!(offered.len(), 7);
        for action in offered {
            let CodeActionOrCommand::CodeAction(action) = action else {
                panic!("code action");
            };
            assert_ne!(action.title, "");
            assert_eq!(action.kind, Some(lsp_types::CodeActionKind::QUICKFIX));
            if let Some(command) = action.command {
                assert_eq!(command.title, action.title);
                let expected = if command.command == cargo_spellotron_lsp::IGNORE_SESSION_COMMAND {
                    serde_json::json!([uri().as_str(), "mispelled"])
                } else {
                    serde_json::json!(["mispelled"])
                };
                assert_eq!(
                    serde_json::to_value(command.arguments.expect("command arguments")).expect("JSON"),
                    expected
                );
            } else {
                let DocumentChanges::Edits(edits) = action.edit.expect("edit or command").document_changes.expect("document edits") else {
                    panic!("text edits");
                };
                assert_eq!(edits.len(), 1);
                assert_eq!(edits[0].text_document.uri, uri());
                assert_eq!(edits[0].text_document.version, Some(1));
            }
        }
        let session = Session::excludes_through_config();
        open(&session, "// a mispelled word\n");
        let _diagnostics = session.diagnostics();
        let exclusion = actions(&session, over_the_word())
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.title == "Exclude this file from spellotron" => Some(action),
                _ => None,
            })
            .expect("configuration exclusion");
        assert_eq!(exclusion.kind, Some(lsp_types::CodeActionKind::QUICKFIX));
        let DocumentChanges::Edits(edits) = exclusion
            .edit
            .expect("configuration edit")
            .document_changes
            .expect("document edits")
        else {
            panic!("text edits");
        };
        assert_eq!(edits[0].text_document.version, None);
    }

    #[test]
    fn a_non_overlapping_earlier_issue_does_not_hide_later_fixes() {
        let session = Session::start(true);
        open(&session, "mispelled mispelled");
        assert_eq!(session.diagnostics().len(), 2);
        let offered = actions(
            &session,
            Range {
                start: Position { line: 0, character: 10 },
                end: Position { line: 0, character: 19 },
            },
        );
        assert!(
            offered
                .iter()
                .any(|action| sole_edit(action).is_some_and(|edit| edit.new_text == "misspelled" && edit.range.start.character == 10))
        );
    }
}

mod watched_files {
    use lsp_server::{Message, Notification};
    use lsp_types::{DidChangeWatchedFilesParams, DidSaveTextDocumentParams, FileChangeType, FileEvent, TextDocumentIdentifier};

    use super::{Session, open, open_named, second_uri, uri};

    fn changed() -> DidChangeWatchedFilesParams {
        DidChangeWatchedFilesParams {
            changes: vec![FileEvent {
                uri: uri(),
                typ: FileChangeType::CHANGED,
            }],
        }
    }

    #[test]
    fn a_watched_configuration_change_reloads_and_republishes_every_open_document() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
        open_named(&session, &second_uri(), "// another mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.configure_word("mispelled");
        session.notify("workspace/didChangeWatchedFiles", changed());

        let publications = [session.publication(), session.publication()];
        assert!(publications.iter().all(|(_, diagnostics)| diagnostics.is_empty()));
        let mut uris: Vec<&str> = publications.iter().map(|(uri, _)| uri.as_str()).collect();
        uris.sort_unstable();
        assert_eq!(uris, ["file:///src/lib.rs", "file:///src/other.rs"]);
    }

    #[test]
    fn malformed_watched_file_parameters_are_ignored_without_ending_the_session() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.send(Message::Notification(Notification::new(
            String::from("workspace/didChangeWatchedFiles"),
            serde_json::Value::Null,
        )));
        session.configure_word("mispelled");
        session.notify("workspace/didChangeWatchedFiles", changed());

        assert_eq!(session.diagnostics(), [] as [lsp_types::Diagnostic; 0]);
    }

    #[test]
    fn a_failed_reload_reports_the_error_and_keeps_the_previous_checker() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.configure_word("mispelled");
        session.fail_reloads_with("invalid configuration");
        session.notify("workspace/didChangeWatchedFiles", changed());

        let Message::Notification(notification) = session.receive() else {
            panic!("a reload failure is shown as a notification");
        };
        assert_eq!(notification.method, "window/showMessage");
        assert!(notification.params.to_string().contains("invalid configuration"));

        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: None,
            },
        );
        assert_eq!(session.diagnostics().len(), 1, "the previous checker remains active");
    }
}

mod commands {
    use cargo_spellotron_lsp::{IGNORE_SESSION_COMMAND, REMEMBER_COMMAND, REMEMBER_EVERYWHERE_COMMAND};
    use lsp_server::Message;
    use lsp_types::{DidSaveTextDocumentParams, ExecuteCommandParams, TextDocumentIdentifier, Uri};

    use super::{Session, open, open_named, second_uri, uri};

    fn execute(session: &Session, id: i32, command: &str, word: &str) -> Message {
        session.request(
            id,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(command),
                arguments: vec![serde_json::Value::String(String::from(word))],
                ..ExecuteCommandParams::default()
            },
        )
    }

    fn response(message: Message) -> Result<serde_json::Value, lsp_server::ResponseError> {
        let Message::Response(response) = message else {
            unreachable!("the server answers a request with a response");
        };

        response.response_result
    }

    #[test]
    fn remembering_a_word_reaches_the_analyzer() {
        let session = Session::start(true);

        let result = response(execute(&session, 2, REMEMBER_COMMAND, "spellotron"));

        let _ignored = result.expect("the analyzer accepts the word");
        assert_eq!(session.remembered(), vec![String::from("spellotron")]);
    }

    #[test]
    fn remembering_a_word_everywhere_reaches_the_analyzer_by_the_other_route() {
        let session = Session::start(true);

        let result = response(execute(&session, 2, REMEMBER_EVERYWHERE_COMMAND, "spellotron"));

        let _ignored = result.expect("the analyzer accepts the word");
        assert_eq!(session.remembered(), vec![String::from("everywhere:spellotron")]);
    }

    #[test]
    fn remembering_a_word_withdraws_the_diagnostics_it_made_stale() {
        // The regression this guards: the command was carried out and nothing was republished, so
        // the squiggle stayed under the word the user had just accepted a fix for. A quick fix
        // that appears not to work is worse than none, because the user's next move is to click
        // it again.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(execute(&session, 2, REMEMBER_COMMAND, "mispelled")).expect("accepted");

        assert_eq!(session.diagnostics(), [] as [lsp_types::Diagnostic; 0]);
    }

    #[test]
    fn every_open_document_is_republished_not_just_the_one_the_fix_came_from() {
        // The word is gone from the word list's point of view everywhere at once, so a second
        // file that was flagging it must stop too, without the user having to touch it.
        let session = Session::start(true);

        let second = second_uri();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
        open_named(&session, &second, "// another mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(execute(&session, 2, REMEMBER_COMMAND, "mispelled")).expect("accepted");

        // One publication per open document, in whichever order the map yields them.
        let published = [session.publication(), session.publication()];
        let mut uris: Vec<String> = published.iter().map(|(uri, _)| uri.clone()).collect();
        uris.sort();

        assert_eq!(uris, vec![String::from("file:///src/lib.rs"), String::from("file:///src/other.rs")]);
        assert!(published.iter().all(|(_, diagnostics)| diagnostics.is_empty()), "{published:?}");
    }

    #[test]
    fn a_saved_only_document_is_not_republished_after_a_later_command() {
        let session = Session::start(true);

        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: Some(String::from("// a mispelled word\n")),
            },
        );
        assert_eq!(session.diagnostics().len(), 1);

        let open_uri = second_uri();
        open_named(&session, &open_uri, "// another mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(execute(&session, 2, REMEMBER_COMMAND, "spellotron")).expect("accepted");
        let (published, diagnostics) = session.publication();

        assert_eq!(published, open_uri.as_str());
        assert_eq!(diagnostics.len(), 1);
        session.assert_quiet("the saved-only document was retained and republished");
    }

    #[test]
    fn an_analyzer_that_cannot_remember_a_word_produces_an_error_not_a_crash() {
        let session = Session::start(false);

        let _ignored = response(execute(&session, 2, REMEMBER_COMMAND, "spellotron")).expect_err("declined");
        assert_eq!(session.remembered(), [] as [std::string::String; 0]);
    }

    #[test]
    fn an_unknown_command_is_refused_without_ending_the_session() {
        let session = Session::start(true);

        let _ignored = response(execute(&session, 2, "spellotron.nonsense", "spellotron")).expect_err("unknown");

        // Still usable afterwards, which is the part that matters.
        let _ignored = response(execute(&session, 3, REMEMBER_COMMAND, "spellotron")).expect("still usable");
    }

    #[test]
    fn an_unknown_request_is_refused_without_ending_the_session() {
        let session = Session::start(true);

        let message = session.request(4, "textDocument/definition", serde_json::json!({}));

        let _ignored = response(message).expect_err("an unhandled method is refused");
    }

    /// Runs the session-suppression command, which takes a document and a word.
    fn ignore_session(session: &Session, id: i32, document: &Uri, word: &str) -> Message {
        session.request(
            id,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(IGNORE_SESSION_COMMAND),
                arguments: vec![
                    serde_json::Value::String(document.as_str().to_owned()),
                    serde_json::Value::String(String::from(word)),
                ],
                ..ExecuteCommandParams::default()
            },
        )
    }

    #[test]
    fn silencing_a_finding_for_the_session_withdraws_it_at_once() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(ignore_session(&session, 2, &uri(), "mispelled")).expect("the suppression is accepted");

        // The republication that follows the command carries the withdrawal, so the squiggle is
        // gone the moment the action runs rather than on the next keystroke.
        assert_eq!(session.diagnostics(), [] as [lsp_types::Diagnostic; 0]);
    }

    #[test]
    fn a_session_suppression_is_scoped_to_the_document_it_named() {
        let session = Session::start(true);
        let second = second_uri();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
        open_named(&session, &second, "// another mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(ignore_session(&session, 2, &uri(), "mispelled")).expect("accepted");

        // Both documents are republished; only the one the suppression named loses its finding.
        let (first_uri, first_diagnostics) = session.publication();
        let (second_uri, second_diagnostics) = session.publication();
        let by_uri = std::collections::HashMap::from([(first_uri, first_diagnostics), (second_uri, second_diagnostics)]);

        assert!(by_uri[uri().as_str()].is_empty(), "the named document is silenced");
        assert_eq!(
            by_uri[second.as_str()].len(),
            1,
            "the same word in another document keeps its finding"
        );
    }

    #[test]
    fn a_session_suppression_survives_a_configuration_reload() {
        // It belongs to the server, not the checker, so rebuilding the checker must not resurrect
        // a finding the user has already dismissed for the session.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(ignore_session(&session, 2, &uri(), "mispelled")).expect("accepted");
        assert_eq!(session.diagnostics(), [] as [lsp_types::Diagnostic; 0]);

        session.notify(
            "workspace/didChangeWatchedFiles",
            lsp_types::DidChangeWatchedFilesParams { changes: Vec::new() },
        );

        assert!(session.diagnostics().is_empty(), "a reload must not undo a session suppression");
    }

    #[test]
    fn a_session_suppression_command_without_a_document_and_word_is_refused() {
        let session = Session::start(true);

        let refusal = response(session.request(
            2,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(IGNORE_SESSION_COMMAND),
                arguments: vec![serde_json::Value::String(String::from("mispelled"))],
                ..ExecuteCommandParams::default()
            },
        ))
        .expect_err("a lone word is not enough");

        assert!(refusal.message.contains("a document and a word"), "{}", refusal.message);
    }
}

mod hover {
    use lsp_server::Message;
    use lsp_types::{
        Hover, HoverContents, HoverParams, MarkupContent, MarkupKind, Position, TextDocumentIdentifier, TextDocumentPositionParams,
        WorkDoneProgressParams,
    };

    use super::{Session, open, uri};

    /// Asks for a hover at `character` on the first line and returns the answer.
    fn hover_at(session: &Session, id: i32, character: u32) -> Option<Hover> {
        let message = session.request(
            id,
            "textDocument/hover",
            HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri() },
                    position: Position { line: 0, character },
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            },
        );

        let Message::Response(response) = message else {
            unreachable!("the server answers a request with a response");
        };

        serde_json::from_value(response.response_result.expect("a successful response")).expect("an optional hover")
    }

    #[test]
    fn hovering_a_checked_word_explains_it_and_highlights_exactly_the_word() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let hover = hover_at(&session, 2, 8).expect("a checked word has an explanation");

        let HoverContents::Markup(MarkupContent { kind, value }) = hover.contents else {
            panic!("a hover explanation is markup");
        };
        assert_eq!(kind, MarkupKind::Markdown);
        assert!(value.contains("mispelled"), "{value}");

        let range = hover.range.expect("the word is highlighted");
        assert_eq!(range.start, Position { line: 0, character: 5 });
        assert_eq!(range.end, Position { line: 0, character: 14 });
    }

    #[test]
    fn hovering_away_from_any_checked_word_explains_nothing() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        assert!(hover_at(&session, 2, 0).is_none(), "there is no checked word at the very start");
    }

    #[test]
    fn hovering_a_document_that_was_never_opened_explains_nothing() {
        let session = Session::start(true);

        assert!(hover_at(&session, 2, 8).is_none());
    }

    #[test]
    fn an_analyzer_that_cannot_explain_a_word_answers_hover_with_nothing() {
        // Its hover capability is never advertised, but an editor that asks anyway is answered
        // rather than refused.
        let session = Session::without_hover();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        assert!(hover_at(&session, 2, 8).is_none());
    }

    #[test]
    fn a_hover_request_with_unusable_parameters_is_refused_without_ending_the_session() {
        let session = Session::start(true);

        let Message::Response(response) = session.request(2, "textDocument/hover", serde_json::json!({"position": "not a position"}))
        else {
            unreachable!("the server answers a request with a response");
        };
        let _error = response.response_result.expect_err("unusable parameters are refused");

        // The document is still checked afterwards, which is the part that matters.
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
    }
}

mod paths {
    use core::str::FromStr as _;

    use camino::Utf8PathBuf;
    use cargo_spellotron_lsp::path_of;
    use lsp_types::Uri;

    fn path(text: &str) -> Option<Utf8PathBuf> {
        path_of(&Uri::from_str(text).expect("a valid URI"))
    }

    #[test]
    fn a_file_uri_gives_the_file_it_names() {
        assert_eq!(path("file:///src/lib.rs"), Some(Utf8PathBuf::from("/src/lib.rs")));
    }

    #[test]
    fn percent_encoding_is_undone() {
        // A path with a space in it arrives encoded, and a checker told to open `My%20Code` finds
        // nothing — and, worse, guesses the language from a mangled extension.
        assert_eq!(path("file:///My%20Code/lib.rs"), Some(Utf8PathBuf::from("/My Code/lib.rs")));
    }

    #[test]
    fn a_document_that_is_not_a_file_has_no_path() {
        // Untitled buffers and documents inside archives are still worth checking, but the caller
        // has to supply a stand-in name rather than being handed a nonsensical path.
        assert_eq!(path("untitled:Untitled-1"), None);
    }

    #[test]
    fn a_windows_drive_letter_loses_the_slash_the_uri_put_in_front_of_it() {
        // `file:///C:/project/src/lib.rs` has the path component `/C:/project/src/lib.rs`, which
        // is not a path Windows takes and which the workspace root `C:\project` cannot be
        // stripped from — so every `[[overrides]]` block silently stopped matching there. The
        // conversion is pure, so it is asserted on every platform rather than only on Windows.
        assert_eq!(
            path("file:///C:/project/src/lib.rs"),
            Some(Utf8PathBuf::from("C:/project/src/lib.rs"))
        );
    }

    #[test]
    fn an_encoded_drive_letter_is_decoded_and_then_unslashed() {
        assert_eq!(
            path("file:///c%3A/project/src/lib.rs"),
            Some(Utf8PathBuf::from("c:/project/src/lib.rs"))
        );
    }

    #[test]
    fn a_posix_path_that_merely_looks_like_a_drive_letter_is_left_alone() {
        // Only a single letter followed by a colon and a separator is a drive; `/CC:/x` and
        // `/C:x` are ordinary POSIX names and must survive intact.
        assert_eq!(path("file:///CC:/thing.rs"), Some(Utf8PathBuf::from("/CC:/thing.rs")));
        assert_eq!(path("file:///C:x/thing.rs"), Some(Utf8PathBuf::from("/C:x/thing.rs")));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_file_uri_authority_is_preserved_as_a_network_path() {
        assert_eq!(
            path("file://server/share/file.rs"),
            Some(Utf8PathBuf::from("//server/share/file.rs"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_file_uri_authority_is_preserved_as_a_unc_path() {
        assert_eq!(
            path("file://server/share/file.rs"),
            Some(Utf8PathBuf::from(r"\\server\share\file.rs"))
        );
    }

    #[test]
    fn localhost_keeps_local_file_semantics() {
        assert_eq!(path("file://localhost/share/file.rs"), Some(Utf8PathBuf::from("/share/file.rs")));
        assert_eq!(
            path("file://LOCALHOST/C:/project/lib.rs"),
            Some(Utf8PathBuf::from("C:/project/lib.rs"))
        );
    }
}

mod unhappy_paths {
    use core::str::FromStr;

    use cargo_spellotron_lsp::REMEMBER_COMMAND;
    use lsp_server::{ErrorCode, Message, RequestId, Response};
    use lsp_types::{
        DidChangeTextDocumentParams, DidSaveTextDocumentParams, ExecuteCommandParams, Position, Range, TextDocumentContentChangeEvent,
        TextDocumentIdentifier, Uri, VersionedTextDocumentIdentifier,
    };

    use super::{MemoryDocument, MemoryLoader, Session, open, open_named, second_uri, uri};

    /// The request a refusal belongs to, and what it says.
    fn refusal(message: Message) -> (RequestId, i32, String) {
        let Message::Response(response) = message else {
            unreachable!("the server answers a request with a response, never with a notification");
        };

        let error = response.response_result.expect_err("a refusal");

        (response.id, error.code, error.message)
    }

    /// Checks that the session came through whatever the test just did to it.
    ///
    /// A second document is opened and its diagnostics awaited, so a server that had answered the
    /// bad message when it should have stayed quiet is caught here rather than passing unnoticed.
    fn still_diagnoses(session: &Session) {
        open_named(session, &second_uri(), "// a mispelled word\n");

        let (published, diagnostics) = session.publication();

        assert_eq!(published, second_uri().as_str());
        assert_eq!(diagnostics.len(), 1);
    }

    /// Tells the server a document was saved, as an editor does on every write.
    fn save(session: &Session, uri: &Uri) {
        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                text: None,
            },
        );
    }

    #[test]
    fn a_response_the_server_never_asked_for_is_ignored() {
        // Clients do send late replies to requests that are no longer live, and a server that
        // treated one as work to do would answer a request nobody made.
        let session = Session::start(true);

        session.send(Message::Response(Response::new_ok(RequestId::from(99), serde_json::Value::Null)));

        still_diagnoses(&session);
    }

    #[test]
    fn a_code_action_request_with_unusable_parameters_names_the_request_that_failed() {
        let session = Session::start(true);

        let (id, code, message) = refusal(session.request(1, "textDocument/codeAction", serde_json::json!({"range": "not a range"})));

        assert_eq!(id, RequestId::from(1));
        assert_eq!(code, ErrorCode::InvalidParams as i32);
        assert!(message.contains("textDocument/codeAction"), "{message}");
        assert!(message.contains("unusable parameters"), "{message}");

        still_diagnoses(&session);
    }

    #[test]
    fn a_command_request_with_unusable_parameters_names_the_request_that_failed() {
        let session = Session::start(true);

        let (id, code, message) = refusal(session.request(2, "workspace/executeCommand", serde_json::json!({"command": 7})));

        assert_eq!(id, RequestId::from(2));
        assert_eq!(code, ErrorCode::InvalidParams as i32);
        assert!(message.contains("workspace/executeCommand"), "{message}");
        assert!(message.contains("unusable parameters"), "{message}");

        still_diagnoses(&session);
    }

    #[test]
    fn an_unknown_method_is_refused_with_its_own_name_in_the_message() {
        // The name is what tells whoever reads the editor's log which side is at fault.
        let session = Session::start(true);

        let (id, code, message) = refusal(session.request(3, "textDocument/formatting", serde_json::json!({})));

        assert_eq!(id, RequestId::from(3));
        assert_eq!(code, ErrorCode::MethodNotFound as i32);
        assert!(message.contains("textDocument/formatting"), "{message}");

        still_diagnoses(&session);
    }

    #[test]
    fn remembering_with_no_word_at_all_is_refused_rather_than_remembering_nothing() {
        let session = Session::start(true);

        let (id, code, message) = refusal(session.request(
            4,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(REMEMBER_COMMAND),
                arguments: Vec::new(),
                ..ExecuteCommandParams::default()
            },
        ));

        assert_eq!(id, RequestId::from(4));
        assert_eq!(code, ErrorCode::InvalidParams as i32);
        assert!(message.contains(REMEMBER_COMMAND), "{message}");
        assert!(message.contains("takes one word"), "{message}");
        assert_eq!(session.remembered(), [] as [std::string::String; 0]);

        still_diagnoses(&session);
    }

    #[test]
    fn remembering_something_that_is_not_a_word_is_refused() {
        let session = Session::start(true);

        let (_ignored, code, message) = refusal(session.request(
            5,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(REMEMBER_COMMAND),
                arguments: vec![serde_json::Value::from(7)],
                ..ExecuteCommandParams::default()
            },
        ));

        assert_eq!(code, ErrorCode::InvalidParams as i32);
        assert!(message.contains("takes one word"), "{message}");
        assert_eq!(session.remembered(), [] as [std::string::String; 0]);

        still_diagnoses(&session);
    }

    #[test]
    fn an_open_notification_that_cannot_be_read_leaves_the_session_running() {
        // There is nobody to refuse: a notification has no reply, so the only right answer to one
        // the server cannot read is to carry on serving the documents it does know about.
        let session = Session::start(true);

        session.notify("textDocument/didOpen", serde_json::json!({"textDocument": {"uri": uri()}}));

        still_diagnoses(&session);
    }

    #[test]
    fn a_change_notification_that_cannot_be_read_leaves_the_document_as_it_was() {
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify("textDocument/didChange", serde_json::json!({"contentChanges": []}));

        still_diagnoses(&session);
    }

    #[test]
    fn a_change_carrying_no_new_text_leaves_the_document_as_it_was() {
        // An editor with nothing to report is not an editor reporting an empty file, and a
        // server that read it that way would drop the user's text.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 2 },
                content_changes: Vec::new(),
            },
        );

        // The save republishes from the text the server still holds, so the word is still flagged
        // and nothing was published in between.
        save(&session, &uri());

        let (published, diagnostics) = session.publication();
        assert_eq!(published, uri().as_str());
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn an_incremental_change_is_refused_without_replacing_the_document() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: Some(Range {
                        start: Position { line: 0, character: 5 },
                        end: Position { line: 0, character: 14 },
                    }),
                    range_length: Some(9),
                    text: String::from("correct"),
                }],
            },
        );

        let Message::Notification(notification) = session.receive() else {
            panic!("the unsupported change is reported with a notification");
        };
        assert_eq!(notification.method, "window/showMessage");
        assert!(notification.params.to_string().contains("incremental"));

        save(&session, &uri());
        let (_published, version, diagnostics) = session.versioned_publication();
        assert_eq!(version, Some(1), "a rejected change must not advance the held version");
        assert_eq!(diagnostics.len(), 1, "the original document remains active");
    }

    #[test]
    fn saving_a_document_republishes_its_diagnostics() {
        // Editors that check on save rather than on type expect an answer to the save itself.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        save(&session, &uri());

        let (published, diagnostics) = session.publication();
        assert_eq!(published, uri().as_str());
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn saving_open_document_text_replaces_the_held_buffer_before_republishing() {
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: Some(String::from("// clean text\n")),
            },
        );

        let (published, diagnostics) = session.publication();
        assert_eq!(published, uri().as_str());
        assert_eq!(diagnostics, [] as [lsp_types::Diagnostic; 0]);
    }

    #[test]
    fn a_save_notification_that_cannot_be_read_leaves_the_session_running() {
        let session = Session::start(true);

        session.notify("textDocument/didSave", serde_json::json!({}));

        still_diagnoses(&session);
    }

    #[test]
    fn a_loader_with_no_saved_document_publishes_nothing() {
        // Publishing an empty list for a document the server can find no text for would wipe out
        // diagnostics some other tool put there.
        let session = Session::loading(MemoryLoader(MemoryDocument::Missing));

        save(&session, &uri());

        still_diagnoses(&session);
    }

    #[test]
    fn saving_a_document_the_server_never_saw_opened_checks_the_text_the_save_carried() {
        // Some editors send `didSave` for a file changed outside the buffer, with no `didOpen`
        // before it. The text on the save is then the only copy the server has, and a server that
        // ignored it would leave that file silently unchecked for the rest of the session.
        let session = Session::start(true);

        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: Some(String::from("// a mispelled word\n")),
            },
        );

        let (published, diagnostics) = session.publication();

        assert_eq!(published, uri().as_str());
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn saving_an_unopened_document_uses_the_injected_loader() {
        // An editor that declines to send the text on save still gets diagnostics, because
        // nothing has edited a document the server was never told was open.
        let saved = Uri::from_str("memory:///saved.rs").expect("a valid URI");
        let session = Session::loading(MemoryLoader(MemoryDocument::Text(String::from("// a mispelled word\n"))));

        save(&session, &saved);

        let (published, version, diagnostics) = session.versioned_publication();

        assert_eq!(published, saved.as_str());
        assert_eq!(version, None, "a save notification carries no document version");
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn a_saved_document_loader_failure_is_reported_and_the_session_continues() {
        let saved = Uri::from_str("memory:///saved.rs").expect("a valid URI");
        let session = Session::loading(MemoryLoader(MemoryDocument::Failure("repository unavailable")));

        save(&session, &saved);

        let Message::Notification(notification) = session.receive() else {
            unreachable!("a loader failure is shown as a notification");
        };
        assert_eq!(notification.method, "window/showMessage");
        assert!(notification.params.to_string().contains(saved.as_str()));
        assert!(notification.params.to_string().contains("repository unavailable"));

        still_diagnoses(&session);
    }

    #[test]
    fn a_close_notification_that_cannot_be_read_leaves_the_session_running() {
        let session = Session::start(true);

        session.notify("textDocument/didClose", serde_json::json!({}));

        still_diagnoses(&session);
    }

    #[test]
    fn a_notification_this_server_does_not_handle_is_ignored() {
        // Editors send plenty the server has no use for, and an answer to any of them would be an
        // answer the client has nowhere to put.
        let session = Session::start(true);

        session.notify("textDocument/willSave", serde_json::json!({}));

        still_diagnoses(&session);
    }
}

mod survivor_regressions {
    use lsp_types::{DidCloseTextDocumentParams, DidSaveTextDocumentParams, TextDocumentIdentifier};

    use super::*;

    fn notification(method: &str, params: serde_json::Value) -> Message {
        Message::Notification(Notification::new(method.to_owned(), params))
    }

    #[test]
    fn serving_a_prequeued_burst_keeps_only_the_last_change_and_defers_other_events() {
        let session = Session::start(true);
        let opened = |uri: &str, text: &str| {
            notification(
                "textDocument/didOpen",
                serde_json::json!({
                    "textDocument":{"uri":uri,"languageId":"rust","version":1,"text":text}
                }),
            )
        };
        let change = |uri: &str, text: &str, version| {
            notification(
                "textDocument/didChange",
                serde_json::json!({
                    "textDocument":{"uri":uri,"version":version},"contentChanges":[{"text":text}]
                }),
            )
        };

        session.deliver([
            opened("file:///a.rs", "open-a"),
            opened("file:///b.rs", "open-b"),
            change("file:///a.rs", "obsolete", 2),
            change("file:///b.rs", "changed-b", 2),
            notification("custom", serde_json::Value::Null),
            change("file:///a.rs", "latest-a", 3),
            Message::Request(Request::new(RequestId::from(9), "unknown".into(), serde_json::Value::Null)),
        ]);

        assert_eq!(session.analyzed_sources(), ["open-a", "open-b", "latest-a", "changed-b"]);
        let messages: Vec<_> = (0..5).map(|_| session.receive()).collect();
        session.assert_quiet("four publications and one answer");
        let Message::Response(response) = &messages[4] else {
            panic!("deferred request");
        };
        assert_eq!(response.id, RequestId::from(9));
    }

    #[test]
    fn an_analyzer_without_exclusion_support_still_offers_other_fixes() {
        let session = Session::with(Stub {
            directive: false,
            exclusion: Exclusion::Unsupported,
            ..Stub::default()
        });

        session.deliver([
            notification(
                "textDocument/didOpen",
                serde_json::json!({"textDocument":{"uri":"file:///a","languageId":"rust","version":1,"text":"mispelled"}}),
            ),
            Message::Request(Request::new(
                RequestId::from(2),
                "textDocument/codeAction".into(),
                serde_json::json!({
                    "textDocument":{"uri":"file:///a"},"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":9}},"context":{"diagnostics":[]}
                }),
            )),
        ]);

        let _publication = session.receive();
        let Message::Response(response) = session.receive() else {
            panic!("code actions");
        };
        let actions = response
            .response_result
            .as_ref()
            .expect("successful response")
            .as_array()
            .expect("actions");
        let titles: Vec<_> = actions
            .iter()
            .map(|action| action["title"].as_str().expect("every action has a title"))
            .collect();
        assert_eq!(
            titles,
            [
                "Replace with `misspelled`",
                "Replace with `dispelled`",
                "Ignore `mispelled` in this file for this session",
                "Add `mispelled` to the project word list",
                "Add `mispelled` to my personal word list",
            ]
        );
    }

    #[test]
    fn connection_failures_are_returned_from_both_publication_and_request_paths() {
        for event in [
            notification(
                "textDocument/didOpen",
                serde_json::json!({"textDocument":{"uri":"file:///a","languageId":"rust","version":1,"text":"x"}}),
            ),
            Message::Request(Request::new(RequestId::from(1), "unknown".into(), serde_json::Value::Null)),
        ] {
            let (connection, client) = Connection::memory();
            client.sender.send(event).expect("queue");
            drop(client);
            assert!(
                Server::new(Stub::default())
                    .serve(&connection)
                    .expect_err("closed response channel")
                    .is_connection_closed()
            );
        }
    }

    #[test]
    fn shutdown_and_initialize_protocol_failures_are_returned_without_panicking() {
        let session = Session::start(true);

        let error = session
            .try_deliver([
                Message::Request(Request::new(RequestId::from(1), "shutdown".into(), serde_json::Value::Null)),
                notification("not-exit", serde_json::Value::Null),
            ])
            .expect_err("shutdown needs exit");

        assert!(error.is_protocol());
        let Message::Response(response) = session.receive() else {
            panic!("the shutdown request is answered before exit is awaited");
        };
        assert_eq!(response.id, RequestId::from(1));

        let (connection, client) = Connection::memory();
        drop(client);
        assert!(
            Server::new(Stub::default())
                .initialize(&connection)
                .expect_err("closed handshake")
                .is_handshake()
        );
    }

    fn save_text(session: &Session, text: &str) {
        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: Some(text.into()),
            },
        );
    }

    fn close(session: &Session) {
        session.notify(
            "textDocument/didClose",
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
            },
        );
    }

    #[test]
    fn saving_an_open_document_publishes_at_its_open_version() {
        let session = Session::start(true);
        open(&session, "mispelled");
        let _diagnostics = session.diagnostics();

        save_text(&session, "clean");

        let (_, version, diagnostics) = session.versioned_publication();
        assert_eq!(version, Some(1));
        assert_eq!(diagnostics, [] as [Diagnostic; 0]);
    }

    #[test]
    fn closing_a_document_clears_it_at_its_last_version() {
        let session = Session::start(true);
        open(&session, "mispelled");
        let _diagnostics = session.diagnostics();

        close(&session);

        let (_, version, diagnostics) = session.versioned_publication();
        assert_eq!(version, Some(1));
        assert_eq!(diagnostics, [] as [Diagnostic; 0]);
    }

    /// Opens, closes, and then saves the document, consuming the publications up to the save.
    fn save_after_close(session: &Session) -> (Option<i32>, Vec<Diagnostic>) {
        open(session, "mispelled");
        let _opened = session.diagnostics();
        close(session);
        let _closed = session.diagnostics();

        save_text(session, "mispelled");

        let (_, version, diagnostics) = session.versioned_publication();
        (version, diagnostics)
    }

    #[test]
    fn saving_a_closed_document_publishes_its_text_without_the_closed_version() {
        let session = Session::start(true);

        let (version, diagnostics) = save_after_close(&session);

        assert_eq!(version, None);
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn saving_a_closed_document_does_not_reopen_it() {
        let session = Session::start(true);
        let _saved = save_after_close(&session);

        close(&session);

        let (_, version, _) = session.versioned_publication();
        assert_eq!(
            version, None,
            "a save of a closed document must not reopen it or retain its version"
        );
    }

    #[test]
    fn a_remembered_word_comes_from_the_first_argument() {
        let session = Session::start(true);

        let response = session.request(
            1,
            "workspace/executeCommand",
            serde_json::json!({
                "command":cargo_spellotron_lsp::REMEMBER_COMMAND,"arguments":["first","last"]
            }),
        );

        let Message::Response(response) = response else {
            panic!("response");
        };
        let _result = response.response_result.expect("remembering the first argument succeeds");
        assert_eq!(session.remembered(), ["first"]);
    }

    #[test]
    fn a_session_suppression_naming_an_unusable_document_is_refused() {
        let session = Session::start(true);

        let response = session.request(
            1,
            "workspace/executeCommand",
            serde_json::json!({
                "command":cargo_spellotron_lsp::IGNORE_SESSION_COMMAND,"arguments":["http://[","word"]
            }),
        );

        let Message::Response(response) = response else {
            panic!("response");
        };
        assert!(response.response_result.expect_err("bad URI").message.contains("unusable document"));
    }

    #[test]
    fn analyzers_receive_decoded_paths_and_reload_only_currently_open_documents() {
        let session = Session::start(true);

        session.deliver([
            notification(
                "textDocument/didOpen",
                serde_json::json!({"textDocument":{"uri":"file:///src/first%20file.rs","languageId":"rust","version":1,"text":"one"}}),
            ),
            notification(
                "textDocument/didClose",
                serde_json::json!({"textDocument":{"uri":"file:///src/first%20file.rs"}}),
            ),
            notification(
                "textDocument/didOpen",
                serde_json::json!({"textDocument":{"uri":"file:///src/second.rs","languageId":"rust","version":2,"text":"two"}}),
            ),
            notification("workspace/didChangeWatchedFiles", serde_json::json!({"changes":[]})),
        ]);

        assert_eq!(
            session.analyzed_paths(),
            [
                Utf8PathBuf::from("/src/first file.rs"),
                Utf8PathBuf::from("/src/second.rs"),
                Utf8PathBuf::from("/src/second.rs")
            ]
        );
        assert_eq!(session.reloaded(), [vec![Utf8PathBuf::from("/src/second.rs")]]);
        for _ in 0..4 {
            let _published = session.receive();
        }
        session.assert_quiet("one publication per open, one clear, and one republication");
    }
}

mod coalescing {
    use lsp_server::{Message, Notification};
    use lsp_types::{
        CodeActionContext, CodeActionOrCommand, CodeActionParams, CodeActionResponse, DidChangeTextDocumentParams,
        DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams, DocumentChanges, OneOf, PartialResultParams,
        Position, Range, TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem, VersionedTextDocumentIdentifier,
        WorkDoneProgressParams,
    };

    use super::{Session, open, uri};

    fn event<P: serde::Serialize>(method: &str, params: P) -> Message {
        Message::Notification(Notification::new(String::from(method), params))
    }

    fn change(text: &str, version: i32) -> Message {
        event(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from(text),
                }],
            },
        )
    }

    fn save() -> Message {
        event(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: None,
            },
        )
    }

    /// The version and text of the single edit the first replacement fix carries.
    fn first_fix(session: &Session, range: Range) -> (Option<i32>, Range) {
        let message = session.request(
            7,
            "textDocument/codeAction",
            CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                range,
                context: CodeActionContext::default(),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            },
        );
        let Message::Response(response) = message else {
            unreachable!("the server answers a request with a response");
        };
        let actions: CodeActionResponse =
            serde_json::from_value(response.response_result.expect("a successful response")).expect("code actions");
        let Some(CodeActionOrCommand::CodeAction(action)) = actions.into_iter().next() else {
            panic!("a fix is offered");
        };
        let Some(DocumentChanges::Edits(documents)) = action.edit.and_then(|edit| edit.document_changes) else {
            panic!("the fix is a document edit");
        };
        let OneOf::Left(edit) = &documents[0].edits[0] else {
            panic!("a plain text edit");
        };

        (documents[0].text_document.version, edit.range)
    }

    #[test]
    fn a_save_between_two_changes_sees_the_text_it_followed() {
        let session = Session::start(true);
        open(&session, "first\n");
        let _opened = session.diagnostics();

        session.deliver([change("// a mispelled word\n", 2), save(), change("// mispelled\n", 3)]);

        assert_eq!(
            session.analyzed_sources(),
            ["first\n", "// a mispelled word\n", "// a mispelled word\n", "// mispelled\n"],
            "the change the save followed is applied before the save is served"
        );
        for expected in [Some(2), Some(2), Some(3)] {
            let (_, version, diagnostics) = session.versioned_publication();
            assert_eq!((version, diagnostics.len()), (expected, 1));
        }
        session.assert_quiet("one publication per event");

        let word = Range {
            start: Position { line: 0, character: 3 },
            end: Position { line: 0, character: 12 },
        };
        assert_eq!(first_fix(&session, word), (Some(3), word));
    }

    #[test]
    fn a_change_does_not_jump_a_close_and_reopen_of_its_document() {
        let session = Session::start(true);
        open(&session, "first\n");
        let _opened = session.diagnostics();

        session.deliver([
            change("changed\n", 2),
            event(
                "textDocument/didClose",
                DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri: uri() },
                },
            ),
            event(
                "textDocument/didOpen",
                DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri: uri(),
                        language_id: String::from("rust"),
                        version: 1,
                        text: String::from("reopened\n"),
                    },
                },
            ),
            change("// mispelled\n", 2),
        ]);

        assert_eq!(session.analyzed_sources(), ["first\n", "changed\n", "reopened\n", "// mispelled\n"]);
        let versions: Vec<_> = (0..4).map(|_| session.versioned_publication().1).collect();
        assert_eq!(versions, [Some(2), Some(2), Some(1), Some(2)]);
        session.assert_quiet("one publication per event");

        let word = Range {
            start: Position { line: 0, character: 3 },
            end: Position { line: 0, character: 12 },
        };
        assert_eq!(first_fix(&session, word), (Some(2), word));
    }
}

mod handshake {
    use cargo_spellotron_lsp::{IGNORE_SESSION_COMMAND, InitializeError, REMEMBER_COMMAND, REMEMBER_EVERYWHERE_COMMAND, Server};
    use lsp_server::{Connection, Message, Notification, Request, RequestId};
    use lsp_types::{
        CodeActionKind, CodeActionOptions, CodeActionProviderCapability, HoverProviderCapability, InitializeParams, InitializeResult,
        SaveOptions, TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions, TextDocumentSyncSaveOptions,
    };

    use super::{Session, Stub, open, second_uri};

    /// Runs the handshake over an editor's opening messages, already queued, and returns how it
    /// ended and everything the server sent.
    fn handshake(params: serde_json::Value) -> (Result<InitializeParams, InitializeError>, Vec<Message>) {
        let (server_end, client) = Connection::memory();

        for message in [
            Message::Request(Request {
                id: RequestId::from(0),
                method: String::from("initialize"),
                params,
            }),
            Message::Notification(Notification {
                method: String::from("initialized"),
                params: serde_json::json!({}),
            }),
        ] {
            client
                .sender
                .send(message)
                .expect("an in-memory channel accepts messages while its receiver is held");
        }

        drop(client.sender);
        // The stub explains words, so hover has to be advertised for it.
        let result = Server::new(Stub::default()).initialize(&server_end);

        (result, client.receiver.try_iter().collect())
    }

    #[test]
    fn malformed_initialize_parameters_are_rejected_after_capabilities_are_sent() {
        let (result, sent) = handshake(serde_json::json!({"processId": "not a number", "capabilities": {}}));

        assert!(result.expect_err("the parameters cannot be read").is_invalid_parameters());
        assert!(
            matches!(sent.as_slice(), [Message::Response(response)] if response.id == RequestId::from(0)),
            "{sent:?}"
        );
    }

    #[test]
    fn the_handshake_advertises_what_the_server_can_do_and_hands_back_what_the_editor_said() {
        // An editor only sends what the server claimed to support, so a capability missing here
        // is a feature that silently never runs.
        let (result, sent) = handshake(serde_json::json!({"processId": 4321, "capabilities": {}}));

        let [Message::Response(response)] = sent.as_slice() else {
            unreachable!("the server answers the handshake with one response: {sent:?}");
        };

        assert_eq!(response.id, RequestId::from(0));

        let result_value = response.response_result.clone().expect("capabilities");
        let initialized: InitializeResult = serde_json::from_value(result_value).expect("an initialize result");
        let capabilities = initialized.capabilities;

        assert_eq!(
            capabilities.text_document_sync,
            Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::FULL),
                save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions { include_text: Some(true) })),
                ..TextDocumentSyncOptions::default()
            })),
            "an editor must be asked for the text on save, or a save before an open has nothing to check"
        );
        assert_eq!(
            capabilities.code_action_provider,
            Some(CodeActionProviderCapability::Options(CodeActionOptions {
                code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
                ..CodeActionOptions::default()
            }))
        );
        assert_eq!(
            capabilities
                .execute_command_provider
                .expect("the remember command is offered")
                .commands,
            vec![
                String::from(REMEMBER_COMMAND),
                String::from(REMEMBER_EVERYWHERE_COMMAND),
                String::from(IGNORE_SESSION_COMMAND),
            ]
        );
        assert_eq!(
            capabilities.hover_provider,
            Some(HoverProviderCapability::Simple(true)),
            "an analyzer that can explain a word must have hover advertised for it"
        );

        let params = result.expect("the handshake succeeds");

        assert_eq!(params.process_id, Some(4321));
    }

    #[test]
    fn a_shutdown_request_is_answered_and_ends_the_session() {
        // The editor waits for this answer before sending `exit`, and one that never arrives
        // leaves it killing the process instead.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        // Anything after `exit` belongs to no session, so a server that kept serving past it would
        // publish for the document opened behind it.
        let opened_after_exit = Message::Notification(Notification::new(
            String::from("textDocument/didOpen"),
            serde_json::json!({"textDocument":{"uri":second_uri().as_str(),"languageId":"rust","version":1,"text":"mispelled"}}),
        ));
        session.deliver([
            Message::Request(Request::new(RequestId::from(9), String::from("shutdown"), serde_json::Value::Null)),
            Message::Notification(Notification::new(String::from("exit"), serde_json::Value::Null)),
            opened_after_exit,
        ]);

        let Message::Response(response) = session.receive() else {
            unreachable!("the server answers a request with a response");
        };

        assert_eq!(response.id, RequestId::from(9));
        let _ignored = response.response_result.expect("shutdown is granted");
        session.assert_quiet("the session ended at exit");
    }
}
