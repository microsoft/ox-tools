// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![cfg(not(miri))] // miri cannot sandbox the filesystem and process operations used here.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "panic-on-failure idioms are appropriate in tests"
)]

//! Behavioral tests for unsafe-Rust detection in `anvil-impact` and conditional
//! skipping in `anvil-pr-miri`.

use std::path::Path;
use std::process::Command;

use cargo_anvil::test_support::{Cli, run_update};
use tempfile::TempDir;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .expect("git must be available on PATH");
    assert!(
        output.status.success(),
        "git {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn tools_available() -> bool {
    ["just", "git"]
        .iter()
        .all(|tool| Command::new(tool).arg("--version").output().is_ok())
}

fn git_workspace(initial_lib_rs: &str) -> TempDir {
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
    write(&root.join("crates/alpha/src/lib.rs"), initial_lib_rs);
    write(&root.join("README.md"), "# fixture\n");
    run_update(
        &cargo_anvil::Catalog::anvil(),
        &Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        },
        root,
    )
    .unwrap();

    git(root, &["init", "--quiet", "--template="]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "commit.gpgSign", "false"]);
    git(root, &["config", "core.hooksPath", ""]);
    git(root, &["add", "."]);
    git(root, &["commit", "--quiet", "--no-verify", "--no-gpg-sign", "-m", "base"]);
    tmp
}

fn detect_unsafe(root: &Path) -> bool {
    let impact_dir = root.join("target/anvil/impact-invocations/42");
    std::fs::create_dir_all(&impact_dir).unwrap();

    let output = Command::new("just")
        .args(["--justfile", "Justfile", "--color", "never", "_anvil-impact-detect-unsafe"])
        .current_dir(root)
        .env("BASE_REF", "HEAD")
        .env("ANVIL_IMPACT_INVOCATION_ID", "42")
        .env("ANVIL_ROOT_MSRV", "none")
        .env_remove("ANVIL_IMPACT")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("TF_BUILD")
        .output()
        .expect("guarded by tools_available() above");
    assert!(
        output.status.success(),
        "_anvil-impact-detect-unsafe failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let flag = std::fs::read_to_string(impact_dir.join("unsafe-rs-touched")).unwrap();
    match flag.trim() {
        "true" => true,
        "false" => false,
        other => panic!("unexpected unsafe-rs-touched value: '{other}'"),
    }
}

#[test]
fn safe_rs_edit_marks_unsafe_false() {
    if !tools_available() {
        return;
    }
    let tmp = git_workspace("pub fn value() -> u8 { 1 }\n");
    write(&tmp.path().join("crates/alpha/src/lib.rs"), "pub fn value() -> u8 { 2 }\n");
    assert!(!detect_unsafe(tmp.path()));
}

#[test]
fn comment_only_unsafe_marks_unsafe_false() {
    if !tools_available() {
        return;
    }
    let tmp = git_workspace("/// Safe helper.\npub fn value() -> u8 { 1 }\n");
    write(
        &tmp.path().join("crates/alpha/src/lib.rs"),
        "/// Does not use unsafe code.\n// No unsafe here either.\npub fn value() -> u8 { 2 } // still no unsafe\n",
    );
    assert!(!detect_unsafe(tmp.path()));
}

#[test]
fn non_rs_file_with_unsafe_marks_unsafe_false() {
    if !tools_available() {
        return;
    }
    let tmp = git_workspace("pub fn value() -> u8 { 1 }\n");
    write(&tmp.path().join("README.md"), "Documents unsafe behavior.\n");
    assert!(!detect_unsafe(tmp.path()));
}

#[test]
fn nearby_unsafe_in_same_file_marks_unsafe_true() {
    if !tools_available() {
        return;
    }
    // Place an `unsafe` block far from the edited line to verify full-file context (-U99999).
    let padding = "\n".repeat(200);
    let initial = format!("pub fn top() -> u8 {{ 1 }}\n{padding}pub fn bottom() -> u8 {{ unsafe {{ 1 }} }}\n");
    let updated = format!("pub fn top() -> u8 {{ 2 }}\n{padding}pub fn bottom() -> u8 {{ unsafe {{ 1 }} }}\n");
    let tmp = git_workspace(&initial);
    write(&tmp.path().join("crates/alpha/src/lib.rs"), &updated);
    assert!(detect_unsafe(tmp.path()));
}

#[test]
fn unsafe_before_inline_comment_marks_unsafe_true() {
    if !tools_available() {
        return;
    }
    let tmp = git_workspace("pub fn value() -> u8 { 1 }\n");
    write(
        &tmp.path().join("crates/alpha/src/lib.rs"),
        "pub fn value() -> u8 { unsafe { 2 } } // inline comment\n",
    );
    assert!(detect_unsafe(tmp.path()));
}

#[test]
fn renamed_unsafe_rs_file_marks_unsafe_false() {
    if !tools_available() {
        return;
    }
    let tmp = git_workspace("pub fn value() -> u8 { unsafe { 1 } }\n");
    git(tmp.path(), &["config", "diff.renames", "false"]);
    git(tmp.path(), &["mv", "crates/alpha/src/lib.rs", "crates/alpha/src/moved.rs"]);
    // A pure file rename is not a logic edit and therefore does not touch unsafe code.
    assert!(!detect_unsafe(tmp.path()));
}

#[test]
fn pr_miri_skips_when_flag_is_false() {
    if !tools_available() {
        return;
    }
    let tmp = git_workspace("pub fn value() -> u8 { 1 }\n");
    write(&tmp.path().join("target/anvil/impact/unsafe-rs-touched"), "false\n");

    let output = Command::new("just")
        .args(["--justfile", "Justfile", "--color", "never", "_anvil-pr-miri-run"])
        .current_dir(tmp.path())
        .env("ANVIL_IMPACT", "consume")
        .env("ANVIL_ROOT_MSRV", "none")
        .output()
        .expect("guarded by tools_available() above");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "_anvil-pr-miri-run failed:\n{combined}");
    assert!(
        combined.contains("anvil-pr-miri: no unsafe code detected in changed Rust files; skipping Miri"),
        "expected skip notice:\n{combined}"
    );
}

#[test]
fn pr_miri_skips_when_anvil_pr_miri_skip_is_true_even_with_impact_off() {
    if !tools_available() {
        return;
    }
    let tmp = git_workspace("pub fn value() -> u8 { 1 }\n");

    let output = Command::new("just")
        .args([
            "--justfile",
            "Justfile",
            "--color",
            "never",
            "--set",
            "anvil_pr_miri_skip",
            "true",
            "_anvil-pr-miri-run",
        ])
        .current_dir(tmp.path())
        .env("ANVIL_IMPACT", "off")
        .env("ANVIL_ROOT_MSRV", "none")
        .output()
        .expect("guarded by tools_available() above");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "_anvil-pr-miri-run failed:\n{combined}");
    assert!(
        combined.contains("anvil-pr-miri: skipping in anvil-full (covered by scheduled runtime analysis)"),
        "expected anvil-full skip notice:\n{combined}"
    );
}
