// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Command-line interface definitions for `cargo-each`.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser};

/// Cargo sub-command entry point.
///
/// Handles the `cargo each` invocation pattern where cargo passes `each`
/// as the first argument to the `cargo-each` binary. The single-variant
/// enum is the standard clap pattern for cargo subcommands.
#[derive(Parser, Debug)]
#[command(name = "cargo", bin_name = "cargo")]
pub(crate) enum CargoCli {
    /// Run a command over Cargo workspace members or JSON records.
    Each(EachArgs),
}

/// Arguments for the `cargo each` command.
#[derive(Args, Debug, Clone)]
#[command(
    version,
    about = "Run a command over Cargo workspace members or JSON records",
    long_about = "Resolve either a cargo-style package selection (-p/--package, --workspace, --exclude) \
                  with optional Cargo metadata filters, or JSON Lines records, then run a command once per member, \
                  matching Cargo target, whole selected set, or JSON record."
)]
#[expect(clippy::struct_excessive_bools, reason = "each bool is an independent clap CLI flag")]
pub(crate) struct EachArgs {
    // --- selection (mirrors cargo build) ---
    /// Select a workspace member. Repeatable. Accepts a name, a
    /// `name@version` spec, a Unix glob (`tokio-*`), or a source-qualified
    /// Cargo package ID. Input forms may be mixed.
    #[arg(short = 'p', long = "package", value_name = "SPEC")]
    pub(crate) packages: Vec<String>,

    /// Read package specs from a UTF-8 file, one per nonempty line.
    /// Accepts mixed name/version specs and source-qualified package IDs.
    /// Repeatable; specs are unioned with --package.
    #[arg(long = "package-file", value_name = "PATH")]
    pub(crate) package_files: Vec<PathBuf>,

    /// Select every workspace member.
    #[arg(long, visible_alias = "all")]
    pub(crate) workspace: bool,

    /// Exclude a member from the selection (requires --workspace). Repeatable.
    #[arg(long, value_name = "SPEC", requires = "workspace")]
    pub(crate) exclude: Vec<String>,

    /// Explicitly select zero members (a no-op that exits 0).
    #[arg(long)]
    pub(crate) none: bool,

    /// Parse one JSON object per nonempty line and run the command once per
    /// record. Repeatable. JSON mode bypasses Cargo workspace selection.
    #[arg(long = "json-lines", value_name = "JSONL")]
    pub(crate) json_lines: Vec<String>,

    /// Read JSON Lines records from a UTF-8 file. Repeatable and may be
    /// combined with --json-lines; inline values are processed before files.
    #[arg(long = "json-lines-file", value_name = "PATH")]
    pub(crate) json_lines_files: Vec<PathBuf>,

    /// Keep only JSON records matching this Boolean expression. Repeatable;
    /// expressions are AND-combined. Atoms are dotted paths (`executable`)
    /// or typed equality checks (`profile.test=true`).
    #[arg(long = "json-filter", value_name = "EXPR")]
    pub(crate) json_filters: Vec<String>,

    /// Run each JSON-record command from the directory in this dotted string
    /// field.
    #[arg(long = "json-work-dir", value_name = "DOTTED_PATH", conflicts_with = "json_work_dir_parent")]
    pub(crate) json_work_dir: Option<String>,

    /// Run each JSON-record command from the parent directory of the path in
    /// this dotted string field.
    #[arg(long = "json-work-dir-parent", value_name = "DOTTED_PATH", conflicts_with = "json_work_dir")]
    pub(crate) json_work_dir_parent: Option<String>,

    // --- filtering ---
    /// Keep only members matching this Boolean expression. Repeatable;
    /// expressions are AND-combined. Supports `not`, `and`, `or`, and
    /// parentheses over predicates such as `doctest`, `target-kind:<kind>`,
    /// `publishable`, `feature:<name>`, `dep:<name>`, and
    /// `metadata:<key>[=<value>]`.
    #[arg(long = "filter", value_name = "EXPR")]
    pub(crate) filters: Vec<String>,

    // --- execution ---
    /// Run the command exactly once for the whole set (skip when empty)
    /// instead of once per member. Use `{packages}` for name/version selection
    /// flags or `{cargo-specs}` for source-qualified selection flags.
    #[arg(long)]
    pub(crate) once: bool,

    /// Run once for each selected Cargo target of this kind. Repeatable;
    /// kinds are OR-combined. Cannot be combined with --once.
    #[arg(long = "each-target", value_name = "KIND", conflicts_with = "once")]
    pub(crate) each_targets: Vec<String>,

