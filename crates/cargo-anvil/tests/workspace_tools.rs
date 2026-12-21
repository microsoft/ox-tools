// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(not(miri))]
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "panic-on-failure assertions keep process-heavy integration tests concise"
)]

//! Executable contracts for same-workspace tool discovery, installation, caching, and CI setup.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};
use std::{fs, thread};

use cargo_anvil::test_support::{Cli, run_update};
use serde_json::Value;
use tempfile::TempDir;

/// Owns a generated repository and its isolated Cargo home.
struct Fixture {
    temp: TempDir,
    root: PathBuf,
    cargo_home: PathBuf,
}

impl Fixture {
    /// Creates an isolated generated repository outside the source worktree.
    fn new(manifest: &str, justfile: &str) -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        assert!(!root.starts_with(std::env::current_dir().unwrap()));
        write(
            &root.join("Cargo.toml"),
            "[package]\nname = \"fixture-bootstrap\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        run_update(
            &cargo_anvil::Catalog::anvil(),
            &Cli {
                backends: vec!["github".to_owned(), "ado".to_owned()],
                no_backends: false,
                dry_run: false,
                force: false,
            },
            &root,
        )
        .unwrap();
        write(&root.join("Cargo.toml"), manifest);
        if manifest.contains("[package]") {
            write(&root.join("src/lib.rs"), "");
        }
        if !justfile.is_empty() {
            write(&root.join("Justfile"), justfile);
        }
        let cargo_home = temp.path().join("cargo-home");
        fs::create_dir_all(cargo_home.join("bin")).unwrap();
        Self { temp, root, cargo_home }
    }

    /// Generates a valid locked workspace after fixture manifests are complete.
    fn lock(&self) {
        run_success(cargo(), &["generate-lockfile"], &self.root, self.environment());
    }

    /// Returns process-local environment values without mutating test-global state.
    fn environment(&self) -> HashMap<String, String> {
        let mut path = native_tool_directory()
            .map(|directory| format!("{}{}", directory.display(), path_separator()))
            .unwrap_or_default();
        path.push_str(&std::env::var("PATH").unwrap_or_default());
        HashMap::from([
            ("CARGO_HOME".to_owned(), self.cargo_home.to_string_lossy().into_owned()),
            // Temporary fixtures lack the repository's rust-toolchain file, so
            // select the same compiler explicitly.
            ("RUSTUP_TOOLCHAIN".to_owned(), "1.99.1".to_owned()),
            ("PATH".to_owned(), path),
        ])
    }

    /// Runs the generated PowerShell helper.
    fn helper(&self, arguments: &[&str]) -> Output {
        self.helper_with_environment(arguments, self.environment())
    }

    /// Runs the generated PowerShell helper with process-local environment overrides.
    fn helper_with_environment(&self, arguments: &[&str], environment: HashMap<String, String>) -> Output {
        let script = self.root.join(".anvil/workspace-tools.ps1");
        run(
            "pwsh",
            &std::iter::once("-NoProfile")
                .chain(std::iter::once("-File"))
                .chain(std::iter::once(script.to_str().unwrap()))
                .chain(arguments.iter().copied())
                .collect::<Vec<_>>(),
            &self.root,
            environment,
        )
    }

    /// Plans workspace tools for one setup group.
    fn plan(&self, group: &str) -> Value {
        let output = self.helper(&["plan", "--repo-root", self.root.to_str().unwrap(), "--group", group]);
        assert_success(&output);
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// Ensures the selected workspace tools in an isolated fingerprint root.
    fn ensure(&self, group: &str, ws_root: &Path) -> PathBuf {
        let output = self.helper(&[
            "ensure",
            "--repo-root",
            self.root.to_str().unwrap(),
            "--group",
            group,
            "--root",
            ws_root.to_str().unwrap(),
        ]);
        assert_success(&output);
        PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
    }

    /// Adds a root-level Just recipe without changing generated Anvil files.
    fn append_just(&self, body: &str) {
        let mut justfile = fs::read_to_string(self.root.join("Justfile")).unwrap();
        justfile.push_str("\n\n");
        justfile.push_str(body);
        write(&self.root.join("Justfile"), &justfile);
    }
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn cargo() -> &'static str {
    if cfg!(windows) { "cargo.exe" } else { "cargo" }
}

fn run(command: impl AsRef<OsStr>, arguments: &[&str], root: &Path, environment: impl IntoIterator<Item = (String, String)>) -> Output {
    let mut child = Command::new(command);
    child.args(arguments).current_dir(root);
    child.env_remove("RUSTUP_TOOLCHAIN");
    child.env_remove("ANVIL_WORKSPACE_TOOLS_ACTIVE_ROOT");
    for (name, value) in environment {
        child.env(name, value);
    }
    child.output().unwrap()
}

fn run_success(command: impl AsRef<OsStr>, arguments: &[&str], root: &Path, environment: impl IntoIterator<Item = (String, String)>) {
    let output = run(command, arguments, root, environment);
    assert_success(&output);
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed with {}.\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn combined(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn prepend_path(environment: &mut HashMap<String, String>, directory: &Path) {
    let previous = environment
        .get("PATH")
        .cloned()
        .unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
    environment.insert(
        "PATH".to_owned(),
        format!("{}{}{}", directory.display(), path_separator(), previous),
    );
}

fn path_separator() -> &'static str {
    if cfg!(windows) { ";" } else { ":" }
}

fn native_tool_directory() -> Option<PathBuf> {
    for directory in std::env::split_paths(&std::env::var_os("PATH")?) {
        let candidate = directory.join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
        if candidate.is_file() && !candidate.to_string_lossy().contains(".msrustup") {
            return Some(directory);
        }
    }
    None
}

/// Finds the executable selected from the test process path.
fn find_executable(name: &str, path: &str) -> PathBuf {
    std::env::split_paths(path)
        .map(|directory| directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        .find(|candidate| candidate.is_file())
        .unwrap()
}

/// Compiles one executable that records and forwards native tool invocations.
fn prepare_recording_proxies(directory: &Path, environment: HashMap<String, String>) {
    let source = directory.join("proxy.rs");
    let proxy = directory.join(format!("proxy{}", std::env::consts::EXE_SUFFIX));
    write(
        &source,
        r#"use std::fs::OpenOptions;
use std::io::Write;
use std::process::Command;

fn main() {
    let name = std::env::current_exe()
        .unwrap()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .to_uppercase();
    let target = std::env::var(format!("ANVIL_TEST_{name}_TARGET")).unwrap();
    let marker = std::env::var(format!("ANVIL_TEST_{name}_MARKER")).unwrap();
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let mut output = OpenOptions::new().create(true).append(true).open(marker).unwrap();
    writeln!(
        output,
        "{}\t{}",
        std::env::current_dir().unwrap().display(),
        arguments.join("\t")
    )
    .unwrap();
    drop(output);

    let status = Command::new(target).args(arguments).status().unwrap();
    std::process::exit(status.code().unwrap_or(1));
}
"#,
    );
    run_success(
        "rustc",
        &[source.to_str().unwrap(), "-o", proxy.to_str().unwrap()],
        directory,
        environment,
    );
    for name in ["cargo", "rustc", "just"] {
        fs::copy(&proxy, directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))).unwrap();
    }
}

fn write_executable(path: &Path, contents: &str) {
    write(path, contents);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }
}

fn write_cargo_list_shim(directory: &Path) {
    #[cfg(windows)]
    {
        let source = directory.join("cargo.rs");
        write(
            &source,
            r#"fn main() {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if arguments != ["install", "--list"] {
        std::process::exit(9);
    }

    print!("{}", std::env::var("ANVIL_TEST_CARGO_LIST").unwrap());
}
"#,
        );
        run_success(
            "rustc",
            &[source.to_str().unwrap(), "-o", directory.join("cargo.exe").to_str().unwrap()],
            directory,
            [],
        );
    }
    #[cfg(not(windows))]
    write_executable(
        &directory.join("cargo"),
        "#!/bin/sh\nprintf '%s' \"$ANVIL_TEST_CARGO_LIST\"\n[ \"$1\" = install ] && [ \"$2\" = --list ] || exit 9\n",
    );
}

fn write_rustup_shim(directory: &Path) {
    #[cfg(windows)]
    write(&directory.join("rustup.cmd"), "@echo off\r\nexit /b 0\r\n");
    #[cfg(not(windows))]
    write_executable(&directory.join("rustup"), "#!/bin/sh\nexit 0\n");
}

fn basic_tool_manifest(version: &str) -> String {
    ("[workspace]\nresolver = \"2\"\nmembers = [\"crates/cargo-each\", \"crates/cargo-delta\"]\n\
         [workspace.package]\nedition = \"2024\"\n\n\
         [package]\nname = \"fixture-root\"\nversion = \"0.1.0\"\nedition.workspace = true\n\n")
        .to_owned()
        + &format!("\n# Tool package is declared in its member manifest.\n# version {version}\n")
}

fn write_cargo_each(root: &Path, version: &str, minimum: Option<&str>, message: &str) {
    write(
        &root.join("crates/cargo-each/Cargo.toml"),
        &format!(
            "[package]\nname = \"cargo-each\"\nversion = \"{version}\"\nedition = \"2024\"\n\
             [[bin]]\nname = \"cargo-each\"\npath = \"src/main.rs\"\n{}",
            minimum
                .map(|value| format!("required-features = [\"{value}\"]\n"))
                .unwrap_or_default()
        ),
    );
    write(
        &root.join("crates/cargo-each/src/main.rs"),
        &format!(
            "fn main() {{\n\
                let marker = std::env::var_os(\"ANVIL_TEST_CARGO_EACH_MARKER\").unwrap();\n\
                std::fs::write(marker, std::env::args().skip(1).collect::<Vec<_>>().join(\" \")).unwrap();\n\
                println!(\"{message}\");\n\
             }}\n"
        ),
    );
}

/// Writes a local cargo-delta binary for workspace tool setup tests.
fn write_cargo_delta(root: &Path, version: &str) {
    write(
        &root.join("crates/cargo-delta/Cargo.toml"),
        &format!(
            "[package]\nname = \"cargo-delta\"\nversion = \"{version}\"\nedition = \"2024\"\n\
             [[bin]]\nname = \"cargo-delta\"\npath = \"src/main.rs\"\n"
        ),
    );
    write(&root.join("crates/cargo-delta/src/main.rs"), "fn main() {}\n");
}

