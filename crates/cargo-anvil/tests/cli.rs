// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(not(miri))] // miri can't spawn subprocesses or do the FS ops these tests need.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "panic-on-failure idioms are appropriate in tests"
)]

//! End-to-end tests that spawn the real `cargo-anvil` binary via
//! `assert_cmd`. These exercise the process-boundary glue (`main`,
//! `run`, argv parsing, backend autodetection from a real `git`
//! remote) that the in-process `run_update` tests deliberately bypass.
//!
//! Exploratory: added to measure what additional coverage spawn-based
//! integration tests contribute over the in-process suite.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command as StdCommand;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt as _;
use predicates::str::contains;
use tempfile::TempDir;

/// Write `contents` to `path`, creating parent directories as needed.
fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

/// A minimal two-file workspace: a virtual `[workspace]` root plus one
/// member crate. anvil synthesizes everything else.
fn workspace() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write(
        &root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
    );
    write(
        &root.join("crates/alpha/Cargo.toml"),
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(&root.join("crates/alpha/src/lib.rs"), "");
    tmp
}

/// Spawn `cargo-anvil anvil <args…>` in `dir`. The leading `anvil`
/// token mimics how cargo invokes the subcommand.
fn anvil(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::cargo_bin("cargo-anvil").expect("cargo-anvil binary should build");
    cmd.current_dir(dir).arg("anvil").args(args);
    cmd
}

/// Initialize a git repo in `dir` with the given `origin` remote URL.
fn git_init_with_origin(dir: &Path, origin: &str) {
    for args in [vec!["init"], vec!["remote", "add", "origin", origin]] {
        let status = StdCommand::new("git")
            .args(&args)
            .current_dir(dir)
            .status()
            .expect("git should be on PATH");
        assert!(status.success(), "git {args:?} failed");
    }
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let relative = entry.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            (relative, std::fs::read(entry.path()).unwrap())
        })
        .collect()
}

