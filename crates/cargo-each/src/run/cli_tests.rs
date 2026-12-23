// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! In-process command-line scenarios: real argument parsing, selection, filtering, planning, console output and
//! exit-code mapping, with controlled workspace metadata and scripted child processes.
//!
//! Real process behavior (PATH resolution, stdin wiring, process-group termination and a metadata smoke test)
//! stays in `tests/cli.rs`.

#![cfg_attr(coverage_nightly, coverage(off))]

use std::fs;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt as _;
use std::path::PathBuf;

use clap::Parser as _;
use clap::error::ErrorKind;
use serde_json::{Value, from_value, json};
use tempfile::TempDir;

use super::*;
use crate::cli::CargoCli;
use crate::error::LoadMetadataError;

const NOTHING_TO_DO: &str = "cargo each: selection resolved to no work; nothing to do\n";

struct Outcome {
    code: ExitCode,
    stdout: String,
    stderr: String,
}

impl Outcome {
    #[track_caller]
    fn assert_success(&self, stdout: &str) {
        assert_eq!(self.code, ExitCode::SUCCESS, "stderr: {}", self.stderr);
        assert_eq!(self.stdout, stdout);
    }

    #[track_caller]
    fn assert_noop(&self) {
        assert_eq!(self.code, ExitCode::SUCCESS, "stderr: {}", self.stderr);
        assert_eq!(self.stdout, "");
        assert_eq!(self.stderr, NOTHING_TO_DO);
    }

    #[track_caller]
    fn assert_usage_error(&self, fragments: &[&str]) {
        assert_eq!(self.code, ExitCode::from(2), "stdout: {}\nstderr: {}", self.stdout, self.stderr);
        assert_eq!(self.stdout, "");
        assert!(self.stderr.starts_with("error: "), "stderr: {}", self.stderr);
        for fragment in fragments {
            assert!(self.stderr.contains(fragment), "missing {fragment:?} in stderr: {}", self.stderr);
        }
    }
}

fn parse(options: &[&str]) -> Result<EachArgs, clap::Error> {
    CargoCli::try_parse_from(["cargo", "each"].into_iter().chain(options.iter().copied())).map(|CargoCli::Each(args)| args)
}

/// Drive the production entry point and `main`'s error mapping with a controlled workspace and executor.
fn each_with(
    workspace: Option<Workspace>,
    options: &[&str],
    execute_plan: impl FnOnce(&Plan, bool, NonZeroUsize, Option<Duration>) -> Result<ExitCode, AppError>,
) -> Outcome {
    let args = parse(options).expect("scenario arguments are valid command-line syntax");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let result = run_to(
        &args,
        |manifest| {
            assert_eq!(manifest, None, "scenarios do not pass `--manifest-path`");
            Ok(workspace.expect("JSON-record mode must not load a workspace"))
        },
        execute_plan,
        &mut stdout,
        &mut stderr,
    );
    let code = crate::finish(result, &mut stderr);
    Outcome {
        code,
        stdout: String::from_utf8(stdout).expect("cargo-each renders UTF-8 output"),
        stderr: String::from_utf8(stderr).expect("cargo-each renders UTF-8 diagnostics"),
    }
}

fn dry_run(workspace: Workspace, options: &[&str]) -> Outcome {
    each_with(Some(workspace), options, |_, _, _, _| {
        panic!("a dry run or rejected plan must not execute")
    })
}

fn json_dry_run(options: &[&str]) -> Outcome {
    each_with(None, options, |_, _, _, _| panic!("a dry run or rejected plan must not execute"))
}

/// Execute through the production sequential scheduler, replacing only the child process with `runner`.
fn execute_scripted(
    workspace: Workspace,
    options: &[&str],
    mut runner: impl FnMut(&Invocation, Option<Duration>) -> InvocationResult,
) -> Outcome {
    let mut execution_stderr = Vec::new();
    let mut outcome = each_with(Some(workspace), options, |plan, keep_going, jobs, timeout| {
        execute_with(
            plan,
            keep_going,
            jobs,
            timeout,
            |plan, keep_going, timeout| execute_sequential_with(plan, keep_going, timeout, &mut execution_stderr, &mut runner),
            |_, _, _, _| panic!("these scenarios run one job, so execution stays sequential"),
        )
    });
    let execution_stderr = String::from_utf8(execution_stderr).expect("cargo-each renders UTF-8 labels");
    outcome.stderr = execution_stderr + &outcome.stderr;
    outcome
}

fn exited(code: i32) -> InvocationResult {
    #[cfg(unix)]
    let status = ExitStatus::from_raw(code << 8);
    #[cfg(windows)]
    let status = ExitStatus::from_raw(u32::try_from(code).expect("scenario exit codes are nonnegative"));
    InvocationResult::Exited(status)
}

fn fixture_root() -> PathBuf {
    PathBuf::from(if cfg!(windows) { r"C:\fixture" } else { "/fixture" })
}

