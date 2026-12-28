// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Write as _;
use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use clap::{Args, Subcommand};
use owo_colors::{OwoColorize as _, Style};

use crate::commands::{CommonArgs, Outcome, layers_for};
use crate::config::Source;
use crate::host::Host;
use crate::persist::Persistence;
use crate::profile::relative_to;
use crate::project_root::ProjectRoot;
use crate::{Error, config};

/// What `spellotron config` was asked to do.
#[derive(Debug, Subcommand)]
pub(crate) enum ConfigCommand {
    /// Write a commented configuration file with every setting at its default.
    Init(InitArgs),

    /// Print the settings in force.
    Show(ShowArgs),

    /// Print the settings in force, with the file that decided each one.
    Explain(ShowArgs),
}

/// What `spellotron config init` was asked to do.
#[derive(Debug, Args)]
pub(crate) struct InitArgs {
    /// Where to write the file. Defaults to `spellotron.toml` in the current directory.
    #[arg(long, value_name = "FILE")]
    output: Option<Utf8PathBuf>,

    /// Overwrite an existing file.
    #[arg(long)]
    force: bool,
}

/// What `spellotron config show` and `explain` were asked to do.
#[derive(Debug, Args)]
pub(crate) struct ShowArgs {
    /// Show the settings that apply to this file, including any per-path overrides.
    #[arg(long, value_name = "FILE")]
    path: Option<Utf8PathBuf>,
}

/// Runs a configuration subcommand.
///
/// # Errors
///
/// Fails if a file cannot be written, or if the configuration cannot be read or resolved.
pub(crate) fn run(host: &mut dyn Host, command: &ConfigCommand, common: &CommonArgs) -> Result<Outcome, Error> {
    match command {
        ConfigCommand::Init(args) => init(host, args),
        ConfigCommand::Show(args) => show(host, args, common, false),
        ConfigCommand::Explain(args) => show(host, args, common, true),
    }
}

/// Writes a starter configuration file.
fn init(host: &mut dyn Host, args: &InitArgs) -> Result<Outcome, Error> {
    let path = args.output.clone().unwrap_or_else(default_config_path);

    write_config(&Persistence::for_host(host), &path, config::template().as_bytes(), args.force)?;

    writeln!(host.out(), "wrote {path}").map_err(|source| Error::Io {
        operation: crate::IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })?;

    Ok(Outcome::Success)
}

fn default_config_path() -> Utf8PathBuf {
    Utf8PathBuf::from(config::FILE_NAME)
}

fn write_config(persistence: &Persistence, path: &Utf8PathBuf, contents: &[u8], force: bool) -> Result<(), Error> {
    let operation = if force {
        crate::IoOperation::Replace
    } else {
        crate::IoOperation::Write
    };
    let result = if force {
        persistence.replace(path, contents)
    } else {
        persistence.create(path, contents)
    };

    result.map_err(|source| {
        if source.kind() == io::ErrorKind::AlreadyExists {
            Error::Config {
                path: path.clone(),
                detail: String::from("already exists; pass --force to overwrite it"),
            }
        } else {
            Error::Io {
                operation,
                path: path.clone(),
                source,
            }
        }
    })
}

/// Prints the settings in force, optionally with their provenance.
///
/// `explain` answers which setting caused a finding and which file supplied that setting.
fn show(host: &mut dyn Host, args: &ShowArgs, common: &CommonArgs, explain: bool) -> Result<Outcome, Error> {
    let (root, layers) = layers_for(common)?;
    show_in(host, args, &root, &layers, explain)
}

