// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![doc = include_str!("../docs/cli.md")]

mod publish_github_release;
mod release_candidates;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cargo_ark::release_dependencies::{Candidates, CargoInvoker, check};
use clap::{Parser, Subcommand};
use ohno::AppError;

#[derive(Parser)]
#[command(name = "cargo ark", version, about)]
struct Cli {
    #[command(subcommand)]
    command: ArkCommand,
}

#[derive(Subcommand)]
enum ArkCommand {
    /// Generate release notes from Git history and publish a GitHub release.
    PublishGithubRelease(publish_github_release::Args),
    /// Discover new and version-bumped publishable packages against a Git baseline.
    ReleaseCandidates(release_candidates::Args),
    /// Validate release candidates by testing their packaged archives.
    ReleaseDependencies {
        /// Read the release candidate JSON array from this file.
        #[arg(long, value_name = "FILE")]
        candidates: PathBuf,
        /// Cargo registry to package for and patch during archive tests.
        #[arg(long, value_name = "NAME")]
        registry: String,
        /// Existing scratch parent (defaults to the CI runner's temp directory, then system temp).
        #[arg(long, value_name = "DIR")]
        temp_dir: Option<PathBuf>,
    },
}

#[derive(Debug)]
enum CliError {
    Arguments(clap::Error),
    Publish(AppError),
    Discovery(AppError),
    Validation(Box<dyn std::error::Error>),
}

fn run_cli(
    mut args: Vec<OsString>,
    read: impl FnOnce(&Path) -> io::Result<String>,
    workspace_root: impl FnOnce() -> io::Result<PathBuf>,
    validate: impl FnOnce(Candidates, &str, CargoInvoker) -> Result<(), Box<dyn std::error::Error>>,
    publish: impl FnOnce(&publish_github_release::Args) -> Result<(), AppError>,
    discover: impl FnOnce(&release_candidates::Args) -> Result<(), AppError>,
) -> Result<(), CliError> {
    if args.get(1).is_some_and(|arg| arg == "ark") {
        // #[gamma::skip(literal.int_decrement, reason = "Clap discards argv[0] and has an explicit command name; leaving ark rather than the binary path in argv[0] is equivalent.")]
        args.remove(1);
    }
    match Cli::try_parse_from(args).map_err(CliError::Arguments)?.command {
        ArkCommand::PublishGithubRelease(args) => publish(&args).map_err(CliError::Publish),
        ArkCommand::ReleaseCandidates(args) => discover(&args).map_err(CliError::Discovery),
        ArkCommand::ReleaseDependencies {
            candidates,
            registry,
            temp_dir,
        } => check_release_dependencies(&candidates, read, |candidates| {
            let cargo = CargoInvoker::new(
                &workspace_root()?,
                BTreeMap::new(),
                scratch_parent(temp_dir, std::env::var_os).as_deref(),
            )?;
            validate(candidates, &registry, cargo)
        })
        .map_err(CliError::Validation),
    }
}