fn create_tool_fixture(version: &str, package: &str, bin: &str, extras: &str) -> Fixture {
    let manifest = format!(
        "[workspace]\nresolver = \"2\"\nmembers = [\"tool\"]\n\n\
         [package]\nname = \"fixture-root\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         {extras}"
    );
    let fixture = Fixture::new(
        &manifest,
        &format!(
            "import '.anvil/anvil.just'\n\n\
             anvil-custom-setup: (anvil-install-tool \"{bin}\" \"\")\n"
        ),
    );
    write(
        &fixture.root.join("tool/Cargo.toml"),
        &format!(
            "[package]\nname = \"{package}\"\nversion = \"{version}\"\nedition = \"2024\"\n\
             [[bin]]\nname = \"{bin}\"\npath = \"src/main.rs\"\n"
        ),
    );
    write(
        &fixture.root.join("tool/src/main.rs"),
        "fn main() { println!(\"workspace tool\"); }\n",
    );
    fixture.lock();
    fixture
}

fn git(root: &Path, arguments: &[&str]) -> Output {
    run("git", arguments, root, [])
}

fn fingerprint(fixture: &Fixture, group: &str) -> String {
    fixture.plan(group)["fingerprint"].as_str().unwrap().to_owned()
}

/// Verifies that a valid cache entry does not need the lease's exclusive lock.
fn assert_valid_cache_hit_with_shared_lease(fixture: &Fixture, ws_root: &Path, group: &str) {
    let fingerprint = fingerprint(fixture, group);
    let lease_path = ws_root.join(format!("{fingerprint}.lease"));
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lease_path)
        .unwrap();
    lease.lock_shared().unwrap();

    let script = fixture.root.join(".anvil/workspace-tools.ps1");
    let root = fixture.root.clone();
    let environment = fixture.environment();
    let ws_root = ws_root.to_owned();
    let group = group.to_owned();
    let mut command = Command::new("pwsh");
    command
        .args([
            "-NoProfile",
            "-File",
            script.to_str().unwrap(),
            "ensure",
            "--repo-root",
            root.to_str().unwrap(),
            "--root",
            ws_root.to_str().unwrap(),
            "--group",
            &group,
        ])
        .current_dir(&root)
        .env_remove("RUSTUP_TOOLCHAIN")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in environment {
        command.env(name, value);
    }

    let mut child = command.spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut stderr_output = String::new();
    let mut lease = Some(lease);
    let mut contention_occurred = false;
    loop {
        let mut line = String::new();
        if stderr.read_line(&mut line).unwrap() == 0 {
            break;
        }
        stderr_output.push_str(&line);
        if line.contains("Waiting for workspace tool cache lock") {
            contention_occurred = true;
            // Release the shared lease immediately so a regressed cache lookup cannot
            // leave the child blocked indefinitely.
            drop(lease.take());
        }
    }
    drop(lease.take());

    let output = child.wait_with_output().unwrap();
    let output = Output {
        status: output.status,
        stdout: output.stdout,
        stderr: stderr_output.into_bytes(),
    };
    assert!(
        !contention_occurred,
        "a valid cache hit waited for the exclusive lease:\n{}",
        combined(&output)
    );
    assert_success(&output);
}

fn make_plan_script(fixture: &Fixture, backend: &str, group: &str) -> (PathBuf, HashMap<String, String>) {
    let template = if backend == "github" {
        include_str!("../templates/github/setup-action.yml")
    } else {
        include_str!("../templates/ado/steps/setup.yml")
    };
    let marker = if backend == "github" {
        "- name: Plan workspace tools"
    } else {
        "displayName: anvil setup (plan workspace tools)"
    };
    let lines = template.lines().collect::<Vec<_>>();
    let marker_index = lines.iter().position(|line| line.contains(marker)).unwrap();
    let block_index = if backend == "github" {
        (marker_index + 1..lines.len())
            .find(|index| lines[*index].trim() == "run: |")
            .unwrap()
    } else {
        (0..marker_index).rev().find(|index| lines[*index].trim() == "- pwsh: |").unwrap()
    };
    let mut body = String::new();
    for line in &lines[block_index + 1..] {
        let indentation = line.chars().take_while(|character| character.is_whitespace()).count();
        if backend == "github" {
            if !line.trim().is_empty() && indentation < 8 {
                break;
            }
            body.push_str(line.strip_prefix("        ").unwrap_or(line));
        } else {
            if !line.trim().is_empty() && indentation < 10 {
                break;
            }
            body.push_str(line.strip_prefix("          ").unwrap_or(line));
        }
        body.push('\n');
    }
    let body = body.replace("@ANVIL_WORKSPACE_DIR_JSON@", "\".\"");
    let body = if backend == "ado" {
        body.replace("${{ parameters.group }}", group)
    } else {
        body
    };
    let script = fixture.temp.path().join(format!("{backend}-plan.ps1"));
    write(&script, &body);
    let mut environment = fixture.environment();
    environment.insert("ANVIL_GROUP".to_owned(), group.to_owned());
    (script, environment)
}

fn extract_install_script(fixture: &Fixture, backend: &str, group: &str) -> PathBuf {
    let template = if backend == "github" {
        include_str!("../templates/github/setup-action.yml")
    } else {
        include_str!("../templates/ado/steps/setup.yml")
    };
    let marker = if backend == "github" {
        "- name: Install workspace tools"
    } else {
        "displayName: anvil setup (install workspace tools)"
    };
    let lines = template.lines().collect::<Vec<_>>();
    let marker_index = lines.iter().position(|line| line.contains(marker)).unwrap();
    let block_index = if backend == "github" {
        (marker_index + 1..lines.len())
            .find(|index| lines[*index].trim() == "run: |")
            .unwrap()
    } else {
        (0..marker_index).rev().find(|index| lines[*index].trim() == "- pwsh: |").unwrap()
    };
    let indentation = if backend == "github" { "        " } else { "          " };
    let mut body = lines[block_index + 1..]
        .iter()
        .take_while(|line| line.trim().is_empty() || line.starts_with(indentation))
        .map(|line| line.strip_prefix(indentation).unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    if backend == "ado" {
        let plan = fixture.plan(group);
        let fingerprint = plan["fingerprint"].as_str().unwrap();
        let cargo_home = fixture.cargo_home.to_string_lossy();
        let ws_root = fixture.temp.path().join("workspace-tools");
        body = body
            .replace("${{ parameters.group }}", group)
            .replace("$(anvil_workspace_tools_root)", ws_root.to_str().unwrap())
            .replace("$(anvil_workspace_tools_fingerprint)", fingerprint)
            .replace("$(anvil_cargo_home)", &cargo_home);
    }
    let body = body.replace("@ANVIL_WORKSPACE_DIR_JSON@", "\".\"");
    let script = fixture.temp.path().join(format!("{backend}-install.ps1"));
    write(&script, &body);
    script
}

#[test]
fn helper_uses_nested_cargo_workspace_under_repository_root() {
    let fixture = Fixture::new(
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "import '.anvil/anvil.just'\n\n\
         anvil-custom-setup: (anvil-install-tool \"cargo-nested\" \"\")\n",
    );
    fs::remove_file(fixture.root.join("Cargo.toml")).unwrap();
    let workspace = fixture.root.join("sources/Rust");
    write(
        &workspace.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"tool\"]\n",
    );
    write(
        &workspace.join("tool/Cargo.toml"),
        "[package]\nname = \"cargo-nested\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-nested\"\npath = \"src/main.rs\"\n",
    );
    write(
        &workspace.join("tool/src/main.rs"),
        "fn main() { println!(\"nested workspace tool\"); }\n",
    );
    run_success(
        cargo(),
        &[
            "generate-lockfile",
            "--manifest-path",
            workspace.join("Cargo.toml").to_str().unwrap(),
        ],
        &fixture.root,
        fixture.environment(),
    );

    let shim = fixture.temp.path().join("recording-tools");
    fs::create_dir_all(&shim).unwrap();
    prepare_recording_proxies(&shim, fixture.environment());
    let mut environment = fixture.environment();
    prepend_path(&mut environment, &shim);
    for name in ["cargo", "rustc", "just"] {
        let key = name.to_uppercase();
        environment.insert(
            format!("ANVIL_TEST_{key}_TARGET"),
            find_executable(name, &fixture.environment()["PATH"]).to_string_lossy().into_owned(),
        );
        environment.insert(
            format!("ANVIL_TEST_{key}_MARKER"),
            shim.join(format!("{name}.log")).to_string_lossy().into_owned(),
        );
    }

    let plan = fixture.helper_with_environment(
        &["plan", "--repo-root", ".", "--workspace-dir", "sources/Rust", "--group", "custom"],
        environment.clone(),
    );
    assert_success(&plan);
    let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert!(plan["has_workspace_tools"].as_bool().unwrap());

    let ensured = fixture.helper_with_environment(
        &[
            "ensure",
            "--repo-root",
            ".",
            "--workspace-dir",
            "sources/Rust",
            "--root",
            "nested-workspace-tools",
            "--group",
            "custom",
        ],
        environment,
    );
    assert_success(&ensured);
    let active = PathBuf::from(String::from_utf8(ensured.stdout).unwrap().trim());
    assert!(active.is_absolute());
    assert!(
        active
            .join("bin")
            .join(if cfg!(windows) { "cargo-nested.exe" } else { "cargo-nested" })
            .is_file()
    );

    for name in ["cargo", "rustc", "just"] {
        let log = fs::read_to_string(shim.join(format!("{name}.log"))).unwrap();
        assert!(!log.is_empty(), "{name} was not invoked");
        for invocation in log.lines() {
            assert_eq!(
                fs::canonicalize(invocation.split('\t').next().unwrap()).unwrap(),
                fs::canonicalize(&workspace).unwrap(),
                "{name} did not run from the selected workspace: {invocation}"
            );
        }
    }
    let just_log = fs::read_to_string(shim.join("just.log")).unwrap();
    let justfile = just_log
        .lines()
        .find_map(|invocation| invocation.split('\t').skip_while(|field| *field != "--justfile").nth(1))
        .unwrap();
    assert_eq!(
        fs::canonicalize(justfile).unwrap(),
        fs::canonicalize(fixture.root.join("Justfile")).unwrap(),
        "the repository Justfile was not selected: {just_log}"
    );
}

#[test]
fn inventory_supports_package_only_manifests() {
    let fixture = Fixture::new(
        "[package]\nname = \"standalone-tool\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
        "import '.anvil/anvil.just'\n",
    );
    write(&fixture.root.join("src/main.rs"), "fn main() {}\n");

    let output = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&output);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        "pkg|standalone-tool|\nbin|standalone-tool|standalone-tool|\n"
    );
}

