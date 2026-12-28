// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Write as _;

use camino::Utf8PathBuf;
use clap::{Args, Subcommand};

use crate::catalog::Catalog;
use crate::commands::{CommonArgs, Outcome, layers_for};
use crate::config::Layers;
use crate::host::Host;
use crate::persist::Persistence;
use crate::project_root::ProjectRoot;
use crate::{Error, IoOperation, dictionary, install, sanitize};

/// The file recording which dictionaries `spellotron dict install` acquired.
const LOCK_FILE: &str = "spellotron-dictionaries.lock";

/// What `spellotron dict` was asked to do.
#[derive(Debug, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "these are independent command line flags, not a state machine"
)]
pub(crate) struct DictArgs {
    #[command(subcommand)]
    command: Option<DictCommand>,

    /// Show every directory searched, whether or not it holds a dictionary.
    #[arg(long)]
    paths: bool,

    /// Report the dictionaries for this language instead of the configured ones. Repeatable.
    #[arg(long = "language", value_name = "LANGUAGE")]
    language: Vec<String>,

    /// An extra directory to search, exactly as `check --search-path` would. Repeatable.
    #[arg(long = "search-path", value_name = "DIR")]
    search_paths: Vec<Utf8PathBuf>,

    /// Report as if the embedded English dictionary were loaded.
    #[arg(long, conflicts_with = "no_builtin_english_dictionary")]
    use_builtin_english_dictionary: bool,

    /// Report as if the embedded English dictionary were not loaded.
    #[arg(long)]
    no_builtin_english_dictionary: bool,

    /// Report as if user and operating-system dictionaries were discovered automatically.
    #[arg(long)]
    use_system_dictionaries: bool,
}

/// The dictionary catalog actions.
#[derive(Debug, Subcommand)]
enum DictCommand {
    /// List the dictionaries that can be installed from the catalog.
    List,

    /// Install a cataloged dictionary from its pinned upstream.
    Install(InstallArgs),
}

/// What `spellotron dict install` was asked to do.
#[derive(Debug, Args)]
struct InstallArgs {
    /// The language to install, named as its Hunspell files are.
    #[arg(value_name = "LANGUAGE")]
    language: String,

    /// Install into the user's data directory rather than the project.
    #[arg(long, conflicts_with = "to")]
    user: bool,

    /// Install into this directory instead of the default `dictionaries` directory.
    #[arg(long, value_name = "DIR")]
    to: Option<Utf8PathBuf>,

    /// Do not use the network: verify an already-installed dictionary instead of downloading.
    #[arg(long)]
    offline: bool,
}

/// Runs `spellotron dict` and its subcommands.
///
/// # Errors
///
/// Fails if the configuration cannot be resolved, a dictionary cannot be installed, or the host's
/// output stream does.
pub(crate) fn run(host: &mut dyn Host, args: &DictArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    match &args.command {
        None => report(host, args, common),
        Some(DictCommand::List) => list(host),
        Some(DictCommand::Install(install)) => acquire(host, install, common, &install::NetworkFetcher::new()),
    }
}

/// Lists the catalog, so a user can see what `install` can acquire and under what license.
fn list(host: &mut dyn Host) -> Result<Outcome, Error> {
    let catalog =
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Dictionary Catalog::bundled parses include_str!-embedded checked-in catalog TOML. No runtime input can change those embedded bytes.")]
    Catalog::bundled()?;

    let mut text = String::new();
    text.push_str("installable dictionaries:\n\n");
    for entry in catalog.entries() {
        let _ignored = writeln!(text, "  {}  {}", entry.language, entry.description);
        let _ignored = writeln!(text, "    license: {} <{}>", entry.license, entry.license_url);
        let _ignored = writeln!(text, "    source:  {} ({})", entry.source, entry.revision);
    }
    text.push_str("\ninstall one with `spellotron dict install <language>`.\n");

    write_out(host, &text)?;

    Ok(Outcome::Success)
}

