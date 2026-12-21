// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(not(miri))]
#![expect(clippy::unwrap_used, reason = "panic-on-failure idioms are appropriate in integration tests")]

//! End-to-end contracts for the generated recipe surface.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use cargo_anvil::Catalog;
use cargo_anvil::test_support::{Cli, run_update};
use serial_test::serial;
use tempfile::TempDir;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

struct Generated {
    temp: TempDir,
    hub: String,
    checks: String,
    groups: String,
    helpers: String,
    setup: String,
    container: String,
}

impl Generated {
    fn all_recipes(&self) -> String {
        [&self.hub, &self.checks, &self.groups, &self.helpers, &self.setup, &self.container]
            .into_iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn generated_with_catalog(catalog: &Catalog) -> Generated {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crate\"]\n\
         [workspace.package]\nrust-version = \"1.95\"\n",
    );
    write(
        &temp.path().join("crate/Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         rust-version = \"1.95\"\n",
    );
    write(&temp.path().join("crate/src/lib.rs"), "pub fn value() -> u8 { 1 }\n");
    write(
        &temp.path().join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    );
    run_update(
        catalog,
        &Cli {
            backends: Vec::new(),
            no_backends: true,
            dry_run: false,
            force: false,
        },
        temp.path(),
    )
    .unwrap();
    let read = |name: &str| std::fs::read_to_string(temp.path().join(".anvil").join(name)).unwrap_or_default();
    Generated {
        hub: read("anvil.just"),
        checks: read("checks.just"),
        groups: read("groups.just"),
        helpers: read("helpers.just"),
        setup: read("setup.just"),
        container: read("container.just"),
        temp,
    }
}

fn generated() -> Generated {
    generated_with_catalog(&Catalog::anvil())
}

/// Generates an Anvil fixture whose Cargo workspace is below the repository root.
fn generated_nested() -> Generated {
    let temp = TempDir::new().unwrap();
    let clear_git_environment = |command: &mut Command| {
        for variable in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ] {
            command.env_remove(variable);
        }
    };
    write(
        &temp.path().join("sources/Rust/Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crate\"]\n\
         [workspace.package]\nrust-version = \"1.95\"\n",
    );
    write(
        &temp.path().join("sources/Rust/crate/Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         rust-version = \"1.95\"\n",
    );
    write(&temp.path().join("sources/Rust/crate/src/lib.rs"), "pub fn value() -> u8 { 1 }\n");
    write(
        &temp.path().join("sources/Rust/Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    );
    let mut init = Command::new("git");
    clear_git_environment(&mut init);
    assert!(init.args(["init", "--quiet"]).current_dir(temp.path()).status().unwrap().success());
    let mut add = Command::new("git");
    clear_git_environment(&mut add);
    assert!(add.args(["add", "--all"]).current_dir(temp.path()).status().unwrap().success());
    run_update(
        &Catalog::anvil(),
        &Cli {
            backends: Vec::new(),
            no_backends: true,
            dry_run: false,
            force: false,
        },
        temp.path(),
    )
    .unwrap();
    let read = |name: &str| std::fs::read_to_string(temp.path().join(".anvil").join(name)).unwrap_or_default();
    Generated {
        hub: read("anvil.just"),
        checks: read("checks.just"),
        groups: read("groups.just"),
        helpers: read("helpers.just"),
        setup: read("setup.just"),
        container: read("container.just"),
        temp,
    }
}

/// Removes terminal control sequences that obscure diagnostic text in assertions.
fn strip_ansi_csi_sequences(input: &str) -> String {
    let mut stripped = String::with_capacity(input.len());
    let mut characters = input.chars().peekable();
    let mut in_sequence = false;
    while let Some(character) = characters.next() {
        if in_sequence {
            in_sequence = !('\x40'..='\x7e').contains(&character);
        } else if character == '\x1b' && characters.next_if_eq(&'[').is_some() {
            in_sequence = true;
        } else {
            stripped.push(character);
        }
    }
    stripped
}

/// Runs an emitted recipe contract in the generated workspace.
fn run_recipe(root: &Path, recipe: &str, environment: &[(&str, PathBuf)]) -> Output {
    let mut command = Command::new("just");
    command
        .args(["--justfile", "Justfile", "--color", "never", recipe])
        .current_dir(root)
        .env_remove("ANVIL_WORKSPACE_TOOLS_ACTIVE_ROOT");
    for (name, value) in environment {
        command.env(name, value);
    }
    command.output().unwrap()
}

/// Runs a Just expression with a synthetic Cargo installation inventory.
fn run_just_with_inventory(root: &Path, inventory: &str, arguments: &[&str]) -> Output {
    Command::new("just")
        .args([
            "--justfile",
            "Justfile",
            "--color",
            "never",
            "--set",
            "installed_cargo_tools",
            inventory,
        ])
        .args(arguments)
        .current_dir(root)
        .env_remove("ANVIL_WORKSPACE_TOOLS_ACTIVE_ROOT")
        .output()
        .unwrap()
}

/// Runs the generated workspace-tools helper in a recipe fixture.
fn run_workspace_tools(root: &Path, arguments: &[&str]) -> Output {
    Command::new("pwsh")
        .arg("-NoProfile")
        .arg("-File")
        .arg(root.join(".anvil/workspace-tools.ps1"))
        .args(arguments)
        .current_dir(root)
        .output()
        .unwrap()
}

/// Creates a cargo-binstall stand-in that prints the arguments it receives.
fn write_recording_binstall(directory: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = directory.join("cargo-binstall-test.cmd");
        write(&path, "@echo off\r\necho %*\r\nexit /b 0\r\n");
        path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join("cargo-binstall-test");
        write(&path, "#!/bin/sh\nprintf '%s\\n' \"$*\"\n");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

/// Creates a Cargo stand-in with no installed or workspace-local tools.
fn write_empty_inventory_cargo(directory: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = directory.join("cargo.cmd");
        write(
            &path,
            "@echo off\r\n\
             if \"%~1\"==\"metadata\" echo {\"packages\":[],\"workspace_members\":[]}\r\n\
             exit /b 0\r\n",
        );
        path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join("cargo");
        write(
            &path,
            "#!/bin/sh\nif [ \"$1\" = metadata ]; then printf '%s\\n' '{\"packages\":[],\"workspace_members\":[]}'; fi\n",
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

/// Creates a Cargo stand-in that records any invocation and fails.
fn write_failing_cargo(directory: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = directory.join("cargo.cmd");
        write(
            &path,
            "@echo off\r\n\
             echo invoked>\"%ANVIL_TEST_CARGO_MARKER%\"\r\n\
             exit /b 97\r\n",
        );
        path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join("cargo");
        write(&path, "#!/bin/sh\nprintf '%s\\n' invoked > \"$ANVIL_TEST_CARGO_MARKER\"\nexit 97\n");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

/// Creates a Cargo stand-in whose metadata contains one library-only workspace package.
fn write_library_only_cargo(directory: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = directory.join("cargo.cmd");
        write(
            &path,
            "@echo off\r\n\
             if \"%~1\"==\"metadata\" type \"%ANVIL_TEST_CARGO_METADATA%\" & exit /b 0\r\n\
             if \"%~1\"==\"install\" if \"%~2\"==\"--list\" exit /b 0\r\n\
             echo install>\"%ANVIL_TEST_CARGO_INSTALL_MARKER%\"\r\n\
             exit /b 97\r\n",
        );
        path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join("cargo");
        write(
            &path,
            "#!/bin/sh\n\
             if [ \"$1\" = metadata ]; then cat \"$ANVIL_TEST_CARGO_METADATA\"; exit 0; fi\n\
             if [ \"$1\" = install ] && [ \"$2\" = --list ]; then exit 0; fi\n\
             printf '%s\\n' install > \"$ANVIL_TEST_CARGO_INSTALL_MARKER\"\n\
             exit 97\n",
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

/// Runs the binstall path with isolated Cargo registry configuration.
fn run_binstall(root: &Path, cargo_home: &Path, environment: &[(&str, OsString)]) -> Output {
    let tools = TempDir::new().unwrap();
    let binstall = write_recording_binstall(tools.path());
    let cargo = write_empty_inventory_cargo(tools.path());
    let path = std::env::join_paths(
        std::iter::once(cargo.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = Command::new("just");
    command
        .args([
            "--justfile",
            "Justfile",
            "--color",
            "never",
            "anvil-install-tool",
            "anvil-registry-contract",
            "999.0.0",
            "binstall",
        ])
        .current_dir(root);
    command.env_remove("CARGO_REGISTRY_DEFAULT");
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("CARGO_SOURCE_") || upper.starts_with("CARGO_REGISTRIES_") {
            command.env_remove(&name);
        }
    }
    command
        .env("CARGO_HOME", cargo_home)
        .env("ANVIL_CARGO_BINSTALL", binstall)
        .env("PATH", path)
        .env_remove("ANVIL_WORKSPACE_TOOLS_ACTIVE_ROOT");
    for (name, value) in environment {
        command.env(name, value);
    }
    command.output().unwrap()
}

/// Extracts the successful stub cargo-binstall invocation from Just output.
fn binstall_arguments(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Asserts the complete cargo-binstall argument vector.
fn assert_binstall_arguments(output: &Output, registry_args: &str) {
    assert_eq!(
        binstall_arguments(output),
        format!("{registry_args}--no-confirm --locked --version =999.0.0 anvil-registry-contract")
    );
}

/// Reports whether the external interpreters needed by recipe contract tests exist.
fn recipe_tools_available() -> bool {
    ["git", "just", "pwsh"]
        .iter()
        .all(|tool| Command::new(tool).arg("--version").output().is_ok())
}

fn native_tool_directory() -> Option<PathBuf> {
    for directory in std::env::split_paths(&std::env::var_os("PATH")?) {
        let candidate = directory.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        if candidate.is_file() && !candidate.to_string_lossy().contains(".msrustup") {
            return Some(directory);
        }
    }
    None
}

/// Creates a selectable engine executable that no test is expected to reach.
fn write_failing_engine(directory: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = directory.join("docker.cmd");
        write(&path, "@echo off\r\nexit /b 1\r\n");
        path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join("docker");
        write(&path, "#!/bin/sh\nexit 1\n");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

/// Creates an engine that records a build argument vector without running Docker.
fn write_recording_engine(directory: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let source = directory.join("record-engine.rs");
        let path = directory.join("docker.exe");
        write(
            &source,
            r#"fn main() {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if arguments == ["--version"] {
        return;
    }
    if arguments.first().map(String::as_str) != Some("build") {
        std::process::exit(1);
    }
    std::fs::write(
        std::env::var_os("ANVIL_TEST_ENGINE_LOG").unwrap(),
        arguments.join("\n"),
    )
    .unwrap();
}
"#,
        );
        let output = Command::new("rustc")
            .args([source.to_str().unwrap(), "-o", path.to_str().unwrap()])
            .current_dir(directory)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join("docker");
        write(
            &path,
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then exit 0; fi\n\
             if [ \"$1\" = \"build\" ]; then printf '%s\\n' \"$@\" > \"$ANVIL_TEST_ENGINE_LOG\"; exit 0; fi\n\
             exit 1\n",
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

/// Creates an engine that records the argument vector from a container run.
fn write_container_run_engine(directory: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let source = directory.join("container-engine.rs");
        let path = directory.join("docker.exe");
        write(
            &source,
            r##"fn main() {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    match arguments.first().map(String::as_str) {
        Some("--version") => {}
        Some("build") => {}
        Some("image") if arguments.get(1).map(String::as_str) == Some("inspect") => {
            println!(r#"[{{"Id":"sha256:fixture"}}]"#);
        }
        Some("run") => {
            std::fs::write(
                std::env::var_os("ANVIL_TEST_ENGINE_LOG").unwrap(),
                arguments.join("\n"),
            )
            .unwrap();
        }
        _ => std::process::exit(1),
    }
}
"##,
        );
        let output = Command::new("rustc")
            .args([source.to_str().unwrap(), "-o", path.to_str().unwrap()])
            .current_dir(directory)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join("docker");
        write(
            &path,
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ] || [ \"$1\" = \"build\" ]; then exit 0; fi\n\
             if [ \"$1\" = \"image\" ] && [ \"$2\" = \"inspect\" ]; then\n\
               printf '%s\\n' '[{\"Id\":\"sha256:fixture\"}]'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"run\" ]; then printf '%s\\n' \"$@\" > \"$ANVIL_TEST_ENGINE_LOG\"; exit 0; fi\n\
             exit 1\n",
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

#[test]
fn generated_recipes_are_split_by_responsibility() {
    let generated = generated();
    for import in ["setup.just", "helpers.just", "checks.just", "groups.just", "container.just"] {
        let declaration = if import == "container.just" {
            format!("import? '{import}'")
        } else {
            format!("import '{import}'")
        };
        assert!(generated.hub.contains(&declaration));
    }
    assert!(generated.hub.contains("alias anvil := anvil-pr"));
    assert!(generated.checks.contains("anvil-clippy:"));
    assert!(generated.checks.contains("anvil-build package="));
    assert!(generated.checks.contains("anvil-readme fix="));
    assert!(generated.checks.contains("anvil-impact:"));
    for recipe in ["_anvil-careful-run", "_anvil-mutants-diff-run"] {
        assert!(generated.checks.contains(&format!("\n{recipe} ")));
        assert!(!generated.helpers.contains(&format!("\n{recipe} ")));
    }
    assert!(!generated.checks.contains("anvil-pr-fast:"));
    assert!(!generated.checks.lines().any(|line| line.starts_with("_anvil-readme ")));
    assert!(generated.groups.contains("anvil-pr-fast:"));
    assert!(!generated.groups.lines().any(|line| line.starts_with("_anvil-unscoped ")));
    assert!(!generated.helpers.lines().any(|line| line.starts_with("anvil-impact:")));
    assert!(generated.helpers.lines().any(|line| line.starts_with("_anvil-readme ")));
    assert!(generated.helpers.contains("[env(\"ANVIL_IMPACT\", \"off\")]\n_anvil-unscoped "));
    assert!(!generated.checks.contains("anvil-clippy-setup"));
    assert!(generated.setup.contains("anvil-clippy-setup"));
    assert!(generated.setup.contains("cargo_delta_version"));
    assert!(!generated.setup.contains("anvil-clippy:"));
    assert!(generated.container.contains("anvil-container *command:"));
    assert!(!generated.container.contains("anvil-clippy:"));
    assert!(!generated.groups.contains("anvil-clippy:"));
    assert!(!generated.helpers.contains("anvil-clippy:"));
}

#[test]
fn scoped_checks_dispatch_after_impact() {
    use cargo_anvil::Artifact;
    use cargo_anvil::artifacts::justfile::{checks, groups, helpers};

    const IMPACT_READ: &str = "read(anvil_impact_input_dir";
    let cases = [
        (
            "anvil-mutants-diff",
            checks::mutants_diff(),
            checks::mutants_diff(),
            "skip_prefix",
            "",
        ),
        ("anvil-careful", checks::careful(), checks::careful(), "skip_prefix", ""),
        ("anvil-pr-miri", groups::pr_miri(), helpers::groups::pr_miri(), "touched", "true"),
    ];
    let expected_reads = cases.len();
    for (recipe, artifact, runner_artifact, parameter, unscoped_value) in cases {
        let header = format!("{recipe}:");
        let dependencies = artifact
            .body()
            .lines()
            .find_map(|line| line.strip_prefix(&header))
            .unwrap_or_else(|| panic!("{recipe} must have a parameterless recipe header"));
        let (prior, subsequent) = dependencies
            .split_once("&&")
            .unwrap_or_else(|| panic!("{recipe} must dispatch its runner as a subsequent dependency: {dependencies}"));
        assert!(
            prior.split_ascii_whitespace().any(|dependency| dependency == "anvil-impact"),
            "{recipe} must run anvil-impact before dispatch: {dependencies}"
        );
        let runner = format!("_{recipe}-run");
        assert_eq!(subsequent.trim(), runner, "{recipe} must defer its runner");

        let source = runner_artifact.body().replace("\\\r\n", " ").replace("\\\n", " ");
        let runner_header = source
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{runner} ")))
            .unwrap_or_else(|| panic!("missing deferred runner {runner}"));
        let guard = format!(r#"{parameter}=(if anvil_impact_mode == "off" {{ "{unscoped_value}" }} else "#);
        let scoped = runner_header
            .split_once(&guard)
            .and_then(|(_, scoped)| scoped.strip_prefix("if ").or_else(|| scoped.strip_prefix("{ ")));
        assert!(
            scoped.is_some_and(|expression| expression.starts_with(&format!("trim({IMPACT_READ}"))),
            "{runner} must read impact input only in the scoped branch: {runner_header}"
        );
    }

    let impact_reads = Catalog::anvil()
        .artifacts()
        .iter()
        .filter_map(|artifact| {
            let path = match artifact {
                Artifact::OwnedFile(spec) => spec.path,
                Artifact::OwnedFileSection(spec) => spec.path,
                Artifact::Region(_) => return None,
            };
            Path::new(path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("just"))
                .then(|| artifact.body().matches(IMPACT_READ).count())
        })
        .sum::<usize>();
    assert_eq!(impact_reads, expected_reads, "impact-input reads must stay in deferred runners");
}

#[test]
fn unused_deps_runs_immediately_before_udeps_in_pr_fast() {
    assert!(
        cargo_anvil::artifacts::justfile::groups::pr_fast()
            .body()
            .contains("    anvil-unused-deps \\\n    anvil-udeps \\\n"),
        "execution order must keep unused-deps immediately before udeps"
    );
}

#[test]
fn common_checks_are_direct_cargo_each_invocations() {
    let recipes = generated().checks;
    for command in [
        "cargo each {{ anvil_affected_selection }} --once -- cargo {{ anvil_stable_toolchain_arg }} clippy '{cargo-specs}'",
        "cargo each {{ anvil_required_selection }} --once -- cargo {{ anvil_stable_toolchain_arg }} hack '{cargo-specs}'",
        "cargo +{{ rust_nightly_external_types }} each {{ anvil_affected_selection }} --filter target-kind:lib",
        "cargo each {{ anvil_affected_selection }} --filter doctest -- cargo {{ anvil_stable_toolchain_arg }} test --doc --package '{cargo-spec}'",
        "cargo each {{ anvil_affected_selection }} --filter feature:loom --each-target test --target-filter required-feature:loom --require-target-per-package",
        "--each-target example --target-filter",
        "not name-in-metadata:anvil.examples.no-run",
        "--timeout {{ timeout }}s --keep-going",
    ] {
        assert!(recipes.contains(command), "missing direct command shape: {command}");
    }
    for retired in [
        "_anvil-examples-run",
        "--target-required-feature",
        r##"{{ if example == "" { "" } else { "# " } }}cargo each"##,
        r##"{{ if example == "" { "# " } else { "" } }}cargo each"##,
        "anvil-doc-test: anvil-doc-test-validate-prereqs anvil-impact\n    $ErrorActionPreference",
    ] {
        assert!(!recipes.contains(retired), "retired recipe implementation survived: {retired}");
    }
    assert!(
        recipes.contains(
            r#"--target-filter {{ quote(if example == "" { "not name-in-metadata:anvil.examples.no-run" } else { "name:" + example }) }} {{ if example == "" { "" } else { "--require-target-per-package" } }}"#
        ),
        "examples must use one target-mode command for automatic and explicit selection"
    );
}

#[test]
fn cargo_commands_preserve_workspace_member_source_identity() {
    use cargo_anvil::artifacts::justfile::{checks, dev, helpers};

    for artifact in [
        checks::bench(),
        checks::careful(),
        checks::cargo_hack(),
        checks::clippy(),
        checks::doc_build(),
        checks::examples(),
        checks::msrv_test(),
        checks::udeps(),
        dev::build(),
        helpers::checks::miri(),
    ] {
        let body = artifact.body();
        let commands = body.lines().filter(|line| line.contains("--once -- cargo")).collect::<Vec<_>>();
        assert!(!commands.is_empty(), "missing aggregate Cargo command: {body}");
        for command in commands {
            assert!(
                command.contains("'{cargo-specs}'"),
                "Cargo must receive source-qualified members: {command}"
            );
            assert!(!command.contains("'{packages}'"), "name/version alone can be ambiguous: {command}");
        }
    }

    for artifact in [checks::check_all_targets(), checks::bolero()] {
        let body = artifact.body();
        assert!(body.contains("--package '{cargo-spec}'"), "missing scalar Cargo identity: {body}");
        assert!(!body.contains("--package '{spec}'") && !body.contains("--package '{name}'"));
    }
}

#[test]
fn formatting_dispatches_explicit_package_including_root_without_impact() {
    let recipe = include_str!("../templates/justfiles/anvil/checks/fmt.just");
    let setup = include_str!("../templates/justfiles/anvil/setup/checks/fmt.just");
    assert!(recipe.contains(
        r#"cargo +{{ rust_nightly }} each --workspace --keep-going -- cargo +{{ rust_nightly }} fmt --manifest-path '{manifest}' --package '{name}' {{ if fix == "true" { "" } else { "--check" } }}"#
    ));
    assert!(setup.contains(
        r#"anvil-fmt-setup installer="install": anvil-component-nightly-rustfmt-install (anvil-tool-cargo-each-install installer)"#
    ));
    assert!(
        setup.contains(
            "anvil-fmt-validate-prereqs: anvil-component-nightly-rustfmt-validate-prereqs anvil-tool-cargo-each-validate-prereqs"
        )
    );
    for contents in [recipe, setup] {
        for scoped_dependency in ["anvil-impact", "anvil_modified_selection", "cargo-delta"] {
            assert!(!contents.contains(scoped_dependency), "unexpected dependency: {scoped_dependency}");
        }
    }
}

#[test]
fn lightweight_workspace_checks_do_not_require_impact() {
    for (recipe, command) in [
        (
            include_str!("../templates/justfiles/anvil/checks/cargo-sort.just"),
            "cargo each --workspace --once -- cargo {{ anvil_stable_toolchain_arg }} sort --workspace --grouped --check --check-format",
        ),
        (
            include_str!("../templates/justfiles/anvil/checks/license-headers.just"),
            r#"cargo each --workspace --once -- cargo {{ anvil_stable_toolchain_arg }} heather {{ if path_exists(justfile_directory() / ".cargo-heather.toml") == "true" { "--project-dir " + quote(justfile_directory()) } else { "" } }}"#,
        ),
    ] {
        assert!(recipe.lines().any(|line| line.trim() == command));
        assert!(!recipe.contains("anvil-impact"));
        assert!(!recipe.contains("anvil_modified_selection"));
    }
}

#[test]
fn domain_tool_selectors_keep_their_own_input_contracts() {
    use cargo_anvil::artifacts::justfile::{checks, helpers};

    assert!(
        helpers::impact()
            .body()
            .contains(r#"if anvil_impact_mode == "off" { "" } else { "'{packages}'" }"#)
    );
    assert!(checks::llvm_cov().body().contains("{{ anvil_explicit_package_args }} run"));
    assert!(checks::bolero().body().contains("--package '{json:package}' '{json:test}'"));
}

#[test]
fn coverage_is_one_domain_tool_invocation() {
    let recipes = generated().checks;
    assert!(recipes.contains("cargo +{{ rust_nightly }} each {{ anvil_affected_selection }} --once --"));
    assert!(recipes.contains("{{ anvil_coverage_gate_command }} {{ anvil_explicit_package_args }} run"));
    assert!(recipes.contains("--configuration all-features --configuration no-default-features"));
    assert!(recipes.contains(r#"--coverage-dir {{ quote(anvil_target_directory / "coverage") }}"#));
    assert!(recipes.contains("--no-coverage-target aarch64-pc-windows-msvc"));
    assert!(!recipes.contains("Invoke-AnvilLcovReport"));
    assert!(!recipes.contains("llvm-cov.rsp"));
}

#[test]
fn spellcheck_runs_spellotron_without_user_configuration() {
    let spellcheck = include_str!("../templates/justfiles/anvil/checks/spellcheck.just");
    let setup = include_str!("../templates/justfiles/anvil/setup/checks/spellcheck.just");
    let tools = include_str!("../templates/justfiles/anvil/setup/tools.just");
    assert!(spellcheck.contains(
        "anvil-spellcheck: anvil-spellcheck-validate-prereqs\n    cargo spellotron --no-user-config check {{ quote(justfile_directory()) }}\n"
    ));
    assert!(setup.contains("anvil-spellcheck-setup installer=\"install\": (anvil-tool-cargo-spellotron-install installer)\n"));
    assert!(setup.contains("anvil-spellcheck-validate-prereqs: anvil-tool-cargo-spellotron-validate-prereqs\n"));
    assert!(tools.contains(
        "anvil-tool-cargo-spellotron-install installer=\"install\": (anvil-install-tool \"cargo-spellotron\" cargo_spellotron_version installer)"
    ));
}

#[test]
fn workspace_inventory_accepts_whitespace_inside_toml_headers() {
    let generated = generated();
    write(
        &generated.temp.path().join("Cargo.toml"),
        "[ package ]\nname = \"spaced-tool\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[ bin ]]\nname = \"cargo-spaced\"\npath = \"src/main.rs\"\n",
    );
    write(&generated.temp.path().join("src/main.rs"), "fn main() {}\n");

    let output = run_workspace_tools(
        generated.temp.path(),
        &["inventory", "--repo-root", generated.temp.path().to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        "pkg|spaced-tool|\nbin|cargo-spaced|spaced-tool|\n"
    );
}

#[test]
fn workspace_inventory_follows_implicit_local_path_members() {
    let generated = generated();
    write(
        &generated.temp.path().join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"app\"]\nexclude = [\"excluded\"]\n",
    );
    write(
        &generated.temp.path().join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [dependencies]\nhelper = { path = \"../helper\" }\nexcluded = { path = \"../excluded\" }\n\
         [build-dependencies.separate]\npath = \"../separate\"\n",
    );
    write(
        &generated.temp.path().join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [[bin]]\nname = \"cargo-foo\"\npath = \"src/main.rs\"\n\
         [dev-dependencies]\nleaf = { path = \"../leaf\" }\n",
    );
    write(&generated.temp.path().join("helper/src/main.rs"), "fn main() {}\n");
    write(
        &generated.temp.path().join("leaf/Cargo.toml"),
        "[package]\nname = \"leaf\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&generated.temp.path().join("leaf/src/lib.rs"), "");
    write(
        &generated.temp.path().join("excluded/Cargo.toml"),
        "[package]\nname = \"excluded\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(
        &generated.temp.path().join("separate/Cargo.toml"),
        "[workspace]\nmembers = []\n\
         [package]\nname = \"separate\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );

    let output = run_workspace_tools(
        generated.temp.path(),
        &["inventory", "--repo-root", generated.temp.path().to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        concat!("pkg|app|\n", "pkg|helper|\n", "pkg|leaf|\n", "bin|cargo-foo|helper|\n")
    );
}

#[test]
fn workspace_inventory_ignores_commented_and_empty_path_dependencies() {
    let generated = generated();
    write(&generated.temp.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n");
    write(
        &generated.temp.path().join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [dependencies]\n\
         # disabled = { path = \"../unused\" }\n\
         blank = { path = \"   \" }\n\
         active = { path = \"../hash#dependency\" } # retained path contains a comment marker\n",
    );
    write(
        &generated.temp.path().join("unused/Cargo.toml"),
        "[package]\nname = \"unused\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(
        &generated.temp.path().join("hash#dependency/Cargo.toml"),
        "[package]\nname = \"active\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );

    let output = run_workspace_tools(
        generated.temp.path(),
        &["inventory", "--repo-root", generated.temp.path().to_str().unwrap()],
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        "pkg|active|\npkg|app|\n"
    );
}

#[test]
fn workspace_inventory_follows_dotted_path_dependencies() {
    let generated = generated();
    write(&generated.temp.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n");
    write(
        &generated.temp.path().join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [dependencies]\n\"quoted-helper\".path = \"../quoted-helper\"\n\
         plain-helper.path = '../plain-helper'\n",
    );
    for (directory, package, binary) in [
        ("quoted-helper", "quoted-helper", "cargo-quoted"),
        ("plain-helper", "plain-helper", "cargo-plain"),
    ] {
        write(
            &generated.temp.path().join(format!("{directory}/Cargo.toml")),
            &format!(
                "[package]\nname = \"{package}\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
                 [[bin]]\nname = \"{binary}\"\npath = \"src/main.rs\"\n"
            ),
        );
        write(&generated.temp.path().join(format!("{directory}/src/main.rs")), "fn main() {}\n");
    }

    let output = run_workspace_tools(
        generated.temp.path(),
        &["inventory", "--repo-root", generated.temp.path().to_str().unwrap()],
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        concat!(
            "pkg|app|\n",
            "pkg|plain-helper|\n",
            "pkg|quoted-helper|\n",
            "bin|cargo-plain|plain-helper|\n",
            "bin|cargo-quoted|quoted-helper|\n"
        )
    );
}

#[test]
fn workspace_inventory_follows_inherited_workspace_path_dependencies() {
    let generated = generated();
    write(
        &generated.temp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\n\
         [workspace.dependencies]\nalpha = { path = \"alpha\" }\n\
         beta.path = \"beta\"\n\
         gamma = { path = \"gamma\" }\n",
    );
    write(
        &generated.temp.path().join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [dependencies]\nalpha = { workspace = true }\n\
         beta.workspace = true\n\
         [dependencies.gamma]\nworkspace = true\n",
    );
    for name in ["alpha", "beta", "gamma"] {
        write(
            &generated.temp.path().join(format!("{name}/Cargo.toml")),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
                 [[bin]]\nname = \"cargo-{name}\"\npath = \"src/main.rs\"\n"
            ),
        );
        write(&generated.temp.path().join(format!("{name}/src/main.rs")), "fn main() {}\n");
    }

    let output = run_workspace_tools(
        generated.temp.path(),
        &["inventory", "--repo-root", generated.temp.path().to_str().unwrap()],
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        concat!(
            "pkg|alpha|\n",
            "pkg|app|\n",
            "pkg|beta|\n",
            "pkg|gamma|\n",
            "bin|cargo-alpha|alpha|\n",
            "bin|cargo-beta|beta|\n",
            "bin|cargo-gamma|gamma|\n"
        )
    );
}

#[test]
fn workspace_inventory_stops_at_ancestor_workspace_boundaries() {
    let generated = generated();
    write(&generated.temp.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n");
    write(
        &generated.temp.path().join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
         [dependencies]\nchild = { path = \"../nested/child\" }\n",
    );
    write(
        &generated.temp.path().join("nested/Cargo.toml"),
        "[workspace]\nmembers = [\"child\"]\n",
    );
    write(
        &generated.temp.path().join("nested/child/Cargo.toml"),
        "[package]\nname = \"child\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&generated.temp.path().join("nested/child/src/main.rs"), "fn main() {}\n");

    let output = run_workspace_tools(
        generated.temp.path(),
        &["inventory", "--repo-root", generated.temp.path().to_str().unwrap()],
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"), "pkg|app|\n");
}

#[test]
fn versioned_library_only_workspace_package_refuses_remote_install() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    write(
        &generated.temp.path().join("Cargo.toml"),
        "[package]\nname = \"library-only\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(&generated.temp.path().join("src/lib.rs"), "");
    let metadata = serde_json::json!({
        "packages": [{
            "id": "path+file:///fixture#library-only@0.1.0",
            "name": "library-only",
            "version": "0.1.0",
            "manifest_path": generated.temp.path().join("Cargo.toml"),
            "targets": [{
                "name": "library_only",
                "kind": ["lib"],
                "crate_types": ["lib"],
                "required-features": []
            }]
        }],
        "workspace_members": ["path+file:///fixture#library-only@0.1.0"]
    });
    let tools = TempDir::new().unwrap();
    let cargo = write_library_only_cargo(tools.path());
    let metadata_path = tools.path().join("metadata.json");
    let marker = tools.path().join("install-invoked.txt");
    write(&metadata_path, &metadata.to_string());
    let path = std::env::join_paths(
        std::iter::once(cargo.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    let mut command = Command::new("just");
    command
        .args([
            "--justfile",
            "Justfile",
            "--color",
            "never",
            "anvil-install-tool",
            "library-only",
            "0.1.0",
        ])
        .current_dir(generated.temp.path())
        .env("PATH", path)
        .env("ANVIL_TEST_CARGO_METADATA", &metadata_path)
        .env("ANVIL_TEST_CARGO_INSTALL_MARKER", &marker)
        .env_remove("ANVIL_WORKSPACE_TOOLS_ACTIVE_ROOT");
    let output = command.output().unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "Workspace package 'library-only' is library-only and has no matching binary target; refusing to fall back to crates.io."
        ),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!marker.exists(), "the remote Cargo installation path was invoked");
}

#[test]
fn workspace_inventory_retains_library_only_packages() {
    let generated = generated();
    write(
        &generated.temp.path().join("Cargo.toml"),
        "[package]\nname = \"library-only\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&generated.temp.path().join("src/lib.rs"), "");

    let output = run_workspace_tools(
        generated.temp.path(),
        &["inventory", "--repo-root", generated.temp.path().to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        "pkg|library-only|\n"
    );
}

#[test]
fn workspace_inventory_supports_sibling_member_patterns() {
    let generated = generated();
    write(
        &generated.temp.path().join("rust/Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"../shared\"]\n",
    );
    write(
        &generated.temp.path().join("shared/Cargo.toml"),
        "[package]\nname = \"shared-tool\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
    );
    write(&generated.temp.path().join("shared/src/main.rs"), "fn main() {}\n");

    let output = run_workspace_tools(
        generated.temp.path(),
        &[
            "inventory",
            "--repo-root",
            generated.temp.path().to_str().unwrap(),
            "--workspace-dir",
            "rust",
        ],
    );
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace("\r\n", "\n"),
        "pkg|shared-tool|\nbin|shared-tool|shared-tool|\n"
    );
}

#[test]
fn setup_uses_lazy_inventory_and_exact_install_policy() {
    let generated = generated();
    let recipes = &generated.setup;
    for contract in [
        "installed_cargo_tools := installed_workspace_tools + \"\\n\" + `cargo install --list`",
        "semver_matches(installed, \">=\" + minimum)",
        "cargo install --locked --version =",
        r#"[script("pwsh", "-NoProfile")]"#,
        "_install-tool-binstall name minimum:",
        r#"anvil_just_command + " --justfile " + quote(justfile()) + " _install-tool-binstall ""#,
        r#"& cargo binstall @extraArgs '--no-confirm' '--locked' '--version' "=$minimum" $name"#,
        r#"anvil-tool-cargo-each-install installer="install": (anvil-install-tool "cargo-each" cargo_each_version installer)"#,
    ] {
        assert!(recipes.contains(contract), "missing setup contract: {contract}");
    }
    assert!(!recipes.contains("_install-bootstrap-tool"));
    assert!(!recipes.contains(r#"anvil-tool-cargo-delta-install installer="install": (anvil-toolchain-stable-install installer)"#));
    assert!(!recipes.contains(r#"source_command=(if name == "cargo-each""#));
    assert!(!recipes.contains("anvil-toolchain-stable-install"));
    assert!(generated.setup.contains("set lazy"));
    assert!(!generated.setup.contains("set lists"));
    assert!(!recipes.contains("`rustup run {{"));
    assert!(!generated.helpers.contains("`rustc +{{"));
}

#[test]
fn check_tool_accepts_registry_annotated_inventory() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let inventory = "cargo-each v0.9.0 (registry `sparse+https://packagefeedproxy.microsoft.io/cargo/index/`):\r\n    cargo-each\r\n";
    let output = run_just_with_inventory(generated.temp.path(), inventory, &["anvil-check-tool", "cargo-each", "0.9.0"]);

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let output_text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output_text.contains("# cargo-each 0.9.0 satisfies >= 0.9.0"));
}

#[test]
fn install_tool_skips_registry_annotated_satisfied_version() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let inventory = "cargo-each v0.9.0 (registry `sparse+https://packagefeedproxy.microsoft.io/cargo/index/`):\n    cargo-each\n";
    let output = run_just_with_inventory(
        generated.temp.path(),
        inventory,
        &["--dry-run", "anvil-install-tool", "cargo-each", "0.9.0", "install"],
    );
    let output_text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(output.status.success(), "{output_text}");
    assert!(output_text.contains("# cargo-each 0.9.0 satisfies >= 0.9.0"));
    assert!(!output_text.contains("cargo install"));
}

#[test]
fn cargo_binstall_found_accepts_registry_annotated_inventory() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let inventory = "cargo-binstall v1.26.2 (registry `sparse+https://packagefeedproxy.microsoft.io/cargo/index/`):\n    cargo-binstall\n";
    let output = Command::new("just")
        .args([
            "--justfile",
            "Justfile",
            "--color",
            "never",
            "--set",
            "installed_cargo_tools",
            inventory,
            "--evaluate",
            "cargo_binstall_found",
        ])
        .env_remove("ANVIL_CARGO_BINSTALL")
        .current_dir(generated.temp.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "true");
}

#[test]
#[serial]
fn binstall_without_source_replacement_uses_no_registry_flags() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "");
}

#[test]
#[serial]
fn binstall_uses_home_named_registry_for_source_replacement() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [registries.corp]\nindex = \"sparse+https://packages.example/index/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--registry corp ");
}

#[test]
#[serial]
fn binstall_uses_home_source_url_when_named_registry_is_unavailable() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = 'corp'\n\n\
         [source.corp]\nregistry = 'sparse+https://packages.example/index/'\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--index sparse+https://packages.example/index/ ");
}

#[test]
#[serial]
fn binstall_respects_repo_and_legacy_home_config_precedence() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = \"ignored-toml\"\n",
    );
    write(
        &cargo_home.path().join("config"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [source.corp]\nregistry = \"sparse+https://legacy.example/index/\"\n",
    );
    write(
        &generated.temp.path().join(".cargo/config.toml"),
        "[source.corp]\nregistry = \"sparse+https://repo.example/index/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--index sparse+https://repo.example/index/ ");
}

#[test]
#[serial]
fn binstall_merges_nested_workspace_repository_configuration() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated_nested();
    let cargo_home = TempDir::new().unwrap();
    write(
        &generated.temp.path().join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"root-mirror\"\n\n\
         [source.root-mirror]\nregistry = \"sparse+https://root.example/index/\"\n\n\
         [source.nested-mirror]\nregistry = \"sparse+https://nested.example/index/\"\n",
    );
    write(
        &generated.temp.path().join("sources/Rust/.cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"nested-mirror\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--index sparse+https://nested.example/index/ ");
}

#[test]
#[serial]
fn binstall_does_not_redirect_legacy_url_to_binstall_home_toml_registry() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [source.corp]\nregistry = \"sparse+https://legacy.example/index/\"\n",
    );
    write(
        &cargo_home.path().join("config.toml"),
        "[registries.corp]\nindex = \"sparse+https://home-toml.example/index/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--index sparse+https://legacy.example/index/ ");
}

#[test]
#[serial]
fn binstall_reuses_named_registry_when_repo_and_home_urls_match() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [registries.corp]\nindex = \"sparse+https://packages.example/index/\"\n",
    );
    write(
        &generated.temp.path().join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [source.corp]\nregistry = \"sparse+https://packages.example/index/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--registry corp ");
}

#[test]
#[serial]
fn binstall_ignores_quotes_in_trailing_comments() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = \"mirror\" # replace-with = \"corp\"\n\n\
         [registries.mirror]\nindex = \"sparse+https://packages.example/index/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--registry mirror ");
}

#[test]
#[serial]
fn binstall_honors_inline_table_source_redirection() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source]\n\
         crates-io = { replace-with = \"corp\" } # replace-with = \"other\"\n\
         corp = { registry = \"sparse+https://example.invalid/index/\" }\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--index sparse+https://example.invalid/index/ ");
}

#[test]
#[serial]
fn binstall_uses_index_when_registry_urls_differ_by_case() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [registries.corp]\nindex = \"sparse+https://packages.example/feed/\"\n",
    );
    write(
        &generated.temp.path().join(".cargo/config.toml"),
        "[source.corp]\nregistry = \"sparse+https://packages.example/Feed/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--index sparse+https://packages.example/Feed/ ");
}

#[test]
#[serial]
fn binstall_supports_dotted_quoted_source_names() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &generated.temp.path().join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"my.mirror\"\n\n\
         [source.\"my.mirror\"]\nregistry = \"sparse+https://config.example/index/\"\n",
    );
    let config_output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);
    assert_binstall_arguments(&config_output, "--index sparse+https://config.example/index/ ");

    std::fs::remove_file(generated.temp.path().join(".cargo/config.toml")).unwrap();
    let environment = [
        ("CARGO_SOURCE_CRATES_IO_REPLACE_WITH", OsString::from("my.mirror")),
        (
            "CARGO_SOURCE_MY_MIRROR_REGISTRY",
            OsString::from("sparse+https://environment.example/index/"),
        ),
    ];
    let environment_output = run_binstall(generated.temp.path(), cargo_home.path(), &environment);
    assert_binstall_arguments(&environment_output, "--index sparse+https://environment.example/index/ ");
}

#[test]
#[serial]
fn binstall_supports_dotted_keys_spaced_headers_and_distinct_quotes() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &generated.temp.path().join(".cargo/config.toml"),
        "source.crates-io.replace-with = 'corp'\n\
         source.corp.registry = \"sparse+https://packages.example/o'hara/index/\"\n",
    );
    let dotted_output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);
    assert_binstall_arguments(&dotted_output, "--index sparse+https://packages.example/o'hara/index/ ");

    std::fs::remove_file(generated.temp.path().join(".cargo/config.toml")).unwrap();
    write(
        &generated.temp.path().join(".cargo/config.toml"),
        "[ source . crates-io ]\nreplace-with = 'corp'\n\n\
         [ source . corp ]\nregistry = 'sparse+https://packages.example/index/'\n",
    );
    let spaced_header_output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);
    assert_binstall_arguments(&spaced_header_output, "--index sparse+https://packages.example/index/ ");
}

#[test]
#[serial]
fn binstall_resolves_registry_replacement_from_environment() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    let source_environment = [
        ("CARGO_SOURCE_CRATES_IO_REPLACE_WITH", OsString::from("corp-mirror")),
        (
            "CARGO_SOURCE_CORP_MIRROR_REGISTRY",
            OsString::from("sparse+https://source-env.example/index/"),
        ),
        (
            "CARGO_REGISTRIES_CORP_MIRROR_INDEX",
            OsString::from("sparse+https://registry-env.example/index/"),
        ),
    ];
    let source_output = run_binstall(generated.temp.path(), cargo_home.path(), &source_environment);
    assert_binstall_arguments(&source_output, "--index sparse+https://source-env.example/index/ ");

    let registry_environment = [
        ("CARGO_SOURCE_CRATES_IO_REPLACE_WITH", OsString::from("corp-mirror")),
        (
            "CARGO_REGISTRIES_CORP_MIRROR_INDEX",
            OsString::from("sparse+https://registry-env.example/index/"),
        ),
    ];
    let registry_output = run_binstall(generated.temp.path(), cargo_home.path(), &registry_environment);
    assert_binstall_arguments(&registry_output, "--registry corp-mirror ");
}

#[test]
#[serial]
fn binstall_ignores_vendored_source_replacement() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored\"\n\n\
         [source.vendored]\ndirectory = \"vendor\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "");
}

#[test]
#[serial]
fn binstall_ignores_named_registry_when_replacement_source_is_non_remote() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [source.corp]\ndirectory = \"vendor\"\n\n\
         [registries.corp]\nindex = \"sparse+https://packages.example/index/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);
    let arguments = binstall_arguments(&output);

    assert!(!arguments.contains("--registry"));
    assert!(!arguments.contains("--index"));
    assert_binstall_arguments(&output, "");
}

#[test]
#[serial]
fn binstall_ignores_registry_from_config_toml_when_legacy_config_selects_vendor() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [source.corp]\ndirectory = \"vendor\"\n",
    );
    write(
        &cargo_home.path().join("config.toml"),
        "[registries.corp]\nindex = \"sparse+https://ignored.example/index/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "");
}

#[test]
#[serial]
fn binstall_reads_registry_from_home_toml_with_legacy_source_config() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [source.corp]\nregistry = \"sparse+https://example.invalid/index/\"\n",
    );
    write(
        &cargo_home.path().join("config.toml"),
        "[registries.corp]\nindex = \"sparse+https://example.invalid/index/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--registry corp ");
}

#[test]
#[serial]
fn binstall_uses_legacy_registry_url_when_home_toml_replaces_named_registry() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [registries.corp]\nindex = \"sparse+https://legacy.example/index/\"\n",
    );
    write(
        &cargo_home.path().join("config.toml"),
        "[registries.corp]\nreplace-with = \"different\"\n\n\
         [registries.different]\nindex = \"sparse+https://different.example/index/\"\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--index sparse+https://legacy.example/index/ ");
}

#[test]
#[serial]
fn binstall_defers_to_cargo_registry_default() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = \"corp\"\n\n\
         [registries.corp]\nindex = \"sparse+https://packages.example/index/\"\n",
    );
    let environment = [("CARGO_REGISTRY_DEFAULT", OsString::from("corp"))];
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &environment);

    assert_binstall_arguments(&output, "");
}

#[test]
#[serial]
fn binstall_defers_to_home_toml_registry_default() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[registry]\ndefault = 'private'\n\n\
         [source.crates-io]\nreplace-with = 'corp'\n\n\
         [registries.corp]\nindex = 'sparse+https://packages.example/index/'\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "");
}

