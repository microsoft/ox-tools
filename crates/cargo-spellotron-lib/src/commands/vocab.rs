// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Write as _;

use camino::Utf8PathBuf;
use clap::{Args, Subcommand};

use crate::commands::{CommonArgs, Outcome, layers_for};
use crate::host::Host;
use crate::install::{self, Acquisition};
use crate::persist::Persistence;
use crate::vocabulary_catalog::Catalog;
use crate::{Error, IoOperation, config, vocabulary_install};

const LOCK_FILE: &str = "spellotron-vocabularies.lock";

/// What `spellotron vocab` was asked to do.
#[derive(Debug, Args)]
pub(crate) struct VocabArgs {
    #[command(subcommand)]
    command: VocabCommand,
}

/// Vocabulary catalog actions.
#[derive(Debug, Subcommand)]
enum VocabCommand {
    /// List the plain word lists that can be installed from the catalog.
    List,

    /// Install a cataloged word list from its pinned upstream.
    Install(InstallArgs),
}

/// What `spellotron vocab install` was asked to do.
#[derive(Debug, Args)]
struct InstallArgs {
    /// The catalog ID of the vocabulary to install.
    #[arg(value_name = "ID")]
    id: String,

    /// Install beside the user's configuration rather than in the project.
    #[arg(long, conflicts_with = "to")]
    user: bool,

    /// Install into this directory instead of the default `vocabularies` directory.
    #[arg(long, value_name = "DIR")]
    to: Option<Utf8PathBuf>,

    /// Do not use the network: verify an already-installed vocabulary instead of downloading.
    #[arg(long)]
    offline: bool,
}

/// Runs `spellotron vocab`.
///
/// # Errors
///
/// Fails if the catalog is malformed, a vocabulary cannot be installed, or output fails.
pub(crate) fn run(host: &mut dyn Host, args: &VocabArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    match &args.command {
        VocabCommand::List => list(host),
        VocabCommand::Install(install) => acquire(host, install, common, &install::NetworkFetcher::new()),
    }
}

fn list(host: &mut dyn Host) -> Result<Outcome, Error> {
    let catalog =
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Vocabulary Catalog::bundled parses include_str!-embedded checked-in catalog TOML. A runtime caller cannot substitute invalid catalog bytes.")]
    Catalog::bundled()?;
    let mut text = String::from("installable vocabularies:\n\n");

    for entry in catalog.entries() {
        let _ignored = writeln!(text, "  {}  {}", entry.id, entry.description);
        let _ignored = writeln!(text, "    license: {} <{}>", entry.license, entry.license_url);
        let _ignored = writeln!(text, "    source:  {} ({})", entry.source, entry.revision);
    }
    text.push_str(
        "\ninstall one with `spellotron vocab install <id>`.\n\
         Smaller built-in lists remain available through `vocabulary.domain-vocabularies`.\n",
    );
    write_out(host, &text)?;

    Ok(Outcome::Success)
}

fn acquire(host: &mut dyn Host, args: &InstallArgs, common: &CommonArgs, fetcher: &dyn install::Fetcher) -> Result<Outcome, Error> {
    let (root, _layers) = layers_for(common)?;
    let catalog =
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Vocabulary Catalog::bundled parses include_str!-embedded checked-in catalog TOML. A runtime caller cannot substitute invalid catalog bytes.")]
    Catalog::bundled()?;
    let entry = catalog.find(&args.id).ok_or_else(|| {
        let available: Vec<&str> = catalog.entries().iter().map(|entry| entry.id.as_str()).collect();
        Error::Setting {
            key: String::from("vocabulary install"),
            detail: format!(
                "`{}` is not in the catalog; the available vocabularies are {}",
                args.id,
                available.join(", ")
            ),
        }
    })?;
    let (directory, lock) =
    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "destination fails only for --user when the OS supplies no configuration directory; distinguishing that branch requires control of native configuration-directory discovery.")]
    destination(args, &root)?;
    let report = vocabulary_install::install(&Persistence::for_host(host), entry, &directory, &lock, fetcher, args.offline)?;

    report_install(host, args, &root, entry, &report)
}