#[test]
fn quoted_manifest_tables_remain_workspace_tools() {
    let fixture = Fixture::new(
        "[workspace]\nmembers = [\"tool\"]\n",
        "import '.anvil/anvil.just'\n\
         anvil-quoted-setup: (anvil-install-tool \"cargo-quoted\" \"1.0.0\")\n",
    );
    write(
        &fixture.root.join("tool/Cargo.toml"),
        "[\"package\"]\nname = \"cargo-quoted\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         autobins = false\n\
         [[ \"bin\" ]]\nname = \"cargo-quoted\"\npath = \"src/main.rs\"\n",
    );
    write(&fixture.root.join("tool/src/main.rs"), "fn main() {}\n");
    fixture.lock();

    let inventory = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&inventory);
    assert_eq!(
        String::from_utf8(inventory.stdout).unwrap().replace("\r\n", "\n"),
        "pkg|cargo-quoted|\nbin|cargo-quoted|cargo-quoted|\n"
    );

    let plan = fixture.plan("quoted");
    assert_eq!(plan["tools"][0]["bin"], "cargo-quoted");
    assert_eq!(plan["tools"][0]["package"], "cargo-quoted");
    assert_success(&run(
        "just",
        &["anvil-install-tool", "cargo-quoted", "1.0.0"],
        &fixture.root,
        fixture.environment(),
    ));
    assert!(fixture.cargo_home.join("bin").join(executable_name("cargo-quoted")).is_file());
}

#[test]
fn inventory_follows_legacy_dependency_tables_with_hyphenated_precedence() {
    let fixture = Fixture::new(
        "[workspace]\nmembers = [\"app\"]\n",
        "import '.anvil/anvil.just'\n\
         anvil-legacy-setup: (anvil-install-tool \"cargo-legacy\" \"1.0.0\")\n",
    );
    write(
        &fixture.root.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\
         [build_dependencies]\ncargo-legacy = { path = \"../legacy\" }\n\
         [target.'cfg(windows)'.dev_dependencies]\ntarget-legacy = { path = \"../target-legacy\" }\n\
         [target.'cfg(unix)'.dev-dependencies]\nignored = { path = \"../missing\" }\n\
         [target.'cfg(unix)'.dev_dependencies]\nshould-ignore = { path = \"../should-ignore\" }\n",
    );
    write(&fixture.root.join("app/src/lib.rs"), "");
    write(
        &fixture.root.join("legacy/Cargo.toml"),
        "[package]\nname = \"cargo-legacy\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-legacy\"\npath = \"src/main.rs\"\n",
    );
    write(&fixture.root.join("legacy/src/main.rs"), "fn main() {}\n");
    write(
        &fixture.root.join("target-legacy/Cargo.toml"),
        "[package]\nname = \"target-legacy\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&fixture.root.join("target-legacy/src/lib.rs"), "");
    write(
        &fixture.root.join("should-ignore/Cargo.toml"),
        "[package]\nname = \"should-ignore\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&fixture.root.join("should-ignore/src/lib.rs"), "");

    let inventory = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&inventory);
    let inventory = String::from_utf8(inventory.stdout).unwrap().replace("\r\n", "\n");
    assert!(inventory.contains("pkg|cargo-legacy|\n"));
    assert!(inventory.contains("pkg|target-legacy|\n"));
    assert!(!inventory.contains("should-ignore"));
}

#[test]
fn inventory_excludes_descendants_of_literal_workspace_excludes() {
    let fixture = Fixture::new(
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"vendor\"]\n",
        "import '.anvil/anvil.just'\n",
    );
    write(
        &fixture.root.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [dependencies]\nvendor-tool = { path = \"../vendor/tool\" }\n",
    );
    write(&fixture.root.join("app/src/lib.rs"), "");
    write(
        &fixture.root.join("vendor/tool/Cargo.toml"),
        "[package]\nname = \"vendor-tool\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&fixture.root.join("vendor/tool/src/main.rs"), "fn main() {}\n");

    let inventory = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&inventory);
    assert_eq!(String::from_utf8(inventory.stdout).unwrap().replace("\r\n", "\n"), "pkg|app|\n");
}

#[test]
fn inventory_preserves_explicit_members_inside_excluded_prefixes() {
    let fixture = Fixture::new(
        "[workspace]\nmembers = [\"app\", \"vendor/explicit\"]\nexclude = [\"vendor\"]\n",
        "import '.anvil/anvil.just'\n",
    );
    write(
        &fixture.root.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [dependencies]\nexplicit = { path = \"../vendor/explicit\" }\n\
         implicit = { path = \"../vendor/implicit\" }\n",
    );
    for name in ["explicit", "implicit"] {
        write(
            &fixture.root.join(format!("vendor/{name}/Cargo.toml")),
            &format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nedition = \"2024\"\n"),
        );
        write(&fixture.root.join(format!("vendor/{name}/src/lib.rs")), "");
    }

    let inventory = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&inventory);
    assert_eq!(
        String::from_utf8(inventory.stdout).unwrap().replace("\r\n", "\n"),
        "pkg|app|\npkg|explicit|\n"
    );
}

#[test]
fn inventory_recognizes_only_exact_dependency_table_names() {
    let fixture = Fixture::new("[workspace]\nmembers = [\"app\"]\n", "import '.anvil/anvil.just'\n");
    write(
        &fixture.root.join("app/Cargo.toml"),
        "dev-dependencies = { inline = { path = \"../inline\" } }\n\
         build-dependencies.dotted.path = \"../dotted\"\n\
         [package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [package.metadata.dependencies]\nphantom = { path = \"../phantom\" }\n\
         [dev_dependencies]\nignored = { path = \"../ignored\" }\n\
         [build_dependencies]\nignored-build = { path = \"../ignored-build\" }\n\
         [target.'cfg(windows)'.Dev-Dependencies]\nuppercase = { path = \"../uppercase\" }\n\
         [target.'cfg(windows)'.dev_dependencies]\nlegacy = { path = \"../legacy\" }\n\
         [target.'cfg(unix)']\n\
         dev-dependencies = { target-inline = { path = \"../target-inline\" } }\n\
         [target.'cfg(unix)'.dev_dependencies]\n\
         ignored-target = { path = \"../ignored-target\" }\n",
    );
    for name in [
        "inline",
        "dotted",
        "phantom",
        "ignored",
        "ignored-build",
        "uppercase",
        "legacy",
        "target-inline",
        "ignored-target",
    ] {
        write(
            &fixture.root.join(format!("{name}/Cargo.toml")),
            &format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nedition = \"2024\"\n"),
        );
    }

    let inventory = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&inventory);
    assert_eq!(
        String::from_utf8(inventory.stdout).unwrap().replace("\r\n", "\n"),
        concat!(
            "pkg|app|\n",
            "pkg|dotted|\n",
            "pkg|inline|\n",
            "pkg|legacy|\n",
            "pkg|target-inline|\n"
        )
    );
}

#[test]
fn inventory_follows_inline_dependency_table_entries() {
    let fixture = Fixture::new(
        "dev-dependencies = { dotted.path = \"dotted\", \
         \"double-quoted\".\"path\" = \"double-quoted\", \
         'literal-quoted'.'path' = \"literal-quoted\", \
         nested-double = { \"path\" = \"nested-double\" }, \
         nested-single = { 'path' = \"nested-single\" }, \
         nested-bare = { path = \"nested-bare\" } }\n\
         [package]\n\
         name = \"app\"\n\
         version = \"1.0.0\"\n\
         edition = \"2024\"\n\
         [dev_dependencies]\n\
         ignored = { path = \"../ignored\" }\n",
        "import '.anvil/anvil.just'\n",
    );
    for name in [
        "dotted",
        "double-quoted",
        "literal-quoted",
        "nested-double",
        "nested-single",
        "nested-bare",
        "ignored",
    ] {
        write(
            &fixture.root.join(format!("{name}/Cargo.toml")),
            &format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nedition = \"2024\"\n"),
        );
    }

    let inventory = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&inventory);
    assert_eq!(
        String::from_utf8(inventory.stdout).unwrap().replace("\r\n", "\n"),
        concat!(
            "pkg|app|\n",
            "pkg|dotted|\n",
            "pkg|double-quoted|\n",
            "pkg|literal-quoted|\n",
            "pkg|nested-bare|\n",
            "pkg|nested-double|\n",
            "pkg|nested-single|\n"
        )
    );
}

#[test]
fn inventory_reads_workspace_globs_excludes_and_standard_binary_targets() {
    let fixture = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\n\
             \"tools/**\",\n\
             \"libs/*\",\n\
         ]\nexclude = [\"tools/excluded\"]\n",
        "import '.anvil/anvil.just'\n",
    );
    write(
        &fixture.root.join("tools/auto/Cargo.toml"),
        "[package]\nname = \"auto-tool\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&fixture.root.join("tools/auto/src/main.rs"), "fn main() {}\n");
    write(&fixture.root.join("tools/auto/src/bin/aux.rs"), "fn main() {}\n");
    write(&fixture.root.join("tools/auto/src/bin/nested/main.rs"), "fn main() {}\n");
    write(
        &fixture.root.join("tools/manual/Cargo.toml"),
        "[package]\nname = \"manual-tool\"\nversion = \"2.0.0\"\nedition = \"2024\"\nautobins = false\n\
         [[bin]]\nname = \"manual-command\"\npath = \"src/main.rs\"\n",
    );
    write(&fixture.root.join("tools/manual/src/main.rs"), "fn main() {}\n");
    write(
        &fixture.root.join("tools/excluded/Cargo.toml"),
        "[package]\nname = \"excluded-tool\"\nversion = \"3.0.0\"\nedition = \"2024\"\n",
    );
    write(&fixture.root.join("tools/excluded/src/main.rs"), "fn main() {}\n");
    write(
        &fixture.root.join("libs/library/Cargo.toml"),
        "[package]\nname = \"library\"\nversion = \"4.0.0\"\nedition = \"2024\"\n",
    );
    write(&fixture.root.join("libs/library/src/lib.rs"), "");

    let output = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&output);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        concat!(
            "pkg|auto-tool|\n",
            "pkg|library|\n",
            "pkg|manual-tool|\n",
            "bin|auto-tool|auto-tool|\n",
            "bin|aux|auto-tool|\n",
            "bin|manual-command|manual-tool|\n",
            "bin|nested|auto-tool|\n"
        )
    );
}

#[test]
fn planning_avoids_locked_metadata_without_workspace_tools() {
    let library = Fixture::new(
        "[package]\nname = \"library-only\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
        "import '.anvil/anvil.just'\n\
         anvil-library-setup: (anvil-install-tool \"external-tool\" \"1.0.0\")\n",
    );
    let lock = library.root.join("Cargo.lock");
    assert!(!lock.exists());
    let plan = library.helper(&["plan", "--repo-root", library.root.to_str().unwrap(), "--group", "library"]);
    assert_success(&plan);
    let payload: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(payload["has_workspace_tools"], false);
    assert_eq!(payload["tools"].as_array().unwrap().len(), 0);

    let ensure = library.helper(&[
        "ensure",
        "--repo-root",
        library.root.to_str().unwrap(),
        "--root",
        library.temp.path().join("workspace-tools").to_str().unwrap(),
        "--group",
        "library",
    ]);
    assert_success(&ensure);
    assert_eq!(ensure.stdout, [] as [u8; 0]);

    let tool = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"tool\"]\n",
        "import '.anvil/anvil.just'\n\
         anvil-local-setup: (anvil-install-tool \"cargo-foo\" \"1.0.0\")\n",
    );
    write(
        &tool.root.join("tool/Cargo.toml"),
        "[package]\nname = \"cargo-foo\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&tool.root.join("tool/src/main.rs"), "fn main() {}\n");
    let missing_lock = tool.helper(&["plan", "--repo-root", tool.root.to_str().unwrap(), "--group", "local"]);
    assert!(!missing_lock.status.success());
    assert!(combined(&missing_lock).contains("cargo generate-lockfile"));
}