#[test]
#[serial]
fn binstall_follows_source_replacement_chains_and_stops_cycles() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    let config_path = cargo_home.path().join("config.toml");
    write(
        &config_path,
        "[source.crates-io]\nreplace-with = 'upstream'\n\n\
         [source.upstream]\nreplace-with = 'corp'\n\n\
         [source.corp]\nregistry = 'sparse+https://corp.example/index/'\n",
    );
    let chained_output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);
    assert_binstall_arguments(&chained_output, "--index sparse+https://corp.example/index/ ");

    write(
        &config_path,
        "[source.crates-io]\nreplace-with = 'a'\n\n\
         [source.a]\nreplace-with = 'b'\n\
         registry = 'sparse+https://cycle.example/index/'\n\n\
         [source.b]\nreplace-with = 'a'\n",
    );
    let cyclic_output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);
    assert_binstall_arguments(&cyclic_output, "");
}

#[test]
#[serial]
fn binstall_prefers_home_source_registry_over_repo_registry_index() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = 'corp'\n\n\
         [source.corp]\nregistry = 'sparse+https://home.example/index/'\n",
    );
    write(
        &generated.temp.path().join(".cargo/config.toml"),
        "[registries.corp]\nindex = 'sparse+https://repo.example/index/'\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--index sparse+https://home.example/index/ ");
}

