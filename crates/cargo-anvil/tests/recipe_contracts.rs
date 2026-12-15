// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(not(miri))]
#![expect(clippy::unwrap_used, reason = "panic-on-failure idioms are appropriate in integration tests")]

//! End-to-end contracts for the generated recipe surface.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use cargo_anvil::Catalog;
use cargo_anvil::test_support::{Cli, run_update};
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

fn install_mutation_recipe_probes(root: &Path) {
    let source = root.join("probe.rs");
    let proxy = root.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    write(
        &source,
        r#"
use std::{env, fs, process::{self, Command}};
fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args[0] == "each" {
        let status = Command::new(env::var_os("ANVIL_TEST_CARGO_EACH").unwrap())
            .args(&args).status().unwrap();
        process::exit(status.code().unwrap_or(1));
    }
    if args[0] == "diff" {
        fs::write("git-args", args.join("\n")).unwrap();
        let file = args.iter().find_map(|arg| arg.strip_prefix("--output=")).unwrap();
        fs::write(file, "diff payload").unwrap();
        process::exit(env::var("PROBE_GIT_EXIT").unwrap().parse().unwrap());
    }
    assert_eq!(args[0], "+stable");
    assert_eq!(args[1], "gamma");
    fs::write("gamma-args", args.join("\n")).unwrap();
    let file = &args[args.iter().position(|arg| arg == "--in-diff").unwrap() + 1];
    assert_eq!(fs::read_to_string(file).unwrap(), "diff payload");
    if env::var("PROBE_CLEANUP_FAILURE").unwrap() == "true" {
        fs::remove_file(file).unwrap();
        fs::create_dir(file).unwrap();
    }
    eprintln!("gamma campaign diagnostic");
    process::exit(env::var("PROBE_GAMMA_EXIT").unwrap().parse().unwrap());
}
"#,
    );
    let compiled = Command::new("rustc")
        .arg("--crate-name=mutation_recipe_probe")
        .arg(&source)
        .arg("-o")
        .arg(&proxy)
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stderr));
    std::fs::copy(&proxy, root.join(format!("git{}", std::env::consts::EXE_SUFFIX))).unwrap();
}