fn target(name: &str, kind: &str, required_features: &[&str]) -> Value {
    json!({
        "kind": [kind],
        "crate_types": [kind],
        "name": name,
        "src_path": format!("/fixture/{name}.rs"),
        "edition": "2021",
        "doc": true,
        "doctest": kind == "lib",
        "test": true,
        "required-features": required_features,
    })
}

/// A `cargo metadata` package record; `extra` overrides individual fields.
fn package(root: &Path, name: &str, version: &str, manifest_path: &Path, targets: &[Value], extra: &Value) -> Value {
    let mut package = json!({
        "name": name,
        "version": version,
        "id": format!("path+file:///{}#{name}@{version}", root.display()),
        "license": null,
        "license_file": null,
        "description": null,
        "source": null,
        "dependencies": [],
        "targets": targets,
        "features": {},
        "manifest_path": manifest_path,
        "metadata": null,
        "publish": null,
        "authors": [],
        "categories": [],
        "keywords": [],
        "readme": null,
        "repository": null,
        "homepage": null,
        "documentation": null,
        "edition": "2021",
        "links": null,
        "default_run": null,
        "rust_version": null,
    });
    for (key, value) in extra.as_object().expect("package overrides are a JSON object") {
        package[key] = value.clone();
    }
    package
}

fn member_package(root: &Path, name: &str, version: &str, targets: &[Value], extra: &Value) -> Value {
    package(root, name, version, &root.join(name).join("Cargo.toml"), targets, extra)
}

/// Project controlled `cargo metadata` output through the production [`Workspace::from_metadata`].
fn workspace_from(root: &Path, packages: &[Value], default_members: Option<&[&str]>) -> Workspace {
    let ids: Vec<Value> = packages.iter().map(|package| package["id"].clone()).collect();
    let default_ids: Vec<Value> = packages
        .iter()
        .filter(|package| default_members.is_none_or(|names| names.iter().any(|name| package["name"] == *name)))
        .map(|package| package["id"].clone())
        .collect();
    let metadata = json!({
        "packages": packages,
        "workspace_members": ids,
        "workspace_default_members": default_ids,
        "resolve": null,
        "target_directory": root.join("target"),
        "version": 1,
        "workspace_root": root,
        "metadata": null,
    });
    Workspace::from_metadata(&from_value(metadata).expect("controlled metadata matches the cargo metadata schema"))
}

/// The metadata `cargo metadata` reports for the `tests/cli.rs` fixture workspace:
/// - `alpha` (lib with a `loom` feature and matching required-feature test),
/// - `beta` (bin with a `demo` example and a dev-dependency on `alpha`),
/// - `gamma` (private lib carrying `[package.metadata] role = "script-only"`),
/// - `delta` (lib, versioned `1.2.3-beta.1+build`),
/// - `epsilon` (both a lib and a bin target).
fn fixture() -> Workspace {
    let root = fixture_root();
    let alpha_dependency = json!({
        "name": "alpha",
        "source": null,
        "req": "*",
        "kind": "dev",
        "rename": null,
        "optional": false,
        "uses_default_features": true,
        "features": [],
        "target": null,
        "registry": null,
        "path": root.join("alpha"),
    });
    workspace_from(
        &root,
        &[
            member_package(
                &root,
                "alpha",
                "0.1.0",
                &[target("alpha", "lib", &[]), target("loom-test", "test", &["loom"])],
                &json!({ "features": { "loom": [] } }),
            ),
            member_package(
                &root,
                "beta",
                "0.1.0",
                &[target("beta", "bin", &[]), target("demo", "example", &[])],
                &json!({ "dependencies": [alpha_dependency] }),
            ),
            member_package(
                &root,
                "gamma",
                "0.1.0",
                &[target("gamma", "lib", &[])],
                &json!({ "publish": [], "metadata": { "role": "script-only" } }),
            ),
            member_package(&root, "delta", "1.2.3-beta.1+build", &[target("delta", "lib", &[])], &json!({})),
            member_package(
                &root,
                "epsilon",
                "0.1.0",
                &[target("epsilon", "lib", &[]), target("epsilon", "bin", &[])],
                &json!({}),
            ),
        ],
        None,
    )
}

/// A two-member workspace whose `default-members` is just `alpha`.
fn default_members_fixture() -> Workspace {
    let root = fixture_root();
    workspace_from(
        &root,
        &[
            member_package(&root, "alpha", "0.1.0", &[target("alpha", "lib", &[])], &json!({})),
            member_package(&root, "beta", "0.1.0", &[target("beta", "bin", &[])], &json!({})),
        ],
        Some(&["alpha"]),
    )
}