#[test]
fn inventory_preserves_member_glob_character_classes_and_literal_excludes() {
    for excludes in ["tools/[!a]*", "tools/[^a]*"] {
        let fixture = Fixture::new(
            &format!("[workspace]\nmembers = [\"tools/[]-a]*\"]\nexclude = [\"{excludes}\"]\n"),
            "import '.anvil/anvil.just'\n",
        );
        for (directory_name, package_name) in [("alpha", "alpha"), ("-alternate", "alternate"), ("]bracket", "bracket")] {
            write(
                &fixture.root.join(format!("tools/{directory_name}/Cargo.toml")),
                &format!("[package]\nname = \"{package_name}\"\nversion = \"1.0.0\"\nedition = \"2024\"\n"),
            );
            write(&fixture.root.join(format!("tools/{directory_name}/src/main.rs")), "fn main() {}\n");
        }

        let output = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
        assert_success(&output);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
            "pkg|alpha|\npkg|bracket|\nbin|alpha|alpha|\nbin|bracket|bracket|\n"
        );
    }
}

#[test]
fn inventory_does_not_auto_discover_paths_claimed_by_explicit_bins() {
    let fixture = Fixture::new(
        "[package]\nname = \"fixture\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"renamed-root\"\n\
         [[bin]]\nname = \"renamed-flat\"\npath = \"src/bin/flat.rs\"\n\
         [[bin]]\nname = \"renamed-nested\"\npath = \"./src/bin/nested/../nested/main.rs\"\n",
        "import '.anvil/anvil.just'\n",
    );
    for relative in ["src/main.rs", "src/bin/flat.rs", "src/bin/nested/main.rs"] {
        write(&fixture.root.join(relative), "fn main() {}\n");
    }

    let output = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&output);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        concat!(
            "pkg|fixture|\n",
            "bin|fixture|fixture|\n",
            "bin|renamed-flat|fixture|\n",
            "bin|renamed-nested|fixture|\n",
            "bin|renamed-root|fixture|\n"
        )
    );
}

#[test]
fn inventory_keeps_package_binary_for_pathless_explicit_bin_name() {
    let fixture = Fixture::new(
        "[package]\nname = \"fixture\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"other\"\n",
        "import '.anvil/anvil.just'\n",
    );
    write(&fixture.root.join("src/main.rs"), "fn main() {}\n");
    write(&fixture.root.join("src/bin/other.rs"), "fn main() {}\n");

    let output = fixture.helper(&["inventory", "--repo-root", fixture.root.to_str().unwrap()]);
    assert_success(&output);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        concat!("pkg|fixture|\n", "bin|fixture|fixture|\n", "bin|other|fixture|\n")
    );
}

#[test]
fn fix_a_handles_install_sources_and_binary_ownership() {
    let fixture = Fixture::new(
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "import '.anvil/anvil.just'\n",
    );
    fs::remove_file(fixture.root.join("Cargo.toml")).unwrap();
    let shim = fixture.temp.path().join("shim");
    fs::create_dir_all(&shim).unwrap();
    write_cargo_list_shim(&shim);
    let cases = [
        "cargo-each v0.9.0:\n    cargo-each\n",
        "cargo-each v0.9.0 (C:\\path\\to\\crate):\n    cargo-each\n",
        "cargo-each v0.9.0 (https://example.invalid/repo.git#abcdef):\n    cargo-each\n",
        "alt-pkg v0.9.0 (C:\\path\\to\\crate):\n    cargo-each\n",
    ];

    for listing in cases {
        for minimum in ["0.8.0", ""] {
            let mut environment = fixture.environment();
            prepend_path(&mut environment, &shim);
            environment.insert("ANVIL_TEST_CARGO_LIST".to_owned(), listing.to_owned());
            let output = run(
                "just",
                &["anvil-check-tool", "cargo-each", minimum],
                &fixture.root,
                environment.clone(),
            );
            assert_success(&output);
            if minimum.is_empty() {
                continue;
            }
            let output = run("just", &["anvil-install-tool", "cargo-each", minimum], &fixture.root, environment);
            assert_success(&output);
        }
    }

    let mut environment = fixture.environment();
    prepend_path(&mut environment, &shim);
    environment.insert(
        "ANVIL_TEST_CARGO_LIST".to_owned(),
        "cargo-each v0.9.0 (C:\\path\\to\\crate):\n    cargo-each\n".to_owned(),
    );
    let below_minimum = run(
        "just",
        &["anvil-check-tool", "cargo-each", "1.0.0"],
        &fixture.root,
        environment.clone(),
    );
    assert!(!below_minimum.status.success());
    let disabled = run(
        "just",
        &["anvil-check-tool", "cargo-missing", "99.0.0", "false"],
        &fixture.root,
        environment.clone(),
    );
    assert_success(&disabled);
    environment.insert(
        "ANVIL_TEST_CARGO_LIST".to_owned(),
        "cargo-foobar v9.0.0:\n    cargo-foobar\n".to_owned(),
    );
    let prefix = run("just", &["anvil-check-tool", "cargo-foo", ""], &fixture.root, environment);
    assert!(!prefix.status.success(), "cargo-foobar must not satisfy cargo-foo");
}

#[test]
fn tool_version_comes_from_the_package_that_owns_the_binary() {
    let fixture = Fixture::new(
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "import '.anvil/anvil.just'\n",
    );
    fs::remove_file(fixture.root.join("Cargo.toml")).unwrap();
    let shim = fixture.temp.path().join("shim");
    fs::create_dir_all(&shim).unwrap();
    write_cargo_list_shim(&shim);
    let mut environment = fixture.environment();
    prepend_path(&mut environment, &shim);
    environment.insert(
        "ANVIL_TEST_CARGO_LIST".to_owned(),
        "cargo-widget v2.0.0:\n    helper\nwidgets v1.0.0:\n    cargo-widget\n".to_owned(),
    );

    let wrong_package_version = run(
        "just",
        &["anvil-check-tool", "cargo-widget", "2.0.0"],
        &fixture.root,
        environment.clone(),
    );
    assert!(!wrong_package_version.status.success());

    let owning_package_version = run("just", &["anvil-check-tool", "cargo-widget", "1.0.0"], &fixture.root, environment);
    assert_success(&owning_package_version);
}

#[test]
fn prerelease_semver_and_all_declared_minimums_are_enforced() {
    let fixture = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"tool\"]\n\
         [package]\nname = \"fixture-root\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "import '.anvil/anvil.just'\n\n\
         anvil-prerelease-setup: \
         (anvil-install-tool \"cargo-foo\" \"1.0.0\") \
         (anvil-install-tool \"cargo-foo\" \"1.2.0-beta.1\")\n",
    );
    write(
        &fixture.root.join("tool/Cargo.toml"),
        "[package]\nname = \"cargo-foo\"\nversion = \"1.2.0-beta.1\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-foo\"\npath = \"src/main.rs\"\n",
    );
    write(&fixture.root.join("tool/src/main.rs"), "fn main() {}\n");
    fixture.lock();
    let failure = fixture.helper(&["plan", "--repo-root", fixture.root.to_str().unwrap(), "--group", "prerelease"]);
    assert!(!failure.status.success(), "a prerelease cannot satisfy stable >=1.0.0");

    let shim = fixture.temp.path().join("shim");
    fs::create_dir_all(&shim).unwrap();
    write_cargo_list_shim(&shim);
    for (installed, minimum, accepted) in [
        ("1.2.0-beta.1", "1.0.0", false),
        ("1.0.0-beta.2", "1.0.0-beta.1", true),
        ("1.0.0", "1.0.0-beta.1", true),
        ("1.0.0-99999999999999999999", "1.0.0-100000000000000000000", false),
    ] {
        let mut environment = fixture.environment();
        prepend_path(&mut environment, &shim);
        environment.insert(
            "ANVIL_TEST_CARGO_LIST".to_owned(),
            format!("cargo-foo v{installed}:\n    cargo-foo\n"),
        );
        let output = run("just", &["anvil-check-tool", "cargo-foo", minimum], &fixture.root, environment);
        assert_eq!(output.status.success(), accepted, "{}", combined(&output));
    }

    let success_fixture = create_tool_fixture("1.0.0", "cargo-foo", "cargo-foo", "");
    success_fixture.append_just(
        "anvil-multi-setup: \
         (anvil-install-tool \"cargo-foo\" \"1.0.0-beta.1\") \
         (anvil-install-tool \"cargo-foo\" \"1.0.0\")\n",
    );
    let plan = success_fixture.plan("multi");
    let minimums = plan["tools"][0]["minimums"].as_array().unwrap();
    assert_eq!(minimums.len(), 2);

    let long_prerelease = create_tool_fixture("1.0.0-99999999999999999999", "cargo-foo", "cargo-foo", "");
    long_prerelease.append_just("anvil-long-prerelease-setup: (anvil-install-tool \"cargo-foo\" \"1.0.0-100000000000000000000\")\n");
    let failure = long_prerelease.helper(&[
        "plan",
        "--repo-root",
        long_prerelease.root.to_str().unwrap(),
        "--group",
        "long-prerelease",
    ]);
    assert!(
        !failure.status.success(),
        "Cargo SemVer compares arbitrary-length numeric prerelease identifiers numerically"
    );
    assert!(combined(&failure).contains("does not satisfy"));
}