#[test]
#[serial]
fn binstall_uses_explicit_source_url_when_home_registry_replaces_itself() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(
        &cargo_home.path().join("config.toml"),
        "[source.crates-io]\nreplace-with = 'corp'\n\n\
         [registries.corp]\nindex = 'sparse+https://home.example/index/'\n\
         replace-with = 'other'\n",
    );
    write(
        &generated.temp.path().join(".cargo/config.toml"),
        "[source.corp]\nregistry = 'sparse+https://home.example/index/'\n",
    );
    let output = run_binstall(generated.temp.path(), cargo_home.path(), &[]);

    assert_binstall_arguments(&output, "--index sparse+https://home.example/index/ ");
}

#[test]
fn install_mode_does_not_read_cargo_configuration() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let output = Command::new("just")
        .args([
            "--justfile",
            "Justfile",
            "--color",
            "never",
            "--set",
            "installed_cargo_tools",
            "",
            "--dry-run",
            "anvil-install-tool",
            "review",
            "0.1.0",
            "install",
        ])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let output_text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output_text.contains("cargo install --locked --version =0.1.0 review"));
    assert!(!output_text.contains("_install-tool-binstall"));
    assert!(!output_text.contains("Read-CargoConfig"));
}

#[test]
fn released_domain_tool_versions_are_pinned() {
    let generated = generated();
    let recipes = &generated.setup;
    for pin in [
        "cargo_aprz_version := \"1.2.2\"",
        "cargo_coverage_gate_version := \"0.7.6\"",
        "cargo_delta_version := \"0.5.1\"",
        "cargo_each_version := \"0.9.0\"",
        "cargo_gamma_version := \"0.9.3\"",
        "cargo_unused_deps_version := \"0.3.4\"",
    ] {
        assert!(recipes.contains(pin), "missing released tool pin: {pin}");
    }
}

