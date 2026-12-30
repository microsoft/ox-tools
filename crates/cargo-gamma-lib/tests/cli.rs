// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(not(miri))]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

//! End-to-end tests of the command-line surface, driven through a fake host.

use std::collections::BTreeSet;
use std::fs;
use std::process::{Command, Stdio};

use camino::Utf8PathBuf;
use cargo_gamma_lib::internals::discover::shard_of;
use cargo_gamma_lib::testing::{Sink, gamma_base, private_system_tempdir, run, write_fixture, write_project};
use tempfile::TempDir;

/// Exit code for a run in which every gate passed.
const EXIT_OK: i32 = 0;

/// Exit code for a usage error.
const EXIT_USAGE: i32 = 1;

/// Builds a throwaway single-package workspace containing `source` as its library.
fn workspace(source: &str) -> TempDir {
    let dir = private_system_tempdir("gamma-cli-");
    write_project(dir.path(), &[("src/lib.rs", source)]);

    dir
}

/// Creates a registry-free stand-in for the runtime dependency before cargo-gamma redirects it.
///
/// The stub deliberately omits `gamma_rt::embedded`: the fixture only compiles after the
/// dependency is redirected to cargo-gamma's real vendored runtime with `embedding` preserved.
fn runtime_stub(root: &std::path::Path) {
    let runtime = root.join("runtime-stub");

    write_fixture(
        &runtime,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"cargo-gamma-rt\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
                 [features]\nembedding = []\n",
            ),
            ("src/lib.rs", ""),
        ],
    );
}

fn scratch_base(dir: &TempDir) -> Utf8PathBuf {
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("path is not UTF-8");

    gamma_base(&root)
}

/// Reproduces the cache-owner marker validated by `exec::workspace`.
///
/// Production stores the canonical workspace root, so the fixture must use the same path form and
/// marker name for seeded caches to be accepted as belonging to this workspace.
fn mark_cache_owner(dir: &TempDir, base: &Utf8PathBuf) {
    let owner = fs::canonicalize(dir.path()).expect("the workspace path can be resolved");
    let owner = Utf8PathBuf::from_path_buf(owner).expect("the resolved workspace path is UTF-8");

    fs::write(base.join(".cargo-gamma-owner"), owner.as_str()).expect("could not write the cache owner");
}

/// Runs the tool against a directory and returns the exit code and captured host.
fn invoke(dir: &TempDir, args: &[&str]) -> (i32, Sink) {
    let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("path is not UTF-8");

    invoke_at(&path, args)
}

fn invoke_at(path: &Utf8PathBuf, args: &[&str]) -> (i32, Sink) {
    let mut command = vec!["cargo-gamma".to_owned(), "gamma".to_owned()];

    command.extend(args.iter().map(|arg| (*arg).to_owned()));

    // `explain` reads only the registry, so it takes no directory.
    if args.first() != Some(&"explain") {
        command.push("--dir".to_owned());
        command.push(path.to_string());
    }

    let mut host = Sink::default();
    let code = run(&mut host, command);

    (code, host)
}

const SUBJECT: &str = "
/// Returns whether the value is in range.
pub fn in_range(value: i32, limit: i32) -> bool {
    value < limit
}

/// Adds a margin.
pub fn with_margin(value: i32) -> i32 {
    value + 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_work() {
        assert!(in_range(1, 2));
    }
}
";

#[test]
fn listing_mutants_reports_the_expected_operators() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["list", "mutants"]);
    let output = host.out();

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(output.contains("relational.lt_to_le"), "{output}");
    assert!(output.contains("arith.add_to_sub"), "{output}");
}

#[test]
fn configured_trait_implementation_exclusions_suppress_their_mutants() {
    let dir = workspace(
        "struct Subject(i32);

         impl core::fmt::Debug for Subject {
             fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                 let value = self.0 + 1;
                 write!(formatter, \"{value}\")
             }
         }

         impl core::fmt::Display for Subject {
             fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                 let value = self.0 - 1;
                 write!(formatter, \"{value}\")
             }
         }

         pub fn outside(value: i32) -> i32 { value * 2 }
        ",
    );
    fs::write(dir.path().join("gamma.toml"), "exclude-trait-impls = [\"Debug\", \"Display\"]\n").expect("could not write gamma.toml");

    let (unfiltered_code, unfiltered_host) = invoke(&dir, &["list", "mutants", "--no-config"]);
    let (filtered_code, filtered_host) = invoke(&dir, &["list", "mutants"]);
    let unfiltered = unfiltered_host.out();
    let filtered = filtered_host.out();

    assert_eq!(unfiltered_code, EXIT_OK, "{}", unfiltered_host.err());
    assert_eq!(filtered_code, EXIT_OK, "{}", filtered_host.err());
    assert!(unfiltered.contains("self.0 + 1"), "{unfiltered}");
    assert!(unfiltered.contains("self.0 - 1"), "{unfiltered}");
    assert!(!unfiltered.contains("[suppressed: config]"), "{unfiltered}");
    assert!(
        filtered
            .lines()
            .any(|line| line.contains("self.0 + 1") && line.contains("[suppressed: config]")),
        "{filtered}"
    );
    assert!(
        filtered
            .lines()
            .any(|line| line.contains("self.0 - 1") && line.contains("[suppressed: config]")),
        "{filtered}"
    );
    assert!(
        filtered
            .lines()
            .any(|line| line.contains("value * 2") && !line.contains("[suppressed:")),
        "{filtered}"
    );
}

#[test]
fn an_unmatched_mutant_exclusion_is_a_usage_error() {
    let dir = workspace("pub fn outside(value: i32) -> i32 { value * 2 }");
    fs::write(dir.path().join("gamma.toml"), "exclude-trait-impls = [\"Debgu\"]\n").expect("could not write gamma.toml");

    let (code, host) = invoke(&dir, &["list", "mutants"]);
    let error = host.err();

    assert_eq!(code, EXIT_USAGE, "{}", host.out());
    assert!(error.contains("matched no trait implementations"), "{error}");
    assert!(error.contains("Debgu"), "{error}");
}

#[test]
fn listing_mutants_reports_the_file_line_and_column() {
    let dir = workspace(SUBJECT);
    let (_, host) = invoke(&dir, &["list", "mutants"]);
    let output = host.out();

    assert!(output.contains("src/lib.rs:4:5"), "{output}");
}

#[test]
fn test_modules_are_not_mutated() {
    let dir = workspace(SUBJECT);
    let (_, host) = invoke(&dir, &["list", "mutants"]);
    let output = host.out();

    assert!(!output.contains("ranges_work"), "{output}");
    assert!(!output.contains("literal.int_to_zero]") || !output.contains("assert"), "{output}");
}

#[test]
fn doc_comments_are_not_reported_as_string_literals() {
    let dir = workspace(SUBJECT);
    let (_, host) = invoke(&dir, &["list", "mutants"]);
    let output = host.out();

    assert!(!output.contains("Returns whether the value is in range"), "{output}");
}

#[test]
fn selecting_one_operator_excludes_the_others() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["list", "mutants", "--mutators", "relational"]);
    let output = host.out();

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(output.contains("relational."), "{output}");
    assert!(!output.contains("arith."), "{output}");
}

#[test]
fn a_negated_selector_carves_out_of_a_family() {
    let dir = workspace(SUBJECT);
    let (_, host) = invoke(&dir, &["list", "mutants", "--mutators", "relational,!relational.lt_to_le"]);
    let output = host.out();

    assert!(output.contains("relational.lt_to_gt"), "{output}");
    assert!(!output.contains("relational.lt_to_le"), "{output}");
}

#[test]
fn an_unknown_selector_is_a_usage_error() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["list", "mutants", "--mutators", "relationl"]);

    assert_eq!(code, EXIT_USAGE, "{}", host.out());
    assert!(host.err().contains("did you mean `relational`"), "{}", host.err());
}

