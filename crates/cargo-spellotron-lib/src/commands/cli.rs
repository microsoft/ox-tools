// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The command line, and the dispatch from a parsed one to the subcommand that serves it.

use std::ffi::OsString;
use std::process::ExitCode;

use camino::Utf8PathBuf;
use clap::builder::Styles;
use clap::builder::styling::{AnsiColor, Effects};
use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

use super::outcome::{EXIT_FAILURE, Outcome};
use super::{baseline, check, completions, config_command, dict, fix, lsp, syntaxes, vocab, why};
use crate::Error;
use crate::commands::color_mode::{ColorHost, ColorMode};
use crate::host::Host;

const CLAP_STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Cyan.on_default());

/// A spell checker for source code, in pure Rust.
#[derive(Debug, Parser)]
#[command(
    name = "spellotron",
    version,
    author,
    about = "Spell checking for source code and prose",
    long_about = "Spell checking for source code and prose.\n\n\
                  Comments, documentation comments, and Markdown are checked by default; string \
                  literals are not. Run `spellotron config init` to write a configuration file, or \
                  `spellotron config explain` to see which file decided each setting.",
    styles = CLAP_STYLES,
    propagate_version = true
)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,

    #[command(flatten)]
    common: CommonArgs,
}

/// The things the tool can be asked to do.
#[derive(Debug, Subcommand)]
enum Command {
    /// Check files for misspellings.
    Check(Box<check::CheckArgs>),

    /// Correct misspellings in place.
    Fix(Box<fix::FixArgs>),

    /// Freeze today's findings so that only new ones are reported.
    Baseline(Box<baseline::BaselineArgs>),

    /// Work with the configuration file.
    #[command(subcommand)]
    Config(config_command::ConfigCommand),

    /// List the source syntaxes whose comments and strings can be extracted.
    Syntaxes(syntaxes::SyntaxesArgs),

    /// Show which dictionaries are available and where they were found.
    Dict(dict::DictArgs),

    /// List and install optional vocabulary word lists.
    Vocab(vocab::VocabArgs),

    /// Run as a Language Server Protocol server, speaking over standard input and output.
    Lsp,

    /// Explain how one word would be judged, and which setting decided.
    Why(Box<why::WhyArgs>),

    /// Print a shell completion script.
    Completions(CompletionsArgs),
}

/// Arguments shared by every command that has to resolve configuration.
#[derive(Debug, Args, Clone)]
pub struct CommonArgs {
    /// Use this configuration file instead of looking for one.
    #[arg(long, value_name = "FILE", global = true)]
    pub config: Option<Utf8PathBuf>,

    /// Resolve configuration as if run from this directory.
    #[arg(long, value_name = "DIR", global = true)]
    pub directory: Option<Utf8PathBuf>,

    /// Ignore the user's own configuration file.
    #[arg(long, global = true)]
    pub no_user_config: bool,

    /// Control when to use colored output.
    #[arg(long, value_name = "WHEN", default_value = "auto", global = true)]
    pub color: ColorMode,
}

/// Which shell to write a completion script for.
#[derive(Debug, Args)]
struct CompletionsArgs {
    /// The shell to generate completions for.
    #[arg(value_enum)]
    shell: Shell,
}

/// Runs the tool.
///
/// Everything the tool prints goes through `host`, so this is the entry point a test drives as
/// well as the one `main` calls. The binary crate exists only to supply a real host and hand the
/// exit status to the operating system.
pub fn main<I, T>(host: &mut dyn Host, args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let use_color = ColorMode::requested(&args).enabled(host.use_color());
    let cli = match Cli::try_parse_from(strip_cargo_subcommand(args)) {
        Ok(cli) => cli,
        Err(error) => {
            // Usage and `--help` are not failures, and must go to the stream the user expects:
            // help on standard output, complaints on standard error.
            let text = if use_color {
                error.render().ansi().to_string()
            } else {
                error.render().to_string()
            };

            let stream = if error.use_stderr() { host.err() } else { host.out() };
            let _ = write!(stream, "{text}");

            return if error.use_stderr() {
                ExitCode::from(EXIT_FAILURE)
            } else {
                ExitCode::SUCCESS
            };
        }
    };

    match dispatch(host, cli) {
        Ok(outcome) => outcome.exit_code(),
        Err(error) => {
            let _ = writeln!(host.err(), "error: {error}");

            ExitCode::from(EXIT_FAILURE)
        }
    }
}