#[test]
fn cold_pr_msrv_setup_uses_the_activated_workspace_tool() {
    let fixture = Fixture::new(&basic_tool_manifest("0.9.0"), "");
    let renamed = fixture.temp.path().join("repo's-msrv-dir");
    fs::rename(&fixture.root, &renamed).unwrap();
    let fixture = Fixture {
        temp: fixture.temp,
        root: renamed,
        cargo_home: fixture.cargo_home,
    };
    write_cargo_each(&fixture.root, "0.9.0", None, "workspace-rust-version=1.99.1");
    write_cargo_delta(&fixture.root, "0.5.1");
    fixture.lock();
    let ws_root = fixture.temp.path().join("workspace-tools");
    let active = fixture.ensure("pr-msrv", &ws_root);
    assert!(active.join("bin").join(executable_name("cargo-each")).is_file());
    assert!(active.join("bin").join(executable_name("cargo-delta")).is_file());

    let mut environment = fixture.environment();
    prepend_path(&mut environment, &active.join("bin"));
    environment.insert(
        "ANVIL_WORKSPACE_TOOLS_ACTIVE_ROOT".to_owned(),
        active.to_string_lossy().into_owned(),
    );
    environment.insert("ANVIL_SKIP_WORKSPACE_TOOLS".to_owned(), "1".to_owned());
    // This test covers tool activation, not rustup installation. The shim
    // prevents host rustup managers from interpreting the isolated Cargo home.
    let shim = fixture.temp.path().join("rustup-shim");
    fs::create_dir_all(&shim).unwrap();
    write_rustup_shim(&shim);
    prepend_path(&mut environment, &shim);
    let marker = fixture.temp.path().join("cargo-each-invocation.txt");
    environment.insert("ANVIL_TEST_CARGO_EACH_MARKER".to_owned(), marker.to_string_lossy().into_owned());
    let output = run("just", &["anvil-pr-msrv-setup"], &fixture.root, environment);
    assert_success(&output);
    let invocation = fs::read_to_string(marker).unwrap();
    assert!(invocation.contains("--workspace"));
    assert!(invocation.contains("--dry-run"));
    let root_justfile = fs::read_to_string(fixture.root.join("Justfile")).unwrap();
    assert!(root_justfile.contains("set windows-shell"));
    assert!(!fixture.cargo_home.join("bin").join(executable_name("cargo-each")).exists());
}

#[cfg(windows)]
fn executable_name(name: &str) -> String {
    format!("{name}.exe")
}

#[cfg(not(windows))]
fn executable_name(name: &str) -> String {
    name.to_owned()
}

#[test]
fn fuzzing_discovery_nested_just_and_ast_fail_closed_are_executable() {
    let fixture = create_tool_fixture("0.9.0", "cargo-each", "cargo-each", "");
    fixture.append_just(
        "anvil-param-setup name minimum=\"\": (anvil-install-tool name minimum)\n\
         anvil-nested-setup:\n    \
         {{ just_executable() }} --justfile {{ quote(justfile()) }} anvil-param-setup \"cargo-each\" \"0.9.0\"\n",
    );
    let plan = fixture.plan("nested");
    assert_eq!(plan["tools"][0]["bin"], "cargo-each");

    let fuzz_fixture = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"cargo-each\", \"cargo-delta\", \"cargo-bolero\"]\n",
        "import '.anvil/anvil.just'\n",
    );
    for package in ["cargo-each", "cargo-delta", "cargo-bolero"] {
        let version = if package == "cargo-bolero" { "0.13.5" } else { "0.9.0" };
        write(
            &fuzz_fixture.root.join(format!("{package}/Cargo.toml")),
            &format!(
                "[package]\nname = \"{package}\"\nversion = \"{version}\"\nedition = \"2024\"\n\
                 [[bin]]\nname = \"{package}\"\npath = \"src/main.rs\"\n"
            ),
        );
        write(&fuzz_fixture.root.join(format!("{package}/src/main.rs")), "fn main() {}\n");
    }
    fuzz_fixture.lock();
    let fuzzing = fuzz_fixture.plan("pr-fuzzing");
    if cfg!(target_os = "linux") {
        let names = fuzzing["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["bin"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["cargo-bolero", "cargo-delta", "cargo-each"]);
    } else {
        assert!(!fuzzing["has_workspace_tools"].as_bool().unwrap());
    }
    let setup = fs::read_to_string(fixture.root.join(".anvil/setup.just")).unwrap();
    assert!(setup.contains(
        "{{ bolero_command_prefix }}{{ anvil_just_command }} --justfile {{ quote(justfile()) }} anvil-tool-cargo-delta-install {{ installer }} anvil-bolero-setup {{ installer }}"
    ));

    fixture.append_just(
        "anvil-variable-command-setup:\n    \
         {{ anvil_just_command }} --justfile {{ quote(justfile()) }} anvil-param-setup \"cargo-each\" \"0.9.0\"\n",
    );
    let variable_command = fixture.plan("variable-command");
    assert_eq!(variable_command["tools"][0]["bin"], "cargo-each");

    fixture.append_just("anvil-dynamic-setup: (anvil-install-tool shell(\"printf cargo-each\") \"0.9.0\")\n");
    let failure = fixture.helper(&["plan", "--repo-root", fixture.root.to_str().unwrap(), "--group", "dynamic"]);
    assert!(!failure.status.success());
    assert!(combined(&failure).contains("Unsupported dynamic Just call"));

    fixture.append_just(
        "anvil-duplicate-setup: \
         (anvil-param-setup \"cargo-each\" \"0.9.0\") \
         (anvil-param-setup \"cargo-each\" \"0.10.0\")\n",
    );
    let duplicate = fixture.helper(&["plan", "--repo-root", fixture.root.to_str().unwrap(), "--group", "duplicate"]);
    assert!(!duplicate.status.success(), "all parameterized minimums must be checked");

    fixture.append_just(
        "anvil-set-setup:\n    \
         {{ just_executable() }} --justfile {{ quote(justfile()) }} --set target \"cargo-each\" anvil-param-setup \"cargo-each\" \"0.9.0\"\n",
    );
    let nested_set = fixture.helper(&["plan", "--repo-root", fixture.root.to_str().unwrap(), "--group", "set"]);
    assert!(!nested_set.status.success());
    assert!(combined(&nested_set).contains("--set"));

    let extra = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"extra\"]\n",
        "import '.anvil/anvil.just'\n\
         anvil-empty-minimum-setup:\n    \
         {{ just_executable() }} --justfile {{ quote(justfile()) }} anvil-install-tool \"cargo-extra\" \"\" binstall\n",
    );
    write(
        &extra.root.join("extra/Cargo.toml"),
        "[package]\nname = \"cargo-extra\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-extra\"\npath = \"src/main.rs\"\n",
    );
    write(&extra.root.join("extra/src/main.rs"), "fn main() {}\n");
    extra.lock();
    let plan = extra.plan("empty-minimum");
    assert_eq!(plan["tools"][0]["bin"], "cargo-extra");
    assert_eq!(plan["tools"][0]["minimums"].as_array().unwrap().len(), 0, "{plan}");
}

#[test]
fn custom_unversioned_tools_and_image_build_deferral_work() {
    let fixture = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"tool\"]\n",
        "import '.anvil/anvil.just'\n\
         anvil-custom-setup: (anvil-install-tool \"cargo-foo\" \"\")\n",
    );
    write(
        &fixture.root.join("tool/Cargo.toml"),
        "[package]\nname = \"cargo-foo\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-foo\"\npath = \"src/main.rs\"\n",
    );
    write(&fixture.root.join("tool/src/main.rs"), "fn main() {}\n");
    fixture.lock();
    assert_success(&fixture.helper(&[
        "install-tool",
        "--repo-root",
        fixture.root.to_str().unwrap(),
        "--name",
        "cargo-foo",
        "--minimum",
        "",
    ]));
    let local_install = run(
        "just",
        &["anvil-install-tool", "cargo-foo", ""],
        &fixture.root,
        fixture.environment(),
    );
    assert_success(&local_install);
    assert!(fixture.cargo_home.join("bin").join(executable_name("cargo-foo")).is_file());

    assert!(fixture.plan("custom")["has_workspace_tools"].as_bool().unwrap());
    let mut environment = fixture.environment();
    let active = fixture.ensure("custom", &fixture.temp.path().join("workspace-tools"));
    environment.insert(
        "ANVIL_WORKSPACE_TOOLS_ACTIVE_ROOT".to_owned(),
        active.to_string_lossy().into_owned(),
    );
    prepend_path(&mut environment, &active.join("bin"));
    let check = run("just", &["anvil-check-tool", "cargo-foo", ""], &fixture.root, environment.clone());
    assert_success(&check);

    fs::remove_file(fixture.root.join("Cargo.lock")).unwrap();
    fs::remove_file(fixture.root.join("Cargo.toml")).unwrap();
    environment.insert("ANVIL_WORKSPACE_TOOLS_IMAGE_BUILD".to_owned(), "1".to_owned());
    environment.insert(
        "ANVIL_WORKSPACE_TOOLS_INVENTORY".to_owned(),
        "pkg|cargo-foo|1.0.0|\nbin|cargo-foo|cargo-foo|1.0.0|".to_owned(),
    );
    let deferred = run("just", &["anvil-install-tool", "cargo-foo", "1.0.0"], &fixture.root, environment);
    assert_success(&deferred);
    assert!(combined(&deferred).contains("# cargo-foo is deferred to container startup"));
    let refused = run(
        "just",
        &["anvil-install-tool", "cargo-foo", ""],
        &fixture.root,
        fixture.environment(),
    );
    assert!(!refused.status.success());
}

#[test]
fn real_install_uses_isolated_root_and_exact_binary_ownership() {
    let fixture = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"tools/*\"]\n",
        "import '.anvil/anvil.just'\n\
         anvil-custom-setup: \
         (anvil-install-tool \"cargo-foo\" \"\") \
         (anvil-install-tool \"cargo-alt\" \"\")\n",
    );
    for (directory, package, bin, message) in [
        ("foo", "cargo-foo-pkg", "cargo-foo", "new foo"),
        ("foobar", "cargo-foobar-pkg", "cargo-foobar", "new foobar"),
        ("alt", "alt-pkg", "cargo-alt", "new alt"),
    ] {
        write(
            &fixture.root.join(format!("tools/{directory}/Cargo.toml")),
            &format!(
                "[package]\nname = \"{package}\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
                 [[bin]]\nname = \"{bin}\"\npath = \"src/main.rs\"\n"
            ),
        );
        write(
            &fixture.root.join(format!("tools/{directory}/src/main.rs")),
            &format!("fn main() {{ println!(\"{message}\"); }}\n"),
        );
    }
    fixture.lock();
    let old_bin = fixture.cargo_home.join("bin").join(executable_name("cargo-foo"));
    write_executable(&old_bin, "echo old foo\n");
    #[cfg(unix)]
    let old_contents = fs::read_to_string(&old_bin).unwrap();
    #[cfg(windows)]
    {
        write_executable(&fixture.cargo_home.join("bin/cargo-foo.cmd"), "@echo old foo\r\n");
    }

    let ws_root = fixture.temp.path().join("workspace-tools");
    let active = fixture.ensure("custom", &ws_root);
    assert!(active.join("bin").join(executable_name("cargo-foo")).is_file());
    assert!(active.join("bin").join(executable_name("cargo-alt")).is_file());

    let mut environment = fixture.environment();
    prepend_path(&mut environment, &active.join("bin"));
    environment.insert(
        "ANVIL_WORKSPACE_TOOLS_ACTIVE_ROOT".to_owned(),
        active.to_string_lossy().into_owned(),
    );
    let output = run("cargo-foo", &[], &fixture.root, environment.clone());
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("new foo"));
    #[cfg(unix)]
    assert_eq!(fs::read_to_string(old_bin).unwrap(), old_contents);
    assert_success(&run(
        "just",
        &["anvil-check-tool", "cargo-foo", ""],
        &fixture.root,
        environment.clone(),
    ));
    assert_success(&run("just", &["anvil-check-tool", "cargo-alt", ""], &fixture.root, environment));
}

