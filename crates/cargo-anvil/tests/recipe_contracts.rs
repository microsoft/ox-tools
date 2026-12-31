// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(not(miri))]
#![expect(clippy::unwrap_used, reason = "panic-on-failure idioms are appropriate in integration tests")]

//! End-to-end contracts for the generated recipe surface.

use std::collections::BTreeSet;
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
        .current_dir(root);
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
        .env_remove("ANVIL_CARGO_BINSTALL")
        .current_dir(root)
        .output()
        .unwrap()
}

fn command_output(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Runs binstall installation with executable stand-ins and returns installer invocations.
fn run_binstall_install(root: &Path, binstall_succeeds: bool) -> (Output, String, String) {
    let tools = TempDir::new().unwrap();
    // The typographic apostrophe catches accidental interpolation into
    // PowerShell source, where the character can delimit a string.
    let tools_dir = tools.path().join("binstall’s tools");
    std::fs::create_dir(&tools_dir).unwrap();
    let binstall_log = tools_dir.join("binstall-install.log");
    let cargo_log = tools_dir.join("cargo-install.log");

    #[cfg(windows)]
    let (binstall, cargo) = {
        let binstall = tools_dir.join("cargo-binstall-test.ps1");
        let failure = if binstall_succeeds {
            String::new()
        } else {
            "exit 1\r\n".to_owned()
        };
        write(
            &binstall,
            &format!("Add-Content -LiteralPath $env:ANVIL_TEST_BINSTALL_LOG -Value ($args -join ' ')\r\n{failure}"),
        );

        let cargo = tools_dir.join("cargo.ps1");
        write(
            &cargo,
            "if ($args[0] -eq 'install') { Add-Content -LiteralPath $env:ANVIL_TEST_CARGO_LOG -Value ($args -join ' ') }\r\n",
        );
        (binstall, cargo)
    };

    #[cfg(not(windows))]
    let (binstall, cargo) = {
        use std::os::unix::fs::PermissionsExt;

        let binstall = tools_dir.join("cargo-binstall-test");
        let exit_code = i32::from(!binstall_succeeds);
        write(
            &binstall,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$ANVIL_TEST_BINSTALL_LOG\"\nexit {exit_code}\n"),
        );
        std::fs::set_permissions(&binstall, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cargo = tools_dir.join("cargo");
        write(
            &cargo,
            "#!/bin/sh\nif [ \"$1\" = install ]; then printf '%s\\n' \"$*\" >> \"$ANVIL_TEST_CARGO_LOG\"; fi\nexit 0\n",
        );
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        (binstall, cargo)
    };

    let path = std::env::join_paths(
        std::iter::once(cargo.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = Command::new("just")
        .args([
            "--justfile",
            "Justfile",
            "--color",
            "never",
            "--set",
            "installed_cargo_tools",
            "",
            "_install-tool",
            "anvil-fallback-contract",
            "9.8.7",
            "binstall",
        ])
        .current_dir(root)
        .env("ANVIL_CARGO_BINSTALL", binstall)
        .env("ANVIL_TEST_BINSTALL_LOG", &binstall_log)
        .env("ANVIL_TEST_CARGO_LOG", &cargo_log)
        .env("PATH", path)
        .output()
        .unwrap();
    let binstall_invocations = std::fs::read_to_string(binstall_log).unwrap_or_default();
    let cargo_invocations = std::fs::read_to_string(cargo_log).unwrap_or_default();
    (output, binstall_invocations, cargo_invocations)
}

/// Reports whether the external interpreters needed by recipe contract tests exist.
fn recipe_tools_available() -> bool {
    ["git", "just", "pwsh"]
        .iter()
        .all(|tool| Command::new(tool).arg("--version").output().is_ok())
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
        let path = directory.join("docker.cmd");
        write(
            &directory.join("record-engine.ps1"),
            "$ErrorActionPreference = 'Stop'\r\n\
             $PSNativeCommandUseErrorActionPreference = $true\r\n\
             Set-Content -LiteralPath $env:ANVIL_TEST_ENGINE_LOG -Value @($args)\r\n",
        );
        write(
            &path,
            "@echo off\r\n\
             if \"%~1\"==\"--version\" exit /b 0\r\n\
             if not \"%~1\"==\"build\" exit /b 1\r\n\
             pwsh -NoProfile -File \"%~dp0record-engine.ps1\" %*\r\n\
             exit /b %ERRORLEVEL%\r\n",
        );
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
        "anvil-tool-cargo-spellotron-install installer=\"install\": (_install-tool \"cargo-spellotron\" cargo_spellotron_version installer)"
    ));
}
#[test]
fn setup_renders_lazy_inventory_and_minimum_version_commands() {
    let generated = generated();
    let recipes = &generated.setup;
    for contract in [
        "installed_cargo_tools := `cargo install --list`",
        "semver_matches(installed, \">=\" + minimum)",
        r#"source_command=("cargo install --locked --version \">=" + minimum + "\" " + name)"#,
        r#"binary_command=(cargo_binstall_command + " --no-confirm --locked --version \">=" + minimum + "\" " + name)"#,
        r#"binary_command + " || " + source_command"#,
        r#"anvil-tool-cargo-each-install installer="install": (_install-tool "cargo-each" cargo_each_version installer)"#,
    ] {
        assert!(recipes.contains(contract), "missing setup contract: {contract}");
    }
    assert!(!recipes.contains("cargo install --locked --version ="));
    assert!(!recipes.contains("--no-confirm --locked --version ="));
    assert!(!recipes.contains("_install-tool-binstall"));
    assert!(!recipes.contains("Read-CargoConfig"));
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
#[serial]
fn check_tool_accepts_registry_annotated_inventory() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let inventory = "cargo-each v0.9.0 (registry `sparse+https://packagefeedproxy.microsoft.io/cargo/index/`):\r\n    cargo-each\r\n";
    let output = run_just_with_inventory(generated.temp.path(), inventory, &["_check-tool", "cargo-each", "0.9.0"]);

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
#[serial]
fn install_tool_emits_installer_command_when_minimum_is_satisfied() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let inventory = "cargo-each v0.9.0 (registry `sparse+https://packagefeedproxy.microsoft.io/cargo/index/`):\n    cargo-each\n";
    let cases: &[&[&str]] = &[
        &["--dry-run", "_install-tool", "cargo-each", "0.9.0", "install"],
        &["--dry-run", "_install-tool", "cargo-each", "0.9.0", "binstall"],
    ];
    for arguments in cases {
        let output = run_just_with_inventory(generated.temp.path(), inventory, arguments);
        let output_text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert!(output.status.success(), "{output_text}");
        assert!(
            output_text.contains(r#"cargo install --locked --version ">=0.9.0" cargo-each"#),
            "{output_text}"
        );
        assert!(!output_text.contains("# cargo-each 0.9.0 satisfies >= 0.9.0"));
        if arguments.contains(&"binstall") {
            assert!(
                output_text.contains(r#"cargo binstall --no-confirm --locked --version ">=0.9.0" cargo-each"#),
                "{output_text}"
            );
            assert!(output_text.contains(" || cargo install"), "{output_text}");
        }
    }
}

#[test]
#[serial]
fn install_tool_always_installs_missing_or_below_minimum_tools() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    for installer in ["install", "binstall"] {
        for inventory in [
            "",
            "cargo-each v0.8.0 (registry `sparse+https://packagefeedproxy.microsoft.io/cargo/index/`):\n    cargo-each\n",
        ] {
            let output = run_just_with_inventory(
                generated.temp.path(),
                inventory,
                &["--dry-run", "_install-tool", "cargo-each", "0.9.0", installer],
            );
            let output_text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );

            assert!(output.status.success(), "{installer}: {output_text}");
            assert!(
                output_text.contains(r#"cargo install --locked --version ">=0.9.0" cargo-each"#),
                "{installer}: {output_text}"
            );
            if installer == "binstall" {
                assert!(
                    output_text.contains(r#"cargo binstall --no-confirm --locked --version ">=0.9.0" cargo-each"#),
                    "{output_text}"
                );
            } else {
                assert!(!output_text.contains("cargo binstall"), "{output_text}");
                assert!(!output_text.contains("cargo install --locked cargo-binstall"), "{output_text}");
            }
            assert!(!output_text.contains("satisfies >= 0.9.0"), "{output_text}");
        }
    }
}

#[test]
#[serial]
fn anvil_impact_setup_installs_only_cargo_each_and_cargo_delta() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let output = run_just_with_inventory(generated.temp.path(), "", &["--dry-run", "anvil-impact-setup", "install"]);
    let output_text = command_output(&output);
    assert!(output.status.success(), "{output_text}");

    let mut installed_tools = output_text
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            trimmed
                .starts_with("cargo install --locked --version ")
                .then(|| trimmed.split_whitespace().last().unwrap())
        })
        .collect::<Vec<_>>();
    installed_tools.sort_unstable();
    assert_eq!(installed_tools, ["cargo-delta", "cargo-each"], "{output_text}");
}