/// Installs one cataloged dictionary, downloading through `fetcher` unless offline.
fn acquire(host: &mut dyn Host, args: &InstallArgs, common: &CommonArgs, fetcher: &dyn install::Fetcher) -> Result<Outcome, Error> {
    let (root, _layers) = layers_for(common)?;
    let catalog =
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Dictionary Catalog::bundled parses include_str!-embedded checked-in catalog TOML. No runtime configuration or fetcher can change those embedded bytes.")]
    Catalog::bundled()?;

    let entry = catalog.find(&args.language).ok_or_else(|| {
        let available: Vec<&str> = catalog.entries().iter().map(|entry| entry.language.as_str()).collect();
        Error::Setting {
            key: String::from("dictionary install"),
            detail: format!(
                "`{}` is not in the catalog; the available languages are {}",
                args.language,
                available.join(", ")
            ),
        }
    })?;

    let (directory, lock) = destination(args, &root);
    let report = install::install(&Persistence::for_host(host), entry, &directory, &lock, fetcher, args.offline)?;

    report_install(host, args, &root, entry, &report)
}

fn report_install(
    host: &mut dyn Host,
    args: &InstallArgs,
    root: &Utf8PathBuf,
    entry: &crate::catalog::CatalogEntry,
    report: &install::Report,
) -> Result<Outcome, Error> {
    let mut text = String::new();
    let action = if report.aff == install::Acquisition::Downloaded || report.dic == install::Acquisition::Downloaded {
        "installed"
    } else {
        "verified"
    };
    let _ignored = writeln!(
        text,
        "{action} {} ({}) into {}",
        report.language, entry.description, report.directory
    );
    let _ignored = writeln!(
        text,
        "  license: {} <{}>  (spellotron does not redistribute it)",
        entry.license, entry.license_url
    );
    let _ignored = writeln!(text, "  locked:  {}", report.lock);
    if args.user {
        text.push_str("\nrun with `--use-system-dictionaries` (or set `dictionary.use-system-dictionaries`) to consult it.\n");
    } else {
        let _ignored = writeln!(
            text,
            "\nadd `search-paths = [\"{}\"]` under `[dictionary]` in spellotron.toml, then commit the\n\
             files and {LOCK_FILE} to check against it everywhere.",
            relative_to_root(&report.directory, root)
        );
    }

    write_out(host, &text)?;

    Ok(Outcome::Success)
}

/// The directory to install into and the lock file to record it in.
fn destination(args: &InstallArgs, root: &Utf8PathBuf) -> (Utf8PathBuf, Utf8PathBuf) {
    if args.user {
        let base = dictionary::automatic_paths().into_iter().next();
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "automatic_paths always includes its fixed operating-system directories, so the first entry exists and this fallback is never evaluated.")]
        let directory = base.unwrap_or_else(|| root.join("dictionaries"));
        let lock = directory
            .parent()
            .map_or_else(|| directory.join(LOCK_FILE), |parent| parent.join(LOCK_FILE));

        return (directory, lock);
    }

    let directory = match &args.to {
        Some(path)
            if
            // #[gamma::skip(match_guard.always_false, tag = "equivalent", reason = "Joining an absolute path replaces the base on every platform, so root.join(path) equals path whenever the guard would have held.")]
            path.is_absolute() =>
        {
            path.clone()
        }
        Some(path) => root.join(path),
        None => root.join("dictionaries"),
    };

    (directory, root.join(LOCK_FILE))
}

/// A directory named relative to the project root when it is beneath it.
fn relative_to_root(directory: &Utf8PathBuf, root: &Utf8PathBuf) -> String {
    directory
        .strip_prefix(root)
        .map_or_else(|_error| directory.to_string(), ToString::to_string)
}