fn report_install(
    host: &mut dyn Host,
    args: &InstallArgs,
    root: &Utf8PathBuf,
    entry: &crate::vocabulary_catalog::CatalogEntry,
    report: &vocabulary_install::Report,
) -> Result<Outcome, Error> {
    let action = if report.acquisition == Acquisition::Downloaded {
        "installed"
    } else {
        "verified"
    };
    let mut text = String::new();
    let _ignored = writeln!(text, "{action} {} ({}) at {}", report.id, entry.description, report.path);
    let _ignored = writeln!(
        text,
        "  license: {} <{}>  (spellotron does not redistribute it)",
        entry.license, entry.license_url
    );
    let _ignored = writeln!(text, "  locked:  {}", report.lock);
    let configured_path = if args.user {
        report.path.to_string()
    } else {
        relative_to_root(&report.path, root)
    };
    let configured = toml::Value::String(configured_path).to_string();
    let target = if args.user {
        "your user spellotron.toml"
    } else {
        "spellotron.toml"
    };
    let _ignored = writeln!(
        text,
        "\nadd `word-files = [{configured}]` under `[vocabulary]` in {target} to use it."
    );
    if !args.user {
        let _ignored = writeln!(text, "Commit the word list and {LOCK_FILE} to reproduce it everywhere.");
    }
    write_out(host, &text)?;

    Ok(Outcome::Success)
}

fn destination(args: &InstallArgs, root: &Utf8PathBuf) -> Result<(Utf8PathBuf, Utf8PathBuf), Error> {
    if args.user {
        // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, tag = "native-boundary", reason = "user_words_path is None only when the operating system provides no configuration directory; the in-process test seam always supplies one, so the error and its text cannot be produced.")]
        let words = config::user_words_path().ok_or_else(|| Error::Setting {
            key: String::from("vocabulary install --user"),
            detail: String::from("the operating system does not provide a user configuration directory"),
        })?;
        let base = words.parent().expect("the conventional user word list has a parent");
        return Ok((base.join("vocabularies"), base.join(LOCK_FILE)));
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
        None => root.join("vocabularies"),
    };
    Ok((directory, root.join(LOCK_FILE)))
}

fn relative_to_root(path: &Utf8PathBuf, root: &Utf8PathBuf) -> String {
    path.strip_prefix(root).map_or_else(|_error| path.to_string(), ToString::to_string)
}