/// A workspace with an on-disk root manifest; a member floor of `workspace` inherits the root floor, as cargo
/// resolves `rust-version.workspace = true`.
fn rust_version_fixture(root_floor: Option<&str>, members: &[(&str, Option<&str>)]) -> (TempDir, Workspace) {
    let directory = tempfile::tempdir().expect("a temporary directory can be created");
    let root = directory.path();
    let workspace_package = root_floor.map_or_else(String::new, |floor| format!("\n[workspace.package]\nrust-version = \"{floor}\"\n"));
    fs::write(
        root.join("Cargo.toml"),
        format!("[workspace]\nresolver = \"2\"\n{workspace_package}"),
    )
    .expect("the temporary directory is writable");
    let packages: Vec<Value> = members
        .iter()
        .map(|(name, rust_version)| {
            let rust_version = match *rust_version {
                Some("workspace") => root_floor,
                other => other,
            };
            member_package(
                root,
                name,
                "0.1.0",
                &[target(name, "lib", &[])],
                &json!({ "rust_version": rust_version }),
            )
        })
        .collect();
    let workspace = workspace_from(root, &packages, None);
    (directory, workspace)
}

fn single_package_fixture(rust_version: &str) -> (TempDir, Workspace) {
    let directory = tempfile::tempdir().expect("a temporary directory can be created");
    let root = directory.path();
    let manifest = root.join("Cargo.toml");
    fs::write(
        &manifest,
        format!("[package]\nname = \"single\"\nversion = \"0.1.0\"\nedition = \"2021\"\nrust-version = \"{rust_version}\"\n"),
    )
    .expect("the temporary directory is writable");
    let single = package(
        root,
        "single",
        "0.1.0",
        &manifest,
        &[target("single", "lib", &[])],
        &json!({ "rust_version": rust_version }),
    );
    let workspace = workspace_from(root, &[single], None);
    (directory, workspace)
}

fn package_file(directory: &TempDir, name: &str, contents: impl AsRef<[u8]>) -> String {
    let path = directory.path().join(name);
    fs::write(&path, contents).expect("the temporary directory is writable");
    path.to_str().expect("temporary paths are UTF-8 on supported test hosts").to_owned()
}

#[test]
fn once_whole_workspace_expands_to_workspace_flag() {
    dry_run(
        fixture(),
        &["--workspace", "--once", "--dry-run", "--", "cargo", "clippy", "{packages}"],
    )
    .assert_success("cargo clippy --workspace\n");
}

#[test]
fn once_implicit_default_members_expand_explicitly() {
    dry_run(default_members_fixture(), &["--once", "--dry-run", "--", "echo", "{packages}"]).assert_success("echo --package alpha@0.1.0\n");
}

#[test]
fn per_package_runs_once_per_selected_member() {
    dry_run(fixture(), &["-p", "alpha", "-p", "gamma", "--dry-run", "--", "echo", "{name}"]).assert_success("echo alpha\necho gamma\n");
}

#[test]
#[cfg_attr(miri, ignore = "uses temporary files")]
fn package_files_union_with_direct_packages_and_each_other() {
    let directory = tempfile::tempdir().expect("a temporary directory can be created");
    let first = package_file(&directory, "first.packages", "alpha\n\ngamma@0.1\n");
    let second = package_file(&directory, "second.packages", "beta\n");
    dry_run(
        fixture(),
        &[
            "--package-file",
            &first,
            "--package-file",
            &second,
            "--package",
            "delta",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ],
    )
    .assert_success("echo alpha\necho beta\necho delta\necho gamma\n");
}

#[test]
#[cfg_attr(miri, ignore = "uses temporary files")]
fn package_file_strips_one_leading_utf8_bom() {
    let directory = tempfile::tempdir().expect("a temporary directory can be created");
    let packages = package_file(&directory, "bom.packages", "\u{feff}alpha\nbeta\n");
    dry_run(fixture(), &["--package-file", &packages, "--dry-run", "--", "echo", "{name}"]).assert_success("echo alpha\necho beta\n");
}

#[test]
#[cfg_attr(miri, ignore = "uses temporary files")]
fn present_empty_package_file_is_an_explicit_empty_selection() {
    // The fixture has no root manifest on disk, so resolving `{workspace-rust-version}` would fail.
    let directory = tempfile::tempdir().expect("a temporary directory can be created");
    let packages = package_file(&directory, "empty.packages", "");
    dry_run(
        default_members_fixture(),
        &[
            "--package-file",
            &packages,
            "--dry-run",
            "--",
            "echo",
            "{name}:{workspace-rust-version}",
        ],
    )
    .assert_noop();
}

#[test]
#[cfg_attr(miri, ignore = "uses temporary files")]
fn package_file_precedence_matches_the_selection_contract() {
    let directory = tempfile::tempdir().expect("a temporary directory can be created");
    let packages = package_file(&directory, "alpha.packages", "alpha\n");
    dry_run(
        fixture(),
        &["--package-file", &packages, "--workspace", "--dry-run", "--", "echo", "{name}"],
    )
    .assert_success("echo alpha\necho beta\necho delta\necho epsilon\necho gamma\n");
    dry_run(
        fixture(),
        &["--package-file", &packages, "--none", "--dry-run", "--", "echo", "{name}"],
    )
    .assert_noop();
}