#[test]
fn an_out_of_range_shard_is_a_usage_error() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["list", "mutants", "--shard-count", "2", "--shard-index", "5"]);

    assert_eq!(code, EXIT_USAGE, "{}", host.out());
    assert!(host.err().contains("out of range"), "{}", host.err());
}

#[test]
fn shards_partition_the_mutants_exactly() {
    let dir = workspace(SUBJECT);
    let (_, whole) = invoke(&dir, &["list", "mutants"]);
    let total = whole.out().lines().count();

    let parts: usize = (0..3)
        .map(|index| {
            let (code, host) = invoke(
                &dir,
                &["list", "mutants", "--shard-count", "3", "--shard-index", &index.to_string()],
            );

            assert_eq!(code, EXIT_OK, "{}", host.err());
            host.out().lines().count()
        })
        .sum();

    assert_eq!(parts, total, "sharding lost or duplicated mutants");
}

#[test]
fn shard_membership_is_deterministic() {
    let dir = workspace(SUBJECT);
    let (_, first) = invoke(&dir, &["list", "mutants", "--shard-count", "3", "--shard-index", "1"]);
    let (_, second) = invoke(&dir, &["list", "mutants", "--shard-count", "3", "--shard-index", "1"]);

    assert_eq!(first.out(), second.out());
}

#[test]
fn file_filters_narrow_the_scan() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["list", "mutants", "--file", "**/lib.rs"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(!host.out().trim().is_empty(), "{}", host.out());
}

#[test]
fn a_file_pattern_matching_nothing_is_a_usage_error() {
    // Silently reporting no mutants and exiting zero reads in CI exactly like a clean run, so a
    // typo in a checked-in pattern could hide a whole crate from mutation testing indefinitely.
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["list", "mutants", "--file", "nothing_matches.rs"]);

    assert_eq!(code, EXIT_USAGE, "{}", host.err());
    assert!(host.err().contains("no source file matches"), "{}", host.err());
}

#[test]
fn excluded_files_are_not_scanned() {
    let dir = workspace(SUBJECT);
    let (_, host) = invoke(&dir, &["list", "mutants", "--exclude-file", "lib.rs"]);

    assert!(host.out().trim().is_empty(), "{}", host.out());
}

#[test]
fn json_output_is_valid_json() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["list", "mutants", "--json"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let parsed: serde_json::Value = serde_json::from_str(&host.out()).expect("output was not valid JSON");

    assert!(parsed.as_array().is_some_and(|items| !items.is_empty()));
}

#[test]
fn json_mutants_carry_a_stable_id() {
    let dir = workspace(SUBJECT);
    let (_, first) = invoke(&dir, &["list", "mutants", "--json"]);
    let (_, second) = invoke(&dir, &["list", "mutants", "--json"]);

    let left: serde_json::Value = serde_json::from_str(&first.out()).expect("not JSON");
    let right: serde_json::Value = serde_json::from_str(&second.out()).expect("not JSON");

    let ids = |value: &serde_json::Value| -> Vec<String> {
        value
            .as_array()
            .expect("not an array")
            .iter()
            .map(|item| item["id"].as_str().expect("no id").to_owned())
            .collect()
    };

    let identifiers = ids(&left);

    assert_ne!(identifiers, [] as [std::string::String; 0]);
    assert_eq!(identifiers, ids(&right));
}

#[test]
fn explicit_mutant_help_explains_the_suppression_restriction() {
    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "gamma", "run", "--help"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    let help = host.out();
    let option = help.split("--mutant").nth(1).expect("run help documents --mutant");
    let option = option.split("\n      --").next().expect("the option has help text");
    let option = option.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(option.contains("Suppressed mutants cannot be requested"), "{option}");
}

#[test]
fn listing_files_reports_the_library() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["list", "files"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.out().contains("src/lib.rs"), "{}", host.out());
}

#[test]
fn listing_ops_marks_the_enabled_set() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["list", "mutators"]);
    let output = host.out();

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(output.contains("relational.lt_to_le"), "{output}");
    assert!(output.contains("* = enabled by the current selection"), "{output}");
}

#[test]
fn a_run_reports_what_it_found() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["run", "--dry-run"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.out().contains("mutants in"), "{}", host.out());
}

#[test]
fn removed_test_execution_option_is_rejected() {
    let path = Utf8PathBuf::from("parser-only-workspace");
    let (code, host) = invoke_at(&path, &["run", "--dry-run", "--optimize-test-execution"]);

    assert_eq!(code, EXIT_USAGE, "{}", host.err());
    assert!(host.err().contains("unexpected argument"), "{}", host.err());
}

#[test]
fn removed_experimental_sweep_option_is_rejected_and_absent_from_help() {
    let path = Utf8PathBuf::from("parser-only-workspace");
    let (code, host) = invoke_at(&path, &["run", "--dry-run", "--experimental-staged-sweep"]);
    assert_eq!(code, EXIT_USAGE, "{}", host.err());
    assert!(host.err().contains("unexpected argument"), "{}", host.err());

    let (code, host) = invoke_at(&path, &["run", "--help"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(!host.out().contains("experimental-staged-sweep"), "{}", host.out());
}

#[test]
fn a_default_measured_run_reports_its_active_phases() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["run", "--jobs", "1"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let diagnostics =
        fs::read_to_string(dir.path().join("target/cargo-gamma/gamma-diagnostics.json")).expect("the measured run writes diagnostics");
    let diagnostics: serde_json::Value = serde_json::from_str(&diagnostics).expect("diagnostics are JSON");
    let phases = &diagnostics["phases"];

    let mut names: Vec<_> = phases
        .as_object()
        .expect("phases are an object")
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["baseline", "copy", "preflight", "sweep"], "{diagnostics}");
}

#[test]
fn clean_deletes_only_the_current_workspaces_cached_data() {
    let dir = workspace(SUBJECT);
    let base = scratch_base(&dir);
    let report = dir.path().join("target/cargo-gamma/gamma-report.json");

    fs::create_dir_all(&base).expect("cache");
    mark_cache_owner(&dir, &base);
    fs::create_dir(base.join("workspace")).expect("cached workspace");
    fs::write(base.join("last-gamma-run.json"), "{}").expect("run record");
    fs::create_dir_all(report.parent().expect("report parent")).expect("report directory");
    fs::write(&report, "{}").expect("published report");

    let (code, host) = invoke(&dir, &["clean"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.err().contains("Cleaned"), "{}", host.err());
    assert!(!base.join("workspace").exists());
    assert!(!base.join("last-gamma-run.json").exists());
    assert!(report.exists(), "published reports must survive cache cleaning");
}

#[test]
fn a_measured_run_journals_every_testing_verdict_in_the_cache_directory() {
    let dir = workspace(SUBJECT);
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("path is not UTF-8");
    let production = cargo_gamma_lib::testing::production_gamma_base(&root);

    assert!(
        !production.exists(),
        "the fixture started with a production-cache entry at `{production}`"
    );

    let (code, host) = invoke(&dir, &["run", "--whole-test-binaries", "--jobs", "1"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let base = scratch_base(&dir);
    let path = base.join("gamma-progress.log");
    let text = fs::read_to_string(&path).unwrap_or_else(|cause| panic!("could not read `{path}`: {cause}"));

    assert!(base.starts_with(&root), "the test cache escaped its workspace: `{base}`");
    assert!(base.join(".cargo-gamma-owner").exists(), "the private cache was not claimed");
    assert!(
        !production.exists(),
        "the run wrote into the user's production cache at `{production}`"
    );
    assert!(text.contains("killed"), "{text}");
    assert!(text.contains("SURVIVED"), "{text}");
    assert!(!text.contains('\x1b'), "the log contains terminal escapes: {text:?}");
}

#[test]
fn cache_and_artifact_directories_are_independent() {
    let dir = workspace(SUBJECT);
    let cache = dir.path().join(".gamma-cache");
    let artifacts = dir.path().join("published");
    let (code, host) = invoke(
        &dir,
        &[
            "run",
            "--whole-test-binaries",
            "--jobs",
            "1",
            "--cache-dir",
            cache.to_str().expect("UTF-8 cache path"),
            "--artifact-dir",
            artifacts.to_str().expect("UTF-8 artifact path"),
        ],
    );

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(cache.join("last-gamma-run.json").exists(), "cache state was not redirected");
    assert!(cache.join("gamma-progress.log").exists(), "progress journal was not redirected");

    for name in [
        "gamma-report.json",
        "gamma-report.html",
        "gamma-report.sarif",
        "gamma-perf-advice.md",
        "gamma-diagnostics.json",
    ] {
        assert!(artifacts.join(name).exists(), "missing `{name}`");
        assert!(!cache.join(name).exists(), "`{name}` leaked into the cache");
    }
}

#[test]
fn a_run_with_no_subcommand_behaves_like_run() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["--dry-run"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.out().contains("mutants in"), "{}", host.out());
}

#[test]
fn results_go_to_stdout_and_progress_goes_to_stderr() {
    // A user piping `list` into another program must not receive progress chatter in the pipe.
    let dir = workspace(SUBJECT);
    let (_, host) = invoke(&dir, &["list", "mutants"]);

    assert_ne!(host.out(), "");
    assert!(!host.out().contains("Scanning"), "{}", host.out());
}

#[test]
fn a_terminal_host_is_colorized() {
    let dir = workspace(SUBJECT);
    let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("path is not UTF-8");
    let mut host = Sink::default().terminal(100);

    let code = run(
        &mut host,
        [
            "cargo-gamma",
            "gamma",
            "run",
            "--dry-run",
            "--color",
            "always",
            "--dir",
            path.as_str(),
        ],
    );

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.out().contains('\x1b'), "{:?}", host.out());
}

#[test]
fn a_piped_host_is_not_colorized() {
    let dir = workspace(SUBJECT);
    let (_, host) = invoke(&dir, &["run", "--dry-run"]);

    assert!(!host.out().contains('\x1b'), "{:?}", host.out());
}

#[test]
fn explaining_a_mutator_describes_how_to_suppress_it() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["explain", "relational.lt_to_le"]);
    let output = host.out();

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(output.contains("replace < with <="), "{output}");
    assert!(output.contains("// #[gamma::skip(relational.lt_to_le)]"), "{output}");
}

