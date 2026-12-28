// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The real application analyzer and protocol server, without a child process.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::{fs, thread};

use camino::Utf8PathBuf;
use cargo_spellotron_lsp::Server;
use lsp_server::{Connection, Message};
use tempfile::TempDir;

use crate::commands::{ColorMode, CommonArgs};
use crate::persist::Persistence;
use crate::workspace::Workspace;

struct Editor {
    connection: Option<Connection>,
    server: Option<thread::JoinHandle<()>>,
    id: i64,
    reaped: Arc<AtomicBool>,
}

impl Editor {
    fn start(directory: &str) -> Self {
        let workspace = Workspace::new(
            &CommonArgs {
                config: None,
                directory: Some(Utf8PathBuf::from(directory)),
                no_user_config: true,
                color: ColorMode::Never,
            },
            Persistence::owned(),
        )
        .expect("the fixture configuration is valid");
        let (server_end, client) = Connection::memory();
        let reaped = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&reaped);
        let server = thread::spawn(move || {
            let mut server = Server::new(workspace);
            if server.initialize(&server_end).is_ok() {
                server.serve(&server_end).expect("the in-memory editor follows the protocol");
            }
            finished.store(true, Ordering::Release);
        });
        Self {
            connection: Some(client),
            server: Some(server),
            id: 0,
            reaped,
        }
    }

    fn send(&self, message: &serde_json::Value) {
        let message: Message = serde_json::from_value(message.clone()).expect("test messages follow JSON-RPC");
        self.connection
            .as_ref()
            .expect("the editor is connected")
            .sender
            .send(message)
            .expect("the server must remain connected while the test sends messages");
    }

    fn request(&mut self, method: &str, params: &serde_json::Value) -> i64 {
        self.id += 1;
        let id = self.id;
        self.send(&serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn notify(&self, method: &str, params: &serde_json::Value) {
        self.send(&serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn receive(&self) -> serde_json::Value {
        let message = self
            .connection
            .as_ref()
            .expect("the editor is connected")
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the server must answer the editor");
        serde_json::to_value(message).expect("LSP messages serialize")
    }

    fn response_to(&self, id: i64) -> serde_json::Value {
        loop {
            let message = self.receive();
            if message.get("id").and_then(serde_json::Value::as_i64) == Some(id) {
                return message;
            }
        }
    }

    fn diagnostics(&self) -> serde_json::Value {
        loop {
            let message = self.receive();
            if message.get("method").and_then(serde_json::Value::as_str) == Some("textDocument/publishDiagnostics") {
                return message["params"].clone();
            }
        }
    }

    fn stop(mut self) {
        let id = self.request("shutdown", &serde_json::Value::Null);
        let _response = self.response_to(id);
        self.notify("exit", &serde_json::Value::Null);
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        drop(self.connection.take());
        if let Some(server) = self.server.take() {
            server.join().expect("the server must finish after its editor disconnects");
        }
    }
}

/// A project with a dictionary, a configuration, and one misspelled comment.
fn project() -> (TempDir, String, String) {
    let guard = TempDir::new().expect("a temporary directory");
    let root = guard.path().to_str().expect("a UTF-8 path").to_owned();

    fs::write(guard.path().join("en_US.aff"), "SET UTF-8\n").expect("written");
    fs::write(guard.path().join("en_US.dic"), "3\nthe\nquick\nworld\n").expect("written");
    fs::write(guard.path().join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

    let file = guard.path().join("src.rs");
    fs::write(&file, "// the wrold\n").expect("written");

    let uri = url::Url::from_file_path(&file).expect("the fixture path is absolute").to_string();

    (guard, root, uri)
}

/// Everything an editor does, in the order it does it.
///
/// One test rather than six, because each step needs the session the one before it left behind,
/// and a process per assertion would test the handshake six times and the rest once each.
#[test]
#[expect(clippy::too_many_lines, reason = "the assertions exercise one stateful editor session")]
fn an_editor_gets_diagnostics_and_quick_fixes_from_the_application_server() {
    let (guard, root, uri) = project();
    let mut editor = Editor::start(&root);

    let id = editor.request(
        "initialize",
        &serde_json::json!({
            "processId": serde_json::Value::Null,
            "rootUri": url::Url::from_directory_path(&root).expect("the fixture directory is absolute").to_string(),
            "capabilities": {},
        }),
    );

    let initialized = editor.response_to(id);
    let capabilities = &initialized["result"]["capabilities"];

    assert!(
        capabilities["codeActionProvider"].is_object(),
        "the recipes promise quick fixes: {initialized}"
    );

    editor.notify("initialized", &serde_json::json!({}));

    editor.notify(
        "textDocument/didOpen",
        &serde_json::json!({
            "textDocument": {
                "uri": uri,
                "languageId": "rust",
                "version": 1,
                "text": "// the wrold\n",
            }
        }),
    );

    let published = editor.diagnostics();
    let found = published["diagnostics"].as_array().expect("a list of diagnostics");

    assert_eq!(found.len(), 1, "{published}");
    assert!(found[0]["message"].as_str().expect("a message").contains("wrold"), "{published}");
    assert_eq!(found[0]["range"]["start"]["line"], 0, "{published}");
    assert_eq!(found[0]["range"]["start"]["character"], 7, "{published}");

    let id = editor.request(
        "textDocument/codeAction",
        &serde_json::json!({
            "textDocument": { "uri": uri },
            "range": found[0]["range"],
            "context": { "diagnostics": [] },
        }),
    );

    let actions = editor.response_to(id);
    let offered = actions["result"].as_array().expect("a list of actions");

    let replace = offered
        .iter()
        .find(|action| action["title"] == "Replace with the known correction `world`");
    assert!(replace.is_some(), "no replacement was offered: {actions}");
    let replace = replace.expect("the replacement was checked");

    assert_eq!(replace["kind"], "quickfix", "{actions}");
    let change = &replace["edit"]["documentChanges"][0];
    assert_eq!(change["textDocument"]["uri"], uri, "{actions}");
    assert_eq!(change["textDocument"]["version"], 1, "{actions}");
    assert_eq!(change["edits"][0]["newText"], "world", "{actions}");

    assert!(
        offered
            .iter()
            .any(|action| action["title"] == "Add `wrold` to the project word list"),
        "the recipes promise a word can be remembered from the editor: {actions}"
    );

    assert!(
        offered
            .iter()
            .any(|action| action["title"] == "Add `wrold` to my personal word list"),
        "a word can also be remembered for every project: {actions}"
    );

    // Editing the buffer has to move the diagnostic, which is what makes the server useful while
    // someone is typing rather than only when they save.
    editor.notify(
        "textDocument/didChange",
        &serde_json::json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{ "text": "// the quick wrold\n" }],
        }),
    );

    let published = editor.diagnostics();
    let found = published["diagnostics"].as_array().expect("a list of diagnostics");

    assert_eq!(found.len(), 1, "{published}");
    assert_eq!(found[0]["range"]["start"]["character"], 13, "{published}");

    // A buffer that has been fixed has to have its underline taken away, and that needs a message
    // carrying an empty list rather than no message at all.
    editor.notify(
        "textDocument/didChange",
        &serde_json::json!({
            "textDocument": { "uri": uri, "version": 3 },
            "contentChanges": [{ "text": "// the quick world\n" }],
        }),
    );

    let published = editor.diagnostics();

    assert_eq!(published["diagnostics"].as_array().expect("a list").len(), 0, "{published}");

    editor.notify(
        "textDocument/didChange",
        &serde_json::json!({
            "textDocument": { "uri": uri, "version": 4 },
            "contentChanges": [{ "text": "// the wrold\n" }],
        }),
    );
    assert_eq!(editor.diagnostics()["diagnostics"].as_array().expect("a list").len(), 1);

    fs::write(
        guard.path().join("spellotron.toml"),
        "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nwords = [\"wrold\"]\n",
    )
    .expect("updated configuration");
    editor.notify(
        "workspace/didChangeWatchedFiles",
        &serde_json::json!({
            "changes": [{
                "uri": url::Url::from_file_path(guard.path().join("spellotron.toml")).expect("the fixture path is absolute").to_string(),
                "type": 2
            }]
        }),
    );
    let published = editor.diagnostics();
    assert_eq!(published["diagnostics"].as_array().expect("a list").len(), 0, "{published}");

    editor.stop();
}

#[test]
fn dropping_an_editor_disconnects_and_joins_its_running_server() {
    let (_guard, root, _uri) = project();
    let editor = Editor::start(&root);
    let reaped = Arc::clone(&editor.reaped);

    drop(editor);

    assert!(reaped.load(Ordering::Acquire), "Editor::drop must reap the language server");
}
