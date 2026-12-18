// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! End-to-end tests for the `cargo-each` binary, driven through a temporary
//! fixture workspace so selection / filtering / execution are exercised
//! against real `cargo metadata`.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

/// Write a fixture workspace with these members:
/// - `alpha` (lib with a `loom` feature and matching required-feature test),
/// - `beta` (bin only, with a path dev-dependency on `alpha` so `dep:alpha`
///   selects it),
/// - `gamma` (private lib carrying `[package.metadata.role] = "script-only"`),
/// - `delta` (lib, versioned `1.2.3-beta.1+build` to exercise prerelease /
///   build-metadata version matching end-to-end),
/// - `epsilon` (both a lib and a bin target, to exercise `--filter`
///   intersection).
fn fixture() -> (TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"alpha\", \"beta\", \"gamma\", \"delta\", \"epsilon\"]\n",
    )
    .expect("write workspace root");

    write_lib(
        root,
        "alpha",
        "0.1.0",
        "\n[features]\nloom = []\n\n[[test]]\nname = \"loom-test\"\npath = \"tests/loom.rs\"\nrequired-features = [\"loom\"]\n",
    );
    fs::create_dir_all(root.join("alpha/tests")).expect("mkdir alpha tests");
    fs::write(root.join("alpha/tests/loom.rs"), "#[test]\nfn loom_test() {}\n").expect("write loom test");
    write_bin(root, "beta", "\n[dev-dependencies]\nalpha = { path = \"../alpha\" }\n");
    fs::create_dir_all(root.join("beta/examples")).expect("mkdir beta examples");
    fs::write(root.join("beta/examples/demo.rs"), "fn main() {}\n").expect("write beta example");
    write_lib(
        root,
        "gamma",
        "0.1.0",
        "publish = false\n\n[package.metadata]\nrole = \"script-only\"\n",
    );
    write_lib(root, "delta", "1.2.3-beta.1+build", "");
    write_lib_and_bin(root, "epsilon");

    let manifest = root.join("Cargo.toml");
    (tmp, manifest)
}

/// Write a two-member workspace whose `default-members` is just `alpha`, to
/// exercise implicit default-member selection end-to-end.
fn default_members_fixture() -> (TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"alpha\", \"beta\"]\ndefault-members = [\"alpha\"]\n",
    )
    .expect("write workspace root");
    write_lib(root, "alpha", "0.1.0", "");
    write_bin(root, "beta", "");
    let manifest = root.join("Cargo.toml");
    (tmp, manifest)
}

fn write_lib(root: &Path, name: &str, version: &str, extra: &str) {
    let dir = root.join(name);
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n{extra}"),
    )
    .expect("write member Cargo.toml");
    fs::write(dir.join("src/lib.rs"), "// fixture\n").expect("write lib.rs");
}

fn write_bin(root: &Path, name: &str, extra: &str) {
    let dir = root.join(name);
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra}"),
    )
    .expect("write member Cargo.toml");
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");
}

fn write_lib_and_bin(root: &Path, name: &str) {
    let dir = root.join(name);
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .expect("write member Cargo.toml");
    fs::write(dir.join("src/lib.rs"), "// fixture\n").expect("write lib.rs");
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");
}

/// Build a `cargo-each each` invocation against the fixture at `manifest`.
fn each(manifest: &Path) -> Command {
    let mut cmd = Command::cargo_bin("cargo-each").expect("binary");
    cmd.arg("each").arg("--manifest-path").arg(manifest);
    cmd
}

fn json_each() -> Command {
    let mut cmd = Command::cargo_bin("cargo-each").expect("binary");
    cmd.arg("each");
    cmd
}

fn rust_version_fixture(root_floor: Option<&str>, members: &[(&str, Option<&str>)]) -> (TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let member_names = members.iter().map(|(name, _)| format!("\"{name}\"")).collect::<Vec<_>>().join(", ");
    let workspace_package = root_floor.map_or_else(String::new, |floor| format!("\n[workspace.package]\nrust-version = \"{floor}\"\n"));
    fs::write(
        root.join("Cargo.toml"),
        format!("[workspace]\nresolver = \"2\"\nmembers = [{member_names}]\n{workspace_package}"),
    )
    .expect("write workspace root");
    for (name, rust_version) in members {
        let declaration = match rust_version {
            Some("workspace") => "rust-version.workspace = true\n".to_owned(),
            Some(version) => format!("rust-version = \"{version}\"\n"),
            None => String::new(),
        };
        write_lib(root, name, "0.1.0", &declaration);
    }
    let manifest = root.join("Cargo.toml");
    (tmp, manifest)
}

fn single_package_fixture(rust_version: &str) -> (TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).expect("mkdir src");
    fs::write(
        root.join("Cargo.toml"),
        format!("[package]\nname = \"single\"\nversion = \"0.1.0\"\nedition = \"2021\"\nrust-version = \"{rust_version}\"\n"),
    )
    .expect("write package manifest");
    fs::write(root.join("src/lib.rs"), "// fixture\n").expect("write lib");
    let manifest = root.join("Cargo.toml");
    (tmp, manifest)
}