#[test]
#[cfg_attr(miri, ignore = "uses temporary files")]
fn package_file_input_errors_fail_loudly() {
    let directory = tempfile::tempdir().expect("a temporary directory can be created");
    let missing = directory.path().join("missing.packages");
    let missing = missing
        .to_str()
        .expect("temporary paths are UTF-8 on supported test hosts")
        .to_owned();
    for (packages, expected) in [
        (
            package_file(&directory, "invalid-utf8.packages", [0xFF, 0xFE]),
            &["not valid UTF-8"][..],
        ),
        (
            package_file(&directory, "malformed.packages", "alpha\n--workspace\n"),
            &["line 2", "command-line tokens"][..],
        ),
        (
            package_file(&directory, "comment.packages", "#alpha\n"),
            &["comments are not supported"][..],
        ),
        (
            package_file(&directory, "unmatched.packages", "does-not-exist\n"),
            &["did not match"][..],
        ),
        (missing, &["could not read package file"][..]),
    ] {
        dry_run(fixture(), &["--package-file", &packages, "--dry-run", "--", "echo", "{name}"]).assert_usage_error(expected);
    }
}

#[test]
fn none_is_a_successful_noop() {
    dry_run(
        fixture(),
        &[
            "--none",
            "--once",
            "--dry-run",
            "--",
            "cargo",
            "test",
            "{packages}",
            "{workspace-rust-version}",
        ],
    )
    .assert_noop();
}

#[test]
fn none_without_optional_workspace_version_is_a_successful_noop() {
    dry_run(fixture(), &["--none", "--once", "--dry-run", "--", "echo", "{packages}"]).assert_noop();
}

#[test]
fn empty_filtered_selection_skips_workspace_rust_version_resolution() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--filter",
            "metadata:does-not-exist",
            "--dry-run",
            "--",
            "echo",
            "{name}:{workspace-rust-version}",
        ],
    )
    .assert_noop();
}

#[test]
fn none_with_misused_placeholder_is_a_usage_error() {
    // Even with an empty selection, a per-package token under --once is a usage error, not a silent no-op.
    dry_run(
        fixture(),
        &["--none", "--once", "--dry-run", "--", "echo", "{name}", "{workspace-rust-version}"],
    )
    .assert_usage_error(&["{name}"]);
}

#[test]
fn version_spec_partial_matches_over_metadata() {
    dry_run(fixture(), &["-p", "alpha@0.1", "--dry-run", "--", "echo", "{spec}"]).assert_success("echo alpha@0.1.0\n");
}

#[test]
fn version_spec_mismatch_is_a_usage_error_over_metadata() {
    dry_run(fixture(), &["-p", "alpha@9.9.9", "--dry-run", "--", "echo", "{name}"]).assert_usage_error(&["did not match"]);
}

#[test]
fn prerelease_version_spec_matches_exactly_over_metadata() {
    // Exact prerelease matches; build metadata is ignored on the qualifier.
    dry_run(fixture(), &["-p", "delta@1.2.3-beta.1", "--dry-run", "--", "echo", "{spec}"])
        .assert_success("echo delta@1.2.3-beta.1+build\n");
    // No prerelease, a different prerelease, and mismatched build metadata do not match.
    for spec in ["delta@1.2.3", "delta@1.2.3-beta", "delta@1.2.3-beta.1+wrong"] {
        dry_run(fixture(), &["-p", spec, "--dry-run", "--", "echo", "{name}"]).assert_usage_error(&["did not match"]);
    }
}

#[test]
fn malformed_version_spec_is_rejected_over_metadata() {
    // Malformed qualifiers match no member instead of resolving `alpha` through their well-formed prefix.
    for spec in ["alpha@0.1.0-", "alpha@0.1.0+", "alpha@01.0.0"] {
        dry_run(fixture(), &["-p", spec, "--dry-run", "--", "echo", "{name}"]).assert_usage_error(&["did not match"]);
    }
}

#[test]
fn multiple_filters_intersect() {
    // `lib` matches {alpha, delta, epsilon, gamma} and `bin` matches {beta, epsilon}; only epsilon has both.
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--filter",
            "lib",
            "--filter",
            "bin",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ],
    )
    .assert_success("echo epsilon\n");
}

#[test]
fn boolean_filter_supports_grouped_or() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--filter",
            "publishable and (feature:loom or target-kind:bin)",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ],
    )
    .assert_success("echo alpha\necho beta\necho epsilon\n");
}

#[test]
fn richer_package_predicates_use_cargo_metadata() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--filter",
            "target-kind:example",
            "--filter",
            "publishable",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ],
    )
    .assert_success("echo beta\n");
}

#[test]
fn publishable_filter_excludes_publish_false() {
    dry_run(
        fixture(),
        &[
            "-p",
            "alpha",
            "-p",
            "gamma",
            "--filter",
            "publishable",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ],
    )
    .assert_success("echo alpha\n");
}

#[test]
fn multiple_negated_filters_intersect() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--filter",
            "not bin",
            "--filter",
            "not metadata:role=script-only",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ],
    )
    .assert_success("echo alpha\necho delta\n");
}

#[test]
fn filter_lib_drops_bin_only_member() {
    dry_run(fixture(), &["--workspace", "--filter", "lib", "--dry-run", "--", "tool", "{name}"])
        .assert_success("tool alpha\ntool delta\ntool epsilon\ntool gamma\n");
}