fn show_in(host: &mut dyn Host, args: &ShowArgs, root: &Utf8Path, layers: &crate::config::Layers, explain: bool) -> Result<Outcome, Error> {
    // An override's globs are written about the project, so the path they are matched against has
    // to be the one the project would call it.
    let path = args.path.as_deref().map(|path| relative_to(root, path));
    let resolved = layers.resolve_in(&ProjectRoot::new(root)?, path.as_deref())?;

    let key_style = if host.use_color() { Style::new().bold() } else { Style::new() };
    let source_style = if host.use_color() { Style::new().dimmed() } else { Style::new() };

    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "The fallback applies only when there are no explanations, and the width is read only inside the loop over those same explanations, so its value is never used.")]
    let width = resolved.explanations.iter().map(|entry| entry.key.len()).max().unwrap_or(0);

    for entry in &resolved.explanations {
        let line = if explain {
            format!(
                "{:width$} = {}  {}",
                entry.key.style(key_style),
                entry.value,
                format_args!("({})", entry.source).style(source_style)
            )
        } else {
            format!("{:width$} = {}", entry.key.style(key_style), entry.value)
        };

        writeln!(host.out(), "{line}").map_err(|source| Error::Io {
            operation: crate::IoOperation::Output,
            path: Utf8PathBuf::from("<output>"),
            source,
        })?;
    }

    if explain {
        let mut out = String::from("\nlayers, lowest precedence first:\n  built-in defaults\n");

        // Writing to a `String` cannot fail, so these results are deliberately discarded.
        for (source, _) in layers.entries() {
            let _ignored = writeln!(out, "  {source}");
        }

        let _ignored = writeln!(out, "  {}", Source::CommandLine);

        write!(host.out(), "{out}").map_err(|source| Error::Io {
            operation: crate::IoOperation::Output,
            path: Utf8PathBuf::from("<output>"),
            source,
        })?;
    }

    Ok(Outcome::Success)
}

#[cfg(test)]
mod tests {
    use crate::persist::Persistence;

