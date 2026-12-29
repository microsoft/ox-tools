// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(not(miri))]
#![expect(clippy::unwrap_used, reason = "panic-on-failure idioms are appropriate in integration tests")]

//! Repository-only contract for the generated unique-target-names gate.

use std::path::Path;
use std::process::Command;
use std::{env, fs};

use cargo_anvil::Catalog;
use cargo_anvil::test_support::{Cli, run_update};
use cargo_unique_target_names::Outcome;
use serde_json::Value;
use serial_test::serial;
use tempfile::TempDir;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn recipe_tools_available() -> bool {
    ["git", "just", "pwsh"]
        .iter()
        .all(|tool| Command::new(tool).arg("--version").output().is_ok())
}

fn compile_cargo_each_stub(root: &Path, bin: &Path, version: &str) -> String {
    let name = format!("cargo-each{}", env::consts::EXE_SUFFIX);
    let source = root.join("cargo-each-stub.rs");
    write(
        &source,
        &format!("fn main() {{ if std::env::args().any(|arg| arg == \"--version\") {{ println!(\"cargo-each {version}\"); }} }}\n"),
    );
    let output = Command::new("rustc")
        .args(["--edition", "2024"])
        .arg(&source)
        .arg("-o")
        .arg(bin.join(&name))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "compiling cargo-each fixture failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    name
}