#[test]
fn negated_metadata_filter_drops_matching_member() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--filter",
            "not metadata:role=script-only",
            "--dry-run",
            "--",
            "tool",
            "{name}",
        ],
    )
    .assert_success("tool alpha\ntool beta\ntool delta\ntool epsilon\n");
}

#[test]
fn exclude_requires_workspace() {
    let error =
        parse(&["-p", "alpha", "--exclude", "beta", "--dry-run", "--", "echo", "{name}"]).expect_err("`--exclude` requires `--workspace`");
    assert_eq!(error.exit_code(), 2);
    assert!(error.render().to_string().contains("--workspace"), "{error}");
}

#[test]
fn exclude_with_workspace_removes_member() {
    dry_run(
        fixture(),
        &["--workspace", "--exclude", "beta", "--dry-run", "--", "echo", "{name}"],
    )
    .assert_success("echo alpha\necho delta\necho epsilon\necho gamma\n");
}

#[test]
fn chdir_shows_crate_root_in_dry_run() {
    let directory = display_arg(&fixture_root().join("alpha").to_string_lossy());
    dry_run(fixture(), &["-p", "alpha", "--chdir", "--dry-run", "--", "echo", "{name}"])
        .assert_success(&format!("(cd {directory}) echo alpha\n"));
}

#[test]
fn chdir_with_once_is_a_usage_error() {
    dry_run(
        fixture(),
        &["--workspace", "--chdir", "--once", "--dry-run", "--", "echo", "{packages}"],
    )
    .assert_usage_error(&["failed to build command plan", "--chdir", "--once"]);
}

#[test]
fn per_target_mode_filters_required_features_and_substitutes_target() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--each-target",
            "test",
            "--target-filter",
            "required-feature:loom",
            "--dry-run",
            "--",
            "echo",
            "{name}::{target}",
        ],
    )
    .assert_success("echo alpha::loom-test\n");
}

#[test]
fn per_target_rejects_unknown_kind() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--each-target",
            "unknown-kind",
            "--dry-run",
            "--",
            "echo",
            "{target}",
        ],
    )
    .assert_usage_error(&["invalid target kind"]);
}

#[test]
fn per_target_and_once_are_mutually_exclusive() {
    let error = parse(&[
        "--workspace",
        "--each-target",
        "test",
        "--once",
        "--dry-run",
        "--",
        "echo",
        "{target}",
    ])
    .expect_err("`--each-target` conflicts with `--once`");
    assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
    assert_eq!(error.exit_code(), 2);
}

#[test]
fn unknown_selector_is_a_usage_error() {
    dry_run(fixture(), &["-p", "does-not-exist", "--dry-run", "--", "echo", "{name}"])
        .assert_usage_error(&["failed to resolve package selection", "did not match"]);
}

#[test]
fn bad_filter_expression_is_a_usage_error() {
    dry_run(
        fixture(),
        &["--workspace", "--filter", "nonsense", "--dry-run", "--", "echo", "{name}"],
    )
    .assert_usage_error(&["> invalid filter expression", "invalid filter expression `nonsense`"]);
}

#[test]
fn metadata_load_error_has_exact_run_context() {
    let manifest = PathBuf::from("missing").join("Cargo.toml");
    let manifest_argument = manifest.to_str().expect("a literal relative path is UTF-8");
    let args = parse(&[
        "--manifest-path",
        manifest_argument,
        "--workspace",
        "--dry-run",
        "--",
        "echo",
        "{name}",
    ])
    .expect("scenario arguments are valid command-line syntax");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let result = run_to(
        &args,
        |path| {
            assert_eq!(path, Some(manifest.as_path()));
            Err(LoadMetadataError::caused_by(io::Error::other("manifest not found")).into())
        },
        |_, _, _, _| panic!("a failed workspace load must not execute"),
        &mut stdout,
        &mut stderr,
    );
    assert_eq!(crate::finish(result, &mut stderr), ExitCode::from(2));
    assert_eq!(stdout, Vec::<u8>::new());
    let stderr = String::from_utf8(stderr).expect("cargo-each renders UTF-8 diagnostics");
    assert!(stderr.contains("> failed to load workspace"), "{stderr}");
    assert!(stderr.contains("manifest not found"), "{stderr}");
}

#[test]
fn executes_command_and_propagates_success() {
    let mut runs = Vec::new();
    let outcome = execute_scripted(
        fixture(),
        &["--workspace", "--once", "--", "cargo", "--version"],
        |invocation, timeout| {
            assert_eq!(timeout, None);
            runs.push(invocation.argv.clone());
            exited(0)
        },
    );
    outcome.assert_success("");
    assert_eq!(runs, [["cargo", "--version"]]);
}

#[test]
fn executes_command_and_propagates_failure() {
    let outcome = execute_scripted(
        fixture(),
        &["-p", "alpha", "--", "cargo", "this-subcommand-does-not-exist"],
        |_, _| exited(101),
    );
    assert_eq!(outcome.code, ExitCode::from(101));
    assert_eq!(outcome.stdout, "");
}