#[test]
fn mutants_diff_finalizes_real_child_failures_and_preserves_arguments() {
    let cargo_each = std::env::var_os("ANVIL_TEST_CARGO_EACH").unwrap_or_else(|| "cargo-each".into());
    let available = Command::new(&cargo_each)
        .args(["each", "--help"])
        .output()
        .is_ok_and(|output| output.status.success() && String::from_utf8_lossy(&output.stdout).contains("--remove-file-after"));
    if !available {
        eprintln!("skipping mutation recipe execution: set ANVIL_TEST_CARGO_EACH to a built cargo-each with --remove-file-after");
        return;
    }

    let temp = tempfile::Builder::new().prefix("anvil O'Brien & $diff ").tempdir().unwrap();
    let root = temp.path();
    install_mutation_recipe_probes(root);
    let path =
        std::env::join_paths(std::iter::once(root.to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
    let diff = root.join("transient O'Brien & $diff.patch");
    let recipes = format!(
        "set windows-shell := [\"pwsh\", \"-NoProfile\", \"-NonInteractive\", \"-Command\"]\n\
         anvil_impact_mode := \"off\"\n\
         anvil_impact_input_dir := \"impact\"\n\
         anvil_base_ref := \"base' & $ref\"\n\
         anvil_stable_toolchain_arg := \"+stable\"\n\
         {}\n{}\n\
         anvil-mutants-diff-validate-prereqs:\n\
         anvil-impact:\n",
        include_str!("../templates/justfiles/anvil/checks/mutants-diff.just"),
        include_str!("../templates/justfiles/anvil/helpers/checks/mutants-diff.just"),
    );
    write(&root.join("Justfile"), &recipes);
    write(&root.join("impact/affected.packages"), "");
    for (git_exit, gamma_exit, cleanup_failure, skip, success) in [
        ("0", "0", false, false, true),
        ("0", "37", false, false, false),
        ("23", "0", false, false, false),
        ("0", "0", true, false, false),
        ("0", "0", false, true, true),
    ] {
        let output = Command::new("just")
            .current_dir(root)
            .args(["--color", "never", "--set", "anvil_mutants_diff_file"])
            .arg(&diff)
            .args([
                "--set",
                "anvil_impact_mode",
                if skip { "consume" } else { "off" },
                "anvil-mutants-diff",
            ])
            .env("PATH", &path)
            .env("ANVIL_TEST_CARGO_EACH", &cargo_each)
            .env("PROBE_GIT_EXIT", git_exit)
            .env("PROBE_GAMMA_EXIT", gamma_exit)
            .env("PROBE_CLEANUP_FAILURE", cleanup_failure.to_string())
            .env_remove("GITHUB_ACTIONS")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), success, "{stderr}");
        if cleanup_failure {
            assert!(diff.is_dir());
            assert!(stderr.contains("failed to remove cleanup file"), "{stderr}");
            std::fs::remove_dir(&diff).unwrap();
        } else {
            assert!(!diff.exists(), "{stderr}");
        }
        if skip {
            assert!(!root.join("git-args").exists());
        } else {
            let git_args = std::fs::read_to_string(root.join("git-args")).unwrap();
            assert!(git_args.contains("base' & $ref\n"), "{git_args}");
            assert!(git_args.contains(":(exclude)scripts/publish-gh-release.rs"), "{git_args}");
            std::fs::remove_file(root.join("git-args")).unwrap();
            if git_exit == "0" {
                let gamma_args = std::fs::read_to_string(root.join("gamma-args")).unwrap();
                for flag in ["--workspace\n", "--min-score\n100\n", "--max-flaky\n0\n", "--update-hints"] {
                    assert!(gamma_args.contains(flag), "{gamma_args}");
                }
                assert!(stderr.contains("gamma campaign diagnostic"), "{stderr}");
                assert!(!stderr.contains("NativeCommandExitException"), "{stderr}");
                std::fs::remove_file(root.join("gamma-args")).unwrap();
            } else {
                assert!(!root.join("gamma-args").exists(), "Git failure must stop gamma");
            }
        }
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
            "cargo each --workspace --once -- cargo {{ anvil_stable_toolchain_arg }} heather",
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
    assert!(recipes.contains("--coverage-dir target/coverage"));
    assert!(recipes.contains("--no-coverage-target aarch64-pc-windows-msvc"));
    assert!(!recipes.contains("Invoke-AnvilLcovReport"));
    assert!(!recipes.contains("llvm-cov.rsp"));
}

#[test]
fn spellcheck_runs_spellotron_without_user_configuration() {
    let spellcheck = include_str!("../templates/justfiles/anvil/checks/spellcheck.just");
    let setup = include_str!("../templates/justfiles/anvil/setup/checks/spellcheck.just");
    let tools = include_str!("../templates/justfiles/anvil/setup/tools.just");
    assert!(spellcheck.contains("anvil-spellcheck: anvil-spellcheck-validate-prereqs\n    cargo spellotron --no-user-config check .\n"));
    assert!(setup.contains("anvil-spellcheck-setup installer=\"install\": (anvil-tool-cargo-spellotron-install installer)\n"));
    assert!(setup.contains("anvil-spellcheck-validate-prereqs: anvil-tool-cargo-spellotron-validate-prereqs\n"));
    assert!(tools.contains(
        "anvil-tool-cargo-spellotron-install installer=\"install\": (_install-tool \"cargo-spellotron\" cargo_spellotron_version installer)"
    ));
}
#[test]
fn setup_uses_lazy_inventory_and_exact_install_policy() {
    let generated = generated();
    let recipes = &generated.setup;
    for contract in [
        "installed_cargo_tools := `cargo install --list`",
        "semver_matches(installed, \">=\" + minimum)",
        "cargo install --locked --version =",
        "cargo_binstall_command + \" --no-confirm --locked --version =",
        r#"anvil-tool-cargo-each-install installer="install": (_install-tool "cargo-each" cargo_each_version installer)"#,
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
fn released_domain_tool_versions_are_pinned() {
    let generated = generated();
    let recipes = &generated.setup;
    for pin in [
        "cargo_aprz_version := \"1.2.2\"",
        "cargo_coverage_gate_version := \"0.7.6\"",
        "cargo_delta_version := \"0.5.1\"",
        "cargo_each_version := \"0.10.0\"",
        "cargo_gamma_version := \"0.9.2\"",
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
    assert!(helper.contains(r#""target/anvil/impact-invocations/" + ANVIL_IMPACT_INVOCATION_ID"#));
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
    assert!(dockerfile.contains("RUN mkdir -p /workspace/repo && chmod 1777 /workspace"));
    assert!(dockerfile.contains("WORKDIR /workspace/repo"));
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