#[test]
fn explaining_an_unknown_subject_is_a_usage_error() {
    let dir = workspace(SUBJECT);
    let (code, _) = invoke(&dir, &["explain", "not_a_mutator"]);

    assert_eq!(code, EXIT_USAGE);
}

#[test]
fn help_goes_to_stdout_and_exits_zero() {
    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "gamma", "--help"]);

    assert_eq!(code, EXIT_OK);
    assert!(host.out().contains("mutation testing"), "{}", host.out());
    assert!(host.err().is_empty(), "{}", host.err());
}

#[test]
fn list_help_shows_modes_instead_of_unrelated_run_options() {
    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "gamma", "list", "--help"]);
    let help = host.out();

    assert_eq!(code, EXIT_OK, "{}", host.err());
    for mode in ["mutants", "files", "mutators", "presets"] {
        assert!(help.contains(mode), "{help}");
    }
    for irrelevant in ["--jobs", "--min-score", "--test-timeout-multiplier", "--artifact-dir"] {
        assert!(!help.contains(irrelevant), "{irrelevant} leaked into list help:\n{help}");
    }
}

#[test]
fn list_mode_help_contains_only_options_for_that_mode() {
    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "gamma", "list", "mutators", "--help"]);
    let help = host.out();

    assert_eq!(code, EXIT_OK, "{}", host.err());
    for relevant in ["--dir", "--mutators", "--config", "--json"] {
        assert!(help.contains(relevant), "{relevant} missing from list mutators help:\n{help}");
    }
    for irrelevant in ["--file", "--package", "--shard-count", "--json-report", "--jobs"] {
        assert!(!help.contains(irrelevant), "{irrelevant} leaked into list mutators help:\n{help}");
    }
}

#[test]
fn suppress_help_contains_no_run_or_selection_options() {
    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "gamma", "suppress", "--help"]);
    let help = host.out();

    assert_eq!(code, EXIT_OK, "{}", host.err());
    for relevant in ["--dir", "--cache-dir", "--apply", "--eligible", "--allow-dirty"] {
        assert!(help.contains(relevant), "{relevant} missing from suppress help:\n{help}");
    }
    for irrelevant in ["--file", "--package", "--jobs", "--dry-run", "--test-timeout-multiplier"] {
        assert!(!help.contains(irrelevant), "{irrelevant} leaked into suppress help:\n{help}");
    }
}

#[test]
fn hints_help_contains_no_run_options() {
    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "gamma", "hints", "--help"]);
    let help = host.out();

    assert_eq!(code, EXIT_OK, "{}", host.err());
    for relevant in ["--dir", "--cache-dir", "--dry-run", "--replace"] {
        assert!(help.contains(relevant), "{relevant} missing from hints help:\n{help}");
    }

    for irrelevant in ["--progress", "--jobs", "--file", "--package", "--test-timeout-multiplier"] {
        assert!(!help.contains(irrelevant), "{irrelevant} leaked into hints help:\n{help}");
    }
}

#[test]
fn run_help_offers_the_dashboard_without_leaking_it_to_hints() {
    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "gamma", "run", "--help"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.out().contains("--dashboard"), "{}", host.out());

    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "gamma", "hints", "--help"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(!host.out().contains("--dashboard"), "{}", host.out());
}

#[test]
fn an_unknown_flag_goes_to_stderr_and_exits_one() {
    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "gamma", "--not-a-flag"]);

    assert_eq!(code, EXIT_USAGE);
    assert_ne!(host.err(), "");
    assert!(host.out().is_empty(), "{}", host.out());
}

#[test]
fn the_tool_works_when_invoked_directly_rather_than_through_cargo() {
    let mut host = Sink::default();
    let code = run(&mut host, ["cargo-gamma", "--help"]);

    assert_eq!(code, EXIT_OK);
    assert!(host.out().contains("mutation testing"), "{}", host.out());
}

#[test]
fn a_directory_that_is_not_a_workspace_fails_without_panicking() {
    let dir = TempDir::new().expect("could not create a temporary directory");
    let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("path is not UTF-8");
    let mut host = Sink::default();

    let code = run(&mut host, ["cargo-gamma", "gamma", "list", "mutants", "--dir", path.as_str()]);

    assert_ne!(code, EXIT_OK);
    assert!(host.err().contains("cargo metadata"), "{}", host.err());
}

#[test]
fn a_file_that_does_not_parse_names_the_file() {
    let dir = workspace("pub fn broken( {");
    let (code, host) = invoke(&dir, &["list", "mutants"]);

    assert_ne!(code, EXIT_OK);
    assert!(host.err().contains("could not parse"), "{}", host.err());
    assert!(host.err().contains("lib.rs"), "{}", host.err());
}