fn write_out(host: &mut dyn Host, text: &str) -> Result<(), Error> {
    write!(host.out(), "{text}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })
}

#[cfg(test)]
mod tests {
    use core::fmt::Write as _;

    use camino::Utf8PathBuf;
    use clap::Parser as _;
    use tempfile::TempDir;

    use crate::commands::{Cli, Outcome, dispatch};
    use crate::host::{BrokenHost, BufferHost};

    #[test]
    fn regression_vocabulary_report_distinguishes_download_and_verification() {
        use crate::install::Acquisition;
        use crate::vocabulary_catalog::Catalog;
        use crate::vocabulary_install::Report;

        let catalog = Catalog::bundled().expect("checked-in vocabulary catalog is valid");
        let entry = catalog.find("rust-crates").expect("catalog includes Rust crates");
        let root = Utf8PathBuf::from("project");
        let args = super::InstallArgs {
            id: String::from("rust-crates"),
            to: None,
            user: false,
            offline: false,
        };
        for (acquisition, action) in [(Acquisition::Downloaded, "installed"), (Acquisition::AlreadyPresent, "verified")] {
            let report = Report {
                id: String::from("rust-crates"),
                path: root.join("vocabularies").join("rust-crates.words"),
                acquisition,
                lock: root.join("spellotron-vocab.lock"),
            };
            let mut host = BufferHost::new();
            assert_eq!(
                super::report_install(&mut host, &args, &root, entry, &report).expect("memory output"),
                Outcome::Success
            );
            assert!(host.output().starts_with(&format!("{action} rust-crates (")), "{}", host.output());
            assert!(
                host.output()
                    .contains(&format!("license: {} <{}>", entry.license, entry.license_url))
            );
        }
    }

    #[test]
    fn regression_unknown_vocabulary_names_the_failed_operation() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("cargo-spellotron")
            .join("tests")
            .join("fixtures")
            .join("project");
        let config = root.join("spellotron.toml");
        let (host, outcome) = attempt(&[
            "vocab",
            "install",
            "not-a-vocabulary",
            "--directory",
            root.as_str(),
            "--config",
            config.as_str(),
        ]);
        assert_eq!(host.output(), "");
        assert!(
            matches!(outcome, Err(crate::Error::Setting { key, detail }) if key == "vocabulary install" && detail.contains("not-a-vocabulary"))
        );
    }

    fn temp() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        (guard, root)
    }

    fn attempt(args: &[&str]) -> (BufferHost, Result<Outcome, crate::Error>) {
        let mut all = vec!["spellotron"];
        all.extend_from_slice(args);
        all.push("--no-user-config");
        let cli = Cli::try_parse_from(&all).expect("the arguments parse");
        let mut host = BufferHost::new();
        let outcome = dispatch(&mut host, cli);
        (host, outcome)
    }

    #[test]
    fn the_catalog_is_listed_with_provenance_and_builtin_guidance() {
        let (host, outcome) = attempt(&["vocab", "list"]);
        assert_eq!(outcome.expect("listed"), Outcome::Success);

        let output = host.output();
        for id in ["companies", "computing-acronyms", "rust-crates", "software-tools"] {
            assert!(output.contains(id), "the catalog must list {id}: {output}");
        }
        assert!(output.contains("license: MIT"), "{output}");
        assert!(output.contains("domain-vocabularies"), "{output}");
    }

    #[test]
    fn the_catalog_listing_is_exactly_one_block_per_entry_between_a_heading_and_guidance() {
        let catalog = crate::vocabulary_catalog::Catalog::bundled().expect("checked-in vocabulary catalog is valid");
        let mut expected = String::from("installable vocabularies:\n\n");
        for entry in catalog.entries() {
            writeln!(
                expected,
                "  {}  {}\n    license: {} <{}>\n    source:  {} ({})",
                entry.id, entry.description, entry.license, entry.license_url, entry.source, entry.revision
            )
            .expect("writing to a String cannot fail");
        }
        expected.push_str(
            "\ninstall one with `spellotron vocab install <id>`.\n\
             Smaller built-in lists remain available through `vocabulary.domain-vocabularies`.\n",
        );
        let mut host = BufferHost::new();

        assert_eq!(super::list(&mut host).expect("memory output"), Outcome::Success);
        assert_eq!(host.output(), expected);
    }

    fn assert_output_error(error: &crate::Error) {
        assert!(
            matches!(error, crate::Error::Io { operation: crate::IoOperation::Output, path, source }
                if path == "<output>" && source.kind() == std::io::ErrorKind::BrokenPipe),
            "{error:?}"
        );
    }

    #[test]
    fn a_listing_nobody_can_read_is_an_error_naming_the_output_stream() {
        assert_output_error(&super::list(&mut BrokenHost::new()).expect_err("the output stream is closed"));
    }

    fn install_args(user: bool, to: Option<Utf8PathBuf>) -> super::InstallArgs {
        super::InstallArgs {
            id: String::from("rust-crates"),
            user,
            to,
            offline: false,
        }
    }

    fn rust_crates_report() -> (crate::vocabulary_catalog::CatalogEntry, crate::vocabulary_install::Report) {
        let catalog = crate::vocabulary_catalog::Catalog::bundled().expect("checked-in vocabulary catalog is valid");
        let entry = catalog.find("rust-crates").expect("catalog includes Rust crates").clone();
        let report = crate::vocabulary_install::Report {
            id: String::from("rust-crates"),
            path: Utf8PathBuf::from("project/vocabularies/rust-crates.words"),
            acquisition: crate::install::Acquisition::Downloaded,
            lock: Utf8PathBuf::from("project/spellotron-vocabularies.lock"),
        };
        (entry, report)
    }

    #[test]
    fn a_project_install_is_configured_relative_to_the_project_and_committed() {
        let (entry, report) = rust_crates_report();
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
                "installed rust-crates ({}) at project/vocabularies/rust-crates.words\n  \
                 license: {} <{}>  (spellotron does not redistribute it)\n  \
                 locked:  project/spellotron-vocabularies.lock\n\n\
                 add `word-files = [\"vocabularies/rust-crates.words\"]` under `[vocabulary]` in spellotron.toml to use it.\n\
                 Commit the word list and spellotron-vocabularies.lock to reproduce it everywhere.\n",
                entry.description, entry.license, entry.license_url
            )
        );
    }

    #[test]
    fn a_user_install_is_configured_by_its_full_path_in_the_users_file() {
        let (entry, report) = rust_crates_report();
        let mut host = BufferHost::new();

        super::report_install(&mut host, &install_args(true, None), &Utf8PathBuf::from("project"), &entry, &report).expect("memory output");

        assert_eq!(
            host.output(),
            format!(
                "installed rust-crates ({}) at project/vocabularies/rust-crates.words\n  \
                 license: {} <{}>  (spellotron does not redistribute it)\n  \
                 locked:  project/spellotron-vocabularies.lock\n\n\
                 add `word-files = [\"project/vocabularies/rust-crates.words\"]` under `[vocabulary]` in your user spellotron.toml to use it.\n",
                entry.description, entry.license, entry.license_url
            )
        );
    }

    #[test]
    fn an_install_report_nobody_can_read_is_an_error_naming_the_output_stream() {
        let (entry, report) = rust_crates_report();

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
    fn a_user_install_goes_beside_the_users_word_list() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let base = crate::config::user_words_path()
            .expect("tests always have a configuration directory")
            .parent()
            .expect("the user word list is inside the configuration directory")
            .to_owned();

        assert_eq!(
            super::destination(&install_args(true, None), &root).expect("tests always have a configuration directory"),
            (base.join("vocabularies"), base.join(super::LOCK_FILE))
        );
    }

    #[test]
    fn a_project_install_goes_where_it_was_told_relative_to_the_project() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let absolute = root.join("elsewhere");
        let lock = root.join(super::LOCK_FILE);

        for (to, expected) in [
            (None, root.join("vocabularies")),
            (Some(Utf8PathBuf::from("lists")), root.join("lists")),
            (Some(absolute.clone()), absolute),
        ] {
            assert_eq!(
                super::destination(&install_args(false, to), &root).expect("project destinations need no lookup"),
                (expected, lock.clone())
            );
        }
    }

    #[test]
    fn a_path_outside_the_project_is_shown_in_full() {
        let root = Utf8PathBuf::from("project");

        assert_eq!(
            super::relative_to_root(&Utf8PathBuf::from("project/lists/a.words"), &root),
            "lists/a.words"
        );
        assert_eq!(super::relative_to_root(&Utf8PathBuf::from("other/a.words"), &root), "other/a.words");
    }

    #[test]
    fn an_unknown_id_names_the_available_vocabularies() {
        let (_guard, root) = temp();
        let (_host, outcome) = attempt(&["vocab", "install", "unknown", "--directory", root.as_str()]);
        let error = outcome.expect_err("an uncataloged vocabulary is a failure");

        assert!(error.to_string().contains("rust-crates"), "{error}");
    }

    #[test]
    fn offline_install_requires_the_cataloged_file_to_exist() {
        let (_guard, root) = temp();
        let (_host, outcome) = attempt(&["vocab", "install", "rust-crates", "--offline", "--directory", root.as_str()]);

        assert!(outcome.is_err(), "offline must not download a missing list");
    }
}