#[test]
fn version_flag_prints_version() {
    let tmp = TempDir::new().unwrap();
    anvil(tmp.path(), &["--version"])
        .assert()
        .success()
        .stdout(contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn help_flag_succeeds_and_describes_backends() {
    let tmp = TempDir::new().unwrap();
    anvil(tmp.path(), &["--help"])
        .assert()
        .success()
        .stdout(contains("--backend"))
        .stdout(contains("--no-backends"));
}

#[test]
fn invalid_backend_name_is_rejected() {
    let ws = workspace();
    anvil(ws.path(), &["--backend", "gitlab"])
        .assert()
        .failure()
        .stderr(contains("gitlab"));
}

#[test]
fn dry_run_on_fresh_workspace_reports_changes_and_exits_1() {
    let ws = workspace();
    anvil(ws.path(), &["--no-backends", "--dry-run"]).assert().failure().code(1);
    // Dry-run must not have written anything.
    assert!(!ws.path().join(".anvil/anvil.just").exists());
}

#[test]
fn apply_writes_files_then_dry_run_is_clean() {
    let ws = workspace();
    let canonical_root = ws.path().canonicalize().expect("temporary workspace path should canonicalize");
    // First apply: writes the managed tree, exits 0.
    anvil(ws.path(), &["--no-backends"])
        .assert()
        .success()
        .stdout(contains("Will create"))
        .stdout(contains(format!("repo_root={}", canonical_root.display())))
        .stdout(predicates::str::contains("INFO").not())
        .stdout(predicates::str::contains("cargo_anvil::run").not());
    assert!(ws.path().join(".anvil/anvil.just").is_file());
    assert!(ws.path().join(".anvil/checks.just").is_file());
    assert!(ws.path().join(".anvil/groups.just").is_file());
    assert!(ws.path().join(".anvil/helpers.just").is_file());
    assert!(ws.path().join(".anvil/setup.just").is_file());
    assert!(ws.path().join(".anvil/container.just").is_file());
    assert!(ws.path().join(".anvil/manifest.toml").is_file());

    // Second dry-run against the now-up-to-date tree: no changes, exit 0.
    anvil(ws.path(), &["--no-backends", "--dry-run"]).assert().success();
}

#[test]
fn root_workspace_preserves_an_adopter_owned_working_directory_setting() {
    let ws = workspace();
    git_init_with_origin(ws.path(), "https://github.com/example/repo.git");
    let recipe = "set working-directory := \".\"\n\nrepo-probe:\n    @git rev-parse --show-prefix\n";
    write(&ws.path().join("Justfile"), recipe);
    anvil(ws.path(), &["--no-backends"]).assert().success();
    assert!(std::fs::read_to_string(ws.path().join("Justfile")).unwrap().starts_with(recipe));
    Command::new("just")
        .current_dir(ws.path())
        .arg("repo-probe")
        .assert()
        .success()
        .stdout("\n");
    anvil(ws.path(), &["--no-backends", "--dry-run"]).assert().success();
}

#[test]
fn nested_workspace_requires_migrating_an_adopter_owned_working_directory_setting() {
    let ws = TempDir::new().unwrap();
    write(
        &ws.path().join("sources/Rust/Cargo.toml"),
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(&ws.path().join("sources/Rust/src/lib.rs"), "");
    git_init_with_origin(ws.path(), "https://github.com/example/repo.git");
    let setting = "set working-directory := \".\"\n";
    write(
        &ws.path().join("Justfile"),
        &format!(
            "{setting}\n[working-directory: justfile_directory()]\nrepo-probe:\n    @git rev-parse --show-prefix\n\nworkspace-probe:\n    @git rev-parse --show-prefix\n"
        ),
    );
    anvil(ws.path(), &["--no-backends"]).assert().success();
    Command::new("just")
        .current_dir(ws.path())
        .arg("--list")
        .assert()
        .failure()
        .stderr(contains("working-directory"));

    let justfile = std::fs::read_to_string(ws.path().join("Justfile")).unwrap();
    write(&ws.path().join("Justfile"), &justfile.replacen(setting, "", 1));
    for (recipe, prefix) in [("repo-probe", "\n"), ("workspace-probe", "sources/Rust/\n")] {
        Command::new("just")
            .current_dir(ws.path())
            .arg(recipe)
            .assert()
            .success()
            .stdout(prefix);
    }
    anvil(ws.path(), &["--no-backends", "--dry-run"]).assert().success();
}

#[test]
fn dry_run_fails_when_only_the_lockfile_is_stale() {
    let ws = workspace();
    anvil(ws.path(), &["--no-backends"]).assert().success();
    let lock_path = ws.path().join(".anvil/manifest.toml");
    let current = std::fs::read_to_string(&lock_path).unwrap();
    let stale = current.replace(
        current.lines().find(|line| line.starts_with("catalog_checksum = ")).unwrap(),
        "catalog_checksum = \"sha256:stale\"",
    );
    std::fs::write(&lock_path, &stale).unwrap();

    anvil(ws.path(), &["--no-backends", "--dry-run"])
        .assert()
        .failure()
        .code(1)
        .stdout(contains(".anvil/manifest.toml"));

    assert_eq!(std::fs::read_to_string(lock_path).unwrap(), stale);
}

#[test]
fn dry_run_refusal_exits_1_without_writing() {
    let ws = workspace();
    anvil(ws.path(), &["--no-backends"]).assert().success();
    write(&ws.path().join(".delta.toml"), "not = [valid toml");
    let before = snapshot_tree(ws.path());

    anvil(ws.path(), &["--no-backends", "--dry-run"])
        .assert()
        .failure()
        .code(1)
        .stdout(contains("Refused: 1 item(s)"))
        .stdout(contains("Refused to manage .delta.toml"));

    assert_eq!(snapshot_tree(ws.path()), before, "dry-run refusal must not modify the workspace");
}

#[test]
fn autodetect_github_backend_from_git_origin() {
    let ws = workspace();
    git_init_with_origin(ws.path(), "https://github.com/example/repo.git");
    // No --backend / --no-backends: anvil autodetects github from origin.
    // Fresh workspace ⇒ changes ⇒ dry-run exits 1, and the github
    // workflow files appear in the plan.
    anvil(ws.path(), &["--dry-run"])
        .assert()
        .failure()
        .code(1)
        .stdout(contains(".github/workflows/anvil-pr.yml"));
}

#[test]
fn apply_with_autodetected_github_backend_writes_workflows() {
    let ws = workspace();
    git_init_with_origin(ws.path(), "https://github.com/example/repo.git");
    // Apply (not dry-run) so the process exits 0 via a normal `main`
    // return: the autodetect-success path is exercised AND its coverage
    // is flushed (a `--dry-run` run would `process::exit(1)` and drop the
    // profile on Windows).
    anvil(ws.path(), &[]).assert().success();
    assert!(ws.path().join(".github/workflows/anvil-pr.yml").is_file());
}

#[test]
fn autodetect_fails_for_unrecognized_origin_host() {
    let ws = workspace();
    git_init_with_origin(ws.path(), "https://gitlab.com/example/repo.git");
    anvil(ws.path(), &["--dry-run"]).assert().failure().stderr(contains("autodetect"));
}

#[test]
fn autodetect_fails_without_origin_remote() {
    let ws = workspace();
    let status = StdCommand::new("git")
        .arg("init")
        .current_dir(ws.path())
        .status()
        .expect("git should be on PATH");
    assert!(status.success());
    anvil(ws.path(), &["--dry-run"]).assert().failure();
}

#[test]
fn missing_git_returns_an_error_instead_of_panicking() {
    let ws = workspace();
    anvil(ws.path(), &["--dry-run"])
        .env("PATH", "")
        .assert()
        .failure()
        .stderr(contains("failed to invoke `git config`"))
        .stderr(contains("panicked").not());
}