#[test]
fn an_empty_library_yields_no_mutants() {
    let dir = workspace("");
    let (code, host) = invoke(&dir, &["list", "mutants"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert_eq!(host.out().trim(), "");
}

/// A redirected runtime dependency must keep the `features` it already carried.
///
/// `cargo-gamma-lib`'s own manifest depends on the runtime with `features = ["embedding"]`, which
/// gates a real API (`gamma_rt::embedded`). Redirecting that dependency to the run's vendored copy
/// used to rebuild it as a bare `{ package, path }` table, silently dropping the feature and
/// breaking any package — this crate included — whose code needs it.
#[test]
fn a_redirected_runtime_dependency_keeps_the_feature_gating_its_own_api() {
    let dir = TempDir::new().expect("could not create a temporary directory");
    let root = dir.path();

    runtime_stub(root);

    write_project(
        root,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"subject\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\ngamma_rt = { package = \"cargo-gamma-rt\", path = \"runtime-stub\", features = [\"embedding\"] }\n",
            ),
            (
                "src/lib.rs",
                "pub fn embedded_source_count() -> usize {\n    gamma_rt::embedded::SOURCES.len()\n}\n",
            ),
        ],
    );

    let (code, host) = invoke(&dir, &["run", "--whole-test-binaries", "--jobs", "1"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
}

/// A member that inherits the runtime dependency with `workspace = true` must keep the `features`
/// declared by the workspace's own `[workspace.dependencies]` entry — those settings live in a
/// different manifest than the one `link_runtime` edits, and used to be dropped once that entry
/// was rebuilt as a bare `{ package, path }` table, breaking any member whose code gates on them.
#[test]
fn a_workspace_inherited_runtime_dependency_keeps_the_feature_gating_its_own_api() {
    let dir = TempDir::new().expect("could not create a temporary directory");
    let root = dir.path();

    runtime_stub(root);

    write_project(
        root,
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"subject\"]\nresolver = \"2\"\n\n\
                 [workspace.dependencies]\ngamma_rt = { package = \"cargo-gamma-rt\", path = \"runtime-stub\", features = [\"embedding\"] }\n",
            ),
            (
                "subject/Cargo.toml",
                "[package]\nname = \"subject\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\ngamma_rt = { workspace = true }\n",
            ),
            (
                "subject/src/lib.rs",
                "pub fn embedded_source_count() -> usize {\n    gamma_rt::embedded::SOURCES.len()\n}\n",
            ),
        ],
    );

    let (code, host) = invoke(&dir, &["run", "--whole-test-binaries", "--jobs", "1"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
}

/// The ids and files of every mutant the tool finds in a workspace, in the order it reports them.
fn population(dir: &TempDir) -> Vec<(String, String)> {
    let (code, host) = invoke(dir, &["list", "mutants", "--json"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let listed: serde_json::Value = serde_json::from_str(&host.out()).expect("the listing is JSON");

    listed
        .as_array()
        .expect("the listing is an array")
        .iter()
        .map(|mutant| {
            (
                mutant["id"].as_str().expect("every mutant has an id").to_owned(),
                mutant["file"].as_str().expect("every mutant names its file").to_owned(),
            )
        })
        .collect()
}

#[test]
fn the_effective_artifact_directory_report_selects_only_its_genuine_survivor_identities() {
    let dir = workspace(SUBJECT);
    let artifact_dir = dir.path().join("artifacts");
    let artifact_arg = artifact_dir.to_str().expect("the artifact directory is UTF-8");
    fs::create_dir_all(&artifact_dir).expect("the artifact directory is creatable");
    let prior = artifact_dir.join("gamma-report.json");
    let prior_arg = prior.to_str().expect("the report path is UTF-8");
    let (listed, listing) = invoke(&dir, &["list", "mutants", "--json-report", prior_arg]);

    assert_eq!(listed, EXIT_OK, "{}", listing.err());

    let mut report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&prior).expect("the population report exists")).expect("the population report is JSON");
    let survivor = report["files"]
        .as_object()
        .expect("the report has files")
        .values()
        .flat_map(|file| file["mutants"].as_array().expect("the file has mutants"))
        .next()
        .expect("the fixture yields mutants")["id"]
        .as_str()
        .expect("the mutant has an id")
        .to_owned();

    for mutant in report["files"]
        .as_object_mut()
        .expect("the report has files")
        .values_mut()
        .flat_map(|file| file["mutants"].as_array_mut().expect("the file has mutants"))
    {
        let status = if mutant["id"].as_str() == Some(survivor.as_str()) {
            "Survived"
        } else {
            "Killed"
        };

        mutant["status"] = serde_json::Value::String(status.to_owned());
    }

    fs::write(&prior, serde_json::to_vec(&report).expect("the report serializes")).expect("the prior report is writable");

    let (code, host) = invoke(&dir, &["run", "--dry-run", "--artifact-dir", artifact_arg, "--only-survivors"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let output = artifact_dir.join("gamma-report.json");
    let selected: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output).expect("the dry-run report exists")).expect("the dry-run report is JSON");
    let selected_ids = selected["files"]
        .as_object()
        .expect("the selected report has files")
        .values()
        .flat_map(|file| file["mutants"].as_array().expect("the selected file has mutants"))
        .map(|mutant| mutant["id"].as_str().expect("the selected mutant has an id"))
        .collect::<Vec<_>>();

    assert_eq!(selected_ids, [survivor]);
}

fn commit_workspace(dir: &TempDir) {
    let git = |arguments: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("git should start")
    };
    let assert_git = |arguments: &[&str]| {
        let output = git(arguments);
        assert!(
            output.status.success(),
            "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };

    assert_git(&["init", "--quiet"]);
    assert_git(&["config", "core.autocrlf", "false"]);
    assert_git(&["add", "Cargo.toml", "src"]);
    assert_git(&[
        "-c",
        "user.name=cargo-gamma",
        "-c",
        "user.email=cargo-gamma@example.invalid",
        "commit",
        "--quiet",
        "-m",
        "fixture",
    ]);
}

/// Writes a run record naming the first mutant unviable and the second one killed by a named test.
///
/// Written as text rather than through the tool so that the on-disk shape of the record is pinned
/// by something outside the code that produces it. A promotion that silently stopped reading a
/// field would otherwise still pass every test it has.
fn seed_record(dir: &TempDir, population: &[(String, String)]) {
    commit_workspace(dir);
    let base = scratch_base(dir);

    fs::create_dir_all(&base).expect("could not create the scratch base");
    mark_cache_owner(dir, &base);

    let (unviable, file) = population.first().expect("the fixture yields mutants");
    let (killed, killed_file) = population.get(1).expect("the fixture yields more than one mutant");
    assert_eq!(file, killed_file, "the promotion fixture expects both mutants in one file");

    let record = serde_json::json!({
        "version": 12,
        "context": {
            "features": "f",
            "profile": "p",
            "rustflags": "r",
            "extra": "e",
            "toolchain": "t",
            "tool": "v",
        },
        "files": [{
            "path": file,
            "digest": "0",
            "size": 0,
            "mutants": [
                { "id": unviable, "outcome": "CompileError" },
                { "id": killed, "outcome": "Killed" },
            ],
        }],
        "hints": {
            killed.clone(): { "package": "subject", "target": "lib", "test": "tests::ranges_work" },
        },
    });

    fs::write(
        base.join("last-gamma-run.json"),
        serde_json::to_string(&record).expect("the record serializes"),
    )
    .expect("could not write the record");
}

/// The promoted artifact carries the two score-neutral tiers and refuses everything else.
#[test]
fn promoting_hints_writes_only_what_cannot_move_a_score() {
    let dir = workspace(SUBJECT);
    let population = population(&dir);

    seed_record(&dir, &population);

    let (code, host) = invoke(&dir, &["hints"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());

    let written = fs::read_to_string(dir.path().join("gamma-hints.yaml")).expect("the artifact should have been written");
    let hints: yaml_serde::Value = yaml_serde::from_str(&written).expect("the artifact is YAML");

    assert_eq!(hints["version"].as_u64(), Some(4), "{written}");
    assert!(
        hints["tool"].as_str().is_some_and(|tool| tool.starts_with("cargo-gamma ")),
        "the artifact has to say what wrote it: {written}"
    );
    assert_eq!(hints["context"].as_mapping().expect("context").len(), 2, "{written}");
    assert_eq!(hints["context"]["repo_sha"].as_str().map(str::len), Some(40), "{written}");
    assert_eq!(hints["context"]["generated_on"].as_str().map(str::len), Some(10), "{written}");

    let files = hints["files"].as_sequence().expect("the artifact groups source files");
    let entries = files
        .iter()
        .flat_map(|file| file["mutants"].as_sequence().expect("the file group lists mutants"))
        .collect::<Vec<_>>();

    assert_eq!(entries.len(), 2, "one unviable mutant and one probe: {written}");

    assert!(
        entries.iter().any(|entry| entry["unviable"] == true),
        "the build-order tier is missing: {written}"
    );
    assert!(
        files.iter().any(|file| {
            file["killers"]
                .as_sequence()
                .expect("the file group interns killers")
                .iter()
                .any(|killer| killer["test"] == "tests::ranges_work")
        }),
        "the probe tier is missing: {written}"
    );

    // A killer hint must not become a verdict in the promoted artifact.
    assert!(!written.contains("Killed"), "a verdict reached the artifact: {written}");
    assert!(!written.contains("Survived"), "a verdict reached the artifact: {written}");
}

#[test]
fn promoting_hints_from_a_workspace_member_writes_at_the_workspace_root() {
    let dir = workspace(SUBJECT);
    let member = Utf8PathBuf::from_path_buf(dir.path().join("member")).expect("member path is UTF-8");
    fs::create_dir_all(member.join("src")).expect("member source directory");
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"subject\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [workspace]\nmembers = [\"member\"]\n",
    )
    .expect("workspace manifest");
    fs::write(
        member.join("Cargo.toml"),
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("member manifest");
    fs::write(member.join("src/lib.rs"), "pub fn member() {}\n").expect("member source");
    let population = population(&dir);
    seed_record(&dir, &population);
    let base = scratch_base(&dir);

    let (code, host) = invoke_at(&member, &["hints", "--cache-dir", base.as_str()]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(dir.path().join("gamma-hints.yaml").exists(), "{}", host.err());
    assert!(!member.join("gamma-hints.yaml").exists());
}

/// A preview says what would be promoted and writes nothing.
#[test]
fn previewing_a_promotion_writes_no_file() {
    let dir = workspace(SUBJECT);
    let population = population(&dir);

    seed_record(&dir, &population);

    let (code, host) = invoke(&dir, &["hints", "--dry-run"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.err().contains("records added"), "{}", host.err());
    assert!(!host.err().contains("killing test"), "{}", host.err());
    assert!(!host.err().contains("build-order hint"), "{}", host.err());
    assert!(!host.err().contains("generalized hint"), "{}", host.err());
    assert!(!host.err().contains("mutant"), "{}", host.err());
    assert!(
        !dir.path().join("gamma-hints.yaml").exists(),
        "a preview must not write the artifact"
    );
}

#[test]
fn hints_and_cleanup_share_the_configured_output_unless_overridden() {
    let dir = workspace(SUBJECT);
    seed_record(&dir, &population(&dir));
    fs::write(dir.path().join("gamma.toml"), "hints-output = 'ci/hints.yaml'\n").unwrap();
    let configured = dir.path().join("ci/hints.yaml");
    let explicit = dir.path().join("other.yaml");
    for command in [&["hints"][..], &["hints", "--output", "other.yaml"]] {
        let (code, host) = invoke(&dir, command);
        assert_eq!(code, EXIT_OK, "{}", host.err());
    }
    assert!(!dir.path().join("gamma-hints.yaml").exists());
    let original = fs::read(&configured).unwrap();
    assert!(explicit.is_file());
    fs::write(dir.path().join("src/lib.rs"), "pub const VALUE: u8 = 0;\n").unwrap();
    let (code, host) = invoke(&dir, &["hints", "--cleanup", "--output", "other.yaml"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.err().contains("2 records removed"), "{}", host.err());
    assert_eq!(fs::read(&configured).unwrap(), original);
    let (code, host) = invoke(&dir, &["hints", "--cleanup"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.err().contains("2 records removed"), "{}", host.err());
    assert_ne!(fs::read(configured).unwrap(), original);
}

#[test]
fn hints_cleanup_needs_no_campaign_and_previews_then_atomically_removes_stale_entries() {
    let dir = workspace("pub fn value(x: u32) -> u32 { x + 7 }\n");
    let population = population(&dir);
    seed_record(&dir, &population);
    let (code, host) = invoke(&dir, &["hints", "--output", "local-hints.yaml"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(!dir.path().join("gamma-hints.yaml").exists());
    let output = dir.path().join("local-hints.yaml");
    let original = fs::read(&output).unwrap();
    fs::remove_file(scratch_base(&dir).join("last-gamma-run.json")).unwrap();
    fs::write(dir.path().join("src/lib.rs"), "pub const VALUE: u32 = 7;\n").unwrap();
    let (code, host) = invoke(&dir, &["hints", "--cleanup", "--output", "local-hints.yaml", "--dry-run"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert_eq!(fs::read(&output).unwrap(), original);
    assert!(host.err().contains("2 records removed"), "{}", host.err());
    let (code, host) = invoke(&dir, &["hints", "--cleanup", "--output", "local-hints.yaml"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(!host.err().contains("could not be promoted"), "{}", host.err());
    let cleaned = fs::read_to_string(&output).unwrap();
    let parsed: yaml_serde::Value = yaml_serde::from_str(&cleaned).unwrap();
    assert_eq!(parsed["files"].as_sequence().unwrap().len(), 0);
    let (code, host) = invoke(&dir, &["hints", "--cleanup", "--output", "local-hints.yaml"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert_eq!(fs::read_to_string(&output).unwrap(), cleaned);
    assert!(host.err().contains("Unchanged"), "{}", host.err());
}

#[test]
fn hints_cleanup_uses_member_configuration_and_workspace_relative_paths() {
    for root_config in ["", "errors = ['1', '2']\n"] {
        let dir = workspace(SUBJECT);
        write_fixture(
            dir.path(),
            &[
                (
                    "Cargo.toml",
                    "[package]\nname='subject'\nversion='0.1.0'\nedition='2024'\n[workspace]\nmembers=['member', 'sibling']\n",
                ),
                ("gamma.toml", root_config),
                ("member/Cargo.toml", "[package]\nname='member'\nversion='0.1.0'\nedition='2024'\n"),
                ("member/gamma.toml", "errors = ['7', '8']\n"),
                ("sibling/Cargo.toml", "[package]\nname='sibling'\nversion='0.1.0'\nedition='2024'\n"),
                ("sibling/src/lib.rs", SUBJECT),
                (
                    "member/src/lib.rs",
                    "pub fn value() -> core::result::Result<u8, u8> { core::result::Result::Ok(9) }\n",
                ),
            ],
        );
        let member = Utf8PathBuf::from_path_buf(dir.path().join("member")).unwrap();
        let (code, host) = invoke_at(&member, &["list", "mutants", "--json", "--mutators", "fn_value.err_with"]);
        assert_eq!(code, EXIT_OK, "{}", host.err());
        let listed: serde_json::Value = serde_json::from_str(&host.out()).unwrap();
        let population: Vec<_> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|mutant| {
                (
                    mutant["id"].as_str().unwrap().to_owned(),
                    mutant["file"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(population.len(), 2);
        assert!(population.iter().all(|(_, file)| file == "member/src/lib.rs"));
        seed_record(&dir, &population);
        let base = scratch_base(&dir);
        let (code, host) = invoke_at(&member, &["hints", "--cache-dir", base.as_str(), "--output", "member-hints.yaml"]);
        assert_eq!(code, EXIT_OK, "{}", host.err());
        fs::remove_file(scratch_base(&dir).join("last-gamma-run.json")).unwrap();
        let output = dir.path().join("member-hints.yaml");
        let original = fs::read(&output).unwrap();
        for selected in [dir.path().to_owned(), dir.path().join("sibling")] {
            let selected = Utf8PathBuf::from_path_buf(selected).unwrap();
            let (code, host) = invoke_at(&selected, &["hints", "--cleanup", "--output", "member-hints.yaml"]);
            assert_eq!(code, EXIT_OK, "{}", host.err());
            assert_eq!(fs::read(&output).unwrap(), original);
        }
        let (code, host) = invoke_at(
            &member,
            &[
                "hints",
                "--cleanup",
                "--cache-dir",
                base.as_str(),
                "--output",
                "member-hints.yaml",
                "--dry-run",
            ],
        );
        assert_eq!(code, EXIT_OK, "{}", host.err());
        assert!(host.err().contains("0 records removed"), "{}", host.err());
        assert_eq!(fs::read(&output).unwrap(), original);
        let (code, host) = invoke_at(
            &member,
            &["hints", "--cleanup", "--cache-dir", base.as_str(), "--output", "member-hints.yaml"],
        );
        assert_eq!(code, EXIT_OK, "{}", host.err());
        assert!(host.err().contains("Unchanged"), "{}", host.err());
        assert_eq!(fs::read(&output).unwrap(), original);
        assert!(!member.join("member-hints.yaml").exists());
        fs::write(member.join("gamma.toml"), "errors = ['7']\n").unwrap();
        let (code, host) = invoke_at(
            &member,
            &["hints", "--cleanup", "--cache-dir", base.as_str(), "--output", "member-hints.yaml"],
        );
        assert_eq!(code, EXIT_OK, "{}", host.err());
        assert!(host.err().contains("1 record removed"), "{}", host.err());
        let cleaned: yaml_serde::Value = yaml_serde::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
        assert_eq!(cleaned["files"][0]["mutants"].as_sequence().unwrap().len(), 1);
        let (code, host) = invoke_at(&member, &["list", "mutants", "--json", "--mutators", "fn_value.err_with"]);
        assert_eq!(code, EXIT_OK, "{}", host.err());
        let remaining: serde_json::Value = serde_json::from_str(&host.out()).unwrap();
        assert_eq!(remaining.as_array().unwrap().len(), 1);
        assert_eq!(
            cleaned["files"][0]["mutants"][0]["id"].as_str().unwrap(),
            remaining[0]["id"].as_str().unwrap()
        );
    }
}

#[test]
fn cleanup_from_another_member_keeps_live_error_replacements_in_shared_hints() {
    let dir = workspace("pub fn value() -> core::result::Result<u8, u8> { core::result::Result::Ok(9) }\n");
    write_fixture(
        dir.path(),
        &[
            (
                "Cargo.toml",
                "[package]\nname='subject'\nversion='0.1.0'\nedition='2024'\n[workspace]\nmembers=['member']\n",
            ),
            ("gamma.toml", "errors = ['7', '8']\nmutators = ['fn_value.err_with']\n"),
            ("member/Cargo.toml", "[package]\nname='member'\nversion='0.1.0'\nedition='2024'\n"),
            ("member/src/lib.rs", SUBJECT),
            ("member/gamma.toml", "errors = ['1']\n"),
        ],
    );
    let population = population(&dir);
    assert_eq!(population.len(), 2);
    seed_record(&dir, &population);
    let (code, host) = invoke(&dir, &["hints"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    let path = dir.path().join("gamma-hints.yaml");
    let original = fs::read(&path).unwrap();
    let member = Utf8PathBuf::from_path_buf(dir.path().join("member")).unwrap();
    let (code, host) = invoke_at(&member, &["hints", "--cleanup"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn cleanup_ignores_an_unowned_campaign_cache() {
    let dir = workspace(SUBJECT);
    let population = population(&dir);
    seed_record(&dir, &population);
    let (code, host) = invoke(&dir, &["hints"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    let path = dir.path().join("gamma-hints.yaml");
    let other = dir.path().join("unowned");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("unrelated"), "leave alone").unwrap();
    fs::write(dir.path().join("src/lib.rs"), "pub fn unrelated() {}\n").unwrap();
    let args = ["hints", "--cleanup", "--cache-dir", other.to_str().unwrap()];
    for dry_run in [true, false] {
        let mut command = args.to_vec();
        if dry_run {
            command.push("--dry-run");
        }
        let (code, host) = invoke(&dir, &command);
        assert_eq!(code, EXIT_OK, "{}", host.err());
        assert!(host.err().contains("2 records removed"), "{}", host.err());
    }
    assert!(!other.join(".cargo-gamma-owner").exists());
    let cleaned: yaml_serde::Value = yaml_serde::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(cleaned["files"], yaml_serde::Value::Sequence(Vec::new()));
}

#[test]
fn cleanup_reports_a_missing_file_without_creating_it() {
    let dir = workspace(SUBJECT);
    let path = dir.path().join("gamma-hints.yaml");
    for command in [&["hints", "--cleanup", "--dry-run"][..], &["hints", "--cleanup"]] {
        let (code, host) = invoke(&dir, command);
        assert_eq!(code, EXIT_OK, "{}", host.err());
        assert!(host.err().contains("nothing to clean") && host.err().contains("gamma-hints.yaml"));
        assert!(!path.exists());
    }
}

#[test]
fn cleanup_refuses_incompatible_files_without_suggesting_replace() {
    let dir = workspace(SUBJECT);
    let path = dir.path().join("gamma-hints.yaml");
    fs::write(&path, "version: 999\n").unwrap();
    let (code, host) = invoke(&dir, &["hints", "--cleanup"]);
    assert_ne!(code, EXIT_OK);
    assert!(
        host.err().contains("incompatible") && !host.err().contains("--replace"),
        "{}",
        host.err()
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "version: 999\n");
}

#[test]
#[cfg(unix)]
fn hints_diagnostics_escape_control_characters_without_changing_the_destination() {
    let dir = workspace(SUBJECT);
    seed_record(&dir, &population(&dir));
    for command in [
        &["hints", "--output", "local\nname.yaml", "--dry-run"][..],
        &["hints", "--output", "local\nname.yaml"],
    ] {
        let (code, host) = invoke(&dir, command);
        assert_eq!(code, EXIT_OK, "{}", host.err());
        assert!(host.err().contains("local\\nname.yaml"), "{}", host.err());
        assert!(!host.err().contains("local\nname.yaml"));
    }
    assert!(dir.path().join("local\nname.yaml").is_file());
}

#[test]
fn unchanged_promotion_and_cleanup_preserve_artifact_formatting_and_context() {
    let dir = workspace(SUBJECT);
    let population = population(&dir);
    seed_record(&dir, &population);
    let output = dir.path().join("local.yaml");
    let (code, host) = invoke(&dir, &["hints", "--output", "local.yaml"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    for cleanup in [false, true] {
        let mut artifact: yaml_serde::Value = yaml_serde::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
        artifact["context"]["generated_on"] = "2000-01-01".into();
        let original = format!("# retained formatting\n{}", yaml_serde::to_string(&artifact).unwrap());
        fs::write(&output, &original).unwrap();
        let args = if cleanup {
            vec!["hints", "--cleanup", "--output", "local.yaml"]
        } else {
            vec!["hints", "--output", "local.yaml"]
        };
        let (code, host) = invoke(&dir, &args);
        assert_eq!(code, EXIT_OK, "{}", host.err());
        assert!(host.err().contains("Unchanged"), "{}", host.err());
        assert_eq!(fs::read_to_string(&output).unwrap(), original);
    }
}

#[test]
fn hints_cleanup_publishes_unused_test_set_compaction_without_logical_record_changes() {
    let dir = workspace(SUBJECT);
    let population = population(&dir);
    seed_record(&dir, &population);
    let (code, host) = invoke(&dir, &["hints", "--output", "local.yaml"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    let output = dir.path().join("local.yaml");
    let mut artifact: yaml_serde::Value = yaml_serde::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
    artifact["generalized"] = yaml_serde::from_str(
        "version: 3\nitems: []\nbinaries: []\nreach: []\ntestSets:\n- - package: subject\n    target: lib:subject\n    test: obsolete\n",
    )
    .unwrap();
    let original = yaml_serde::to_string(&artifact).unwrap();
    fs::write(&output, &original).unwrap();
    let (code, host) = invoke(&dir, &["hints", "--cleanup", "--output", "local.yaml", "--dry-run"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.err().contains("compact unused test sets"), "{}", host.err());
    assert_eq!(fs::read_to_string(&output).unwrap(), original);
    let (code, host) = invoke(&dir, &["hints", "--cleanup", "--output", "local.yaml"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.err().contains("Wrote"), "{}", host.err());
    let cleaned: yaml_serde::Value = yaml_serde::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
    assert_eq!(cleaned["files"], artifact["files"]);
    assert_eq!(cleaned["generalized"]["testSets"].as_sequence().unwrap().len(), 0);
}

#[test]
fn hints_cleanup_returns_configuration_and_source_errors_without_replacing_the_artifact() {
    let dir = workspace(SUBJECT);
    let population = population(&dir);
    seed_record(&dir, &population);
    let (code, host) = invoke(&dir, &["hints", "--output", "local.yaml"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    let output = dir.path().join("local.yaml");
    let original = fs::read(&output).unwrap();
    let config = dir.path().join("gamma.toml");
    fs::write(&config, "mutators = 12").unwrap();
    let (code, host) = invoke(&dir, &["hints", "--cleanup", "--output", "local.yaml"]);
    assert_eq!(code, EXIT_USAGE, "{}", host.err());
    assert!(host.err().contains("gamma.toml"), "{}", host.err());
    assert_eq!(fs::read(&output).unwrap(), original);
    fs::remove_file(config).unwrap();
    let unborn = workspace(SUBJECT);
    assert!(
        Command::new("git")
            .current_dir(unborn.path())
            .args(["init", "--quiet"])
            .status()
            .unwrap()
            .success()
    );
    let unpublished = unborn.path().join("local.yaml");
    fs::write(&unpublished, &original).unwrap();
    let (code, host) = invoke(&unborn, &["hints", "--cleanup", "--output", "local.yaml"]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert_eq!(fs::read(&unpublished).unwrap(), original);
    fs::write(unborn.path().join("src/lib.rs"), "pub fn value() -> u8 { 7 }\n").unwrap();
    let (code, host) = invoke(&unborn, &["hints", "--cleanup", "--output", "local.yaml"]);
    assert_eq!(code, 3, "{}", host.err());
    assert!(
        host.err().contains("could not resolve `HEAD` for hints provenance"),
        "{}",
        host.err()
    );
    assert_eq!(fs::read(&unpublished).unwrap(), original);
    fs::write(dir.path().join("src/lib.rs"), [0xff]).unwrap();
    let (code, host) = invoke(&dir, &["hints", "--cleanup", "--output", "local.yaml"]);
    assert_eq!(code, 3, "{}", host.err());
    assert!(
        host.err().contains("could not read `src/lib.rs` while cleaning hints"),
        "{}",
        host.err()
    );
    assert_eq!(fs::read(output).unwrap(), original);
}

#[test]
fn configured_hints_paths_must_be_relative_for_runs_and_standalone_hints() {
    let dir = workspace(SUBJECT);
    let outside = private_system_tempdir("outside-hints-");
    let absolute = outside.path().join("abs.yaml");
    let traversal = format!("../{}/escape.yaml", outside.path().file_name().unwrap().to_str().unwrap());
    for path in [absolute.to_str().unwrap(), &traversal] {
        fs::write(dir.path().join("gamma.toml"), format!("hints-output = '{path}'")).unwrap();
        for command in [
            &["run", "--update-hints"][..],
            &["run", "--resume-testing", "--update-hints"],
            &["hints"],
            &["hints", "--cleanup"],
        ] {
            let (code, host) = invoke(&dir, command);
            assert_eq!(code, EXIT_USAGE, "{}", host.err());
            assert!(host.err().contains("hints-output must be"), "{}", host.err());
            assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
        }
    }
}

#[cfg(any(unix, windows))]
#[test]
fn repository_hints_links_cannot_redirect_default_or_configured_publication() {
    let dir = workspace(SUBJECT);
    let outside = private_system_tempdir("outside-hints-");
    seed_record(&dir, &population(&dir));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path().join("shared.yaml"), dir.path().join("gamma-hints.yaml")).unwrap();
        for command in [["hints", "--replace"], ["hints", "--cleanup"]] {
            let (code, host) = invoke(&dir, &command);
            assert_eq!(code, EXIT_USAGE, "{}", host.err());
            assert!(host.err().contains("outside its permitted root"), "{}", host.err());
        }
        std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).unwrap();
    }
    #[cfg(windows)]
    cargo_gamma_lib::internals::exec::sync_test_util::junction_for_test(
        camino::Utf8Path::from_path(&dir.path().join("linked")).unwrap(),
        camino::Utf8Path::from_path(outside.path()).unwrap(),
    );
    fs::write(dir.path().join("gamma.toml"), "hints-output = 'linked/nested/output.yaml'").unwrap();
    let base = scratch_base(&dir);
    for command in [
        &["run", "--update-hints"][..],
        &["run", "--resume-testing", "--cache-dir", base.as_str(), "--update-hints"],
        &["hints"],
        &["hints", "--cleanup"],
    ] {
        let (code, host) = invoke(&dir, command);
        assert_eq!(code, EXIT_USAGE, "{}", host.err());
        assert!(host.err().contains("outside its permitted root"), "{}", host.err());
    }
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
}

#[test]
fn explicit_hints_destinations_can_be_shared_across_workspaces() {
    let dir = workspace(SUBJECT);
    let outside = private_system_tempdir("shared-hints-");
    seed_record(&dir, &population(&dir));
    let explicit = outside.path().join("explicit.yaml");
    let (code, host) = invoke(&dir, &["hints", "--output", explicit.to_str().unwrap()]);
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(explicit.is_file());
    let automatic = outside.path().join("automatic.yaml");
    let (code, host) = invoke(
        &dir,
        &[
            "run",
            "--jobs",
            "1",
            "--update-hints",
            "--hints-output",
            automatic.to_str().unwrap(),
        ],
    );
    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(automatic.is_file());
}

#[test]
fn run_consumes_selected_hints_and_promotes_to_an_independent_destination() {
    for configured in [false, true] {
        let dir = workspace(SUBJECT);
        let population = population(&dir);
        seed_record(&dir, &population);
        let (code, host) = invoke(&dir, &["hints", "--output", "ci.yaml"]);
        assert_eq!(code, EXIT_OK, "{}", host.err());
        let input = fs::read(dir.path().join("ci.yaml")).unwrap();
        fs::remove_file(scratch_base(&dir).join("last-gamma-run.json")).unwrap();
        let destination = if cfg!(unix) && configured {
            "local\nname.yaml"
        } else {
            "local.yaml"
        };
        let args = if configured {
            fs::write(
                dir.path().join("gamma.toml"),
                format!("hints-files = ['ci.yaml']\nhints-output = {destination:?}\n"),
            )
            .unwrap();
            vec!["run", "--jobs", "1", "--update-hints"]
        } else {
            vec![
                "run",
                "--jobs",
                "1",
                "--update-hints",
                "--hints-file",
                "ci.yaml",
                "--hints-output",
                "local.yaml",
            ]
        };
        let (code, host) = invoke(&dir, &args);
        assert_eq!(code, EXIT_OK, "{}", host.err());
        assert!(!host.out().contains("Run `cargo gamma hints`"), "{}", host.out());
        let diagnostics: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("target/cargo-gamma/gamma-diagnostics.json")).unwrap()).unwrap();
        assert_eq!(
            diagnostics["phases"]["sweep"]["accounting"]["initialExactHints"], 1,
            "{diagnostics}"
        );
        assert!(dir.path().join(destination).is_file(), "{}", host.err());
        if cfg!(unix) && configured {
            assert!(
                host.err().contains("local\\nname.yaml") && !host.err().contains(destination),
                "{}",
                host.err()
            );
        }
        assert!(!dir.path().join("gamma-hints.yaml").exists());
        assert_eq!(fs::read(dir.path().join("ci.yaml")).unwrap(), input);
    }
}

#[test]
fn weighted_listing_reports_cover_each_mutant_once_and_record_the_partition() {
    use core::num::NonZeroU32;

    let dir = workspace(SUBJECT);
    let all: BTreeSet<_> = population(&dir).into_iter().map(|(id, _)| id).collect();
    let mut union = BTreeSet::new();
    let mut differs_from_equal_split = false;
    for index in ["0", "1"] {
        let path = dir.path().join(format!("shard-{index}.json"));
        let (code, host) = invoke(
            &dir,
            &[
                "list",
                "--shard-weights",
                "3,1",
                "--shard-index",
                index,
                "--json-report",
                path.to_str().unwrap(),
            ],
        );
        assert_eq!(code, EXIT_OK, "{}", host.err());
        let report: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(report["config"]["shard"]["weights"], serde_json::json!([3, 1]));
        assert_eq!(report["config"]["populationComplete"], false);
        for mutant in report["files"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|file| file["mutants"].as_array().unwrap())
        {
            let id = mutant["id"].as_str().unwrap();
            let expected = u32::from(shard_of(id, NonZeroU32::new(4).unwrap()) == 3);
            assert_eq!(expected.to_string(), index, "{id}");
            differs_from_equal_split |= expected != shard_of(id, NonZeroU32::new(2).unwrap());
            assert!(union.insert(id.to_owned()));
        }
    }
    assert_eq!(union, all);
    assert!(differs_from_equal_split, "the fixture must distinguish weighted and equal splits");
}

/// Regenerating an artifact from an unchanged record produces the same bytes and says so.
///
/// Order stability is what makes a generated file reviewable in version control. A population in
/// the tens of thousands regenerated on a schedule would otherwise produce a diff nobody can read,
/// and an unreviewable file in a repository is a liability rather than an asset.
#[test]
fn regenerating_an_unchanged_artifact_changes_no_bytes() {
    let dir = workspace(SUBJECT);
    let population = population(&dir);

    seed_record(&dir, &population);

    let (first_code, first_host) = invoke(&dir, &["hints"]);

    assert_eq!(first_code, EXIT_OK, "{}", first_host.err());

    let first = fs::read_to_string(dir.path().join("gamma-hints.yaml")).expect("the artifact exists");

    let (second_code, host) = invoke(&dir, &["hints"]);
    let second = fs::read_to_string(dir.path().join("gamma-hints.yaml")).expect("the artifact still exists");

    assert_eq!(second_code, EXIT_OK, "{}", host.err());
    assert_eq!(first, second, "the artifact is not byte-stable across regeneration");
    assert!(host.err().contains("Unchanged"), "{}", host.err());
    assert!(host.err().contains("records preserved"), "{}", host.err());
    assert!(!host.err().contains("killing test"), "{}", host.err());
    assert!(!host.err().contains("build-order hint"), "{}", host.err());
    assert!(!host.err().contains("generalized hint"), "{}", host.err());
    assert!(!host.err().contains("mutant"), "{}", host.err());
}

#[test]
fn no_op_promotion_preserves_a_current_artifact_without_generalized_hints() {
    let dir = workspace(SUBJECT);
    let artifact = concat!(
        "version: 4\n",
        "tool: cargo-gamma older\n",
        "context:\n",
        "  repo_sha: old\n",
        "  generated_on: '2026-09-16'\n",
        "files: []\n",
    );
    let path = dir.path().join("gamma-hints.yaml");
    fs::write(&path, artifact).expect("current hints are writable");

    let (code, host) = invoke(&dir, &["hints"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert_eq!(fs::read_to_string(path).expect("current hints remain readable"), artifact);
    assert!(host.err().contains("Unchanged"), "{}", host.err());
}

/// A record that learned nothing promotes nothing, and says so rather than writing an empty file.
#[test]
fn promoting_without_a_record_writes_nothing_and_explains_why() {
    let dir = workspace(SUBJECT);
    let (code, host) = invoke(&dir, &["hints"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.err().contains("nothing to promote"), "{}", host.err());
    assert!(!dir.path().join("gamma-hints.yaml").exists());
}

/// Explicit replacement requires campaign evidence before replacing an existing artifact.
#[test]
fn replacing_without_a_record_preserves_the_existing_artifact() {
    let dir = workspace(SUBJECT);
    commit_workspace(&dir);
    let path = dir.path().join("gamma-hints.yaml");
    let artifact = "unknown: artifact\n";
    fs::write(&path, artifact).expect("unknown hints are writable");

    let (code, host) = invoke(&dir, &["hints", "--replace"]);

    assert_ne!(code, EXIT_OK, "{}", host.err());
    assert!(host.err().contains("could not read campaign state"), "{}", host.err());
    assert_eq!(fs::read_to_string(path).expect("current hints remain readable"), artifact);
}

/// Promotion consumes persisted campaign state without rediscovering current source.
#[test]
fn source_changes_do_not_reinterpret_persisted_hints() {
    let dir = workspace(SUBJECT);
    let population = population(&dir);

    seed_record(&dir, &population);
    let (first_code, first_host) = invoke(&dir, &["hints"]);

    assert_eq!(first_code, EXIT_OK, "{}", first_host.err());
    let before = fs::read_to_string(dir.path().join("gamma-hints.yaml")).expect("the first generation");

    // Rewriting source after the campaign does not reinterpret or discard its score-neutral
    // knowledge. Hints are checked before use, so stale identities can only cost work.
    fs::write(dir.path().join("src/lib.rs"), "pub fn unrelated() -> u8 { 7 }\n").expect("could not rewrite the library");

    let (code, host) = invoke(&dir, &["hints"]);
    let preserved = fs::read_to_string(dir.path().join("gamma-hints.yaml")).expect("the preserved generation");

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert_eq!(preserved, before);
    assert!(host.err().contains("preserved"), "{}", host.err());

    let (replacement_code, replacement) = invoke(&dir, &["hints", "--replace"]);
    let replaced = fs::read_to_string(dir.path().join("gamma-hints.yaml")).expect("the replacement generation");

    assert_eq!(replacement_code, EXIT_OK, "{}", replacement.err());
    assert_eq!(replaced, before);
}

/// A corrupt artifact is ignored by automatic consumers but protected from incremental promotion.
///
/// The file lives in version control, so it will be merged badly, truncated by a failed checkout,
/// and written by a version that does not exist yet. A run that failed over any of that would have
/// turned an optimization into a dependency. Promotion is explicit, so it must refuse to discard
/// unknown knowledge unless replacement was requested.
#[test]
fn a_corrupt_artifact_costs_runs_only_and_requires_explicit_replacement() {
    let dir = workspace(SUBJECT);

    fs::write(dir.path().join("gamma-hints.yaml"), "{ not yaml at all").expect("could not write the artifact");

    let (code, host) = invoke(&dir, &["list", "mutants"]);

    assert_eq!(code, EXIT_OK, "{}", host.err());
    assert!(host.out().contains("relational.lt_to_le"), "{}", host.out());

    let population = population(&dir);

    seed_record(&dir, &population);

    let (promoted, promotion) = invoke(&dir, &["hints"]);

    assert_ne!(promoted, EXIT_OK, "incremental promotion replaced unknown knowledge");
    assert!(promotion.err().contains("use `--replace`"), "{}", promotion.err());
    assert_eq!(
        fs::read_to_string(dir.path().join("gamma-hints.yaml")).expect("the corrupt artifact remains"),
        "{ not yaml at all"
    );

    let (replaced, replacement) = invoke(&dir, &["hints", "--replace"]);

    assert_eq!(replaced, EXIT_OK, "{}", replacement.err());

    let written = fs::read_to_string(dir.path().join("gamma-hints.yaml")).expect("the artifact was rewritten");

    assert!(yaml_serde::from_str::<yaml_serde::Value>(&written).is_ok(), "{written}");
}