#[test]
fn fail_fast_propagates_exact_child_status() {
    let outcome = execute_scripted(fixture(), &["-p", "alpha", "--", "tool"], |_, _| exited(37));
    assert_eq!(outcome.code, ExitCode::from(37));
    assert_eq!(outcome.stderr, "cargo each: alpha\n");
}

#[test]
fn chdir_executes_from_crate_root() {
    // Inspect the command the production launcher hands to the OS, then fail the spawn instead of running it.
    let alpha = fixture_root().join("alpha");
    let outcome = execute_scripted(fixture(), &["-p", "alpha", "--chdir", "--", "tool"], |invocation, _| {
        run_streamed_with(invocation, |command| {
            assert_eq!(command.get_current_dir(), Some(alpha.as_path()));
            Err("captured before spawn".to_owned())
        })
    });
    assert_eq!(outcome.code, ExitCode::from(2));
    assert_eq!(outcome.stdout, "");
    assert_eq!(
        outcome.stderr,
        "cargo each: alpha\ncargo each: failed to spawn `tool`: captured before spawn\n"
    );
}

#[test]
fn keep_going_runs_all_members_then_fails() {
    // Every member runs although each fails; the overall exit is a flat 1, not a child's exit code.
    let mut runs = Vec::new();
    let outcome = execute_scripted(
        fixture(),
        &["-p", "alpha", "-p", "gamma", "--keep-going", "--", "tool", "{name}"],
        |invocation, _| {
            runs.push(invocation.argv.clone());
            exited(37)
        },
    );
    assert_eq!(outcome.code, ExitCode::FAILURE);
    assert_eq!(runs, [["tool", "alpha"], ["tool", "gamma"]]);
}

#[test]
fn keep_going_treats_spawn_failure_as_invocation_failure() {
    let outcome = execute_scripted(
        fixture(),
        &["-p", "alpha", "-p", "gamma", "--keep-going", "--", "missing-tool", "{name}"],
        |invocation, _| run_streamed_with(invocation, |_| Err("program not found".to_owned())),
    );
    assert_eq!(outcome.code, ExitCode::FAILURE);
    assert_eq!(
        outcome.stderr,
        "cargo each: alpha\ncargo each: failed to spawn `missing-tool`: program not found\n\
         cargo each: gamma\ncargo each: failed to spawn `missing-tool`: program not found\n"
    );
}

#[test]
fn spawn_failure_without_keep_going_is_a_usage_error() {
    let outcome = execute_scripted(fixture(), &["-p", "alpha", "-p", "gamma", "--", "missing-tool"], |invocation, _| {
        run_streamed_with(invocation, |_| Err("program not found".to_owned()))
    });
    assert_eq!(outcome.code, ExitCode::from(2));
    assert_eq!(
        outcome.stderr,
        "cargo each: alpha\ncargo each: failed to spawn `missing-tool`: program not found\n"
    );
}

#[test]
fn fail_fast_stops_before_running_later_members() {
    let mut runs = 0;
    let outcome = execute_scripted(fixture(), &["-p", "alpha", "-p", "gamma", "--", "tool"], |_, _| {
        runs += 1;
        exited(101)
    });
    assert_eq!(outcome.code, ExitCode::from(101));
    assert_eq!(runs, 1);
    assert_eq!(outcome.stderr, "cargo each: alpha\n");
}

#[test]
fn dry_run_quotes_arguments_with_whitespace() {
    dry_run(fixture(), &["--workspace", "--once", "--dry-run", "--", "echo", "a b"]).assert_success("echo \"a b\"\n");
}

#[test]
fn once_with_filter_uses_explicit_packages_not_workspace() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--filter",
            "lib",
            "--once",
            "--dry-run",
            "--",
            "cargo",
            "x",
            "{packages}",
        ],
    )
    .assert_success("cargo x --package alpha@0.1.0 --package delta@1.2.3-beta.1+build --package epsilon@0.1.0 --package gamma@0.1.0\n");
}

#[test]
fn once_with_boolean_filter_uses_explicit_packages_not_workspace() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--filter",
            "feature:loom",
            "--once",
            "--dry-run",
            "--",
            "cargo",
            "x",
            "{packages}",
        ],
    )
    .assert_success("cargo x --package alpha@0.1.0\n");
}

#[test]
fn once_with_negated_filter_uses_explicit_packages_not_workspace() {
    dry_run(
        fixture(),
        &[
            "--workspace",
            "--filter",
            "not metadata:role=script-only",
            "--once",
            "--dry-run",
            "--",
            "cargo",
            "x",
            "{packages}",
        ],
    )
    .assert_success("cargo x --package alpha@0.1.0 --package beta@0.1.0 --package delta@1.2.3-beta.1+build --package epsilon@0.1.0\n");
}

#[test]
fn dep_filter_selects_member_with_declared_dependency() {
    dry_run(
        fixture(),
        &["--workspace", "--filter", "dep:alpha", "--dry-run", "--", "echo", "{name}"],
    )
    .assert_success("echo beta\n");
}

