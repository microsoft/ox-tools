// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! System tests for the `cargo-each` binary: behavior that only real processes
//! and real `cargo metadata` can prove.
//!
//! Command-line scenarios (selection, filtering, placeholders, JSON records,
//! dry runs, error rendering and exit codes) run in process in
//! `src/run/cli_tests.rs`. Keep a test here only when it depends on:
//! - OS process behavior: program resolution, stdin wiring, process-group
//!   termination on timeout, surviving background descendants, or exact exit
//!   status propagation through `main`;
//! - real `cargo metadata` output, which the in-process fixtures mirror and
//!   these smoke tests keep honest, and its failure as reported by `main`.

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

/// Returns once the harness creates `path`; the 10 s deadline only bounds an abandoned descendant.
fn wait_for_release(path: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !std::path::Path::new(path).exists() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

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
            // outlived its process group writes the survival marker.
            wait_for_release(&args[4]);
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
            // The harness creates the release file only after cargo-each returns.
            wait_for_release(&args[3]);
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

/// Guards the controlled metadata in the in-process scenarios against drift from what `cargo metadata` actually
/// reports for these manifests: dependency, target-kind, publish, package-metadata and prerelease projection.
#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn real_metadata_matches_the_in_process_fixture() {
    let (_tmp, manifest) = fixture();
    each(&manifest)
        .args([
            "--workspace",
            "--filter",
            "(dep:alpha and target-kind:example) or (not publishable and metadata:role=script-only) or feature:loom",
            "--dry-run",
            "--",
            "echo",
            "{spec}",
        ])
        .assert()
        .success()
        .stdout("echo alpha@0.1.0\necho beta@0.1.0\necho gamma@0.1.0\n");
    each(&manifest)
        .args(["--workspace", "--filter", "lib and bin", "--dry-run", "--", "echo", "{spec}"])
        .assert()
        .success()
        .stdout("echo epsilon@0.1.0\n");
    each(&manifest)
        .args(["-p", "delta@1.2.3-beta.1", "--dry-run", "--", "echo", "{spec}"])
        .assert()
        .success()
        .stdout("echo delta@1.2.3-beta.1+build\n");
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
        .stdout("echo alpha::loom-test\n");
}

/// A real `cargo metadata` failure reaches `main`'s error path: rendered on stderr with the run context, exit 2.
#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn metadata_load_error_has_exact_run_context() {
    let missing = PathBuf::from("cargo-each-fixture-that-does-not-exist").join("Cargo.toml");
    each(&missing)
        .args(["--workspace", "--dry-run", "--", "echo", "{name}"])
        .assert()
        .failure()
        .code(2)
        .stdout("")
        .stderr(predicate::str::starts_with("error: ").and(predicate::str::contains("> failed to load workspace")));
}

/// Guards the in-process default-members and `rust-version` fixtures against drift from real `cargo metadata`.
#[cfg_attr(miri, ignore = "spawns the cargo-each binary and cargo subprocesses; miri supports neither")]
#[test]
fn real_metadata_resolves_default_members_and_rust_versions() {
    let (_default_members, manifest) = default_members_fixture();
    each(&manifest)
        .args(["--dry-run", "--", "echo", "{name}"])
        .assert()
        .success()
        .stdout("echo alpha\n");

    let (_workspace, manifest) = rust_version_fixture(Some("1.80"), &[("alpha", Some("1.70")), ("beta", Some("workspace"))]);
    each(&manifest)
        .args(["--workspace", "--dry-run", "--", "echo", "{name}:{workspace-rust-version}"])
        .assert()
        .success()
        .stdout("echo alpha:1.80\necho beta:1.80\n");

    let (_single, manifest) = single_package_fixture("1.75");
    each(&manifest)
        .args(["--once", "--dry-run", "--", "echo", "{workspace-rust-version}"])
        .assert()
        .success()
        .stdout("echo 1.75\n");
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
    loop {
        for (case, marker) in &survival_markers {
            assert!(
                !marker.exists(),
                "{case}: a timed-out ordinary descendant must be terminated with its process group"
            );
        }
        // Checking before the deadline test keeps a marker written during the last sleep from going unobserved.
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