    #[test]
    fn regression_config_show_returns_invalid_project_root_errors() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("invalid\0root");
        let error = super::show_in(
            &mut BufferHost::new(),
            &super::ShowArgs { path: None },
            &root,
            &crate::config::Layers::new(),
            true,
        )
        .expect_err("a project directory cannot contain NUL");
        assert!(matches!(error, crate::Error::Io { operation: crate::IoOperation::Read, path, .. } if path == root));
    }

    use std::fs;
    use std::io::ErrorKind;

    use camino::Utf8PathBuf;
    use clap::Parser as _;
    use tempfile::TempDir;

    use super::default_config_path;
    use crate::Error;
    use crate::commands::{Cli, Outcome, dispatch};
    use crate::config::RawConfig;
    use crate::host::{BrokenHost, BufferHost, Host};

    fn temp() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        (guard, root)
    }

    #[test]
    fn omitted_config_paths_use_the_documented_defaults() {
        assert_eq!(default_config_path(), Utf8PathBuf::from(crate::config::FILE_NAME));
    }

    #[test]
    fn a_failed_write_names_the_operation_the_force_flag_chose() {
        let (_guard, root) = temp();
        let path = root.join("missing").join(crate::config::FILE_NAME);

        for (force, expected) in [(false, crate::IoOperation::Write), (true, crate::IoOperation::Replace)] {
            let error = super::write_config(&Persistence::owned(), &path, b"", force).expect_err("the parent directory does not exist");

            assert!(
                matches!(&error, Error::Io { operation, path: failed, .. } if *operation == expected && *failed == path),
                "force {force}: {error:?}"
            );
        }
    }

    #[test]
    #[should_panic(expected = "missing")]
    fn extracting_an_absent_setting_is_an_explicit_test_failure() {
        let _ignored = value_of("", "missing");
    }

    /// The value shown for one setting, whatever the column alignment happens to be.
    fn value_of(output: &str, key: &str) -> String {
        let line = output
            .lines()
            .find(|line| line.trim_start().starts_with(key))
            .unwrap_or_else(|| panic!("`{key}` is missing from:\n{output}"));

        let (_, value) = line.split_once('=').expect("every line shows a value");

        value.trim().to_owned()
    }

    fn command(args: &[&str]) -> (BufferHost, Result<Outcome, Error>) {
        let mut host = BufferHost::new();
        let outcome = run_with(&mut host, args);

        (host, outcome)
    }

    /// The command line for `spellotron config`, whatever the test asked for.
    fn parsed(args: &[&str]) -> Cli {
        let mut all = vec!["spellotron"];
        all.extend_from_slice(args);
        all.push("--no-user-config");

        Cli::try_parse_from(&all).expect("the arguments parse")
    }

    /// Runs `spellotron config` against a host the test supplies.
    fn run_with(host: &mut dyn Host, args: &[&str]) -> Result<Outcome, Error> {
        dispatch(host, parsed(args))
    }

    /// The path of a file in a directory that is not there, which no platform can be written to.
    fn unwritable(root: &Utf8PathBuf) -> Utf8PathBuf {
        root.join("no-such-directory").join("out.toml")
    }

    /// Whether the outcome is a failure to write `path`, with the reason a closed stream gives.
    fn refused_to_write(outcome: &Result<Outcome, Error>, path: &str) -> bool {
        matches!(*outcome, Err(Error::Io { path: ref named, ref source, .. })
            if named == path && source.kind() == ErrorKind::BrokenPipe)
    }

    /// Whether the outcome is a failure to write `path`, whatever the operating system said.
    fn named_the_file(outcome: &Result<Outcome, Error>, path: &Utf8PathBuf) -> bool {
        matches!(*outcome, Err(Error::Io { path: ref named, .. }) if named == path)
    }

    #[test]
    fn init_that_cannot_be_written_says_which_file_it_could_not_write() {
        let (_guard, root) = temp();
        let path = unwritable(&root);

        let (_host, outcome) = command(&["config", "init", "--output", path.as_str()]);

        assert!(named_the_file(&outcome, &path), "{outcome:?}");
        assert!(!path.exists(), "nothing was written");
    }

    #[test]
    fn init_that_cannot_report_itself_is_an_error_naming_the_output_stream() {
        let (_guard, root) = temp();
        let path = root.join("spellotron.toml");

        let mut host = BrokenHost::new();
        let outcome = run_with(&mut host, &["config", "init", "--output", path.as_str()]);

        assert!(refused_to_write(&outcome, "<output>"), "a closed pipe is a failure");
        assert!(path.exists(), "the file itself was written before the report failed");
    }

    #[test]
    fn settings_nobody_can_read_are_an_error_naming_the_output_stream() {
        let (_guard, root) = temp();

        let mut host = BrokenHost::new();
        let outcome = run_with(&mut host, &["config", "show", "--directory", root.as_str()]);

        assert!(refused_to_write(&outcome, "<output>"), "a closed pipe is a failure");
    }

    #[test]
    fn a_list_of_layers_nobody_can_read_is_an_error_naming_the_output_stream() {
        // `spellotron config explain | head` is the ordinary way to lose the trailer: every
        // setting is written first, and only the layer list at the end meets the closed pipe.
        let (_guard, root) = temp();

        let (reference, _) = command(&["config", "explain", "--directory", root.as_str()]);
        let allowed = reference
            .output()
            .find("\nlayers, lowest precedence first")
            .expect("the trailer is written");

        let mut host = BrokenHost::after(allowed);
        let outcome = run_with(&mut host, &["config", "explain", "--directory", root.as_str()]);

        assert!(refused_to_write(&outcome, "<output>"), "a closed pipe is a failure");
    }

    #[test]
    fn init_writes_a_file_that_the_tool_can_read_back() {
        // A generated file the tool then refuses is the worst possible first impression.
        let (_guard, root) = temp();
        let path = root.join("spellotron.toml");

        let (host, outcome) = command(&["config", "init", "--output", path.as_str()]);

        assert_eq!(outcome.expect("the file is written"), Outcome::Success);
        assert!(host.output().contains(path.as_str()), "{}", host.output());

        let text = fs::read_to_string(&path).expect("read back");
        let _ignored = toml::from_str::<RawConfig>(&text).expect("the generated file must parse");
    }

    #[test]
    fn init_refuses_to_overwrite_by_default() {
        let (_guard, root) = temp();
        let path = root.join("spellotron.toml");
        fs::write(&path, "# mine\n").expect("written");

        let (_host, outcome) = command(&["config", "init", "--output", path.as_str()]);

        let error = outcome.expect_err("an existing file is not overwritten");
        assert!(error.to_string().contains("--force"), "{error}");
        assert_eq!(fs::read_to_string(&path).expect("read back"), "# mine\n");
    }

    #[test]
    fn init_overwrites_when_told_to() {
        let (_guard, root) = temp();
        let path = root.join("spellotron.toml");
        fs::write(&path, "# mine\n").expect("written");

        let (_host, outcome) = command(&["config", "init", "--output", path.as_str(), "--force"]);

        assert_eq!(outcome.expect("the file is written"), Outcome::Success);
        assert_ne!(fs::read_to_string(&path).expect("read back"), "# mine\n");
    }

    #[test]
    fn show_prints_every_setting() {
        let (_guard, root) = temp();

        let (host, outcome) = command(&["config", "show", "--directory", root.as_str()]);

        assert_eq!(outcome.expect("the settings resolve"), Outcome::Success);

        let output = host.output();
        for key in ["dictionary.language", "options.min-length", "files.respect-gitignore"] {
            assert!(output.contains(key), "`{key}` is missing from:\n{output}");
        }
    }

    #[test]
    fn show_reflects_the_configuration_file() {
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[options]\nmin-length = 7\n").expect("written");

        let (host, _) = command(&["config", "show", "--directory", root.as_str()]);

        assert_eq!(value_of(host.output(), "options.min-length"), "7");
    }

    #[test]
    fn explain_names_the_file_that_decided_a_setting() {
        // This is the command the whole configuration design exists to make possible.
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[options]\nmin-length = 7\n").expect("written");

        let (host, outcome) = command(&["config", "explain", "--directory", root.as_str()]);

        assert_eq!(outcome.expect("the settings resolve"), Outcome::Success);

        let output = host.output();
        let line = output
            .lines()
            .find(|line| line.contains("min-length"))
            .expect("the setting is shown");

        assert!(line.contains("spellotron.toml"), "{line}");
    }

    #[test]
    fn explain_says_when_a_setting_came_from_nowhere_but_the_defaults() {
        let (_guard, root) = temp();

        let (host, _) = command(&["config", "explain", "--directory", root.as_str()]);

        let output = host.output();
        let line = output
            .lines()
            .find(|line| line.contains("min-length"))
            .expect("the setting is shown");

        assert!(line.contains("default"), "{line}");
    }

    #[test]
    fn explain_lists_the_layers_in_precedence_order() {
        let (_guard, root) = temp();

        let (host, _) = command(&["config", "explain", "--directory", root.as_str()]);

        assert!(host.output().contains("lowest precedence first"), "{}", host.output());
    }

    #[test]
    fn explaining_a_path_shows_the_overrides_that_apply_to_it() {
        let (_guard, root) = temp();
        fs::write(
            root.join("spellotron.toml"),
            "[[overrides]]\npaths = [\"tests/**\"]\noptions.min-length = 9\n",
        )
        .expect("written");

        let (general, _) = command(&["config", "show", "--directory", root.as_str()]);
        assert_eq!(value_of(general.output(), "options.min-length"), "3");

        let (specific, _) = command(&["config", "show", "--directory", root.as_str(), "--path", "tests/thing.rs"]);
        assert_eq!(value_of(specific.output(), "options.min-length"), "9");
    }

    #[test]
    fn a_malformed_configuration_file_is_reported_rather_than_shown_as_defaults() {
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[check\n").expect("written");

        let (_host, outcome) = command(&["config", "show", "--directory", root.as_str()]);

        let _ignored = outcome.expect_err("a missing file is an error");
    }
}