#[test]
fn bare_invocation_runs_only_default_members() {
    dry_run(default_members_fixture(), &["--dry-run", "--", "echo", "{name}"]).assert_success("echo alpha\n");
}

#[test]
#[cfg_attr(miri, ignore = "reads a temporary root manifest")]
fn workspace_rust_version_expands_in_all_modes_and_accepts_lower_members() {
    let (_directory, workspace) = rust_version_fixture(Some("1.80"), &[("alpha", Some("1.70")), ("beta", Some("workspace"))]);
    dry_run(
        workspace.clone(),
        &["--workspace", "--dry-run", "--", "echo", "{name}:{workspace-rust-version}"],
    )
    .assert_success("echo alpha:1.80\necho beta:1.80\n");
    dry_run(
        workspace.clone(),
        &[
            "--workspace",
            "--each-target",
            "lib",
            "--dry-run",
            "--",
            "echo",
            "{target}:{workspace-rust-version}",
        ],
    )
    .assert_success("echo alpha:1.80\necho beta:1.80\n");
    dry_run(
        workspace,
        &[
            "--package",
            "alpha",
            "--once",
            "--dry-run",
            "--",
            "echo",
            "{workspace-rust-version}",
        ],
    )
    .assert_success("echo 1.80\n");
}

#[test]
#[cfg_attr(miri, ignore = "reads a temporary root manifest")]
fn workspace_rust_version_validation_is_lazy() {
    let (_directory, workspace) = rust_version_fixture(Some("1.80"), &[("alpha", Some("1.70")), ("beta", None)]);
    dry_run(workspace.clone(), &["--workspace", "--dry-run", "--", "echo", "{name}"]).assert_success("echo alpha\necho beta\n");
    dry_run(
        workspace,
        &[
            "--package",
            "alpha",
            "--once",
            "--dry-run",
            "--",
            "echo",
            "{workspace-rust-version}",
        ],
    )
    .assert_usage_error(&["workspace member `beta` does not expose a resolved `rust-version`"]);
}

#[test]
#[cfg_attr(miri, ignore = "reads a temporary root manifest")]
fn workspace_rust_version_rejects_newer_members() {
    let (_directory, workspace) = rust_version_fixture(Some("1.80"), &[("alpha", Some("1.81")), ("beta", Some("1.70"))]);
    dry_run(
        workspace,
        &["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"],
    )
    .assert_usage_error(&["workspace member `alpha` requires Rust 1.81.0, newer than the root floor 1.80"]);
}

#[test]
#[cfg_attr(miri, ignore = "reads a temporary root manifest")]
fn workspace_rust_version_is_empty_without_a_root_floor_and_rejects_an_invalid_floor() {
    let (_missing, workspace) = rust_version_fixture(None, &[("alpha", Some("1.70"))]);
    let outcome = dry_run(
        workspace,
        &[
            "--workspace",
            "--once",
            "--dry-run",
            "--",
            "workspace-rust-version={workspace-rust-version}",
        ],
    );
    outcome.assert_success("workspace-rust-version=\n");
    assert_eq!(outcome.stderr, "");

    let (_invalid, workspace) = rust_version_fixture(Some("2.0"), &[("alpha", Some("1.70"))]);
    dry_run(workspace.clone(), &["--workspace", "--dry-run", "--", "echo", "{name}"]).assert_success("echo alpha\n");
    dry_run(
        workspace,
        &["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"],
    )
    .assert_usage_error(&["root Rust version `2.0` is invalid", "Rust 1.x"]);
}

#[test]
#[cfg_attr(miri, ignore = "reads a temporary root manifest")]
fn absent_workspace_rust_version_is_empty_even_when_members_have_no_floor() {
    let (_directory, workspace) = rust_version_fixture(None, &[("alpha", None)]);
    let outcome = dry_run(
        workspace,
        &[
            "--workspace",
            "--once",
            "--dry-run",
            "--",
            "workspace-rust-version={workspace-rust-version}",
        ],
    );
    outcome.assert_success("workspace-rust-version=\n");
    assert_eq!(outcome.stderr, "");
}

#[test]
#[cfg_attr(miri, ignore = "reads a temporary root manifest")]
fn workspace_rust_version_substitutes_when_declared() {
    let (_directory, workspace) = rust_version_fixture(Some("1.80"), &[("alpha", Some("workspace"))]);
    let outcome = dry_run(
        workspace,
        &["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"],
    );
    outcome.assert_success("echo 1.80\n");
    assert_eq!(outcome.stderr, "");
}

#[test]
#[cfg_attr(miri, ignore = "reads a temporary root manifest")]
fn workspace_rust_version_does_not_absorb_invalid_configuration() {
    let (_invalid, workspace) = rust_version_fixture(Some("2.0"), &[("alpha", Some("1.70"))]);
    dry_run(
        workspace,
        &["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"],
    )
    .assert_usage_error(&["root Rust version `2.0` is invalid", "Rust 1.x"]);

    let (_missing_member, workspace) = rust_version_fixture(Some("1.80"), &[("alpha", Some("workspace")), ("beta", None)]);
    dry_run(
        workspace,
        &["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"],
    )
    .assert_usage_error(&["workspace member `beta` does not expose a resolved `rust-version`"]);
}