    /// Keep only targets matching this Boolean expression.
    ///
    /// Repeatable; expressions are AND-combined. Supports `not`, `and`, `or`, and
    /// parentheses over `name:<glob>`, `required-feature:<name>`, and
    /// `name-in-metadata:<dotted.key>`.
    #[arg(long = "target-filter", value_name = "EXPR", requires = "each_targets")]
    pub(crate) target_filters: Vec<String>,

    /// Require every selected package to retain at least one target after
    /// target-kind and target-expression filtering.
    #[arg(long, requires = "each_targets")]
    pub(crate) require_target_per_package: bool,

    /// Run each per-package command from that member's crate root (the
    /// directory containing its Cargo.toml) instead of the current directory.
    /// Per-package and per-target modes only; cannot be combined with --once.
    #[arg(long)]
    pub(crate) chdir: bool,

    /// Run all commands even if some fail; exit non-zero if any failed.
    #[arg(long)]
    pub(crate) keep_going: bool,

    /// Run at most N per-package, per-target, or JSON-record commands
    /// concurrently. Use `auto` to detect available parallelism once. Defaults
    /// to 1. Buffered output is redirected to unique temporary files and
    /// emitted in plan order. Only an effective count above 1 disconnects child
    /// standard input for capture.
    #[arg(long, default_value_t = NonZeroUsize::MIN, value_name = "N|auto", value_parser = parse_jobs)]
    pub(crate) jobs: NonZeroUsize,

    /// Terminate each invocation's Windows job or Unix process group after this
    /// duration. Unix descendants can escape by starting a new session. Accepts
    /// a positive integer followed by `ms`, `s`, or `m`.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub(crate) timeout: Option<Duration>,

    /// Print the fully-substituted commands without executing them.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Path to the workspace root Cargo.toml (default: auto-detect).
    #[arg(long, value_name = "PATH")]
    pub(crate) manifest_path: Option<PathBuf>,

    /// The command to run, after `--`. Placeholders are substituted per the
    /// selected mode.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub(crate) command: Vec<String>,
}

fn parse_jobs(value: &str) -> Result<NonZeroUsize, String> {
    parse_jobs_with(value, std::thread::available_parallelism)
}

fn parse_jobs_with(value: &str, available_parallelism: impl FnOnce() -> std::io::Result<NonZeroUsize>) -> Result<NonZeroUsize, String> {
    if value == "auto" {
        available_parallelism().map_err(|error| format!("failed to detect available parallelism for `--jobs auto`: {error}"))
    } else {
        value
            .parse()
            .map_err(|error| format!("expected a positive integer or `auto`: {error}"))
    }
}