fn compile_execution_probe(directory: &Path) -> PathBuf {
    let source = directory.join("execution-probe.rs");
    let executable = directory.join(format!("execution-probe{}", std::env::consts::EXE_SUFFIX));
    fs::write(
        &source,
        r#"
use std::env;
use std::fs;
use std::io::Read as _;
use std::process::Command;
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = env::args().collect();
    match args[1].as_str() {
        "stdin" => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input).expect("read stdin");
            println!("{}:stdin:{input}", args[2]);
        }
        "tree-parent" => {
            Command::new(env::current_exe().expect("current exe"))
                .arg("tree-child")
                .args(&args[2..5])
                .spawn()
                .expect("spawn tree child");
            thread::sleep(Duration::from_secs(10));
        }
        "tree-child" => {
            fs::write(&args[2], "started").expect("write started marker");
            // The harness creates the release file only after cargo-each returns, so only a descendant that
            // outlived its process group writes the survival marker; the deadline bounds an abandoned one.
            let release = std::path::Path::new(&args[4]);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !release.exists() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            fs::write(&args[3], "survived").expect("write survival marker");
        }
        "background-parent" => {
            Command::new(env::current_exe().expect("current exe"))
                .arg("background-child")
                .arg(&args[2])
                .arg(&args[3])
                .spawn()
                .expect("spawn background child");
        }
        "background-child" => {
            // The harness creates the release file only after cargo-each returns; the deadline merely
            // bounds an abandoned descendant.
            let release = std::path::Path::new(&args[3]);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !release.exists() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            fs::write(&args[2], "completed").expect("write background marker");
        }
        other => panic!("unknown probe mode: {other}"),
    }
}
"#,
    )
    .expect("write execution probe");
    let output = std::process::Command::new("rustc")
        .arg(&source)
        .arg("-o")
        .arg(&executable)
        .output()
        .expect("rustc must be available to compile the execution probe");
    assert!(
        output.status.success(),
        "failed to compile execution probe:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    executable
}

#[cfg(windows)]
fn compile_probe(source: &Path, executable: &Path, marker: &str) {
    fs::write(source, format!("fn main() {{ println!(\"{marker}\"); }}\n")).expect("write probe source");
    let output = std::process::Command::new("rustc")
        .arg(source)
        .arg("-o")
        .arg(executable)
        .output()
        .expect("rustc must be available to compile the Windows resolution probe");
    assert!(
        output.status.success(),
        "failed to compile Windows resolution probe:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(windows)]
#[cfg_attr(miri, ignore = "spawns cargo-each and child processes; miri supports neither")]
#[test]
fn relative_child_program_uses_path_before_cargo_each_directory() {
    let (_workspace, manifest) = fixture();
    let layout = tempfile::tempdir().expect("resolution layout");
    let executable_dir = layout.path().join("executable");
    let path_dir = layout.path().join("path");
    fs::create_dir_all(&executable_dir).expect("create executable directory");
    fs::create_dir_all(&path_dir).expect("create PATH directory");

    let cargo_each = executable_dir.join("cargo-each.exe");
    fs::copy(assert_cmd::cargo::cargo_bin!("cargo-each"), &cargo_each).expect("copy cargo-each");

    let probe_name = "cargo-each-path-resolution-probe.exe";
    compile_probe(
        &layout.path().join("adjacent.rs"),
        &executable_dir.join(probe_name),
        "adjacent executable",
    );
    compile_probe(&layout.path().join("path.rs"), &path_dir.join(probe_name), "PATH executable");

    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(path_dir).chain(std::env::split_paths(&inherited))).expect("fixture PATH must be valid");

    Command::new(cargo_each)
        .arg("each")
        .arg("--manifest-path")
        .arg(manifest)
        .args(["--package", "alpha", "--once", "--", probe_name])
        .env("PATH", path)
        .assert()
        .success()
        .stdout(predicate::str::contains("PATH executable"))
        .stdout(predicate::str::contains("adjacent executable").not());
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn once_whole_workspace_expands_to_workspace_flag() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--once", "--dry-run", "--", "cargo", "clippy", "{packages}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("cargo clippy --workspace"));
}