#[test]
#[cfg_attr(miri, ignore = "reads a temporary root manifest")]
fn workspace_rust_version_uses_root_package_for_single_package_repository() {
    let (_directory, workspace) = single_package_fixture("1.75");
    dry_run(workspace, &["--once", "--dry-run", "--", "echo", "{workspace-rust-version}"]).assert_success("echo 1.75\n");
}

#[test]
fn once_rejects_jobs_greater_than_one() {
    dry_run(
        fixture(),
        &["--workspace", "--once", "--jobs", "2", "--dry-run", "--", "echo", "{packages}"],
    )
    .assert_usage_error(&["--jobs", "--once"]);
}

#[test]
fn jobs_help_documents_auto_and_default() {
    let help = parse(&["--help"]).expect_err("`--help` stops parsing to display help");
    assert_eq!(help.kind(), ErrorKind::DisplayHelp);
    assert_eq!(help.exit_code(), 0);
    let help = help.render().to_string();
    for fragment in ["--jobs <N|auto>", "available parallelism", "Defaults to 1"] {
        assert!(help.contains(fragment), "missing {fragment:?} in help: {help}");
    }
}

#[test]
fn auto_jobs_is_accepted() {
    let options = ["--workspace", "--jobs", "auto", "--dry-run", "--", "echo", "{name}"];
    // `auto` asks the host; a host that cannot answer must reject the flag rather than guess.
    if let Ok(detected) = std::thread::available_parallelism() {
        assert_eq!(
            parse(&options).expect("`--jobs auto` parses when parallelism is detectable").jobs,
            detected
        );
        dry_run(fixture(), &options).assert_success("echo alpha\necho beta\necho delta\necho epsilon\necho gamma\n");
    } else {
        let error = parse(&options).expect_err("`--jobs auto` cannot resolve without detectable parallelism");
        assert_eq!(error.kind(), ErrorKind::ValueValidation);
    }
}

#[test]
fn inline_json_records_preserve_order_duplicates_and_substitute_string_fields() {
    json_dry_run(&[
        "--json-lines",
        "{\"package\":\"alpha\",\"test\":\"one\"}\n{\"package\":\"beta\",\"test\":\"two\"}\n{\"package\":\"alpha\",\"test\":\"one\"}",
        "--dry-run",
        "--",
        "echo",
        "{json:package}:{json:test}",
    ])
    .assert_success("echo alpha:one\necho beta:two\necho alpha:one\n");
}

#[test]
fn json_dry_run_escapes_control_characters_quotes_and_backslashes() {
    json_dry_run(&[
        "--json-lines",
        "{\"value\":\"first\\nsecond\\t\\\"quoted\\\"\\\\path\"}",
        "--dry-run",
        "--",
        "echo",
        "{json:value}",
    ])
    .assert_success("echo \"first\\nsecond\\t\\\"quoted\\\"\\\\path\"\n");
}

#[test]
#[cfg_attr(miri, ignore = "uses temporary files")]
fn json_line_files_follow_inline_records_and_need_no_workspace() {
    let directory = tempfile::tempdir().expect("a temporary directory can be created");
    let records = package_file(&directory, "records.jsonl", "\u{feff}{\"value\":\"file\"}\n\n");
    json_dry_run(&[
        "--json-lines",
        "{\"value\":\"inline\"}",
        "--json-lines-file",
        &records,
        "--dry-run",
        "--",
        "echo",
        "{json:value}",
    ])
    .assert_success("echo inline\necho file\n");
}

#[test]
fn empty_json_input_is_a_successful_noop() {
    let outcome = json_dry_run(&["--json-lines", "\n", "--", "rustc", "--version"]);
    outcome.assert_success("");
    assert_eq!(outcome.stderr, "cargo each: JSON input resolved to no work; nothing to do\n");
}

#[test]
fn json_input_rejects_invalid_records_fields_and_placeholders_before_execution() {
    for (input, command, expected) in [
        ("{bad", "{json:value}", "invalid JSON"),
        ("[]", "{json:value}", "must be an object"),
        ("{\"other\":\"value\"}", "{json:value}", "field is missing"),
        ("{\"value\":1}", "{json:value}", "field is not a string"),
        ("{\"value\":\"ok\"}", "{json:value", "missing its closing"),
        ("{\"value\":\"ok\"}", "{name}", "not valid in JSON-record mode"),
    ] {
        json_dry_run(&["--json-lines", input, "--dry-run", "--", "echo", command]).assert_usage_error(&[expected]);
    }
}

#[test]
fn json_input_rejects_workspace_selection_options() {
    json_dry_run(&[
        "--json-lines",
        "{\"value\":\"ok\"}",
        "--workspace",
        "--dry-run",
        "--",
        "echo",
        "{json:value}",
    ])
    .assert_usage_error(&["cannot be combined with `--workspace`"]);
}