/// Runs one already-parsed command.
///
/// # Errors
///
/// Fails if the tool could not do what was asked; finding misspellings is not a failure and comes
/// back as [`Outcome::Findings`].
pub fn dispatch(host: &mut dyn Host, cli: Cli) -> Result<Outcome, Error> {
    let common = cli.common;
    let mut host = ColorHost::new(host, common.color);

    match cli.command {
        Command::Check(args) => check::run(&mut host, &args, &common),
        Command::Fix(args) => fix::run(&mut host, &args, &common),
        Command::Baseline(args) => baseline::run(&mut host, &args, &common),
        Command::Config(command) => config_command::run(&mut host, &command, &common),
        Command::Syntaxes(args) => syntaxes::run(&mut host, &args),
        Command::Dict(args) => dict::run(&mut host, &args, &common),
        Command::Vocab(args) => vocab::run(&mut host, &args, &common),
        Command::Lsp => lsp::run(&mut host, &common),
        Command::Why(args) => why::run(&mut host, &args, &common),
        Command::Completions(args) => completions::run(&mut host, args.shell),
    }
}

/// Drops the argument `cargo` inserts when the tool is run as `cargo spellotron`.
///
/// Cargo invokes `cargo-spellotron spellotron …`, so without this the subcommand name would be taken
/// as a positional argument. Supporting both spellings costs one line and saves every user who
/// types the wrong one.
fn strip_cargo_subcommand<I, T>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut args: Vec<OsString> = args.into_iter().map(Into::into).collect();

    if args.get(1).is_some_and(|argument| argument == "spellotron") {
        _ = args.remove(1);
    }

    args
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::process::ExitCode;

    use clap::{CommandFactory as _, Parser as _};

    use super::{Cli, main, strip_cargo_subcommand};
    use crate::commands::outcome::EXIT_FAILURE;
    use crate::host::BufferHost;

    fn names(args: &[&str]) -> Vec<String> {
        strip_cargo_subcommand(args.iter().map(OsString::from))
            .into_iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn the_command_line_is_internally_consistent() {
        // Catches conflicting short flags, duplicate argument names, and the other mistakes that
        // otherwise only show up as a panic in front of a user.
        Cli::command().debug_assert();
    }

    #[test]
    fn running_as_a_cargo_subcommand_works_the_same_way() {
        assert_eq!(
            names(&["cargo-spellotron", "spellotron", "check"]),
            vec!["cargo-spellotron", "check"]
        );
    }

    #[test]
    fn running_directly_is_left_alone() {
        assert_eq!(names(&["spellotron", "check"]), vec!["spellotron", "check"]);
    }

    #[test]
    fn a_file_that_happens_to_be_called_spellotron_is_not_mistaken_for_the_subcommand() {
        // Only the argument cargo itself inserts is dropped, and it is always the first one.
        assert_eq!(
            names(&["spellotron", "check", "spellotron"]),
            vec!["spellotron", "check", "spellotron"]
        );
    }

    #[test]
    fn help_goes_to_the_output_stream_and_succeeds() {
        // `--help` is something the user asked for, not a failure: a script that pipes it must
        // find it on standard output, and a shell must see success.
        let mut host = BufferHost::new();

        let code = main(&mut host, ["spellotron", "--help"]);

        assert!(host.output().contains("spellotron"));
        assert!(!host.output().contains("\u{1b}["), "plain hosts must not receive terminal escapes");
        assert_eq!(host.errors(), "");
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
    }

    #[test]
    fn color_option_controls_help_styling() {
        let mut forced = BufferHost::new();
        let forced_code = main(&mut forced, ["spellotron", "--color", "always", "--help"]);
        assert!(forced.output().contains("\u{1b}["), "{}", forced.output());
        assert_eq!(format!("{forced_code:?}"), format!("{:?}", ExitCode::SUCCESS));

        let mut suppressed = BufferHost::new().with_color(true);
        let suppressed_code = main(&mut suppressed, ["spellotron", "--color=never", "--help"]);
        assert!(!suppressed.output().contains("\u{1b}["), "{}", suppressed.output());
        assert_eq!(format!("{suppressed_code:?}"), format!("{:?}", ExitCode::SUCCESS));
    }

    #[test]
    fn a_usage_mistake_goes_to_the_error_stream_and_fails() {
        let mut host = BufferHost::new();

        let code = main(&mut host, ["spellotron", "nonsense"]);

        assert_eq!(host.output(), "");
        assert_ne!(host.errors().len(), 0);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(EXIT_FAILURE)));
    }

    #[test]
    fn the_version_is_available_without_a_subcommand() {
        let mut host = BufferHost::new();

        let _ = main(&mut host, ["spellotron", "--version"]);

        assert!(host.output().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn a_valid_command_reaches_dispatch() {
        let mut host = BufferHost::new();

        let code = main(&mut host, ["spellotron", "syntaxes"]);

        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
        assert_ne!(host.output().len(), 0);
    }

    #[test]
    fn every_subcommand_parses() {
        for args in [
            vec!["spellotron", "check"],
            vec!["spellotron", "check", "src", "--json", "report.json"],
            vec!["spellotron", "config", "init"],
            vec!["spellotron", "config", "show"],
            vec!["spellotron", "config", "explain"],
            vec!["spellotron", "syntaxes"],
            vec!["spellotron", "dict"],
            vec!["spellotron", "vocab", "list"],
            vec!["spellotron", "lsp"],
            vec!["spellotron", "completions", "bash"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
    }

    #[test]
    fn languages_is_not_retained_as_an_alias_for_syntaxes() {
        let _ = Cli::try_parse_from(["spellotron", "languages"]).unwrap_err();
    }

    #[test]
    fn config_import_is_not_a_command() {
        let _ = Cli::try_parse_from(["spellotron", "config", "import"]).unwrap_err();

        let help = Cli::command()
            .find_subcommand_mut("config")
            .expect("config command")
            .render_long_help()
            .to_string();
        assert!(!help.contains("import"), "{help}");
    }

    #[test]
    fn configuration_aligned_vocabulary_options_parse() {
        let args = [
            "spellotron",
            "check",
            "--search-path",
            "dictionaries",
            "--correction-file",
            "corrections.csv",
            "--replacement-file",
            "replacements.csv",
            "--word-file",
            "words.txt",
            "--word",
            "spellotron",
        ];

        let _cli = Cli::try_parse_from(args).expect("the aligned command-line options parse");

        for obsolete in ["--dictionary-path", "--corrections", "--word-list"] {
            assert!(
                Cli::try_parse_from(["spellotron", "check", obsolete, "value"]).is_err(),
                "{obsolete} should not remain as a compatibility alias"
            );
        }
    }

    #[test]
    fn check_help_groups_settings_like_the_configuration_file() {
        let help = Cli::command()
            .find_subcommand_mut("check")
            .expect("check command")
            .render_long_help()
            .to_string();

        for heading in ["Dictionary Options:", "File Options:", "Spelling Options:", "Vocabulary Options:"] {
            assert!(help.contains(heading), "missing {heading}\n{help}");
        }
    }

    #[test]
    fn check_help_uses_distinct_report_output_flags() {
        let help = Cli::command()
            .find_subcommand_mut("check")
            .expect("check command")
            .render_long_help()
            .to_string();

        for option in ["--console", "--json <FILE>", "--sarif <FILE>", "--github"] {
            assert!(help.contains(option), "missing {option}\n{help}");
        }
        assert!(help.contains("Output Options:"), "{help}");
        assert!(!help.contains("[default: console]"), "{help}");
        assert!(!help.contains("--output"), "{help}");
        assert!(!help.contains("--format"), "{help}");
        let _ = Cli::try_parse_from(["spellotron", "check", "--format", "json"]).unwrap_err();
        let _ = Cli::try_parse_from(["spellotron", "check", "--output", "json"]).unwrap_err();
    }
}