#[test]
fn lowercase_root_justfile_is_discovered() {
    let fixture = create_tool_fixture("1.0.0", "cargo-foo", "cargo-foo", "");
    let root_justfile = fs::read_to_string(fixture.root.join("Justfile")).unwrap();
    fs::remove_file(fixture.root.join("Justfile")).unwrap();
    write(&fixture.root.join("justfile"), &root_justfile);

    let plan = fixture.plan("custom");
    assert_eq!(plan["tools"][0]["bin"], "cargo-foo");
}

#[test]
fn cargo_home_config_changes_workspace_tool_fingerprint_and_cache_entry() {
    let fixture = create_tool_fixture("1.0.0", "cargo-foo", "cargo-foo", "");
    let ws_root = fixture.temp.path().join("workspace-tools");
    let original_fingerprint = fingerprint(&fixture, "custom");
    let original_active = fixture.ensure("custom", &ws_root);
    let installed = original_active.join("bin").join(executable_name("cargo-foo"));
    assert!(installed.is_file());
    let stale = b"stale cached binary";
    fs::write(&installed, stale).unwrap();

    write(
        &fixture.cargo_home.join("config.toml"),
        "[build]\nrustflags = [\"--cfg\", \"anvil_cargo_home_config_changed\"]\n",
    );

    let changed_fingerprint = fingerprint(&fixture, "custom");
    assert_ne!(changed_fingerprint, original_fingerprint);
    let changed_active = fixture.ensure("custom", &ws_root);
    assert_ne!(changed_active, original_active);
    let rebuilt = changed_active.join("bin").join(executable_name("cargo-foo"));
    assert!(rebuilt.is_file());
    assert_ne!(fs::read(rebuilt).unwrap(), stale);
}