#[test]
fn msrv_recipes_use_only_the_declared_root_version() {
    let generated = generated();
    assert!(generated.checks.contains("cargo '+{workspace-rust-version}' test"));
    assert!(
        generated
            .setup
            .contains("rustup toolchain install \" + quote(workspace_rust_version) + \" --profile minimal")
    );
    assert!(
        generated
            .setup
            .contains("rustup run \" + quote(workspace_rust_version) + \" rustc --version")
    );
    assert!(generated.setup.contains(
        "anvil-msrv-test-setup installer=\"install\": (anvil-tool-cargo-each-install installer)\n    \
         {{ if os() == \"windows\" { \"& \" } else { \"\" } }}{{ if os() == \"windows\" { \"'\" + replace(just_executable(), \"'\", \"''\") + \"'\" } else { quote(just_executable()) } }} --justfile {{ if os() == \"windows\" { \"'\" + replace(justfile(), \"'\", \"''\") + \"'\" } else { quote(justfile()) } }} _anvil-msrv-test-setup"
    ));
    assert!(generated.setup.contains(
        "anvil-msrv-test-validate-prereqs: anvil-tool-cargo-each-validate-prereqs\n    \
         {{ if os() == \"windows\" { \"& \" } else { \"\" } }}{{ if os() == \"windows\" { \"'\" + replace(just_executable(), \"'\", \"''\") + \"'\" } else { quote(just_executable()) } }} --justfile {{ if os() == \"windows\" { \"'\" + replace(justfile(), \"'\", \"''\") + \"'\" } else { quote(justfile()) } }} _anvil-msrv-test-validate-prereqs"
    ));
    assert!(!generated.setup.contains("cargo each {{ anvil_msrv_workspace_selection }}"));
    assert!(
        generated
            .helpers
            .contains("anvil_msrv_selection := if workspace_rust_version == \"\"")
    );
    assert!(!generated.all_recipes().contains("ANVIL_MSRV_TOOLCHAIN"));
}

