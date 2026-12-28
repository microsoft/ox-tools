// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![cfg(not(miri))] // miri can't sandbox FS ops these tests do (TempDir, assert_cmd, etc.)
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "panic-on-failure idioms are appropriate in tests"
)]

//! Schema validation for emitted files.
//!
//! Each test generates the full output of `cargo anvil` for a
//! particular backend into a tempdir, then runs an external schema
//! validator (`actionlint`, `taplo`, `just`) over the relevant files.
//!
//! If the validator isn't installed, the test is skipped — never failed.
//! in cloud workflows we enforce installation via the `anvil-tools-install` recipe;
//! locally the test suite degrades gracefully.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration tests favor concise assertions over Result plumbing"
)]

use std::path::Path;
use std::process::{Command, Output};

use cargo_anvil::test_support::{Cli, run_update};
use tempfile::TempDir;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn empty_workspace() -> TempDir {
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

fn run_with_backend(backend: &str) -> TempDir {
    let tmp = empty_workspace();
    let args = Cli {
        backends: vec![backend.to_owned()],
        no_backends: false,
        dry_run: false,
        force: false,
    };
    run_update(&cargo_anvil::Catalog::anvil(), &args, tmp.path()).unwrap();
    tmp
}

fn try_run(cmd: &mut Command) -> Option<Output> {
    match cmd.output() {
        Ok(o) => Some(o),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => panic!("unexpected error spawning validator: {e}"),
    }
}

#[test]
fn taplo_validates_emitted_toml_files() {
    let tmp = run_with_backend("github");
    let mut cmd = Command::new("taplo");
    cmd.args([
        "check",
        "Cargo.toml",
        "deny.toml",
        "rustfmt.toml",
        ".delta.toml",
        ".anvil/manifest.toml",
    ])
    .current_dir(tmp.path());

    let Some(out) = try_run(&mut cmd) else {
        eprintln!("skipping: taplo not installed");
        return;
    };
    assert!(
        out.status.success(),
        "taplo rejected emitted TOML:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn actionlint_validates_emitted_workflows() {
    let tmp = run_with_backend("github");
    let mut workflows = std::fs::read_dir(tmp.path().join(".github/workflows"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "yml" || extension == "yaml"))
        .collect::<Vec<_>>();
    workflows.sort();
    assert!(!workflows.is_empty(), "the GitHub backend must emit workflows to validate");
    let mut cmd = Command::new("actionlint");
    cmd.args(workflows).current_dir(tmp.path());
    let Some(out) = try_run(&mut cmd) else {
        eprintln!("skipping: actionlint not installed");
        return;
    };
    assert!(
        out.status.success(),
        "actionlint rejected emitted workflows:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn just_lists_emitted_recipes() {
    let tmp = run_with_backend("github");
    let mut cmd = Command::new("just");
    cmd.args(["--justfile", "Justfile", "--list"]).current_dir(tmp.path());
    let Some(out) = try_run(&mut cmd) else {
        eprintln!("skipping: just not installed");
        return;
    };
    assert!(
        out.status.success(),
        "just --list failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let listing = String::from_utf8_lossy(&out.stdout);
    for (recipe, summary) in [
        (
            "anvil-full",
            "# Run both pull-request and scheduled tiers across the full workspace.",
        ),
        ("anvil-pr", "# Run every pull-request check group."),
        ("anvil-pr-fast", "# Run pull-request static analysis and repository policy checks."),
        (
            "anvil-pr-miri",
            "# Run pull-request Miri checks when changed Rust files contain `unsafe`.",
        ),
        ("anvil-pr-msrv", "# Run pull-request compatibility tests under the declared MSRV."),
        ("anvil-pr-mutants", "# Run pull-request mutation testing for changed code."),
        (
            "anvil-pr-release",
            "# Observe release checks without failing pull-request validation.",
        ),
        ("anvil-pr-slow", "# Run all slow pull-request groups sequentially."),
        ("anvil-pr-test", "# Run pull-request tests, coverage, doctests, and examples."),
        ("anvil-scheduled", "# Run every scheduled check group across the full workspace."),
        (
            "anvil-scheduled-advisories",
            "# Recheck external advisories, dependency risk, and evolving lints.",
        ),
        (
            "anvil-scheduled-exhaustive",
            "# Run full mutation, feature-combination, and benchmark checks.",
        ),
        (
            "anvil-scheduled-runtime-analysis",
            "# Run full-workspace Miri, Careful, and Loom checks on the schedule.",
        ),
        (
            "anvil-scheduled-test",
            "# Run full-workspace tests, coverage, doctests, and examples.",
        ),
    ] {
        let found = listing.lines().any(|line| {
            let line = line.trim();
            line.starts_with(recipe) && line.contains(summary)
        });
        assert!(found, "`just --list` did not contain '{recipe}\\s+{summary}':\n{listing}");
    }
}

#[test]
fn emitted_powershell_scripts_disable_profiles() {
    let tmp = run_with_backend("github");
    let mut script_count = 0;
    let mut workflow_shell_count = 0;
    for entry in walkdir::WalkDir::new(tmp.path()) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let contents = std::fs::read_to_string(entry.path()).unwrap();
        assert!(
            !contents.contains("[script(\"pwsh\")]"),
            "{} contains a profile-loading PowerShell script attribute",
            entry.path().display()
        );
        assert!(
            !contents.lines().any(|line| line.trim() == "shell: pwsh"),
            "{} contains a profile-loading GitHub Actions PowerShell shell",
            entry.path().display()
        );
        script_count += contents.matches("[script(\"pwsh\", \"-NoProfile\")]").count();
        workflow_shell_count += contents.matches("shell: pwsh -NoProfile").count();
    }
    assert!(script_count > 0, "expected emitted PowerShell script recipes");
    assert!(workflow_shell_count > 0, "expected an emitted GitHub Actions PowerShell shell");
}

#[test]
fn ado_yaml_emitted_files_have_consistent_indent() {
    let tmp = run_with_backend("ado");
    let mut count = 0_usize;
    for entry in [tmp.path().join(".pipelines"), tmp.path().join(".anvil/ado")]
        .into_iter()
        .flat_map(walkdir::WalkDir::new)
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|s| s == "yml"))
    {
        count += 1;
        let text = std::fs::read_to_string(entry.path()).unwrap();
        assert!(!text.contains('\t'), "tab indentation in {}", entry.path().display());
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let indent = line.len() - line.trim_start_matches(' ').len();
            assert_eq!(
                indent % 2,
                0,
                "non-aligned indent ({indent} spaces) in {}: {line}",
                entry.path().display()
            );
        }
    }
    assert!(count >= 11, "expected at least 11 emitted ADO yml files, got {count}");
}