#[test]
fn cargo_build_rustflags_changes_fingerprint_and_rebuilds_cache() {
    let fixture = create_tool_fixture("1.0.0", "cargo-foo", "cargo-foo", "");
    let ws_root = fixture.temp.path().join("workspace-tools");
    let original = fixture.ensure("custom", &ws_root);
    let installed = original.join("bin").join(executable_name("cargo-foo"));
    let stale = b"stale cached binary";
    fs::write(&installed, stale).unwrap();

    let mut environment = fixture.environment();
    environment.insert("CARGO_BUILD_RUSTFLAGS".to_owned(), "--cfg anvil_rustflags_changed".to_owned());
    let plan = fixture.helper_with_environment(
        &["plan", "--repo-root", fixture.root.to_str().unwrap(), "--group", "custom"],
        environment.clone(),
    );
    assert_success(&plan);
    let changed_fingerprint = serde_json::from_slice::<Value>(&plan.stdout).unwrap()["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(changed_fingerprint, original.file_name().unwrap().to_string_lossy());

    let changed = fixture.helper_with_environment(
        &[
            "ensure",
            "--repo-root",
            fixture.root.to_str().unwrap(),
            "--root",
            ws_root.to_str().unwrap(),
            "--group",
            "custom",
        ],
        environment,
    );
    assert_success(&changed);
    let changed = PathBuf::from(String::from_utf8(changed.stdout).unwrap().trim());
    assert_ne!(changed, original);
    assert_ne!(fs::read(changed.join("bin").join(executable_name("cargo-foo"))).unwrap(), stale);
}

#[test]
fn repository_cargo_cache_does_not_change_workspace_tool_fingerprint() {
    let fixture = Fixture::new(
        "[package]\nname = \"cargo-root-cache\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-root-cache\"\npath = \"src/main.rs\"\n",
        "import '.anvil/anvil.just'\n\
         anvil-custom-setup: (anvil-install-tool \"cargo-root-cache\" \"\")\n",
    );
    write(&fixture.root.join("src/main.rs"), "fn main() {}\n");
    fixture.lock();
    assert_success(&git(&fixture.root, &["init", "-q"]));
    assert_success(&git(&fixture.root, &["add", "."]));
    let mut environment = fixture.environment();
    environment.insert("CARGO_HOME".to_owned(), ".cargo".to_owned());
    let plan = |environment: HashMap<String, String>| {
        let output = fixture.helper_with_environment(
            &["plan", "--repo-root", fixture.root.to_str().unwrap(), "--group", "custom"],
            environment,
        );
        assert_success(&output);
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let before = plan(environment.clone());

    write(&fixture.root.join(".cargo/anvil-workspace-tools/fingerprint/cache"), "cache output");
    let ensured = fixture.helper_with_environment(
        &[
            "ensure",
            "--repo-root",
            fixture.root.to_str().unwrap(),
            "--root",
            fixture.temp.path().join("workspace-tools").to_str().unwrap(),
            "--group",
            "custom",
        ],
        environment.clone(),
    );
    assert_success(&ensured);

    assert_eq!(plan(environment)["fingerprint"], before["fingerprint"]);
}

#[test]
fn intermediate_tool_cargo_config_changes_fingerprint_and_rebuilds_cache() {
    let fixture = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"tools/foo\"]\n",
        "import '.anvil/anvil.just'\n\
         anvil-custom-setup: (anvil-install-tool \"cargo-foo\" \"\")\n",
    );
    write(
        &fixture.root.join("tools/foo/Cargo.toml"),
        "[package]\nname = \"cargo-foo\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-foo\"\npath = \"src/main.rs\"\n",
    );
    write(&fixture.root.join("tools/foo/src/main.rs"), "fn main() {}\n");
    write(&fixture.root.join("tools/.cargo/config.toml"), "[build]\nincremental = true\n");
    fixture.lock();
    let ws_root = fixture.temp.path().join("workspace-tools");
    let original = fixture.ensure("custom", &ws_root);
    let installed = original.join("bin").join(executable_name("cargo-foo"));
    let stale = b"stale cached binary";
    fs::write(&installed, stale).unwrap();

    write(&fixture.root.join("tools/.cargo/config.toml"), "[build]\nincremental = false\n");

    let changed = fixture.ensure("custom", &ws_root);
    assert_ne!(changed, original);
    assert_ne!(fs::read(changed.join("bin").join(executable_name("cargo-foo"))).unwrap(), stale);
}

#[test]
fn install_tool_respects_cargo_install_root() {
    let fixture = create_tool_fixture("1.0.0", "cargo-foo", "cargo-foo", "");
    let install_root = fixture.temp.path().join("configured-install-root");
    let mut environment = fixture.environment();
    environment.insert("CARGO_INSTALL_ROOT".to_owned(), install_root.to_string_lossy().into_owned());
    let output = fixture.helper_with_environment(
        &[
            "install-tool",
            "--repo-root",
            fixture.root.to_str().unwrap(),
            "--name",
            "cargo-foo",
            "--minimum",
            "",
        ],
        environment,
    );
    assert_success(&output);
    assert!(install_root.join("bin").join(executable_name("cargo-foo")).is_file());
    assert!(!fixture.cargo_home.join("bin").join(executable_name("cargo-foo")).exists());
}

#[test]
fn relative_cargo_home_config_is_resolved_from_workspace_directory() {
    let fixture = create_tool_fixture("1.0.0", "cargo-foo", "cargo-foo", "");
    let workspace = fixture.root.join("sources/Rust");
    fs::create_dir_all(&workspace).unwrap();
    fs::rename(fixture.root.join("Cargo.toml"), workspace.join("Cargo.toml")).unwrap();
    fs::rename(fixture.root.join("Cargo.lock"), workspace.join("Cargo.lock")).unwrap();
    fs::rename(fixture.root.join("tool"), workspace.join("tool")).unwrap();
    fs::rename(fixture.root.join("src"), workspace.join("src")).unwrap();
    let relative_cargo_home = "relative-cargo-home";
    write(&workspace.join(relative_cargo_home).join("config"), "[net]\noffline = true\n");
    let mut environment = fixture.environment();
    environment.insert("CARGO_HOME".to_owned(), relative_cargo_home.to_owned());
    let fingerprint = |environment: HashMap<String, String>| {
        let output = fixture.helper_with_environment(
            &[
                "plan",
                "--repo-root",
                fixture.root.to_str().unwrap(),
                "--workspace-dir",
                workspace.to_str().unwrap(),
                "--group",
                "custom",
            ],
            environment,
        );
        assert_success(&output);
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let original = fingerprint(environment.clone());

    write(&workspace.join(relative_cargo_home).join("config"), "[net]\noffline = false\n");

    assert_ne!(fingerprint(environment), original);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the scenario intentionally compares every source invalidation contract"
)]
fn fingerprints_track_normal_path_sources_and_ignore_irrelevant_files() {
    let parent = TempDir::new().unwrap();
    let root = parent.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    let fixture = Fixture {
        temp: parent,
        root: root.clone(),
        cargo_home: root.join("isolated-cargo-home"),
    };
    write(
        &root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"tool\", \"dep\", \"dev\"]\n",
    );
    write(
        &root.join("tool/Cargo.toml"),
        "[package]\nname = \"cargo-each\"\nversion = \"0.9.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-each\"\npath = \"src/main.rs\"\n\
         [dependencies]\ndep = { path = \"../dep\" }\nexternal = { path = \"../../external\" }\n\
         [dev-dependencies]\ndev = { path = \"../dev\" }\n",
    );
    write(&root.join("tool/src/main.rs"), "fn main() {}\n");
    for package in ["dep", "dev"] {
        write(
            &root.join(format!("{package}/Cargo.toml")),
            &format!("[package]\nname = \"{package}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        );
        write(&root.join(format!("{package}/src/lib.rs")), "pub fn value() {}\n");
    }
    let external = fixture.temp.path().join("external");
    write(
        &external.join("Cargo.toml"),
        "[package]\nname = \"external\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(&external.join("src/lib.rs"), "pub fn external() {}\n");
    write(&root.join("Justfile"), "import '.anvil/anvil.just'\n");
    run_update(
        &cargo_anvil::Catalog::anvil(),
        &Cli {
            backends: Vec::new(),
            no_backends: true,
            dry_run: false,
            force: false,
        },
        &root,
    )
    .unwrap();
    fixture.append_just("anvil-custom-setup: (anvil-install-tool \"cargo-each\" \"0.9.0\")\n");
    fixture.lock();
    assert_success(&git(&root, &["init", "-q"]));
    assert_success(&git(&root, &["add", "."]));
    assert_success(&git(
        &root,
        &[
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "user.name=test",
            "commit",
            "-qm",
            "fixture",
        ],
    ));

    let original = fingerprint(&fixture, "custom");
    write(&root.join("tool/src/main.rs"), "fn main() { println!(\"dirty\"); }\n");
    assert_ne!(fingerprint(&fixture, "custom"), original);
    assert_success(&git(&root, &["checkout", "--", "tool/src/main.rs"]));
    write(&root.join("tool/src/untracked.rs"), "pub fn untracked() {}\n");
    assert_ne!(fingerprint(&fixture, "custom"), original);
    fs::remove_file(root.join("tool/src/untracked.rs")).unwrap();
    write(&root.join(".gitignore"), "tool/src/ignored.rs\n");
    write(&root.join(".gitignore"), "tool/src/ignored.rs\n");
    write(&root.join("tool/src/ignored.rs"), "pub fn ignored() {}\n");
    assert_eq!(fingerprint(&fixture, "custom"), original);
    fs::remove_file(root.join("tool/src/ignored.rs")).unwrap();
    fs::remove_file(root.join(".gitignore")).unwrap();

    write(&root.join("dep/src/tracked.rs"), "pub fn tracked() {}\n");
    assert_success(&git(&root, &["add", "dep/src/tracked.rs"]));
    assert_success(&git(
        &root,
        &[
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "user.name=test",
            "commit",
            "-qm",
            "tracked source",
        ],
    ));
    let with_tracked = fingerprint(&fixture, "custom");
    fs::remove_file(root.join("dep/src/tracked.rs")).unwrap();
    assert_ne!(fingerprint(&fixture, "custom"), with_tracked);
    write(&root.join("dep/src/tracked.rs"), "pub fn tracked() {}\n");
    write(&root.join("dev/src/lib.rs"), "pub fn changed() {}\n");
    assert_eq!(fingerprint(&fixture, "custom"), with_tracked);
    write(&external.join("src/lib.rs"), "pub fn external_changed() {}\n");
    assert_ne!(fingerprint(&fixture, "custom"), with_tracked);
    write(&external.join("src/lib.rs"), "pub fn external() {}\n");
    write(&root.join(".cargo/config.toml"), "[build]\njobs = 2\n");
    assert_ne!(fingerprint(&fixture, "custom"), with_tracked);
    fs::remove_file(root.join(".cargo/config.toml")).unwrap();

    let root_tool = Fixture::new(
        "[package]\nname = \"cargo-root\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-root\"\npath = \"src/main.rs\"\n",
        "import '.anvil/anvil.just'\nanvil-custom-setup: (anvil-install-tool \"cargo-root\" \"\")\n",
    );
    write(&root_tool.root.join("src/main.rs"), "fn main() {}\n");
    root_tool.lock();
    let before = fingerprint(&root_tool, "custom");
    write(&root_tool.root.join("notes.txt"), "source change\n");
    assert_ne!(fingerprint(&root_tool, "custom"), before);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one cache test deliberately covers concurrent, corrupt-hit, and pruning contracts"
)]
fn cache_ensures_are_concurrent_and_rebuild_corrupt_entries() {
    let fixture = create_tool_fixture("1.0.1", "cargo-foo", "cargo-foo", "");
    let plan = fixture.plan("custom");
    let fingerprint = plan["fingerprint"].as_str().unwrap().to_owned();
    let ws_root = fixture.temp.path().join("workspace-tools");
    let script = fixture.root.join(".anvil/workspace-tools.ps1");
    let mut handles = Vec::new();
    for _ in 0..2 {
        let script = script.clone();
        let root = fixture.root.clone();
        let cargo_home = fixture.cargo_home.clone();
        let path = {
            let mut path = native_tool_directory()
                .map(|directory| format!("{}{}", directory.display(), path_separator()))
                .unwrap_or_default();
            path.push_str(&std::env::var("PATH").unwrap_or_default());
            path
        };
        let ws_root = ws_root.clone();
        handles.push(thread::spawn(move || {
            run(
                "pwsh",
                &[
                    "-NoProfile",
                    "-File",
                    script.to_str().unwrap(),
                    "ensure",
                    "--repo-root",
                    root.to_str().unwrap(),
                    "--root",
                    ws_root.to_str().unwrap(),
                    "--group",
                    "custom",
                ],
                &root,
                [
                    ("CARGO_HOME".to_owned(), cargo_home.to_string_lossy().into_owned()),
                    ("RUSTUP_TOOLCHAIN".to_owned(), "1.99.1".to_owned()),
                    ("PATH".to_owned(), path),
                ],
            )
        }));
    }
    for handle in handles {
        assert_success(&handle.join().unwrap());
    }
    let active = ws_root.join(&fingerprint);
    assert!(active.join(".ready").is_file());
    serde_json::from_str::<Value>(&fs::read_to_string(active.join(".ready")).unwrap()).unwrap();

    for corrupt in ["{", "{}", r#"{"schema":"anvil-workspace-tools-v2"}"#] {
        write(&active.join(".ready"), corrupt);
        assert_success(&fixture.helper(&[
            "ensure",
            "--repo-root",
            fixture.root.to_str().unwrap(),
            "--root",
            ws_root.to_str().unwrap(),
            "--group",
            "custom",
        ]));
        serde_json::from_str::<Value>(&fs::read_to_string(active.join(".ready")).unwrap()).unwrap();
        assert!(active.join("bin").join(executable_name("cargo-foo")).is_file());
    }
    write(
        &active.join(".ready"),
        r#"{"schema":"anvil-workspace-tools-v2","fingerprint":"wrong","tools":[]}"#,
    );
    assert_success(&fixture.helper(&[
        "ensure",
        "--repo-root",
        fixture.root.to_str().unwrap(),
        "--root",
        ws_root.to_str().unwrap(),
        "--group",
        "custom",
    ]));
    fs::remove_file(active.join("bin").join(executable_name("cargo-foo"))).unwrap();
    let rebuilt = fixture.ensure("custom", &ws_root);
    assert!(rebuilt.join(".ready").is_file());

    assert_valid_cache_hit_with_shared_lease(&fixture, &ws_root, "custom");

    let mut changed_ledger = false;
    for name in [".crates.toml", ".crates2.json"] {
        let ledger = rebuilt.join(name);
        if !ledger.is_file() {
            continue;
        }
        let contents = fs::read_to_string(&ledger).unwrap();
        let changed = contents.replace("1.0.1", "1.0.10");
        if changed == contents {
            continue;
        }
        write(&ledger, &changed);
        changed_ledger = true;
    }
    assert!(changed_ledger, "cargo install must create a versioned install ledger");
    let forged_ledger = run(
        "cargo",
        &["install", "--list", "--root", rebuilt.to_str().unwrap()],
        &fixture.root,
        fixture.environment(),
    );
    assert_success(&forged_ledger);
    assert!(String::from_utf8(forged_ledger.stdout).unwrap().contains("cargo-foo v1.0.10 ("));
    fixture.ensure("custom", &ws_root);
    let ledger = run(
        "cargo",
        &["install", "--list", "--root", rebuilt.to_str().unwrap()],
        &fixture.root,
        fixture.environment(),
    );
    assert_success(&ledger);
    let ledger = String::from_utf8(ledger.stdout).unwrap();
    assert!(ledger.contains("cargo-foo v1.0.1 ("));
    assert!(!ledger.contains("cargo-foo v1.0.10 ("));

    for index in 0..12 {
        let directory = ws_root.join(format!("{index:032x}"));
        fs::create_dir_all(&directory).unwrap();
        let ready = directory.join(".ready");
        write(&ready, "{}");
        let file = fs::OpenOptions::new().write(true).open(&ready).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(index + 1)).unwrap();
    }
    let leased = ws_root.join(format!("{:032x}", 0));
    write(&ws_root.join(format!("{:032x}.lease", 0)), "");
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(ws_root.join(format!("{:032x}.lease", 0)))
        .unwrap();
    lease.lock_shared().unwrap();
    let output = fixture.helper(&[
        "ensure",
        "--repo-root",
        fixture.root.to_str().unwrap(),
        "--root",
        ws_root.to_str().unwrap(),
        "--group",
        "custom",
        "--prune",
        "10",
    ]);
    drop(lease);
    assert_success(&output);
    assert!(leased.exists(), "the active lease must protect the fingerprint directory");
    assert!(!ws_root.join(format!("{:032x}", 1)).exists());
    assert!(!ws_root.join(format!("{:032x}", 2)).exists());
    assert!(
        fs::read_dir(&ws_root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().unwrap().is_dir())
            .count()
            <= 11
    );

    write(&active.join(".ready"), "{");
    let lease_path = ws_root.join(format!("{fingerprint}.lease"));
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lease_path)
        .unwrap();
    lease.lock_shared().unwrap();
    let mut command = Command::new("pwsh");
    command
        .args([
            "-NoProfile",
            "-File",
            script.to_str().unwrap(),
            "ensure",
            "--repo-root",
            fixture.root.to_str().unwrap(),
            "--root",
            ws_root.to_str().unwrap(),
            "--group",
            "custom",
        ])
        .current_dir(&fixture.root)
        .env_remove("RUSTUP_TOOLCHAIN")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in fixture.environment() {
        command.env(name, value);
    }
    let mut child = command.spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    loop {
        let mut line = String::new();
        let bytes = stderr.read_line(&mut line).unwrap();
        assert_ne!(bytes, 0, "corrupt-hit recovery must wait for a shared lease");
        if line.contains("Waiting for workspace tool cache lock") {
            break;
        }
    }
    drop(lease);
    let mut remaining_stderr = String::new();
    stderr.read_to_string(&mut remaining_stderr).unwrap();
    assert!(
        child.wait().unwrap().success(),
        "corrupt-hit rebuild failed after lease release:\n{remaining_stderr}"
    );
    assert!(active.join(".ready").is_file());
    assert!(active.join("bin").join(executable_name("cargo-foo")).is_file());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one matrix covers the documented failure modes and platform edge cases"
)]
fn errors_are_actionable_and_platform_paths_are_quoted() {
    let apostrophe = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"tool\"]\n",
        "import '.anvil/anvil.just'\nanvil-custom-setup: (anvil-install-tool \"cargo-foo\" \"1.0.0\")\n",
    );
    let renamed = apostrophe.temp.path().join("repo's-dir");
    fs::rename(&apostrophe.root, &renamed).unwrap();
    let moved = Fixture {
        temp: apostrophe.temp,
        root: renamed,
        cargo_home: apostrophe.cargo_home,
    };
    write(
        &moved.root.join("tool/Cargo.toml"),
        "[package]\nname = \"cargo-foo\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-foo\"\npath = \"src/main.rs\"\n",
    );
    write(&moved.root.join("tool/src/main.rs"), "fn main() {}\n");
    moved.lock();
    assert!(moved.plan("custom")["has_workspace_tools"].as_bool().unwrap());

    let no_lock = create_tool_fixture("1.0.0", "cargo-foo", "cargo-foo", "");
    fs::remove_file(no_lock.root.join("Cargo.lock")).unwrap();
    let missing = no_lock.helper(&["plan", "--repo-root", no_lock.root.to_str().unwrap(), "--group", "custom"]);
    assert!(!missing.status.success());
    assert!(combined(&missing).contains("cargo generate-lockfile"));

    let stale = create_tool_fixture("1.0.0", "cargo-foo", "cargo-foo", "");
    let manifest = stale.root.join("tool/Cargo.toml");
    write(&manifest, &fs::read_to_string(&manifest).unwrap().replace("1.0.0", "1.0.1"));
    let stale_output = stale.helper(&["plan", "--repo-root", stale.root.to_str().unwrap(), "--group", "custom"]);
    assert!(!stale_output.status.success());
    assert!(combined(&stale_output).contains("cargo update --workspace"));

    let library = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"lib\"]\n",
        "import '.anvil/anvil.just'\nanvil-library-setup: (anvil-install-tool \"library-only\" \"\")\n",
    );
    write(
        &library.root.join("lib/Cargo.toml"),
        "[package]\nname = \"library-only\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&library.root.join("lib/src/lib.rs"), "");
    library.lock();
    assert!(
        combined(&library.helper(&["plan", "--repo-root", library.root.to_str().unwrap(), "--group", "library",])).contains("library-only")
    );

    let duplicate = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"one\", \"two\"]\n",
        "import '.anvil/anvil.just'\nanvil-duplicate-setup: (anvil-install-tool \"cargo-dup\" \"\")\n",
    );
    for directory in ["one", "two"] {
        write(
            &duplicate.root.join(format!("{directory}/Cargo.toml")),
            &format!(
                "[package]\nname = \"dup-{directory}\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
                 [[bin]]\nname = \"cargo-dup\"\npath = \"src/main.rs\"\n"
            ),
        );
        write(&duplicate.root.join(format!("{directory}/src/main.rs")), "fn main() {}\n");
    }
    duplicate.lock();
    assert!(
        combined(&duplicate.helper(&["plan", "--repo-root", duplicate.root.to_str().unwrap(), "--group", "duplicate",]))
            .contains("ambiguous")
    );

    for (name, version, required_features, minimum, expected) in [
        ("features", "1.0.0", true, "", "required-features"),
        ("minimum", "0.9.0", false, "1.0.0", "does not satisfy"),
    ] {
        let fixture = Fixture::new(
            "[workspace]\nresolver = \"2\"\nmembers = [\"tool\"]\n",
            &format!("import '.anvil/anvil.just'\nanvil-{name}-setup: (anvil-install-tool \"cargo-{name}\" \"{minimum}\")\n"),
        );
        write(
            &fixture.root.join("tool/Cargo.toml"),
            &format!(
                "[package]\nname = \"cargo-{name}\"\nversion = \"{version}\"\nedition = \"2024\"\n\
                 [[bin]]\nname = \"cargo-{name}\"\npath = \"src/main.rs\"\n{}",
                if required_features {
                    "required-features = [\"feature\"]\n[features]\nfeature = []\n"
                } else {
                    ""
                }
            ),
        );
        write(&fixture.root.join("tool/src/main.rs"), "fn main() {}\n");
        fixture.lock();
        let output = fixture.helper(&["plan", "--repo-root", fixture.root.to_str().unwrap(), "--group", name]);
        assert!(!output.status.success());
        assert!(combined(&output).contains(expected));
    }

    let empty = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"lib\"]\n",
        "import '.anvil/anvil.just'\n",
    );
    write(
        &empty.root.join("lib/Cargo.toml"),
        "[package]\nname = \"empty-lib\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&empty.root.join("lib/src/lib.rs"), "");
    empty.lock();
    let zero = empty.plan("pr-fuzzing");
    assert!(!zero["has_workspace_tools"].as_bool().unwrap());
    let root = empty.temp.path().join("zero-tools");
    let output = empty.helper(&[
        "ensure",
        "--repo-root",
        empty.root.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
        "--group",
        "pr-fuzzing",
    ]);
    assert_success(&output);
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert!(!root.exists());
}