#[test]
fn miri_setup_includes_the_cargo_each_driver() {
    let setup = generated().setup;
    assert!(setup.contains(
        "anvil-miri-setup installer=\"install\": anvil-component-nightly-miri-install \
         anvil-component-nightly-rust-src-install (anvil-tool-cargo-each-install installer)"
    ));
    assert!(setup.contains(
        "anvil-miri-validate-prereqs: anvil-component-nightly-miri-validate-prereqs \
         anvil-component-nightly-rust-src-validate-prereqs \
         anvil-tool-cargo-each-validate-prereqs"
    ));
}

#[test]
fn impact_setup_uses_the_public_tool_recipes() {
    let setup = generated().setup;
    assert!(setup.contains(
        "anvil-impact-setup installer=\"install\": \\\n    \
         (anvil-tool-cargo-each-install installer) \\\n    \
         (anvil-tool-cargo-delta-install installer)"
    ));
    assert!(setup.contains(
        "anvil-impact-validate-prereqs: anvil-tool-cargo-each-validate-prereqs \
         anvil-tool-cargo-delta-validate-prereqs"
    ));
}

#[test]
fn mutation_diff_setup_includes_the_impact_driver() {
    let setup = generated().setup;
    assert!(setup.contains(
        "anvil-mutants-diff-setup installer=\"install\": (anvil-tool-cargo-gamma-install installer) \
         (anvil-tool-cargo-each-install installer)"
    ));
    assert!(setup.contains(
        "anvil-mutants-diff-validate-prereqs: anvil-tool-cargo-gamma-validate-prereqs \
         anvil-tool-cargo-each-validate-prereqs"
    ));
}