fn cargo_compiler_host_target(manifest: &Path, target: &Path) -> String {
    let output = Command::new("cargo")
        .args([
            "rustc",
            "--locked",
            "--offline",
            "--package",
            "cargo-unique-target-names",
            "--bin",
            "cargo-unique-target-names",
            "--target",
            "host-tuple",
        ])
        .arg("--manifest-path")
        .arg(manifest)
        .arg("--target-dir")
        .arg(target)
        .args(["--", "--print", "host-tuple"])
        .env("CARGO_BUILD_TARGET", "wasm32-unknown-unknown")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTDOCFLAGS")
        .output()
        .expect("Cargo is required to identify its configured compiler's host target");
    assert!(
        output.status.success(),
        "querying Cargo's configured compiler host target failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
#[serial]
fn emitted_gate_checks_unchanged_workspace_members() {
    if !recipe_tools_available() {
        return;
    }

    let tmp = TempDir::new().unwrap();
    let installation = TempDir::new().unwrap();
    let root = tmp.path();
    write(
        &root.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\ndefault-members = [\"crates/alpha\"]\n\
         \n[workspace.package]\nrust-version = \"1.95\"\n",
    );
    for name in ["alpha", "beta"] {
        write(
            &root.join(format!("crates/{name}/Cargo.toml")),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\nrust-version.workspace = true\n"),
        );
        write(&root.join(format!("crates/{name}/src/lib.rs")), "");
        write(&root.join(format!("crates/{name}/examples/{name}_basic.rs")), "fn main() {}\n");
    }
    run_update(
        &Catalog::anvil(),
        &Cli {
            backends: Vec::new(),
            no_backends: true,
            dry_run: false,
            force: false,
        },
        root,
    )
    .unwrap();

    let groups = fs::read_to_string(root.join(".anvil/groups.just")).unwrap();
    let setup = fs::read_to_string(root.join(".anvil/setup.just")).unwrap();
    assert!(
        groups.contains("anvil-pr-fast: anvil-pr-fast-validate-prereqs \\\n    anvil-unique-target-names"),
        "the required fast group must execute the checker before its other checks"
    );
    assert!(
        setup.contains("anvil-tool-cargo-unique-target-names-install")
            && setup.contains(
                "anvil-unique-target-names-validate-prereqs: \
                 anvil-tool-cargo-unique-target-names-validate-prereqs \
                 anvil-tool-rustc-validate-prereqs anvil-tool-cargo-each-validate-prereqs"
            ),
        "generated setup must install the checker and validate its checker, toolchain, and cargo-each prerequisites"
    );

    let pin = setup
        .lines()
        .find_map(|line| line.strip_prefix("cargo_unique_target_names_version := "))
        .expect("generated setup must pin the checker")
        .trim()
        .trim_matches('"');
    let cargo_each_pin = setup
        .lines()
        .find_map(|line| line.strip_prefix("cargo_each_version := "))
        .expect("generated setup must pin cargo-each")
        .trim()
        .trim_matches('"');
    let target = installation.path().join("target");
    let checker_manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cargo-unique-target-names/Cargo.toml");
    let host = cargo_compiler_host_target(&checker_manifest, &target);
    let build = Command::new("cargo")
        .args([
            "build",
            "--locked",
            "--offline",
            "--package",
            "cargo-unique-target-names",
            "--message-format=json-render-diagnostics",
            "--target",
            &host,
        ])
        .arg("--manifest-path")
        .arg(&checker_manifest)
        .arg("--target-dir")
        .arg(&target)
        .env("CARGO_BUILD_TARGET", "wasm32-unknown-unknown")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTDOCFLAGS")
        .output()
        .expect("Cargo is required to build the fixture checker");
    assert!(
        build.status.success(),
        "building the fixture checker offline failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let binary_name = format!("cargo-unique-target-names{}", env::consts::EXE_SUFFIX);
    let built_executable = String::from_utf8(build.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|message| {
            (message["reason"] == "compiler-artifact" && message["target"]["name"] == "cargo-unique-target-names")
                .then(|| message["executable"].as_str().map(ToOwned::to_owned))
                .flatten()
        })
        .expect("Cargo must report the fixture checker executable");
    let bin = installation.path().join("bin");
    let executable = bin.join(&binary_name);
    fs::create_dir_all(&bin).unwrap();
    fs::copy(built_executable, &executable).unwrap();
    let cargo_each_name = compile_cargo_each_stub(installation.path(), &bin, cargo_each_pin);
    let cargo_each_executable = bin.join(&cargo_each_name);
    let version = Command::new(&executable)
        .args(["unique-target-names", "--version"])
        .output()
        .unwrap();
    assert!(version.status.success());
    let version = String::from_utf8(version.stdout)
        .unwrap()
        .trim()
        .strip_prefix("cargo-unique-target-names ")
        .unwrap()
        .to_owned();
    let cargo_each_version = Command::new(&cargo_each_executable).args(["each", "--version"]).output().unwrap();
    assert!(cargo_each_version.status.success());
    let cargo_each_version = String::from_utf8(cargo_each_version.stdout)
        .unwrap()
        .trim()
        .strip_prefix("cargo-each ")
        .unwrap()
        .to_owned();
    let parse_version = |value: &str| {
        let mut parts = value.split('.').map(|part| part.parse::<u64>().unwrap());
        (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap())
    };
    assert!(
        parse_version(&version) >= parse_version(pin),
        "fixture checker {version} is older than generated minimum {pin}"
    );
    assert!(
        parse_version(&cargo_each_version) >= parse_version(cargo_each_pin),
        "fixture cargo-each {cargo_each_version} is older than generated minimum {cargo_each_pin}"
    );

    let mut paths = vec![bin];
    paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    let path = env::join_paths(paths).unwrap();
    let run = |recipe: &str| {
        Command::new("just")
            .args(["--justfile", "Justfile", "--color", "never", recipe])
            .current_dir(root)
            .env("CARGO_INSTALL_ROOT", installation.path())
            .env("PATH", &path)
            .env("RUSTUP_TOOLCHAIN", "stable")
            .env_remove("ANVIL_ROOT_MSRV")
            .output()
            .unwrap()
    };

    let unmanaged = run("anvil-tool-cargo-unique-target-names-validate-prereqs");
    assert!(
        !unmanaged.status.success(),
        "an executable on PATH must not satisfy Cargo installation validation"
    );
    write(
        &installation.path().join(".crates.toml"),
        &format!(
            "[v1]\n\
             \"cargo-each {cargo_each_version} (registry+https://github.com/rust-lang/crates.io-index)\" = [\"{cargo_each_name}\"]\n\
             \"cargo-unique-target-names {version} (registry+https://github.com/rust-lang/crates.io-index)\" = [\"{binary_name}\"]\n"
        ),
    );
    assert!(run("anvil-unique-target-names-validate-prereqs").status.success());

    let clean = run("anvil-unique-target-names");
    assert!(
        clean.status.success(),
        "clean workspace failed:\n{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert!(String::from_utf8_lossy(&clean.stdout).contains(&Outcome::Clean.render()));

    let original = root.join("crates/alpha/examples/alpha_basic.rs");
    let colliding = root.join("crates/alpha/examples/beta_basic.rs");
    fs::rename(&original, &colliding).unwrap();
    let collision = run("anvil-unique-target-names");
    assert_eq!(collision.status.code(), Some(1));
    let diagnostic = String::from_utf8_lossy(&collision.stderr);
    for expected in ["alpha", "beta", "beta_basic"] {
        assert!(diagnostic.contains(expected), "missing '{expected}' in:\n{diagnostic}");
    }
}