#[test]
#[cfg_attr(miri, ignore = "uses temporary directories and spawns cargo-each")]
fn once_implicit_default_members_expand_explicitly() {
    let (_tmp, manifest) = default_members_fixture();
    each(&manifest)
        .args(["--once", "--dry-run", "--", "echo", "{packages}"])
        .assert()
        .success()
        .stdout("echo --package alpha@0.1.0\n");
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn per_package_runs_once_per_selected_member() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha", "-p", "gamma", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo alpha").and(predicate::str::contains("echo gamma")));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn package_files_union_with_direct_packages_and_each_other() {
    let (tmp, manifest) = fixture();
    let first = tmp.path().join("first.packages");
    let second = tmp.path().join("second.packages");
    fs::write(&first, "alpha\n\ngamma@0.1\n").expect("write first package file");
    fs::write(&second, "beta\n").expect("write second package file");

    each(&manifest)
        .arg("--package-file")
        .arg(&first)
        .arg("--package-file")
        .arg(&second)
        .args(["--package", "delta", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("echo alpha")
                .and(predicate::str::contains("echo beta"))
                .and(predicate::str::contains("echo delta"))
                .and(predicate::str::contains("echo gamma")),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn package_file_strips_one_leading_utf8_bom() {
    let (tmp, manifest) = fixture();
    let packages = tmp.path().join("bom.packages");
    fs::write(&packages, "\u{feff}alpha\nbeta\n").expect("write BOM-prefixed package file");

    each(&manifest)
        .arg("--package-file")
        .arg(packages)
        .args(["--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo alpha").and(predicate::str::contains("echo beta")));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn present_empty_package_file_is_an_explicit_empty_selection() {
    let (tmp, manifest) = default_members_fixture();
    let packages = tmp.path().join("empty.packages");
    fs::write(&packages, "").expect("write empty package file");

    each(&manifest)
        .arg("--package-file")
        .arg(packages)
        .args(["--dry-run", "--", "echo", "{name}:{workspace-rust-version}"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("nothing to do"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn package_file_precedence_matches_the_selection_contract() {
    let (tmp, manifest) = fixture();
    let packages = tmp.path().join("alpha.packages");
    fs::write(&packages, "alpha\n").expect("write package file");

    each(&manifest)
        .arg("--package-file")
        .arg(&packages)
        .args(["--workspace", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("echo alpha")
                .and(predicate::str::contains("echo beta"))
                .and(predicate::str::contains("echo gamma")),
        );

    each(&manifest)
        .arg("--package-file")
        .arg(packages)
        .args(["--none", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("nothing to do"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn package_file_input_errors_fail_loudly() {
    let (tmp, manifest) = fixture();
    let invalid_utf8 = tmp.path().join("invalid-utf8.packages");
    fs::write(&invalid_utf8, [0xFF, 0xFE]).expect("write invalid UTF-8");
    each(&manifest)
        .arg("--package-file")
        .arg(&invalid_utf8)
        .args(["--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("not valid UTF-8"));

    let malformed = tmp.path().join("malformed.packages");
    fs::write(&malformed, "alpha\n--workspace\n").expect("write malformed package file");
    each(&manifest)
        .arg("--package-file")
        .arg(&malformed)
        .args(["--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("line 2").and(predicate::str::contains("command-line tokens")));

    let comment = tmp.path().join("comment.packages");
    fs::write(&comment, "#alpha\n").expect("write package file comment");
    each(&manifest)
        .arg("--package-file")
        .arg(&comment)
        .args(["--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("comments are not supported"));

    let unmatched = tmp.path().join("unmatched.packages");
    fs::write(&unmatched, "does-not-exist\n").expect("write unmatched package file");
    each(&manifest)
        .arg("--package-file")
        .arg(&unmatched)
        .args(["--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("did not match"));

    each(&manifest)
        .arg("--package-file")
        .arg(tmp.path().join("missing.packages"))
        .args(["--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("could not read package file"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn none_is_a_successful_noop() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--none",
            "--once",
            "--dry-run",
            "--",
            "cargo",
            "test",
            "{packages}",
            "{workspace-rust-version}",
        ])
        .assert()
        .success()
        .stderr(predicate::str::contains("nothing to do"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn none_without_optional_workspace_version_is_a_successful_noop() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--none", "--once", "--dry-run", "--", "echo", "{packages}"])
        .assert()
        .success()
        .stderr(predicate::str::contains("nothing to do"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn empty_filtered_selection_skips_workspace_rust_version_resolution() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "metadata:does-not-exist",
            "--dry-run",
            "--",
            "echo",
            "{name}:{workspace-rust-version}",
        ])
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("nothing to do"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn none_with_misused_placeholder_is_a_usage_error() {
    // Even with an empty selection, a per-package token under --once is a
    // usage error (exit 2), not a silent no-op.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--none", "--once", "--dry-run", "--", "echo", "{name}", "{workspace-rust-version}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("{name}"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn version_spec_partial_matches_over_metadata() {
    // End-to-end over real `cargo metadata`: a partial version qualifier
    // (cargo package-id-spec) resolves the member (fixtures are 0.1.0).
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha@0.1", "--dry-run", "--", "echo", "{spec}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo alpha@0.1.0"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn version_spec_mismatch_is_a_usage_error_over_metadata() {
    // A non-matching version fails loudly (exit 2) rather than silently
    // selecting the name — the metadata -> selection -> exit-2 path.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha@9.9.9", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("did not match"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn prerelease_version_spec_matches_exactly_over_metadata() {
    // End-to-end over real `cargo metadata`, exercising the manifest ->
    // metadata -> selector projection of the prerelease/build-metadata rules
    // against the `delta` fixture member (version `1.2.3-beta.1+build`).
    let (_tmp, manifest) = fixture();
    // Exact prerelease matches; build metadata is ignored on the qualifier.
    each(&manifest)
        .args(["-p", "delta@1.2.3-beta.1", "--dry-run", "--", "echo", "{spec}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo delta@1.2.3-beta.1+build"));
    // A qualifier without a prerelease does not match a prerelease version.
    each(&manifest)
        .args(["-p", "delta@1.2.3", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("did not match"));
    // A different (shorter) prerelease does not match.
    each(&manifest)
        .args(["-p", "delta@1.2.3-beta", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("did not match"));
    // Build metadata, when supplied, is an exact constraint.
    each(&manifest)
        .args(["-p", "delta@1.2.3-beta.1+wrong", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("did not match"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn malformed_version_spec_is_rejected_over_metadata() {
    // End-to-end: a malformed version qualifier cargo's grammar rejects (empty
    // prerelease/build suffix, leading-zero component) matches no member, so it
    // is a loud usage error (exit 2, "did not match") rather than silently
    // resolving `alpha` as its well-formed `0.1.0` prefix would.
    let (_tmp, manifest) = fixture();
    for spec in ["alpha@0.1.0-", "alpha@0.1.0+", "alpha@01.0.0"] {
        each(&manifest)
            .args(["-p", spec, "--dry-run", "--", "echo", "{name}"])
            .assert()
            .failure()
            .code(2)
            .stderr(predicate::str::contains("did not match"));
    }
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn multiple_filters_intersect() {
    // `--filter` is AND-combined: `lib` matches {alpha, gamma, delta, epsilon},
    // `bin` matches {beta, epsilon}; the intersection is only `epsilon` (both a
    // lib and a bin). A flip to `any()` would wrongly keep every member.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "lib",
            "--filter",
            "bin",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("echo epsilon")
                .and(predicate::str::contains("echo alpha").not())
                .and(predicate::str::contains("echo beta").not())
                .and(predicate::str::contains("echo gamma").not()),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn boolean_filter_supports_grouped_or() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "publishable and (feature:loom or target-kind:bin)",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("echo alpha")
                .and(predicate::str::contains("echo beta"))
                .and(predicate::str::contains("echo epsilon"))
                .and(predicate::str::contains("echo gamma").not())
                .and(predicate::str::contains("echo delta").not()),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn richer_package_predicates_use_cargo_metadata() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "target-kind:example",
            "--filter",
            "publishable",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo beta").and(predicate::str::contains("echo gamma").not()));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn publishable_filter_excludes_publish_false() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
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
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo alpha").and(predicate::str::contains("echo gamma").not()));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn multiple_negated_filters_intersect() {
    // Repeated filters are AND-combined: excluding `bin` removes {beta,
    // epsilon}, and excluding `metadata:role=script-only` removes {gamma},
    // leaving {alpha, delta}.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "not bin",
            "--filter",
            "not metadata:role=script-only",
            "--dry-run",
            "--",
            "echo",
            "{name}",
        ])
        .assert()
        .success()
        .stdout("echo alpha\necho delta\n");
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn filter_lib_drops_bin_only_member() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--filter", "lib", "--dry-run", "--", "tool", "{name}"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("tool alpha")
                .and(predicate::str::contains("tool gamma"))
                .and(predicate::str::contains("tool beta").not()),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn negated_metadata_filter_drops_matching_member() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "not metadata:role=script-only",
            "--dry-run",
            "--",
            "tool",
            "{name}",
        ])
        .assert()
        .success()
        .stdout("tool alpha\ntool beta\ntool delta\ntool epsilon\n");
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn exclude_requires_workspace() {
    // `--exclude` is documented as requiring `--workspace`; clap enforces it,
    // so `--exclude` with an implicit / `-p` selection is a usage error (2).
    // Assert the message names `--workspace` so the test is tied to *this*
    // constraint, not any incidental exit-2 parse error.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha", "--exclude", "beta", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("--workspace"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn exclude_with_workspace_removes_member() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--exclude", "beta", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo alpha").and(predicate::str::contains("echo beta").not()));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn chdir_shows_crate_root_in_dry_run() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha", "--chdir", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("(cd ").and(predicate::str::contains("alpha")));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn chdir_with_once_is_a_usage_error() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--chdir", "--once", "--dry-run", "--", "echo", "{packages}"])
        .assert()
        .failure()
        .code(2)
        .stderr(
            predicate::str::contains("failed to build command plan")
                .and(predicate::str::contains("--chdir"))
                .and(predicate::str::contains("--once")),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn per_target_mode_filters_required_features_and_substitutes_target() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--each-target",
            "test",
            "--target-filter",
            "required-feature:loom",
            "--dry-run",
            "--",
            "echo",
            "{name}::{target}",
        ])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("echo alpha::loom-test")
                .and(predicate::str::contains("beta").not())
                .and(predicate::str::contains("epsilon").not()),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn per_target_rejects_unknown_kind() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--each-target",
            "unknown-kind",
            "--dry-run",
            "--",
            "echo",
            "{target}",
        ])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("invalid target kind"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn per_target_and_once_are_mutually_exclusive() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--each-target",
            "test",
            "--once",
            "--dry-run",
            "--",
            "echo",
            "{target}",
        ])
        .assert()
        .failure()
        .code(2);
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn unknown_selector_is_a_usage_error() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "does-not-exist", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("failed to resolve package selection").and(predicate::str::contains("did not match")));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn bad_filter_expression_is_a_usage_error() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--filter", "nonsense", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(
            predicate::str::contains("> invalid filter expression").and(predicate::str::contains("invalid filter expression `nonsense`")),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn metadata_load_error_has_exact_run_context() {
    let missing = PathBuf::from("cargo-each-fixture-that-does-not-exist").join("Cargo.toml");
    each(&missing)
        .args(["--workspace", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("> failed to load workspace"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn executes_command_and_propagates_success() {
    // Actually spawns a command (not --dry-run) to cover the execution path.
    // `cargo --version` is available on every CI runner and is a no-op.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--once", "--", "cargo", "--version"])
        .assert()
        .success();
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn executes_command_and_propagates_failure() {
    // A failing child command's exit code propagates (fail-fast). The exact
    // code is intentionally left unspecified here: it is cargo's
    // no-such-subcommand code, which is not a stable contract we want to pin.
    // The `exit_byte` unit tests cover the low-byte reduction arithmetic
    // directly.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha", "--", "cargo", "this-subcommand-does-not-exist"])
        .assert()
        .failure();
}

#[cfg(windows)]
#[cfg_attr(miri, ignore = "spawns cargo-each and a child process; miri supports neither")]
#[test]
fn fail_fast_propagates_exact_child_status() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha", "--", "cmd", "/C", "exit", "37"])
        .assert()
        .failure()
        .code(37);
}

#[cfg(unix)]
#[cfg_attr(miri, ignore = "spawns cargo-each and a child process; miri supports neither")]
#[test]
fn fail_fast_propagates_exact_child_status() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha", "--", "sh", "-c", "exit 37"])
        .assert()
        .failure()
        .code(37);
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn chdir_executes_from_crate_root() {
    // Observe that --chdir actually set the child's working directory:
    // `cargo locate-project` resolves the closest Cargo.toml from the CWD, so
    // it must report the *member's* manifest. A dropped or miswired
    // `current_dir` would report a different manifest and fail this assertion.
    let (_tmp, manifest) = fixture();
    // Match the `alpha/Cargo.toml` suffix rather than the full temp path, so
    // the assertion is robust to any canonicalization of the parent dirs.
    let member_suffix = format!("alpha{}Cargo.toml", std::path::MAIN_SEPARATOR);
    each(&manifest)
        .args([
            "-p",
            "alpha",
            "--chdir",
            "--",
            "cargo",
            "locate-project",
            "--message-format",
            "plain",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(member_suffix));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn keep_going_runs_all_members_then_fails() {
    // With --keep-going every member runs even though the command fails for
    // each; the overall exit is a flat 1 (the documented contract), not any
    // individual child's exit code.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "-p",
            "alpha",
            "-p",
            "gamma",
            "--keep-going",
            "--",
            "cargo",
            "this-subcommand-does-not-exist",
        ])
        .assert()
        .failure()
        .code(1);
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn keep_going_treats_spawn_failure_as_invocation_failure() {
    // A program that cannot be spawned at all (the binary does not exist) is a
    // failed invocation under --keep-going, not an abort: every member is still
    // attempted and the exit is a flat 1 — not the exit-2 usage code the
    // fail-fast path returns for a spawn failure.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "-p",
            "alpha",
            "-p",
            "gamma",
            "--keep-going",
            "--",
            "cargo-each-no-such-program-xyz",
            "{name}",
        ])
        .assert()
        .failure()
        .code(1)
        .stderr(
            predicate::str::contains("cargo each: alpha")
                .and(predicate::str::contains("cargo each: gamma"))
                .and(predicate::str::contains("failed to spawn")),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn spawn_failure_without_keep_going_is_a_usage_error() {
    // Without --keep-going, an un-spawnable program aborts as a cargo-each
    // failure (exit 2 via main.rs), distinct from a child that spawned and then
    // exited non-zero (which propagates its own code).
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha", "--", "cargo-each-no-such-program-xyz"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("failed to spawn"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn dry_run_quotes_arguments_with_whitespace() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--once", "--dry-run", "--", "echo", "a b"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"a b\""));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn once_with_filter_uses_explicit_packages_not_workspace() {
    // A `--filter` narrows the whole workspace, so `{packages}` must expand to
    // an explicit `--package` list rather than a bare `--workspace`.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "lib",
            "--once",
            "--dry-run",
            "--",
            "cargo",
            "x",
            "{packages}",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("--package alpha").and(predicate::str::contains("--workspace").not()));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn once_with_boolean_filter_uses_explicit_packages_not_workspace() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "feature:loom",
            "--once",
            "--dry-run",
            "--",
            "cargo",
            "x",
            "{packages}",
        ])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("--package alpha")
                .and(predicate::str::contains("--workspace").not())
                .and(predicate::str::contains("--package beta").not()),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn once_with_negated_filter_uses_explicit_packages_not_workspace() {
    // A negated filter narrows the set, so `{packages}` must expand to an
    // explicit `--package` list, not `--workspace`.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "not metadata:role=script-only",
            "--once",
            "--dry-run",
            "--",
            "cargo",
            "x",
            "{packages}",
        ])
        .assert()
        .success()
        .stdout("cargo x --package alpha@0.1.0 --package beta@0.1.0 --package delta@1.2.3-beta.1+build --package epsilon@0.1.0\n");
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn fail_fast_stops_before_running_later_members() {
    // Without --keep-going, a failure on the first member must stop the run:
    // cargo-each prints a per-member label to stderr before each command, so a
    // stopped run never prints the second member's label.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["-p", "alpha", "-p", "gamma", "--", "cargo", "this-subcommand-does-not-exist"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cargo each: alpha").and(predicate::str::contains("cargo each: gamma").not()));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn dep_filter_selects_member_with_declared_dependency() {
    // End-to-end over real `cargo metadata`: the `dep:` predicate is fed by the
    // per-member dependency projection. Only `beta` declares `alpha` (as a path
    // dev-dependency), so `--filter dep:alpha` must select it and nothing else.
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--filter", "dep:alpha", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("echo beta")
                .and(predicate::str::contains("echo alpha").not())
                .and(predicate::str::contains("echo gamma").not()),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn bare_invocation_runs_only_default_members() {
    // With no explicit selection, cargo-each falls back to the workspace's
    // `default-members`, exercising the `default-members` projection end-to-end.
    let (_tmp, manifest) = default_members_fixture();
    each(&manifest)
        .args(["--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo alpha").and(predicate::str::contains("echo beta").not()));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn workspace_rust_version_expands_in_all_modes_and_accepts_lower_members() {
    let (_tmp, manifest) = rust_version_fixture(Some("1.80"), &[("alpha", Some("1.70")), ("beta", Some("workspace"))]);
    each(&manifest)
        .args(["--workspace", "--dry-run", "--", "echo", "{name}:{workspace-rust-version}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo alpha:1.80").and(predicate::str::contains("echo beta:1.80")));

    each(&manifest)
        .args([
            "--workspace",
            "--each-target",
            "lib",
            "--dry-run",
            "--",
            "echo",
            "{target}:{workspace-rust-version}",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(":1.80"));

    each(&manifest)
        .args([
            "--package",
            "alpha",
            "--once",
            "--dry-run",
            "--",
            "echo",
            "{workspace-rust-version}",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo 1.80"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn workspace_rust_version_validation_is_lazy() {
    let (_tmp, manifest) = rust_version_fixture(Some("1.80"), &[("alpha", Some("1.70")), ("beta", None)]);
    each(&manifest)
        .args(["--workspace", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success();
    each(&manifest)
        .args([
            "--package",
            "alpha",
            "--once",
            "--dry-run",
            "--",
            "echo",
            "{workspace-rust-version}",
        ])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("beta").and(predicate::str::contains("rust-version")));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn workspace_rust_version_rejects_newer_members() {
    let (_tmp, manifest) = rust_version_fixture(Some("1.80"), &[("alpha", Some("1.81")), ("beta", Some("1.70"))]);
    each(&manifest)
        .args(["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("alpha").and(predicate::str::contains("newer than")));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn workspace_rust_version_is_empty_without_a_root_floor_and_rejects_an_invalid_floor() {
    let (_missing, missing_manifest) = rust_version_fixture(None, &[("alpha", Some("1.70"))]);
    each(&missing_manifest)
        .args([
            "--workspace",
            "--once",
            "--dry-run",
            "--",
            "workspace-rust-version={workspace-rust-version}",
        ])
        .assert()
        .success()
        .stdout(predicate::eq("workspace-rust-version=\n"))
        .stderr(predicate::str::is_empty());

    let (_invalid, invalid_manifest) = rust_version_fixture(Some("2.0"), &[("alpha", Some("1.70"))]);
    each(&invalid_manifest)
        .args(["--workspace", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success();
    each(&invalid_manifest)
        .args(["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("2.0").and(predicate::str::contains("Rust 1.x")));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn absent_workspace_rust_version_is_empty_even_when_members_have_no_floor() {
    let (_tmp, manifest) = rust_version_fixture(None, &[("alpha", None)]);
    each(&manifest)
        .args([
            "--workspace",
            "--once",
            "--dry-run",
            "--",
            "workspace-rust-version={workspace-rust-version}",
        ])
        .assert()
        .success()
        .stdout(predicate::eq("workspace-rust-version=\n"))
        .stderr(predicate::str::is_empty());
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn workspace_rust_version_substitutes_when_declared() {
    let (_tmp, manifest) = rust_version_fixture(Some("1.80"), &[("alpha", Some("workspace"))]);
    each(&manifest)
        .args(["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo 1.80"))
        .stderr(predicate::str::is_empty());
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn workspace_rust_version_does_not_absorb_invalid_configuration() {
    let (_invalid, invalid_manifest) = rust_version_fixture(Some("2.0"), &[("alpha", Some("1.70"))]);
    each(&invalid_manifest)
        .args(["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("2.0").and(predicate::str::contains("Rust 1.x")));

    let (_missing_member, missing_member_manifest) = rust_version_fixture(Some("1.80"), &[("alpha", Some("workspace")), ("beta", None)]);
    each(&missing_member_manifest)
        .args(["--workspace", "--once", "--dry-run", "--", "echo", "{workspace-rust-version}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("beta").and(predicate::str::contains("rust-version")));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn workspace_rust_version_uses_root_package_for_single_package_repository() {
    let (_tmp, manifest) = single_package_fixture("1.75");
    each(&manifest)
        .args(["--once", "--dry-run", "--", "echo", "{workspace-rust-version}"])
        .assert()
        .success()
        .stdout(predicate::str::contains("echo 1.75"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn once_rejects_jobs_greater_than_one() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--once", "--jobs", "2", "--dry-run", "--", "echo", "{packages}"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("--jobs").and(predicate::str::contains("--once")));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn jobs_help_documents_auto_and_default() {
    Command::cargo_bin("cargo-each")
        .expect("binary")
        .args(["each", "--help"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("--jobs <N|auto>")
                .and(predicate::str::contains("available parallelism"))
                .and(predicate::str::contains("Defaults to 1")),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary; miri does not support processes")]
#[test]
fn inline_json_records_preserve_order_duplicates_and_substitute_string_fields() {
    json_each()
        .args([
            "--json-lines",
            "{\"package\":\"alpha\",\"test\":\"one\"}\n{\"package\":\"beta\",\"test\":\"two\"}\n{\"package\":\"alpha\",\"test\":\"one\"}",
            "--dry-run",
            "--",
            "echo",
            "{json:package}:{json:test}",
        ])
        .assert()
        .success()
        .stdout(predicate::eq("echo alpha:one\necho beta:two\necho alpha:one\n"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary; miri does not support processes")]
#[test]
fn json_dry_run_escapes_control_characters_quotes_and_backslashes() {
    json_each()
        .args([
            "--json-lines",
            "{\"value\":\"first\\nsecond\\t\\\"quoted\\\"\\\\path\"}",
            "--dry-run",
            "--",
            "echo",
            "{json:value}",
        ])
        .assert()
        .success()
        .stdout(predicate::eq("echo \"first\\nsecond\\t\\\"quoted\\\"\\\\path\"\n"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary; miri does not support processes")]
#[test]
fn json_line_files_follow_inline_records_and_need_no_workspace() {
    let temp = tempfile::tempdir().expect("tempdir");
    let records = temp.path().join("records.jsonl");
    fs::write(&records, "\u{feff}{\"value\":\"file\"}\n\n").expect("write JSON Lines");
    json_each()
        .current_dir(temp.path())
        .args(["--json-lines", "{\"value\":\"inline\"}", "--json-lines-file"])
        .arg(records)
        .args(["--dry-run", "--", "echo", "{json:value}"])
        .assert()
        .success()
        .stdout(predicate::eq("echo inline\necho file\n"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary; miri does not support processes")]
#[test]
fn empty_json_input_is_a_successful_noop() {
    json_each()
        .args(["--json-lines", "\n", "--", "rustc", "--version"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("JSON input resolved to no work"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary; miri does not support processes")]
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
        json_each()
            .args(["--json-lines", input, "--dry-run", "--", "echo", command])
            .assert()
            .failure()
            .code(2)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains(expected));
    }
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary; miri does not support processes")]
#[test]
fn json_input_rejects_workspace_selection_options() {
    json_each()
        .args([
            "--json-lines",
            "{\"value\":\"ok\"}",
            "--workspace",
            "--dry-run",
            "--",
            "echo",
            "{json:value}",
        ])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("cannot be combined with `--workspace`"));
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn auto_jobs_is_accepted() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args(["--workspace", "--jobs", "auto", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .success();
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn only_genuinely_parallel_children_receive_null_stdin() {
    let (tmp, manifest) = fixture();
    let probe = compile_execution_probe(tmp.path());
    each(&manifest)
        .args(["-p", "alpha", "--jobs", "2", "--"])
        .arg(&probe)
        .args(["stdin", "{name}"])
        .write_stdin("inherited-input")
        .assert()
        .success()
        .stdout(predicate::str::contains("alpha:stdin:inherited-input"));
    each(&manifest)
        .args(["-p", "alpha", "-p", "beta", "--jobs", "2", "--"])
        .arg(&probe)
        .args(["stdin", "{name}"])
        .write_stdin("must-not-reach-children")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("alpha:stdin:\n")
                .and(predicate::str::contains("beta:stdin:\n"))
                .and(predicate::str::contains("must-not-reach-children").not()),
        );
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn successful_leaders_preserve_ordinary_background_descendants() {
    let (tmp, manifest) = fixture();
    let probe = compile_execution_probe(tmp.path());
    // Streamed plain child, genuinely parallel process group, and timed process group. Each descendant
    // writes its marker only after the harness releases it, so waiting on the whole group instead of the
    // leader either reports a timeout or returns only after the descendant's bounded deadline.
    let mut markers = Vec::new();
    for (case, selection, packages) in [
        ("streamed", &["-p", "alpha", "--jobs", "2"][..], &["alpha"][..]),
        (
            "parallel",
            &["-p", "alpha", "-p", "beta", "--jobs", "2"][..],
            &["alpha", "beta"][..],
        ),
        // Far below the descendant's own deadline, yet generous enough for a loaded host to observe the leader.
        ("timed", &["-p", "alpha", "--timeout", "5s"][..], &["alpha"][..]),
    ] {
        let marker = tmp.path().join(format!("{case}-{{name}}-completed"));
        let release = tmp.path().join(format!("{case}-release"));
        // Null stdio keeps the descendant from holding a harness pipe open, which would make the harness
        // itself wait for the descendant.
        let status = std::process::Command::new(assert_cmd::cargo::cargo_bin!("cargo-each"))
            .arg("each")
            .arg("--manifest-path")
            .arg(&manifest)
            .args(selection)
            .arg("--")
            .arg(&probe)
            .arg("background-parent")
            .arg(&marker)
            .arg(&release)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run cargo-each with an ordinary background descendant");
        assert!(status.success(), "{case} execution failed: {status}");
        for package in packages {
            let marker = tmp.path().join(format!("{case}-{package}-completed"));
            assert!(
                !marker.exists(),
                "{case} execution waited for {package}'s ordinary background descendant instead of its leader"
            );
            markers.push((case, marker));
        }
        fs::write(&release, "").expect("release the background descendants");
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while markers.iter().any(|(_, marker)| !marker.exists()) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    for (case, marker) in markers {
        assert!(
            marker.exists(),
            "{case} execution must not kill an ordinary background descendant after leader success"
        );
    }
}

#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn timeout_kills_an_ordinary_descendant_in_the_process_group() {
    let (tmp, manifest) = fixture();
    let probe = compile_execution_probe(tmp.path());
    let release = tmp.path().join("release");
    let mut survival_markers = Vec::new();
    // A single worker takes the sequential runner; two take the parallel scheduler.
    for (case, selection, packages) in [
        ("sequential", &["-p", "alpha"][..], &["alpha"][..]),
        (
            "parallel",
            &["-p", "alpha", "-p", "beta", "--jobs", "2"][..],
            &["alpha", "beta"][..],
        ),
    ] {
        let output = each(&manifest)
            .args(selection)
            // Ample time for a loaded host to start the descendant; the started marker below enforces it.
            .args(["--timeout", "2s", "--"])
            .arg(&probe)
            .arg("tree-parent")
            .arg(tmp.path().join(format!("{case}-{{name}}-started")))
            .arg(tmp.path().join(format!("{case}-{{name}}-survived")))
            .arg(&release)
            .output()
            .expect("run cargo-each tree timeout");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{case} stderr: {stderr}");
        assert!(stderr.contains("timed out after 2s"), "{case} stderr: {stderr}");
        for package in packages {
            assert!(
                tmp.path().join(format!("{case}-{package}-started")).exists(),
                "{case}: {package}'s descendant must start before the timeout, or the termination check proves nothing"
            );
            survival_markers.push((case, tmp.path().join(format!("{case}-{package}-survived"))));
        }
    }
    fs::write(&release, "").expect("release any surviving descendants");
    // A survivor polls the release file every 10 ms, so one second is ample for it to write its marker.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        for (case, marker) in &survival_markers {
            assert!(
                !marker.exists(),
                "{case}: a timed-out ordinary descendant must be terminated with its process group"
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