#[test]
fn impact_delegates_snapshot_management_to_delta_without_a_shell_script() {
    let check = include_str!("../templates/justfiles/anvil/checks/impact.just");
    let helper = include_str!("../templates/justfiles/anvil/helpers/impact.just");
    for tier in ["modified", "affected", "required"] {
        assert!(check.contains(&format!(
            "impact --base-ref {{{{ quote(anvil_base_ref) }}}} --{tier} --format packages --output {{{{ quote(anvil_impact_input_dir + \"/{tier}.packages\") }}}}"
        )));
        assert!(check.contains(&format!("(_anvil-impact-consume-file \"{tier}\")")));
    }
    assert!(check.contains(r#"[env("RUSTUP_TOOLCHAIN", anvil_impact_toolchain)]"#));
    assert!(check.contains(r#"[env("GIT_LFS_SKIP_SMUDGE", "1")]"#));
    assert!(helper.contains(r#"shell("rustc " + anvil_stable_toolchain_arg + " --print sysroot")"#));
    assert!(helper.contains("cloud impact computation requires a clean working tree"));
    assert!(helper.contains(r#"anvil_target_directory / "anvil/impact-invocations" / ANVIL_IMPACT_INVOCATION_ID"#));
    assert!(helper.contains(r#"if read(file) == """#));
    assert!(helper.contains("download a complete impact artifact or correct ANVIL_IMPACT_INPUT_DIR"));
    for recipes in [check, helper] {
        assert!(!recipes.contains("[script("));
        assert!(!recipes.contains("_anvil-impact-snapshot"));
    }
}

#[test]
fn shell_scripts_are_limited_to_domain_exceptions() {
    let recipes = generated().all_recipes();
    let recipe_names = recipes
        .lines()
        .filter_map(|line| {
            let head = line.split_once(':')?.0.split_whitespace().next()?;
            (head.starts_with("anvil-") || head.starts_with("_anvil-")).then_some(head)
        })
        .collect::<BTreeSet<_>>();
    for portable in [
        "anvil-impact",
        "anvil-clippy",
        "anvil-fmt",
        "anvil-llvm-cov",
        "anvil-external-types",
        "anvil-loom",
    ] {
        assert!(recipe_names.contains(portable));
    }
    for retired in ["_anvil-impact-format", "_anvil-resolve-stable", "_anvil-stable-toolchain-args"] {
        assert!(!recipes.contains(retired), "retired helper survived: {retired}");
    }
}

#[test]
fn miri_profiles_set_their_distinct_environment() {
    let checks = generated().all_recipes();
    for (miri_flags, rust_flags) in [
        ("-Zmiri-tree-borrows ", "--cfg miri_tree_borrows "),
        ("-Zmiri-strict-provenance ", "--cfg miri_strict_provenance "),
        ("-Zmiri-many-seeds=", "--cfg miri_race_coverage "),
    ] {
        assert!(checks.contains(miri_flags), "{checks}");
        assert!(checks.contains(rust_flags), "{checks}");
    }
    for inherited in [r#"env("MIRIFLAGS", "")"#, r#"env("RUSTFLAGS", "")"#] {
        assert!(checks.contains(inherited), "{checks}");
    }
    let miri_run = checks.lines().find(|line| line.starts_with("_anvil-miri-test-run ")).unwrap();
    assert!(miri_run.contains("$MIRIFLAGS=(trim("), "{miri_run}");
    let rustflags = checks.lines().find(|line| line.starts_with("_anvil-miri-test-rustflags ")).unwrap();
    assert!(rustflags.contains("$RUSTFLAGS=(trim("), "{rustflags}");
    let encoded = checks.lines().find(|line| line.starts_with("_anvil-miri-test-encoded ")).unwrap();
    assert!(encoded.contains("$CARGO_ENCODED_RUSTFLAGS=("), "{encoded}");
    for variable in ["MIRIFLAGS", "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
        assert!(!checks.contains(&format!("env.{variable}.")), "{checks}");
    }
    assert!(checks.contains("anvil_miri_race_seed_window"), "{checks}");
    assert!(
        checks.contains("reason=compiler-artifact and profile.test=true and executable"),
        "{checks}"
    );
    assert!(checks.contains("--json-work-dir-parent manifest_path"), "{checks}");
    assert!(checks.contains(r#"[env("__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT", anvil_miri_build_dir_layout_opt_out)]"#));
    assert!(!checks.contains(r#"anvil_cargo_env_config("__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT""#));
    assert!(!checks.contains("ForEach-Object -Parallel"), "{checks}");
    assert!(!checks.contains("[script(\"pwsh\", \"-NoProfile\")]\n_anvil-miri-test"), "{checks}");
}

#[test]
fn container_context_and_setup_use_all_generated_recipe_files() {
    let generated = generated();
    let root = generated.temp.path();
    let ignore = std::fs::read_to_string(root.join(".anvil/container/Dockerfile.dockerignore")).unwrap();
    let dockerfile = std::fs::read_to_string(root.join(".anvil/container/Dockerfile")).unwrap();
    for path in [
        "anvil.just",
        "checks.just",
        "groups.just",
        "helpers.just",
        "setup.just",
        "container.just",
    ] {
        assert!(ignore.contains(&format!("!.anvil/{path}")));
        assert!(generated.container.contains(&format!("'.anvil/{path}'")));
    }
    assert!(generated.container.contains(r#"anvil_container_workdir := "/workspace/repo""#));
    assert!(dockerfile.contains("CARGO_INSTALL_ROOT=/usr/local/cargo"));
    assert!(dockerfile.contains("RUN mkdir -p /workspace/repo && chmod 1777 /workspace"));
    assert!(dockerfile.contains("WORKDIR /workspace/repo"));
}

#[test]
#[serial]
fn cargo_config_prefers_legacy_spelling_over_toml() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(&cargo_home.path().join("config.toml"), "[net]\noffline = true\n");
    write(&cargo_home.path().join("config"), "[net]\noffline = false\n");

    let output = run_recipe(
        generated.temp.path(),
        "_anvil-cargo-config",
        &[("CARGO_HOME", cargo_home.path().to_path_buf())],
    );

    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        cargo_home.path().join("config").display().to_string()
    );
}

#[test]
#[serial]
fn cargo_config_uses_toml_when_legacy_spelling_is_absent() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();
    write(&cargo_home.path().join("config.toml"), "[net]\noffline = true\n");

    let output = run_recipe(
        generated.temp.path(),
        "_anvil-cargo-config",
        &[("CARGO_HOME", cargo_home.path().to_path_buf())],
    );

    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        cargo_home.path().join("config.toml").display().to_string()
    );
}

#[test]
#[serial]
fn cargo_config_resolves_relative_cargo_home_to_an_absolute_path() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = generated.temp.path().join("cargo-home");
    let config = cargo_home.join("config");
    write(&config, "[net]\noffline = true\n");

    let output = run_recipe(
        generated.temp.path(),
        "_anvil-cargo-config",
        &[("CARGO_HOME", PathBuf::from("cargo-home"))],
    );

    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let actual = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    assert!(actual.is_absolute());
    assert_eq!(std::fs::canonicalize(&actual).unwrap(), std::fs::canonicalize(&config).unwrap());
}

#[test]
#[serial]
fn cargo_config_outputs_nothing_when_absent() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let cargo_home = TempDir::new().unwrap();

    let output = run_recipe(
        generated.temp.path(),
        "_anvil-cargo-config",
        &[("CARGO_HOME", cargo_home.path().to_path_buf())],
    );

    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, [] as [u8; 0]);
}

#[test]
#[serial]
fn build_secret_stages_cargo_config_paths_containing_commas() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let git_init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_init.status.success());
    let git_add = Command::new("git")
        .args(["add", ".anvil"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_add.status.success());

    let cargo_home = generated.temp.path().join("cargo, home");
    write(&cargo_home.join("config"), "[net]\noffline = true\n");
    let tools = TempDir::new().unwrap();
    let engine = write_recording_engine(tools.path());
    let engine_log = generated.temp.path().join("engine-arguments.txt");
    let path = std::env::join_paths(
        std::iter::once(engine.parent().unwrap().to_path_buf())
            .chain(native_tool_directory())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = Command::new("just")
        .args(["--justfile", "Justfile", "--color", "never", "_anvil-container-image"])
        .current_dir(generated.temp.path())
        .env("PATH", path)
        .env("ANVIL_TEST_ENGINE_LOG", &engine_log)
        .env("ANVIL_CONTAINER_ENGINE", "docker")
        .env("ANVIL_CONTAINER_NO_CACHE", "1")
        .env("CARGO_HOME", &cargo_home)
        .env("RUSTUP_TOOLCHAIN", "1.99.1")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let arguments = std::fs::read_to_string(&engine_log).unwrap();
    let staged = arguments
        .lines()
        .find_map(|argument| argument.strip_prefix("id=anvil_cargo_config,src="))
        .map_or_else(|| panic!("missing staged Cargo config secret path: {arguments}"), PathBuf::from);
    assert!(!staged.to_string_lossy().contains(','));
    assert!(
        staged.file_name().unwrap().to_string_lossy().starts_with("anvil-cargo-config-"),
        "{staged:?}"
    );
    assert!(!staged.exists(), "the staged Cargo config must be removed: {staged:?}");
}

#[test]
#[serial]
fn build_secrets_reject_reserved_host_cargo_config_id() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let git_init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_init.status.success());
    let git_add = Command::new("git")
        .args(["add", ".anvil"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_add.status.success());
    let tools = TempDir::new().unwrap();
    let engine = write_failing_engine(tools.path());
    let cargo_home = TempDir::new().unwrap();
    write(
        &generated.temp.path().join(".anvil/container/hooks.ps1"),
        "function Anvil-BuildSecrets {\n    @{ Secrets = @{ anvil_cargo_config = 'reserved' } }\n}\n",
    );
    let path = std::env::join_paths(
        std::iter::once(engine.parent().unwrap().to_path_buf())
            .chain(native_tool_directory())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = Command::new("just");
    command
        .args(["--justfile", "Justfile", "--color", "never", "_anvil-container-image"])
        .current_dir(generated.temp.path())
        .env("PATH", path)
        .env("NO_COLOR", "1")
        .env("ANVIL_CONTAINER_ENGINE", "docker")
        .env("ANVIL_CONTAINER_NO_CACHE", "1")
        .env("RUSTUP_TOOLCHAIN", "1.99.1")
        .env("CARGO_HOME", cargo_home.path());
    let output = command.output().unwrap();

    assert!(!output.status.success());
    let stderr = strip_ansi_csi_sequences(&String::from_utf8_lossy(&output.stderr));
    let stderr = stderr
        .lines()
        .map(|line| line.trim().strip_prefix('|').unwrap_or(line).trim())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        stderr.contains("anvil-container: build secret id 'anvil_cargo_config' is reserved for host Cargo configuration"),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[serial]
fn nested_workspace_container_passes_container_workspace_directory() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated_nested();
    let tools = TempDir::new().unwrap();
    let engine = write_container_run_engine(tools.path());
    let engine_log = generated.temp.path().join("container-run-arguments.txt");
    let path = std::env::join_paths(
        std::iter::once(engine.parent().unwrap().to_path_buf())
            .chain(native_tool_directory())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = Command::new("just")
        .args([
            "--justfile",
            "Justfile",
            "--color",
            "never",
            "anvil-container",
            "just",
            "anvil-fmt",
            "--fix",
        ])
        .current_dir(generated.temp.path())
        .env("PATH", path)
        .env("ANVIL_TEST_ENGINE_LOG", &engine_log)
        .env("ANVIL_CONTAINER_ENGINE", "docker")
        .env("ANVIL_CONTAINER_NO_CACHE", "1")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let arguments = std::fs::read_to_string(&engine_log).unwrap();
    let arguments = arguments.lines().collect::<Vec<_>>();
    let invocation = ["--", "/workspace/repo/sources/Rust", "just", "anvil-fmt", "--fix"];
    assert!(
        arguments.windows(invocation.len()).any(|window| window == invocation),
        "container run did not forward the nested workspace and target command:\n{}",
        arguments.join("\n")
    );
    let image_environment = ["-e", "ANVIL_CONTAINER_IMAGE_ID=sha256:fixture"];
    assert!(
        arguments.windows(image_environment.len()).any(|window| window == image_environment),
        "container run did not forward the immutable image identity:\n{}",
        arguments.join("\n")
    );
    let wrapper = arguments
        .iter()
        .find(|argument| {
            argument.contains("workspace-tools.ps1 ensure")
                && argument.contains("--workspace-dir \"$ws\"")
                && argument.contains("exec \"$@\"")
        })
        .unwrap_or_else(|| panic!("missing workspace tool wrapper:\n{}", arguments.join("\n")));
    assert!(
        wrapper.contains("--repo-root /workspace/repo"),
        "workspace tool wrapper lost the repository root: {wrapper}"
    );
}

#[test]
#[serial]
fn container_tag_ignores_workspace_tool_versions_but_tracks_tools() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let git_init = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_init.status.success());
    let git_add = Command::new("git")
        .args(["add", ".anvil"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_add.status.success());
    let tag = |inventory: &str| {
        let output = Command::new("just")
            .args(["--justfile", "Justfile", "--color", "never", "anvil-container-tag"])
            .current_dir(generated.temp.path())
            .env("ANVIL_WORKSPACE_TOOLS_INVENTORY", inventory)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };

    let alpha = "pkg|cargo-alpha|1.0.0|\nbin|cargo-alpha-cli|cargo-alpha|1.0.0|";
    let updated_alpha = "pkg|cargo-alpha|9.0.0|\nbin|cargo-alpha-cli|cargo-alpha|9.0.0|";
    let alpha_and_beta = concat!(
        "pkg|cargo-alpha|1.0.0|\n",
        "bin|cargo-alpha-cli|cargo-alpha|1.0.0|\n",
        "pkg|cargo-beta|1.0.0|\n",
        "bin|cargo-beta-cli|cargo-beta|1.0.0|"
    );

    assert_eq!(tag(alpha), tag(updated_alpha));
    assert_ne!(tag(alpha), tag(alpha_and_beta));
    assert_ne!(tag(alpha_and_beta), tag(alpha));
}

#[test]
#[serial]
fn container_tag_inventory_does_not_require_host_cargo() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    write(
        &generated.temp.path().join("crate/Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         rust-version = \"1.95\"\n\
         [[bin]]\nname = \"fixture-tool\"\npath = \"src/main.rs\"\n",
    );
    write(&generated.temp.path().join("crate/src/main.rs"), "fn main() {}\n");
    let git_init = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_init.status.success());
    let git_add = Command::new("git")
        .args(["add", ".anvil"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_add.status.success());
    let tag = |path: Option<&std::ffi::OsStr>, marker: Option<&Path>| {
        let mut command = Command::new("just");
        command
            .args(["--justfile", "Justfile", "--color", "never", "anvil-container-tag"])
            .current_dir(generated.temp.path());
        if let Some(path) = path {
            command.env("PATH", path);
        }
        if let Some(marker) = marker {
            command.env("ANVIL_TEST_CARGO_MARKER", marker);
        }
        command.output().unwrap()
    };
    let native = tag(None, None);
    assert!(native.status.success(), "{}", String::from_utf8_lossy(&native.stderr));

    let tools = TempDir::new().unwrap();
    let cargo = write_failing_cargo(tools.path());
    let marker = generated.temp.path().join("cargo-invoked.txt");
    let path = std::env::join_paths(
        std::iter::once(cargo.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let without_cargo = tag(Some(&path), Some(&marker));
    assert!(
        without_cargo.status.success(),
        "{}{}",
        String::from_utf8_lossy(&without_cargo.stdout),
        String::from_utf8_lossy(&without_cargo.stderr)
    );
    assert_eq!(native.stdout, without_cargo.stdout);
    assert!(!marker.exists(), "inventory must not invoke host Cargo");
}

#[test]
#[serial]
fn container_build_forwards_workspace_tool_inventory() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    write(
        &generated.temp.path().join("crate/Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         rust-version = \"1.95\"\n\
         [[bin]]\nname = \"fixture-tool\"\npath = \"src/main.rs\"\n",
    );
    write(&generated.temp.path().join("crate/src/main.rs"), "fn main() {}\n");
    let git_init = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_init.status.success());
    let git_add = Command::new("git")
        .args(["add", ".anvil"])
        .current_dir(generated.temp.path())
        .output()
        .unwrap();
    assert!(git_add.status.success());
    let tools = TempDir::new().unwrap();
    let engine = write_recording_engine(tools.path());
    let engine_log = generated.temp.path().join("container-build-arguments.txt");
    let path = std::env::join_paths(
        std::iter::once(engine.parent().unwrap().to_path_buf())
            .chain(native_tool_directory())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = Command::new("just")
        .args(["--justfile", "Justfile", "--color", "never", "_anvil-container-image"])
        .current_dir(generated.temp.path())
        .env("PATH", path)
        .env("ANVIL_TEST_ENGINE_LOG", &engine_log)
        .env("ANVIL_CONTAINER_ENGINE", "docker")
        .env("ANVIL_CONTAINER_NO_RESOLVE", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let arguments = std::fs::read_to_string(&engine_log).unwrap().replace("\r\n", "\n");
    let expected = concat!("ANVIL_WORKSPACE_TOOLS_INVENTORY=", "pkg|fixture|\n", "bin|fixture-tool|fixture|");
    assert!(
        arguments.contains(expected),
        "missing workspace inventory build argument:\n{arguments}"
    );
}

#[test]
fn generated_root_imports_only_the_hub() {
    let generated = generated();
    let root = std::fs::read_to_string(generated.temp.path().join("Justfile")).unwrap();
    assert!(root.contains("import '.anvil/anvil.just'"));
    assert!(!root.contains("set unstable"));
    assert!(!root.contains("checks.just"));
    assert!(!root.contains("setup.just"));
    assert!(!root.contains("container.just"));
}
