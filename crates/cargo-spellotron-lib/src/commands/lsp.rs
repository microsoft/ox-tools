// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io;

use lsp_server::Connection;

use crate::commands::{CommonArgs, Outcome};
use crate::host::Host;
use crate::persist::Persistence;
use crate::workspace::Workspace;
use crate::{Error, sanitize};

/// Runs the language server, speaking the protocol over standard input and output.
///
/// The server ships inside the same binary as the command line tool rather than as a second
/// executable, so that installing the tool installs the editor integration and the two can never
/// be different versions of each other. It is also why the editor and CI agree about a word: they
/// are the same checker reading the same configuration file.
///
/// # Errors
///
/// Fails if the configuration cannot be read, or if the connection to the editor breaks in a way
/// the protocol cannot recover from.
pub(crate) fn run(host: &mut dyn Host, common: &CommonArgs) -> Result<Outcome, Error> {
    let workspace = Workspace::new(common, Persistence::for_host(host))?;

    // Progress goes to the error stream: standard output is the protocol channel, and a stray
    // byte on it desynchronizes the session.
    let _ = writeln!(
        host.err(),
        "spellotron: language server starting in {}",
        sanitize::present(workspace.root().as_str(), false)
    );

    let (connection, io) = Connection::stdio();

    session(workspace, connection, || io.join())
}

/// Runs one editor session over `connection`, then waits for its transport with `join`.
fn session(workspace: Workspace, connection: Connection, join: impl FnOnce() -> io::Result<()>) -> Result<Outcome, Error> {
    let mut server = cargo_spellotron_lsp::Server::new(workspace);

    let _params = server.initialize(&connection).map_err(|error| Error::Setting {
        key: String::from("lsp"),
        detail: format!("the editor's initialization could not be understood: {error}"),
    })?;

    let outcome = server.serve(&connection).map_err(|error| Error::Setting {
        key: String::from("lsp"),
        detail: error.to_string(),
    });

    // The writing thread runs until nothing can send to it any more, so the connection has to go
    // before the join and not after it: holding it keeps a sender alive, the join waits forever,
    // and the editor is left with a process it thought it had closed. The error from `serve` is
    // held over the drop rather than returned through `?` for the same reason.
    drop(connection);

    outcome?;

    join().map_err(|error| Error::Setting {
        key: String::from("lsp"),
        detail: format!("the connection to the editor did not close cleanly: {error}"),
    })?;

    Ok(Outcome::Success)
}

#[cfg(test)]
mod tests {
    use std::{fs, io};

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_lsp::REMEMBER_COMMAND;
    use lsp_server::{Connection, Message, Notification, Request, RequestId};
    use tempfile::TempDir;

    use crate::Error;
    use crate::commands::{Cli, ColorMode, CommonArgs, Outcome, dispatch};
    use crate::host::BufferHost;
    use crate::persist::Persistence;
    use crate::workspace::Workspace;

    #[test]
    fn a_configuration_that_cannot_be_read_stops_the_server_before_it_starts() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let common = CommonArgs {
            config: Some(root.join("not-present.toml")),
            directory: Some(root.clone()),
            no_user_config: true,
            color: ColorMode::Auto,
        };
        let mut host = BufferHost::new();

        let error = super::run(&mut host, &common).expect_err("the named configuration does not exist");