fn scratch_parent(explicit: Option<PathBuf>, env: impl Fn(&'static str) -> Option<OsString>) -> Option<PathBuf> {
    if explicit.is_some() {
        return explicit;
    }
    ["RUNNER_TEMP", "AGENT_TEMPDIRECTORY"]
        .into_iter()
        .find_map(|key| env(key).filter(|dir| !dir.is_empty()).map(PathBuf::from))
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn main() -> ExitCode {
    match run_cli(
        std::env::args_os().collect(),
        |path| std::fs::read_to_string(path),
        std::env::current_dir,
        check,
        publish_github_release::run,
        release_candidates::run,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Arguments(error)) => error.exit(),
        Err(CliError::Publish(error)) => {
            eprintln!("cargo ark publish-github-release: {error}");
            ExitCode::FAILURE
        }
        Err(CliError::Discovery(error)) => {
            eprintln!("cargo ark release-candidates: {error}");
            ExitCode::FAILURE
        }
        Err(CliError::Validation(error)) => {
            eprintln!("cargo ark release-dependencies: {error}");
            ExitCode::FAILURE
        }
    }
}

fn check_release_dependencies(
    path: &Path,
    read: impl FnOnce(&Path) -> io::Result<String>,
    validate: impl FnOnce(Candidates) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let report = read(path).map_err(|error| format!("Reading candidate report {}: {error}", path.display()))?;
    let candidates = Candidates::from_report(&report).map_err(|error| format!("Invalid candidate report {}: {error}", path.display()))?;
    if candidates.is_empty() {
        println!("cargo ark release-dependencies: no release candidates");
        return Ok(());
    }

    validate(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_temp_precedes_agent_temp_and_empty_values_are_absent() {
        for (runner, agent, expected) in [
            (Some("runner"), Some("agent"), Some("runner")),
            (Some(""), Some("agent"), Some("agent")),
            (None, Some(""), None),
        ] {
            let selected = scratch_parent(None, |key| match key {
                "RUNNER_TEMP" => runner.map(OsString::from),
                "AGENT_TEMPDIRECTORY" => agent.map(OsString::from),
                other => panic!("unexpected scratch variable {other}"),
            });
            assert_eq!(selected.as_deref(), expected.map(Path::new));
        }
        assert_eq!(
            scratch_parent(Some("explicit".into()), |_| panic!("explicit parent wins")),
            Some("explicit".into())
        );
    }

    #[test]
    fn both_cli_spellings_dispatch_github_publishing() {
        for prefix in [&["cargo-ark"][..], &["cargo-ark", "ark"]] {
            let mut args: Vec<_> = prefix.iter().map(OsString::from).collect();
            args.extend(["publish-github-release", "sample-v1.2.3", "--repo", "owner/name", "--dry-run"].map(OsString::from));
            let mut called = false;
            run_cli(
                args,
                |_| panic!("publishing read a candidate report"),
                || panic!("publishing attempted validation workspace setup"),
                |_, _, _| panic!("publishing attempted dependency validation"),
                |args| {
                    assert_eq!(args.tag, "sample-v1.2.3");
                    assert_eq!(args.repo.as_deref(), Some("owner/name"));
                    assert!(args.dry_run);
                    called = true;
                    Ok(())
                },
                unexpected_discovery,
            )
            .unwrap();
            assert!(called);
        }
    }

    fn unexpected_publish(_: &publish_github_release::Args) -> Result<(), AppError> {
        panic!("unexpected GitHub publishing");
    }

    fn unexpected_discovery(_: &release_candidates::Args) -> Result<(), AppError> {
        panic!("unexpected candidate discovery");
    }

    #[test]
    fn both_cli_spellings_dispatch_discovery_without_reading_a_report_file() {
        for prefix in [&["cargo-ark"][..], &["cargo-ark", "ark"]] {
            let mut args: Vec<_> = prefix.iter().map(OsString::from).collect();
            args.extend(["release-candidates", "--base", "HEAD^", "--output", "report.json"].map(OsString::from));
            let error = run_cli(
                args,
                |_| panic!("discovery attempted to read a candidate report"),
                || panic!("discovery attempted validation workspace setup"),
                |_, _, _| panic!("discovery attempted validation"),
                unexpected_publish,
                |args| {
                    assert_eq!(args.base.as_deref(), Some("HEAD^"));
                    assert_eq!(args.output.as_deref(), Some(Path::new("report.json")));
                    Err(ohno::app_err!("scripted discovery failure"))
                },
            )
            .unwrap_err();
            assert!(matches!(error, CliError::Discovery(error) if error.to_string().contains("scripted discovery failure")));
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses the host filesystem")]
    fn both_cli_spellings_pass_candidates_and_registry_to_validation() {
        let scratch_parent = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir_in(scratch_parent.path()).unwrap();
        for prefix in [&["cargo-ark"][..], &["cargo-ark", "ark"]] {
            let mut args: Vec<_> = prefix.iter().map(OsString::from).collect();
            args.extend(
                [
                    "release-dependencies",
                    "--candidates",
                    "my report.json",
                    "--registry",
                    "Common",
                    "--temp-dir",
                ]
                .map(OsString::from),
            );
            args.push(scratch_parent.path().as_os_str().to_owned());
            let error = run_cli(
                args,
                |path| {
                    assert_eq!(path, Path::new("my report.json"));
                    Ok(REPORT.to_owned())
                },
                || Ok(workspace.path().to_path_buf()),
                |candidates, registry, _cargo| {
                    assert!(!candidates.is_empty());
                    assert_eq!(registry, "Common");
                    Err("scripted validation failure".into())
                },
                unexpected_publish,
                unexpected_discovery,
            )
            .unwrap_err();
            assert!(matches!(error, CliError::Validation(error) if error.to_string() == "scripted validation failure"));
        }
    }

    #[test]
    fn rejects_a_second_cargo_subcommand_token() {
        let args = ["cargo-ark", "ark", "ark", "release-dependencies"].map(OsString::from);
        assert!(matches!(
            run_cli(
                args.into(),
                |_| panic!("invalid arguments attempted report input"),
                || panic!("invalid arguments attempted workspace setup"),
                |_, _, _| panic!("invalid arguments attempted validation"),
                unexpected_publish,
                unexpected_discovery,
            ),
            Err(CliError::Arguments(error)) if error.kind() == clap::error::ErrorKind::InvalidSubcommand
        ));
    }

    const REPORT: &str = r#"[{"name":"peer","new_version":"1.0.0"}]"#;

    fn release_args() -> Vec<OsString> {
        [
            "cargo-ark",
            "release-dependencies",
            "--candidates",
            "report.json",
            "--registry",
            "unconfigured-test-registry",
        ]
        .map(OsString::from)
        .into()
    }

    #[test]
    fn validation_requires_a_report_path() {
        let Err(error) = Cli::try_parse_from(["cargo-ark", "release-dependencies", "--registry", "crates-io"]) else {
            panic!("missing --candidates was accepted");
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        assert!(error.to_string().contains("--candidates"));
    }

    #[test]
    fn validation_requires_a_registry() {
        use clap::error::{ContextKind, ContextValue, ErrorKind};

        let Err(error) = Cli::try_parse_from(["cargo-ark", "release-dependencies", "--candidates", "report.json"]) else {
            panic!("missing --registry was accepted");
        };
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        assert!(matches!(
            error.get(ContextKind::InvalidArg),
            Some(ContextValue::Strings(args)) if args == &["--registry <NAME>"]
        ));
    }

    #[test]
    fn skips_validation_for_an_empty_report() {
        run_cli(
            release_args(),
            |_| Ok("[]".to_owned()),
            || panic!("an empty report attempted workspace setup"),
            |_, _, _| panic!("an empty report attempted validation"),
            unexpected_publish,
            unexpected_discovery,
        )
        .unwrap();
    }

    #[test]
    fn reports_the_unreadable_input_path() {
        let error = check_release_dependencies(
            Path::new("missing.json"),
            |_| Err(io::Error::other("read failed")),
            |_| panic!("an unreadable report attempted validation"),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Reading candidate report missing.json: read failed");
    }

    #[test]
    fn rejects_an_invalid_report_before_validation() {
        let error = check_release_dependencies(
            Path::new("bad.json"),
            |_| Ok(r#"[{"name":"peer"}]"#.to_owned()),
            |_| panic!("an invalid report attempted validation"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid candidate report bad.json: candidate is missing its version"
        );
    }

    #[test]
    fn returns_the_workspace_lookup_error() {
        let error = run_cli(
            release_args(),
            |_| Ok(REPORT.to_owned()),
            || Err(io::Error::new(io::ErrorKind::NotFound, "workspace directory disappeared")),
            |_, _, _| panic!("a failed workspace lookup attempted validation"),
            unexpected_publish,
            unexpected_discovery,
        )
        .unwrap_err();
        assert!(matches!(error, CliError::Validation(error) if error.to_string() == "workspace directory disappeared"));
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses the host filesystem")]
    fn returns_the_cargo_setup_error() {
        let workspace = tempfile::tempdir().unwrap();
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let mut args = release_args();
        args.extend([OsString::from("--temp-dir"), file.as_os_str().to_owned()]);
        let error = run_cli(
            args,
            |_| Ok(REPORT.to_owned()),
            || Ok(workspace.path().to_path_buf()),
            |_, _, _| panic!("a failed Cargo setup attempted validation"),
            unexpected_publish,
            unexpected_discovery,
        )
        .unwrap_err();
        let context = format!("preparing release scratch directory in {}: ", file.display());
        assert!(matches!(error, CliError::Validation(error) if error.to_string().starts_with(&context)));
    }
}