#[test]
#[serial]
fn anvil_setup_deduplicates_binstall_bootstrap() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    for (name, inventory, expected) in [
        ("missing", "", 1),
        ("available", "cargo-binstall v1.26.2:\n    cargo-binstall\n", 0),
    ] {
        let output = run_just_with_inventory(generated.temp.path(), inventory, &["--dry-run", "anvil-setup", "binstall"]);
        let output_text = command_output(&output);

        assert!(output.status.success(), "{name}: {output_text}");
        assert_eq!(
            output_text.matches("cargo install --locked cargo-binstall").count(),
            expected,
            "{name}: {output_text}"
        );
    }
}

#[test]
#[serial]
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
fn binstall_failure_falls_back_to_cargo_install() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let (output, binstall_invocations, cargo_invocations) = run_binstall_install(generated.temp.path(), false);

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        binstall_invocations.trim(),
        "--no-confirm --locked --version >=9.8.7 anvil-fallback-contract"
    );
    assert_eq!(
        cargo_invocations.trim(),
        "install --locked --version >=9.8.7 anvil-fallback-contract"
    );
}

#[test]
#[serial]
fn binstall_success_does_not_invoke_cargo_install() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let (output, binstall_invocations, cargo_invocations) = run_binstall_install(generated.temp.path(), true);

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        binstall_invocations.trim(),
        "--no-confirm --locked --version >=9.8.7 anvil-fallback-contract"
    );
    assert!(cargo_invocations.is_empty(), "unexpected cargo invocations: {cargo_invocations}");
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
         {{ just_executable() }} --justfile {{ quote(justfile()) }} _anvil-msrv-test-setup"
    ));
    assert!(generated.setup.contains(
        "anvil-msrv-test-validate-prereqs: anvil-tool-cargo-each-validate-prereqs\n    \
         {{ just_executable() }} --justfile {{ quote(justfile()) }} _anvil-msrv-test-validate-prereqs"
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
fn container_path_preserves_punctuation_and_spaces() {
    if !recipe_tools_available() {
        return;
    }

    let generated = generated();
    let tools = TempDir::new().unwrap();
    let engine = write_recording_engine(tools.path());
    let path = std::env::join_paths(
        std::iter::once(engine.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let host_path = "/home/Dev’s 'tools'/.cargo";
    let output = Command::new("just")
        .args(["--justfile", "Justfile", "--color", "never", "_anvil-container-path", host_path])
        .current_dir(generated.temp.path())
        .env("PATH", path)
        .env("ANVIL_CONTAINER_ENGINE", "docker")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), host_path);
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
        std::iter::once(engine.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = Command::new("just")
        .args(["--justfile", "Justfile", "--color", "never", "_anvil-container-image"])
        .current_dir(generated.temp.path())
        .env("PATH", path)
        .env("ANVIL_TEST_ENGINE_LOG", &engine_log)
        .env("ANVIL_CONTAINER_ENGINE", "docker")
        .env("ANVIL_CONTAINER_NO_CACHE", "1")
        .env_remove("ANVIL_CONTAINER_NO_REBUILD")
        .env("CARGO_HOME", &cargo_home)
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
        std::iter::once(engine.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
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
        .env_remove("ANVIL_CONTAINER_NO_REBUILD")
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
fn generated_root_imports_only_the_hub() {
    let generated = generated();
    let root = std::fs::read_to_string(generated.temp.path().join("Justfile")).unwrap();
    assert!(root.contains("import '.anvil/anvil.just'"));
    assert!(!root.contains("set unstable"));
    assert!(!root.contains("checks.just"));
    assert!(!root.contains("setup.just"));
    assert!(!root.contains("container.just"));
}

#[cfg(unix)]
#[test]
fn github_compute_cargo_cache_key_decides_save_from_inventory() {
    use std::os::unix::fs::PermissionsExt;

    let action = cargo_anvil::artifacts::github::setup_action();
    let mut script = None;
    let mut in_step = false;
    let mut next_is_run = false;
    for event in saphyr_parser::Parser::new_from_str(action.body()) {
        if let saphyr_parser::Event::Scalar(value, ..) = event.unwrap().0 {
            if value == "cargo-cache-key" {
                in_step = true;
            } else if in_step && value == "run" {
                next_is_run = true;
            } else if next_is_run {
                script = Some(value.into_owned());
                break;
            }
        }
    }
    let script = script.unwrap();

    let temp = TempDir::new().unwrap();
    let bin_dir = temp.path().join("bin");
    let fake_home = temp.path().join("home");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&fake_home).unwrap();

    // Stub `cargo` verifies `--root "$HOME/.cargo"` and emits fixture output or
    // exits nonzero when `FAKE_CARGO_FAIL=1`.
    let cargo_stub = bin_dir.join("cargo");
    write(
        &cargo_stub,
        "#!/usr/bin/env bash\n\
         set -euo pipefail\n\
         if [[ \"$*\" != \"install --list --root $HOME/.cargo\" ]]; then\n\
           echo \"unexpected args: $*\" >&2\n\
           exit 2\n\
         fi\n\
         if [[ \"${FAKE_CARGO_FAIL:-0}\" == \"1\" ]]; then\n\
           exit 1\n\
         fi\n\
         printf '%s\\n' \"$FAKE_CARGO_INVENTORY\"\n",
    );
    std::fs::set_permissions(&cargo_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run_case = |primary_key: &str, matched_key: &str, inventory: &str, fail_cargo: bool| -> Vec<(String, String)> {
        let output_file = temp.path().join("github_output");
        std::fs::write(&output_file, "").unwrap();
        let path = std::env::join_paths(std::iter::once(bin_dir.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
            .unwrap();
        let output = Command::new("bash")
            .args(["-c", &script])
            .env("PATH", path)
            .env("HOME", &fake_home)
            .env("GITHUB_OUTPUT", &output_file)
            .env("ANVIL_CACHE_PRIMARY_KEY", primary_key)
            .env("ANVIL_CACHE_MATCHED_KEY", matched_key)
            .env("FAKE_CARGO_INVENTORY", inventory)
            .env("FAKE_CARGO_FAIL", if fail_cargo { "1" } else { "0" })
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "script failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::read_to_string(&output_file)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    };

    let primary = "anvil-v5-Linux-X64-abc123-check.restore";
    let inv_v1 = "cargo-each v0.9.0:\n    cargo-each\n";
    let inv_v2 = "cargo-each v0.9.1:\n    cargo-each\n";

    // Cold miss computes save-key and enables saving.
    let miss = run_case(primary, "", inv_v1, false);
    let save_key_v1 = miss.iter().find(|(k, _)| k == "save-key").unwrap().1.clone();
    assert!(save_key_v1.starts_with("anvil-v5-Linux-X64-abc123-check."), "{save_key_v1}");
    assert!(miss.iter().any(|(k, v)| k == "should-save" && v == "true"), "{miss:?}");

    // Warm exact match skips redundant upload.
    let warm = run_case(primary, &save_key_v1, inv_v1, false);
    assert!(warm.iter().any(|(k, v)| k == "should-save" && v == "false"), "{warm:?}");

    // Upgraded tool version changes save-key and enables saving.
    let upgraded = run_case(primary, &save_key_v1, inv_v2, false);
    let save_key_v2 = upgraded.iter().find(|(k, _)| k == "save-key").unwrap().1.clone();
    assert_ne!(save_key_v2, save_key_v1);
    assert!(upgraded.iter().any(|(k, v)| k == "should-save" && v == "true"), "{upgraded:?}");

    // Sibling-job restore with identical inventory still seeds this job's key.
    let sibling_key = save_key_v1.replace("-check.", "-other.");
    let sibling = run_case(primary, &sibling_key, inv_v1, false);
    assert!(sibling.iter().any(|(k, v)| k == "save-key" && v == &save_key_v1), "{sibling:?}");
    assert!(sibling.iter().any(|(k, v)| k == "should-save" && v == "true"), "{sibling:?}");

    // Failed inventory command stays non-fatal and skips saving.
    let failed = run_case(primary, "", "", true);
    assert!(failed.iter().any(|(k, v)| k == "should-save" && v == "false"), "{failed:?}");
}