fn parse_duration(value: &str) -> Result<Duration, String> {
    enum Unit {
        Milliseconds,
        Seconds,
        Minutes,
    }

    let (digits, unit) = if let Some(digits) = value.strip_suffix("ms") {
        (digits, Unit::Milliseconds)
    } else if let Some(digits) = value.strip_suffix('s') {
        (digits, Unit::Seconds)
    } else if let Some(digits) = value.strip_suffix('m') {
        (digits, Unit::Minutes)
    } else {
        return Err("expected a positive integer followed by `ms`, `s`, or `m`".to_owned());
    };
    if digits.is_empty() {
        return Err("expected a positive integer followed by `ms`, `s`, or `m`".to_owned());
    }
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("expected a positive integer followed by `ms`, `s`, or `m`".to_owned());
    }
    let amount = digits.parse::<u64>().map_err(|error| format!("duration is too large: {error}"))?;
    if amount == 0 {
        return Err("duration must be greater than zero".to_owned());
    }
    match unit {
        Unit::Milliseconds => Ok(Duration::from_millis(amount)),
        Unit::Seconds => Ok(Duration::from_secs(amount)),
        Unit::Minutes => amount
            .checked_mul(60)
            .map(Duration::from_secs)
            .ok_or_else(|| "duration is too large".to_owned()),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use clap::CommandFactory;
    use clap::error::ErrorKind;

    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "native Clap argument/conflict policy")]
    fn cli_definition_is_well_formed() {
        CargoCli::command().debug_assert();
    }

    #[test]
    #[cfg_attr(miri, ignore = "native Clap argument/conflict policy")]
    fn jobs_default_is_one() {
        let CargoCli::Each(args) =
            CargoCli::try_parse_from(["cargo", "each", "--", "echo"]).expect("documented minimal invocation must parse");
        assert_eq!(args.jobs, NonZeroUsize::MIN);
    }

    #[test]
    #[cfg_attr(miri, ignore = "native Clap argument/conflict policy")]
    fn exclude_filter_is_not_a_cli_option() {
        let error = CargoCli::try_parse_from(["cargo", "each", "--exclude-filter", "bin", "--", "echo"])
            .expect_err("the redundant exclusion-specific option must stay removed");
        assert_eq!(error.kind(), ErrorKind::UnknownArgument);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native removed-option matrix exercises Clap diagnostics; argument and target-filter parsing remain interpreted"
    )]
    fn target_filter_exclusion_and_legacy_options_are_not_cli_options() {
        for option in ["--exclude-target-filter", "--target-required-feature"] {
            let error = CargoCli::try_parse_from(["cargo", "each", "--each-target", "test", option, "loom", "--", "echo"])
                .expect_err("target filtering has one Boolean-expression option");
            assert_eq!(error.kind(), ErrorKind::UnknownArgument);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "native Clap argument/conflict policy")]
    fn target_requirement_requires_target_mode() {
        let error = CargoCli::try_parse_from(["cargo", "each", "--require-target-per-package", "--", "echo"])
            .expect_err("the per-package target invariant only applies in target mode");
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        assert_eq!(
            error.to_string(),
            "error: the following required arguments were not provided:\n  --each-target <KIND>\n\nUsage: cargo each --each-target <KIND> --require-target-per-package -- <COMMAND>...\n\nFor more information, try '--help'.\n"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native Clap argument/conflict policy")]
    fn target_filter_requires_target_mode() {
        let error = CargoCli::try_parse_from(["cargo", "each", "--target-filter", "name:unit", "--", "echo"])
            .expect_err("target filtering requires per-target mode");
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        assert_eq!(
            error.to_string(),
            "error: the following required arguments were not provided:\n  --each-target <KIND>\n\nUsage: cargo each --each-target <KIND> --target-filter <EXPR> -- <COMMAND>...\n\nFor more information, try '--help'.\n"
        );
    }

    #[test]
    fn parses_positive_and_auto_jobs() {
        assert_eq!(
            parse_jobs_with("7", || panic!("numeric jobs must not detect parallelism")),
            Ok(NonZeroUsize::new(7).expect("literal seven is nonzero"))
        );

        let mut detections = 0;
        let jobs = parse_jobs_with("auto", || {
            detections += 1;
            Ok(NonZeroUsize::new(8).expect("literal eight is nonzero"))
        });
        assert_eq!(jobs, Ok(NonZeroUsize::new(8).expect("literal eight is nonzero")));
        assert_eq!(detections, 1);
    }

    #[test]
    fn rejects_invalid_jobs() {
        for value in ["0", "-1", "bogus", "AUTO"] {
            assert!(parse_jobs(value).is_err(), "{value}");
        }
    }

    #[test]
    fn reports_auto_jobs_detection_failure() {
        let error = parse_jobs_with("auto", || Err(std::io::Error::other("parallelism unavailable")))
            .expect_err("detection failure must not fall back");
        assert_eq!(
            error,
            "failed to detect available parallelism for `--jobs auto`: parallelism unavailable"
        );
    }

    #[test]
    fn parses_documented_durations() {
        assert_eq!(parse_duration("250ms"), Ok(Duration::from_millis(250)));
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("2m"), Ok(Duration::from_mins(2)));
    }

    #[test]
    fn rejects_zero_malformed_and_overflowing_durations() {
        let parse_overflow = format!("{}s", u128::from(u64::MAX) + 1);
        let multiplication_overflow = format!("{}m", u64::MAX);
        for (value, expected) in [
            ("0s", "duration must be greater than zero"),
            ("1", "expected a positive integer followed by `ms`, `s`, or `m`"),
            ("1h", "expected a positive integer followed by `ms`, `s`, or `m`"),
            ("-1s", "expected a positive integer followed by `ms`, `s`, or `m`"),
            ("1.5s", "expected a positive integer followed by `ms`, `s`, or `m`"),
            ("ms", "expected a positive integer followed by `ms`, `s`, or `m`"),
            (&parse_overflow, "duration is too large: number too large to fit in target type"),
            (&multiplication_overflow, "duration is too large"),
        ] {
            assert_eq!(parse_duration(value).expect_err(value), expected, "{value}");
        }
    }

    #[test]
    fn malformed_duration_uses_the_grammar_diagnostic() {
        let expected = Err("expected a positive integer followed by `ms`, `s`, or `m`".to_owned());
        assert_eq!(parse_duration("ms"), expected);
        assert_eq!(parse_duration("1.5s"), expected);
    }
}