#[test]
#[expect(clippy::too_many_lines, reason = "both CI backend snippets share one end-to-end execution matrix")]
fn generated_ci_workspace_tool_snippets_execute_and_fail_closed() {
    let fixture = create_tool_fixture("1.0.0", "cargo-foo", "cargo-foo", "");
    fixture.append_just("anvil-ci-setup: (anvil-install-tool \"cargo-foo\" \"1.0.0\")\n");
    for backend in ["github", "ado"] {
        let (plan_script, mut plan_environment) = make_plan_script(&fixture, backend, "ci");
        let output_file = fixture.temp.path().join(format!("{backend}-output.txt"));
        plan_environment.insert("GITHUB_OUTPUT".to_owned(), output_file.to_string_lossy().into_owned());
        let output = run(
            "pwsh",
            &["-NoProfile", "-File", plan_script.to_str().unwrap()],
            &fixture.root,
            plan_environment.clone(),
        );
        assert_success(&output);
        let plan = fixture.plan("ci");
        if backend == "github" {
            let values = fs::read_to_string(&output_file).unwrap();
            assert!(values.contains("has_workspace_tools=true"));
            assert!(values.contains(plan["fingerprint"].as_str().unwrap()));
        } else {
            assert!(combined(&output).contains("anvil_has_workspace_tools]true"));
        }

        let install_script = extract_install_script(&fixture, backend, "ci");
        let mut install_environment = fixture.environment();
        install_environment.insert("ANVIL_GROUP".to_owned(), "ci".to_owned());
        let root = fixture.temp.path().join("workspace-tools");
        install_environment.insert("ANVIL_WS_ROOT".to_owned(), root.to_string_lossy().into_owned());
        install_environment.insert("ANVIL_CARGO_HOME".to_owned(), fixture.cargo_home.to_string_lossy().into_owned());
        install_environment.insert("ANVIL_WS_FINGERPRINT".to_owned(), plan["fingerprint"].as_str().unwrap().to_owned());
        let path_file = fixture.temp.path().join(format!("{backend}-path.txt"));
        let env_file = fixture.temp.path().join(format!("{backend}-env.txt"));
        install_environment.insert("GITHUB_PATH".to_owned(), path_file.to_string_lossy().into_owned());
        install_environment.insert("GITHUB_ENV".to_owned(), env_file.to_string_lossy().into_owned());
        let output = run(
            "pwsh",
            &["-NoProfile", "-File", install_script.to_str().unwrap()],
            &fixture.root,
            install_environment.clone(),
        );
        assert_success(&output);
        if backend == "github" {
            let lines = fs::read_to_string(&path_file)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(lines.len(), 2);
            assert!(lines[0].ends_with("bin"));
            assert!(lines[1].contains("workspace-tools"));
        } else {
            assert!(combined(&output).contains("##vso[task.prependpath]"));
            assert!(combined(&output).contains("[task.prependpath]"));
        }

        install_environment.insert("ANVIL_WS_FINGERPRINT".to_owned(), "wrong".to_owned());
        if backend == "ado" {
            let body = fs::read_to_string(&install_script)
                .unwrap()
                .replace(plan["fingerprint"].as_str().unwrap(), "wrong");
            write(&install_script, &body);
        }
        let mismatch = run(
            "pwsh",
            &["-NoProfile", "-File", install_script.to_str().unwrap()],
            &fixture.root,
            install_environment,
        );
        assert!(!mismatch.status.success());
        assert!(combined(&mismatch).contains("fingerprint mismatch"));
    }

    for backend in ["github", "ado"] {
        let (script, mut environment) = make_plan_script(&fixture, backend, "");
        let body = fs::read_to_string(&script).unwrap();
        write(
            &script,
            &format!(
                "if (Get-Variable -Name PSNativeCommandArgumentPassing -ErrorAction SilentlyContinue) {{\n\
                    $PSNativeCommandArgumentPassing = 'Legacy'\n\
                 }}\n\
                 {body}"
            ),
        );
        let output_file = fixture.temp.path().join(format!("{backend}-empty-group-output.txt"));
        environment.insert("GITHUB_OUTPUT".to_owned(), output_file.to_string_lossy().into_owned());
        let output = run(
            "pwsh",
            &["-NoProfile", "-File", script.to_str().unwrap()],
            &fixture.root,
            environment,
        );
        assert_success(&output);
        if backend == "github" {
            assert!(fs::read_to_string(output_file).unwrap().contains("has_workspace_tools=false"));
        } else {
            assert!(combined(&output).contains("anvil_has_workspace_tools]false"));
        }
    }

    let zero = Fixture::new(
        "[workspace]\nresolver = \"2\"\nmembers = [\"lib\"]\n",
        "import '.anvil/anvil.just'\n",
    );
    write(
        &zero.root.join("lib/Cargo.toml"),
        "[package]\nname = \"zero-lib\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&zero.root.join("lib/src/lib.rs"), "");
    zero.lock();
    let (script, mut environment) = make_plan_script(&zero, "github", "pr-fuzzing");
    let output_file = zero.temp.path().join("zero-output.txt");
    environment.insert("GITHUB_OUTPUT".to_owned(), output_file.to_string_lossy().into_owned());
    let output = run("pwsh", &["-NoProfile", "-File", script.to_str().unwrap()], &zero.root, environment);
    assert_success(&output);
    assert!(fs::read_to_string(output_file).unwrap().contains("has_workspace_tools=false"));

    let real_pwsh = find_executable("pwsh", &std::env::var("PATH").unwrap());
    let (script, mut environment) = make_plan_script(&fixture, "github", "ci");
    let failure_shim = fixture.temp.path().join("failing-pwsh");
    fs::create_dir_all(&failure_shim).unwrap();
    #[cfg(windows)]
    {
        let source = failure_shim.join("pwsh.rs");
        write(&source, "fn main() { std::process::exit(23); }\n");
        run_success(
            "rustc",
            &[source.to_str().unwrap(), "-o", failure_shim.join("pwsh.exe").to_str().unwrap()],
            &failure_shim,
            [],
        );
    }
    #[cfg(not(windows))]
    write_executable(&failure_shim.join("pwsh"), "#!/bin/sh\nexit 23\n");
    prepend_path(&mut environment, &failure_shim);
    #[cfg(windows)]
    {
        // PowerShell resolves its own executable before PATH. Select the first
        // other executable so the injected failure shim remains authoritative.
        let body = fs::read_to_string(&script).unwrap().replace(
            "$planJson = & pwsh @planArgs",
            "$pathPwsh = @(Get-Command pwsh -CommandType Application -All).Source |
                Where-Object { $_ -ne (Join-Path $PSHOME 'pwsh.exe') } |
                Select-Object -First 1
            $planJson = & $pathPwsh @planArgs",
        );
        write(&script, &body);
    }
    let output_file = fixture.temp.path().join("failure-output.txt");
    environment.insert("GITHUB_OUTPUT".to_owned(), output_file.to_string_lossy().into_owned());
    let failure = run(
        &real_pwsh,
        &["-NoProfile", "-File", script.to_str().unwrap()],
        &fixture.root,
        environment,
    );
    assert_eq!(failure.status.code(), Some(23), "{}", combined(&failure));
}