fn write_out(host: &mut dyn Host, text: &str) -> Result<(), Error> {
    write!(host.out(), "{text}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })
}

/// Reports which dictionaries are in use and where they came from.
///
/// "It says my dictionary is missing" is the single most common way a spell checker fails to start,
/// and answering it well means showing every source a run loads, in the order they are consulted,
/// per language. A word is accepted if any of them knows it, so a report that showed only the first
/// would make a user think the others were ignored.
///
/// # Errors
///
/// Fails if the configuration cannot be resolved, or if the host's output stream does.
fn report(host: &mut dyn Host, args: &DictArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    let (root, layers) = layers_for(common)?;
    report_in(host, args, &root, &layers)
}

fn report_in(host: &mut dyn Host, args: &DictArgs, root: &Utf8PathBuf, layers: &Layers) -> Result<Outcome, Error> {
    let mut config = layers.resolve_in(&ProjectRoot::new(root)?, None)?.config;

    // The same source controls a run takes, applied to the report so that `dict` previews exactly
    // what `check` would load rather than a differently configured guess.
    if !args.language.is_empty() {
        config.languages.clone_from(&args.language);
    }
    if args.use_builtin_english_dictionary {
        config.use_builtin_english_dictionary = true;
    } else if args.no_builtin_english_dictionary {
        config.use_builtin_english_dictionary = false;
    }
    if args.use_system_dictionaries {
        config.use_system_dictionaries = true;
    }

    // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Joining an absolute path replaces the base on every platform, so root.join(path) equals path.clone() for the absolute paths this condition selects.")]
    let mut explicit: Vec<Utf8PathBuf> = config
        .search_paths
        .iter()
        .map(|path| if path.is_absolute() { path.clone() } else { root.join(path) })
        .collect();
    for path in &args.search_paths {
        // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Joining an absolute path replaces the base on every platform, so root.join(path) equals path.clone() for the absolute paths this condition selects.")]
        explicit.push(if path.is_absolute() { path.clone() } else { root.join(path) });
    }

    let mut text = String::new();
    let mut missing = Vec::new();

    // Writing to a `String` cannot fail, so the results below are deliberately discarded rather
    // than threaded through this function's error type.
    let _ignored = writeln!(
        text,
        "language: {}",
        config
            .languages
            .iter()
            .map(|l| sanitize::present(l, false))
            .collect::<Vec<_>>()
            .join(", ")
    );

    for language in &config.languages {
        let _ignored = writeln!(text, "\n{}:", sanitize::present(language, false));

        let sources = dictionary::collect_sources(
            language,
            &explicit,
            config.use_builtin_english_dictionary,
            config.use_system_dictionaries,
        );

        if sources.is_empty() {
            text.push_str("  status:  not found\n");
            missing.push(language.clone());
            // #[gamma::skip(loop.delete_continue, tag = "equivalent", reason = "Without the continue the loop body only iterates over the sources it just found to be empty, so nothing more is written.")]
            continue;
        }

        for source in &sources {
            let _ignored = writeln!(text, "  - {} [{}]", source.describe(), origin_label(source.origin()));
        }
    }

    if args.paths || !missing.is_empty() {
        text.push_str("\nsearch paths, in order:\n");

        for path in &explicit {
            let _ignored = writeln!(text, "  explicit:  {}", sanitize::present(path.as_str(), false));
        }
        if explicit.is_empty() {
            text.push_str("  explicit:  none\n");
        }

        if config.use_system_dictionaries {
            for path in dictionary::automatic_paths() {
                let _ignored = writeln!(text, "  automatic: {}", sanitize::present(path.as_str(), false));
            }
        } else {
            text.push_str("  automatic: disabled (set `dictionary.use-system-dictionaries` or pass `--use-system-dictionaries`)\n");
        }

        for language in missing.iter().map(|language| sanitize::present(language, false)) {
            let _ignored = writeln!(
                text,
                "\nput {language}.aff and {language}.dic in one of the explicit directories, or add one\n\
                 to `search-paths` under `[dictionary]` in spellotron.toml"
            );
        }
    }

    write!(host.out(), "{text}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })?;

    if missing.is_empty() {
        return Ok(Outcome::Success);
    }

    // A report saying the dictionary is missing is still a run that could not do what it was asked,
    // and a script that installs a dictionary when one is absent has only the exit status to go on.
    // The detail is deliberately short: the sources were listed above, and repeating them here
    // would print the same list twice in one run.
    Err(Error::Setting {
        key: String::from("dictionary.language"),
        detail: format!(
            "no dictionary was found for {}; the sources that were searched are listed above",
            missing.join(", ")
        ),
    })
}

/// The label `dict` prints for a source's origin.
const fn origin_label(origin: dictionary::Origin) -> &'static str {
    match origin {
        dictionary::Origin::Explicit => "explicit",
        dictionary::Origin::Embedded => "bundled",
        dictionary::Origin::Automatic => "automatic",
    }
}

#[cfg(test)]
mod tests {
    use core::fmt::Write as _;
    use std::fs;
    use std::io::ErrorKind;
    use std::process::ExitCode;

    use camino::Utf8PathBuf;
    use clap::Parser as _;
    use tempfile::TempDir;

    use crate::Error;
    use crate::commands::{Cli, EXIT_FAILURE, Outcome, dispatch};
    use crate::host::{BrokenHost, BufferHost};

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "1\nthe\n";

    #[test]
    fn regression_install_report_distinguishes_each_downloaded_artifact() {
        use crate::catalog::Catalog;
        use crate::install::{Acquisition, Report};

        let catalog = Catalog::bundled().expect("checked-in catalog is valid");
        let entry = catalog.find("en_US").expect("catalog contains American English");
        let root = Utf8PathBuf::from("project");
        let args = super::InstallArgs {
            language: String::from("en_US"),
            to: None,
            user: false,
            offline: false,
        };
        for (aff, dic, action) in [
            (Acquisition::AlreadyPresent, Acquisition::AlreadyPresent, "verified"),
            (Acquisition::Downloaded, Acquisition::AlreadyPresent, "installed"),
            (Acquisition::AlreadyPresent, Acquisition::Downloaded, "installed"),
            (Acquisition::Downloaded, Acquisition::Downloaded, "installed"),
        ] {
            let report = Report {
                language: String::from("en_US"),
                directory: root.join("dictionaries"),
                aff,
                dic,
                lock: root.join("spellotron.lock"),
            };
            let mut host = BufferHost::new();
            assert_eq!(
                super::report_install(&mut host, &args, &root, entry, &report).expect("memory output"),
                Outcome::Success
            );
            assert!(host.output().starts_with(&format!("{action} en_US (")), "{}", host.output());
            assert!(
                host.output()
                    .contains(&format!("license: {} <{}>", entry.license, entry.license_url))
            );
        }
    }

    fn temp() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        (guard, root)
    }

    fn command(args: &[&str]) -> BufferHost {
        let (host, outcome) = attempt(args);

        assert_eq!(outcome.expect("reporting cannot fail"), Outcome::Success);

        host
    }

    /// Runs the command and hands back both what it printed and what it came to.
    fn attempt(args: &[&str]) -> (BufferHost, Result<Outcome, Error>) {
        let mut all = vec!["spellotron"];
        all.extend_from_slice(args);
        all.push("--no-user-config");

        let cli = Cli::try_parse_from(&all).expect("the arguments parse");
        let mut host = BufferHost::new();
        let outcome = dispatch(&mut host, cli);

        (host, outcome)
    }

    #[test]
    fn the_catalog_is_listed_with_its_licenses() {
        let host = command(&["dict", "list"]);

        let output = host.output();
        assert!(output.contains("installable dictionaries"), "{output}");
        for language in ["en_US", "en_GB", "de_DE", "fr_FR", "es_ES"] {
            assert!(output.contains(language), "the catalog must list {language}: {output}");
        }
        assert!(output.contains("license:"), "{output}");
        assert!(output.contains("wooorm/dictionaries"), "{output}");
    }

    #[test]
    fn installing_a_language_that_is_not_in_the_catalog_names_the_ones_that_are() {
        let (_guard, root) = temp();

        let (_host, outcome) = attempt(&["dict", "install", "xx_YY", "--directory", root.as_str()]);
        let error = outcome.expect_err("an uncataloged language is a failure");

        assert!(
            matches!(&error, Error::Setting { key, detail } if key == "dictionary install" && detail.contains("en_US")),
            "{error}"
        );
    }

    #[test]
    fn an_offline_install_of_a_dictionary_that_is_not_present_fails_without_the_network() {
        // Offline, `install` never reaches the network — it verifies what is already there — so a
        // missing dictionary is a plain file error rather than a download attempt.
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"de_DE\"\n").expect("written");

        let (_host, outcome) = attempt(&["dict", "install", "de_DE", "--offline", "--directory", root.as_str()]);
        let error = outcome.expect_err("offline with nothing installed is a failure");

        assert!(matches!(error, Error::Io { .. }), "{error}");
    }

    #[test]
    fn a_dictionary_that_is_present_is_reported_with_its_files() {
        let (_guard, root) = temp();
        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        let host = command(&["dict", "--directory", root.as_str()]);

        let output = host.output();
        assert!(output.contains("language: en_US"), "{output}");
        assert!(output.contains("en_US.aff"), "{output}");
        assert!(output.contains("en_US.dic"), "{output}");
    }

    #[test]
    fn a_missing_dictionary_lists_the_search_paths_that_were_tried() {
        // Without this, "dictionary not found" is a dead end: the user has nowhere to put the file.
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let (host, _outcome) = attempt(&["dict", "--directory", root.as_str()]);

        let output = host.output();
        assert!(output.contains("not found"), "{output}");
        assert!(output.contains("search paths, in order"), "{output}");
        assert!(output.contains("automatic: disabled"), "{output}");
        assert!(output.contains("put xx_YY.aff"), "{output}");
    }

    #[test]
    fn the_bundled_dictionary_is_labeled_and_system_discovery_is_reported_as_disabled() {
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"en_US\"\n").expect("written");

        let host = command(&["dict", "--directory", root.as_str(), "--paths"]);

        let output = host.output();
        assert!(output.contains("bundled (embedded) [bundled]"), "{output}");
        assert!(output.contains("automatic: disabled"), "{output}");
    }

    #[test]
    fn opting_into_system_discovery_lists_the_automatic_directories() {
        let (_guard, root) = temp();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"en_US\"\nuse-system-dictionaries = true\n",
        )
        .expect("written");

        let host = command(&["dict", "--directory", root.as_str(), "--paths"]);

        let output = host.output();
        assert!(output.contains("automatic: "), "{output}");
        assert!(output.contains("hunspell"), "{output}");
    }

    #[test]
    fn a_missing_dictionary_says_what_to_do_about_it() {
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let (host, _outcome) = attempt(&["dict", "--directory", root.as_str()]);

        assert!(host.output().contains("search-paths"), "{}", host.output());
    }

    #[test]
    fn a_run_that_finds_no_dictionary_fails_rather_than_reporting_success() {
        // The report is the answer to the question asked, but the run still could not do the job,
        // and a script that installs a dictionary when one is absent has only the status to go on.
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let (_host, outcome) = attempt(&["dict", "--directory", root.as_str()]);
        let error = outcome.expect_err("a missing dictionary is a failure");

        assert!(
            matches!(&error, Error::Setting { key, detail }
                if key == "dictionary.language" && detail.contains("xx_YY")),
            "{error:?}"
        );
    }

    #[test]
    fn a_missing_dictionary_leaves_the_shell_the_status_the_documentation_promises() {
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let mut host = BufferHost::new();
        let code = crate::commands::main(
            &mut host,
            ["spellotron", "dict", "--directory", root.as_str(), "--no-user-config"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );

        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(EXIT_FAILURE)));
        assert!(host.output().contains("not found"), "{}", host.output());
    }

    #[test]
    fn the_search_path_is_shown_on_request_even_when_a_dictionary_was_found() {
        let (_guard, root) = temp();
        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        let host = command(&["dict", "--directory", root.as_str(), "--paths"]);

        assert!(host.output().contains("search paths, in order"), "{}", host.output());
    }

    #[test]
    fn every_loaded_source_is_listed_with_its_origin() {
        let (_guard, root) = temp();
        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        let host = command(&["dict", "--directory", root.as_str()]);

        let output = host.output();
        // The explicit pair the project pinned, and the bundled dictionary it unions with.
        let explicit = output.lines().find(|line| line.contains("[explicit]")).expect("an explicit source");
        assert!(explicit.contains(root.as_str()), "{explicit}");
        assert!(output.contains("bundled (embedded) [bundled]"), "{output}");
    }

    #[test]
    fn a_report_that_cannot_be_written_is_an_error_naming_the_output_stream() {
        // `spellotron dict | head` closes the pipe, and a report nobody can read is a failure to
        // say so rather than a success.
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        let cli =
            Cli::try_parse_from(["spellotron", "dict", "--directory", root.as_str(), "--no-user-config"]).expect("the arguments parse");
        let mut host = BrokenHost::new();

        let error = dispatch(&mut host, cli).expect_err("a closed output stream is a failure");

        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );
    }

    #[test]
    fn a_configuration_that_does_not_resolve_is_returned_as_its_setting_error() {
        let config = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config/no-language.toml");

        let (host, outcome) = attempt(&["dict", "--config", config.as_str()]);

        assert!(
            matches!(&outcome, Err(Error::Setting { key, detail })
                if key == "dictionary.language" && detail == "at least one language is required"),
            "{outcome:?}"
        );
        assert_eq!(host.output(), "");
    }

    const NOT_FOUND_ADVICE: &str = "to `search-paths` under `[dictionary]` in spellotron.toml\n";
    const AUTOMATIC_DISABLED: &str =
        "  automatic: disabled (set `dictionary.use-system-dictionaries` or pass `--use-system-dictionaries`)\n";

    fn report_args() -> super::DictArgs {
        super::DictArgs {
            command: None,
            paths: false,
            language: Vec::new(),
            search_paths: Vec::new(),
            use_builtin_english_dictionary: false,
            no_builtin_english_dictionary: false,
            use_system_dictionaries: false,
        }
    }

    fn command_line(toml: &str) -> crate::config::Layers {
        let mut layers = crate::config::Layers::new();
        layers.push(
            crate::config::Source::CommandLine,
            toml::from_str(toml).expect("literal layer parses"),
        );
        layers
    }

    fn report(args: &super::DictArgs, layers: &crate::config::Layers) -> (Utf8PathBuf, String, Result<Outcome, Error>) {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut host = BufferHost::new();
        let outcome = super::report_in(&mut host, args, &root, layers);

        (root, host.output().to_owned(), outcome)
    }

    fn missing(language: &str) -> String {
        format!("\nput {language}.aff and {language}.dic in one of the explicit directories, or add one\n{NOT_FOUND_ADVICE}")
    }

    #[test]
    fn a_dictionary_that_is_found_is_reported_without_the_search_paths() {
        let (_root, output, outcome) = report(&report_args(), &crate::config::Layers::new());

        assert_eq!(outcome.expect("the bundled dictionary is found"), Outcome::Success);
        assert_eq!(output, "language: en_US\n\nen_US:\n  - bundled (embedded) [bundled]\n");
    }

    #[test]
    fn the_report_lists_every_requested_language_and_every_explicit_directory() {
        let args = super::DictArgs {
            language: vec![String::from("xx_YY"), String::from("zz_ZZ")],
            search_paths: vec![Utf8PathBuf::from("flag")],
            ..report_args()
        };

        let (root, output, outcome) = report(&args, &command_line("[dictionary]\nsearch-paths = ['configured']\n"));

        assert!(matches!(outcome, Err(Error::Setting { key, .. }) if key == "dictionary.language"));
        assert_eq!(
            output,
            format!(
                "language: xx_YY, zz_ZZ\n\nxx_YY:\n  status:  not found\n\nzz_ZZ:\n  status:  not found\n\n\
                 search paths, in order:\n  explicit:  {}\n  explicit:  {}\n{AUTOMATIC_DISABLED}{}{}",
                root.join("configured"),
                root.join("flag"),
                missing("xx_YY"),
                missing("zz_ZZ")
            )
        );
    }

    #[test]
    fn a_search_path_holding_a_control_character_is_listed_inert() {
        let args = super::DictArgs {
            paths: true,
            search_paths: vec![Utf8PathBuf::from("a\n::error::b")],
            ..report_args()
        };

        let (root, output, _outcome) = report(&args, &crate::config::Layers::new());

        let expected = format!(
            "  explicit:  {}\n",
            crate::sanitize::present(root.join("a\n::error::b").as_str(), false)
        );
        assert!(output.contains(&expected), "{output}");
        assert!(!output.contains("\n::error"), "{output}");
    }

    #[test]
    fn a_missing_language_holding_a_tab_is_named_inert_in_the_advice() {
        let args = super::DictArgs {
            language: vec![String::from("xx\tYY")],
            ..report_args()
        };

        let (_root, output, _outcome) = report(&args, &crate::config::Layers::new());

        assert!(output.ends_with(&missing("xx\\u{0009}YY")), "{output}");
        assert!(!output.contains('\t'), "{output}");
    }

    #[test]
    fn a_search_without_explicit_directories_says_so() {
        let args = super::DictArgs {
            paths: true,
            ..report_args()
        };

        let (_root, output, outcome) = report(&args, &crate::config::Layers::new());

        assert_eq!(outcome.expect("the bundled dictionary is found"), Outcome::Success);
        assert_eq!(
            output,
            format!(
                "language: en_US\n\nen_US:\n  - bundled (embedded) [bundled]\n\nsearch paths, in order:\n  explicit:  none\n{AUTOMATIC_DISABLED}"
            )
        );
    }

    #[test]
    fn the_builtin_dictionary_flag_overrides_a_configuration_that_disables_it() {
        let args = super::DictArgs {
            use_builtin_english_dictionary: true,
            ..report_args()
        };

        let (_root, output, outcome) = report(&args, &command_line("[dictionary]\nuse-builtin-english-dictionary = false\n"));

        assert_eq!(outcome.expect("the bundled dictionary is found"), Outcome::Success);
        assert_eq!(output, "language: en_US\n\nen_US:\n  - bundled (embedded) [bundled]\n");
    }

    #[test]
    fn the_no_builtin_dictionary_flag_overrides_the_default() {
        let args = super::DictArgs {
            no_builtin_english_dictionary: true,
            ..report_args()
        };

        let (_root, output, outcome) = report(&args, &crate::config::Layers::new());

        assert!(matches!(outcome, Err(Error::Setting { key, .. }) if key == "dictionary.language"));
        assert_eq!(
            output,
            format!(
                "language: en_US\n\nen_US:\n  status:  not found\n\nsearch paths, in order:\n  explicit:  none\n{AUTOMATIC_DISABLED}{}",
                missing("en_US")
            )
        );
    }

    #[test]
    fn the_system_dictionaries_flag_lists_the_automatic_directories() {
        let args = super::DictArgs {
            language: vec![String::from("xx_YY")],
            use_system_dictionaries: true,
            ..report_args()
        };
        let automatic = crate::dictionary::automatic_paths().iter().fold(String::new(), |mut text, path| {
            writeln!(text, "  automatic: {path}").expect("writing to a String cannot fail");
            text
        });

        let (_root, output, outcome) = report(&args, &crate::config::Layers::new());

        assert!(matches!(outcome, Err(Error::Setting { key, .. }) if key == "dictionary.language"));
        assert_eq!(
            output,
            format!(
                "language: xx_YY\n\nxx_YY:\n  status:  not found\n\nsearch paths, in order:\n  explicit:  none\n{automatic}{}",
                missing("xx_YY")
            )
        );
    }

    #[test]
    fn a_project_root_that_cannot_exist_is_returned_as_a_read_error() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("invalid\0root");

        let error = super::report_in(&mut BufferHost::new(), &report_args(), &root, &crate::config::Layers::new())
            .expect_err("a project directory cannot contain NUL");

        assert!(matches!(error, Error::Io { operation: crate::IoOperation::Read, path, .. } if path == root));
    }

    #[test]
    fn the_catalog_listing_is_exactly_one_block_per_entry_between_a_heading_and_guidance() {
        let catalog = crate::catalog::Catalog::bundled().expect("checked-in catalog is valid");
        let mut expected = String::from("installable dictionaries:\n\n");
        for entry in catalog.entries() {
            writeln!(
                expected,
                "  {}  {}\n    license: {} <{}>\n    source:  {} ({})",
                entry.language, entry.description, entry.license, entry.license_url, entry.source, entry.revision
            )
            .expect("writing to a String cannot fail");
        }
        expected.push_str("\ninstall one with `spellotron dict install <language>`.\n");
        let mut host = BufferHost::new();

        assert_eq!(super::list(&mut host).expect("memory output"), Outcome::Success);
        assert_eq!(host.output(), expected);
    }

    fn assert_output_error(error: &Error) {
        assert!(
            matches!(error, Error::Io { operation: crate::IoOperation::Output, path, source }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );
    }

    #[test]
    fn a_listing_nobody_can_read_is_an_error_naming_the_output_stream() {
        assert_output_error(&super::list(&mut BrokenHost::new()).expect_err("the output stream is closed"));
    }

    fn install_args(user: bool, to: Option<Utf8PathBuf>) -> super::InstallArgs {
        super::InstallArgs {
            language: String::from("en_US"),
            user,
            to,
            offline: false,
        }
    }

    fn en_us_report() -> (crate::catalog::CatalogEntry, crate::install::Report) {
        let catalog = crate::catalog::Catalog::bundled().expect("checked-in catalog is valid");
        let entry = catalog.find("en_US").expect("catalog contains American English").clone();
        let report = crate::install::Report {
            language: String::from("en_US"),
            directory: Utf8PathBuf::from("project/dictionaries"),
            aff: crate::install::Acquisition::Downloaded,
            dic: crate::install::Acquisition::Downloaded,
            lock: Utf8PathBuf::from("project/spellotron-dictionaries.lock"),
        };
        (entry, report)
    }

    fn install_heading(entry: &crate::catalog::CatalogEntry) -> String {
        format!(
            "installed en_US ({}) into project/dictionaries\n  \
             license: {} <{}>  (spellotron does not redistribute it)\n  \
             locked:  project/spellotron-dictionaries.lock\n",
            entry.description, entry.license, entry.license_url
        )
    }

    #[test]
    fn a_project_install_is_configured_relative_to_the_project_and_committed() {
        let (entry, report) = en_us_report();
        let mut host = BufferHost::new();

        super::report_install(
            &mut host,
            &install_args(false, None),
            &Utf8PathBuf::from("project"),
            &entry,
            &report,
        )
        .expect("memory output");

        assert_eq!(
            host.output(),
            format!(
                "{}\nadd `search-paths = [\"dictionaries\"]` under `[dictionary]` in spellotron.toml, then commit the\n\
                 files and spellotron-dictionaries.lock to check against it everywhere.\n",
                install_heading(&entry)
            )
        );
    }

    #[test]
    fn a_user_install_says_how_to_consult_system_dictionaries() {
        let (entry, report) = en_us_report();
        let mut host = BufferHost::new();

        super::report_install(&mut host, &install_args(true, None), &Utf8PathBuf::from("project"), &entry, &report).expect("memory output");

        assert_eq!(
            host.output(),
            format!(
                "{}\nrun with `--use-system-dictionaries` (or set `dictionary.use-system-dictionaries`) to consult it.\n",
                install_heading(&entry)
            )
        );
    }

    #[test]
    fn an_install_report_nobody_can_read_is_an_error_naming_the_output_stream() {
        let (entry, report) = en_us_report();

        let error = super::report_install(
            &mut BrokenHost::new(),
            &install_args(false, None),
            &Utf8PathBuf::from("project"),
            &entry,
            &report,
        )
        .expect_err("the output stream is closed");

        assert_output_error(&error);
    }

    #[test]
    fn a_user_install_goes_to_the_first_automatic_directory() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let directory = crate::dictionary::automatic_paths()
            .into_iter()
            .next()
            .expect("the automatic paths include fixed system directories");
        let lock = directory.parent().expect("automatic directories are nested").join(super::LOCK_FILE);

        assert_eq!(super::destination(&install_args(true, None), &root), (directory, lock));
    }

    #[test]
    fn a_project_install_goes_where_it_was_told_relative_to_the_project() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let absolute = root.join("elsewhere");
        let lock = root.join(super::LOCK_FILE);

        for (to, expected) in [
            (None, root.join("dictionaries")),
            (Some(Utf8PathBuf::from("lists")), root.join("lists")),
            (Some(absolute.clone()), absolute),
        ] {
            assert_eq!(super::destination(&install_args(false, to), &root), (expected, lock.clone()));
        }
    }

    #[test]
    fn a_directory_outside_the_project_is_shown_in_full() {
        let root = Utf8PathBuf::from("project");

        assert_eq!(super::relative_to_root(&Utf8PathBuf::from("project/lists"), &root), "lists");
        assert_eq!(super::relative_to_root(&Utf8PathBuf::from("other/lists"), &root), "other/lists");
    }
}