        assert!(error.to_string().contains("not-present.toml"), "{error:?}");
        assert!(host.errors().is_empty(), "{}", host.errors());
        assert!(matches!(error, Error::Io { .. } | Error::Config { .. }), "{error:?}");
    }

    /// The shared arguments for a project rooted at `root`, ignoring the user's own configuration.
    fn common(root: &Utf8Path) -> CommonArgs {
        CommonArgs {
            config: None,
            directory: Some(root.to_owned()),
            no_user_config: true,
            color: ColorMode::Auto,
        }
    }

    /// A checked-in project with no configuration file, which is enough for a session.
    fn fixture() -> CommonArgs {
        common(&Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services"))
    }

    /// What became of one editor session.
    struct Ended {
        outcome: Result<Outcome, Error>,

        /// Everything the server sent.
        sent: Vec<Message>,

        /// Whether the transport was waited on, and if so whether the connection had already
        /// been let go of — holding it over the wait is what leaves a stdio session hanging.
        released_before_join: Option<bool>,
    }

    /// Runs a session in which the editor sends `messages` and hangs up, and the transport ends
    /// with `transport`.
    fn converse(common: &CommonArgs, messages: Vec<Message>, transport: io::Result<()>) -> Ended {
        let (server_end, client) = Connection::memory();
        for message in messages {
            client
                .sender
                .send(message)
                .expect("an in-memory channel accepts messages while its receiver is held");
        }
        drop(client.sender);

        let workspace = Workspace::new(common, Persistence::owned()).expect("the project's configuration is readable");
        let mut sent = Vec::new();
        let mut released_before_join = None;
        let outcome = super::session(workspace, server_end, || {
            sent.extend(client.receiver.try_iter());
            released_before_join = Some(client.receiver.try_recv().is_err_and(|error| error.is_disconnected()));
            transport
        });
        sent.extend(client.receiver.try_iter());

        Ended {
            outcome,
            sent,
            released_before_join,
        }
    }

    fn request(id: i32, method: &str, params: serde_json::Value) -> Message {
        Message::Request(Request::new(RequestId::from(id), String::from(method), params))
    }

    fn notification(method: &str) -> Message {
        Message::Notification(Notification::new(String::from(method), serde_json::json!({})))
    }

    /// The editor's side of a session that opens, optionally does `work`, and shuts down cleanly.
    fn whole_session(work: Vec<Message>) -> Vec<Message> {
        let mut messages = vec![
            request(1, "initialize", serde_json::json!({"processId": null, "capabilities": {}})),
            notification("initialized"),
        ];
        messages.extend(work);
        messages.push(request(9, "shutdown", serde_json::Value::Null));
        messages.push(notification("exit"));
        messages
    }

    fn answered(sent: &[Message]) -> Vec<RequestId> {
        sent.iter()
            .filter_map(|message| match message {
                Message::Response(response) => Some(response.id.clone()),
                _ => None,
            })
            .collect()
    }

    fn setting_detail(outcome: Result<Outcome, Error>) -> String {
        match outcome {
            Err(Error::Setting { key, detail }) if key == "lsp" => detail,
            other => panic!("expected an lsp setting error, got {other:?}"),
        }
    }

    #[test]
    fn an_editor_that_hangs_up_before_saying_anything_is_reported_rather_than_waited_on() {
        // An editor that starts the server and dies leaves it holding a pipe nobody will write
        // to, and a server that treats that as normal is a process the user has to kill by hand.
        let ended = converse(&fixture(), Vec::new(), Ok(()));

        assert!(setting_detail(ended.outcome).contains("initialization"));
    }

    #[test]
    fn a_session_that_starts_and_shuts_down_lets_go_of_the_connection_before_waiting_on_it() {
        let ended = converse(&fixture(), whole_session(Vec::new()), Ok(()));

        assert_eq!(ended.outcome.expect("the session runs to its end"), Outcome::Success);
        assert_eq!(answered(&ended.sent), [RequestId::from(1), RequestId::from(9)]);
        assert_eq!(ended.released_before_join, Some(true));
    }

    #[test]
    fn an_editor_that_says_something_else_after_asking_to_shut_down_is_a_failure() {
        // The protocol allows exactly one thing between `shutdown` and the end of the session,
        // and an editor that sends anything else has lost track of where it is.
        let mut messages = whole_session(Vec::new());
        let _exit = messages.pop();
        messages.push(notification("initialized"));

        let ended = converse(&fixture(), messages, Ok(()));

        assert!(setting_detail(ended.outcome).contains("during shutdown"));
    }

    #[test]
    fn a_transport_that_fails_after_a_clean_shutdown_is_a_failure() {
        // A half-written message is what a crashed editor leaves behind, and the session cannot be
        // called closed cleanly when the last thing on the wire made no sense.
        let ended = converse(
            &fixture(),
            whole_session(Vec::new()),
            Err(io::Error::new(io::ErrorKind::InvalidData, "malformed header")),
        );

        let detail = setting_detail(ended.outcome);
        assert!(
            detail.contains("did not close cleanly") && detail.contains("malformed header"),
            "{detail}"
        );
    }

    fn assert_no_lock_sidecars(path: &Utf8Path) {
        for entry in fs::read_dir(path).expect("project directory") {
            let entry = entry.expect("directory entry");
            let name = entry.file_name().to_string_lossy().into_owned();

            assert!(
                !name.ends_with(".spellotron-lock"),
                "lock sidecar remained at {}",
                entry.path().display()
            );
            if entry.file_type().expect("file type").is_dir() {
                assert_no_lock_sidecars(&Utf8PathBuf::from_path_buf(entry.path()).expect("UTF-8 project path"));
            }
        }
    }

    fn cli(root: &Utf8Path, arguments: &[&str]) -> Cli {
        use clap::Parser as _;

        let mut command = vec!["spellotron"];
        command.extend(arguments);
        command.extend(["--directory", root.as_str(), "--no-user-config"]);

        Cli::try_parse_from(command).expect("the arguments parse")
    }

    #[test]
    fn repository_writes_leave_no_persistence_lock_sidecars() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        fs::write(root.join("en_US.aff"), "SET UTF-8\n").expect("affix");
        fs::write(root.join("en_US.dic"), "2\nthe\nworld\n").expect("dictionary");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n",
        )
        .expect("configuration");
        fs::write(root.join("project.words"), "").expect("word list");
        fs::write(root.join("one.rs"), "// the wrold\n").expect("first source");
        fs::write(root.join("two.rs"), "// the wrold\n").expect("second source");

        assert_eq!(
            dispatch(&mut BufferHost::new(), cli(&root, &["fix"])).expect("two files are fixed"),
            Outcome::Success
        );
        assert_eq!(
            dispatch(&mut BufferHost::new(), cli(&root, &["baseline"])).expect("baseline is written"),
            Outcome::Success
        );
        let settings = root.join("generated.toml");
        assert_eq!(
            dispatch(
                &mut BufferHost::new(),
                cli(&root, &["config", "init", "--output", settings.as_str()])
            )
            .expect("settings are written"),
            Outcome::Success
        );
        let remember = request(
            2,
            "workspace/executeCommand",
            serde_json::json!({"command": REMEMBER_COMMAND, "arguments": ["spellotron"]}),
        );
        let ended = converse(&common(&root), whole_session(vec![remember]), Ok(()));
        assert_eq!(ended.outcome.expect("the editor session completes"), Outcome::Success);

        assert_eq!(fs::read_to_string(root.join("one.rs")).expect("first source"), "// the world\n");
        assert_eq!(fs::read_to_string(root.join("two.rs")).expect("second source"), "// the world\n");
        assert!(root.join("spellotron-baseline.txt").is_file());
        assert!(settings.is_file());
        assert!(
            fs::read_to_string(root.join("project.words"))
                .expect("word list")
                .contains("spellotron")
        );
        assert_no_lock_sidecars(&root);
    }
}
