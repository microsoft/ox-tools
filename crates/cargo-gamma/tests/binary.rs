// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![cfg(not(miri))]

//! The installed executable, launched as a process rather than called as a library.
//!
//! Everything else in the suite calls `cargo_gamma_lib::run` directly, which is deliberate: `run`
//! returns an exit code instead of exiting so that every path through the CLI is reachable from an
//! ordinary test. What that leaves untested is the executable boundary that turns a returned code
//! into a process outcome — forwarding the real arguments, and exiting with what came back.
//! Replacing `main` with an empty body, or with one that ignores the code, breaks the installed tool
//! completely while the library tests continue to pass.
//!
//! So these launch the built binary and read what a shell would read: the exit status, and which of
//! the two streams the output arrived on.

use std::process::{Command, Output};

use cargo_gamma_lib::internals::commands::{EXIT_OK, EXIT_USAGE};
#[cfg(feature = "system-tests")]
use cargo_gamma_lib::testing::private_system_tempdir;
use cargo_gamma_lib::testing::{workdir, write_project};

/// Runs the built executable with `arguments` and returns everything the process produced.
fn gamma(arguments: &[&str]) -> Output {
    let directory = workdir("gamma-binary-");
    write_project(directory.path(), &[("src/lib.rs", "")]);
    Command::new(env!("CARGO_BIN_EXE_cargo-gamma"))
        .current_dir(directory.path())
        .args(arguments)
        .output()
        .expect("the built cargo-gamma binary runs")
}

fn wrapper(arguments: &[&str]) -> Output {
    let directory = workdir("gamma-wrapper-");
    write_project(directory.path(), &[("src/lib.rs", "")]);
    Command::new(env!("CARGO_BIN_EXE_cargo-gamma"))
        .current_dir(directory.path())
        .env("CARGO_GAMMA_RUSTC_CAPTURE_DIR", directory.path())
        .args(arguments)
        .output()
        .expect("the built cargo-gamma binary runs as a rustc wrapper")
}

/// The exit status as a code, insisting the process exited rather than dying to a signal.
#[track_caller]
fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or_else(|| {
        panic!(
            "the process was killed rather than exiting: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// `--version` succeeds, and says the version on standard output.
///
/// Two things at once, and neither is incidental. The exit code proves `main` forwards what `run`
/// returned rather than exiting on its own account, and the printed version proves the arguments
/// reached the parser at all — a `main` that dropped them would print help or an error instead.
#[test]
fn the_installed_binary_reports_its_version_and_succeeds() {
    let output = gamma(&["--version"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    let expected = format!("cargo-gamma {}", env!("CARGO_PKG_VERSION"));

    assert_eq!(code(&output), EXIT_OK, "{errors}");
    assert_eq!(printed.trim(), expected);
    assert!(output.stderr.is_empty(), "version output reached standard error: {errors}");
}

/// The same, invoked the way cargo invokes it, with the subcommand name in front.
///
/// Cargo runs `cargo-gamma gamma …`, so the second argument is the subcommand's own name and has to
/// be dropped before the parser ever sees it. Nothing in a direct call to `run` notices if
/// that stops happening, because every test that calls it writes the arguments the parser expects.
#[test]
fn the_installed_binary_accepts_the_argument_shape_cargo_passes_it() {
    let output = gamma(&["gamma", "--version"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    let expected = format!("cargo-gamma {}", env!("CARGO_PKG_VERSION"));

    assert_eq!(code(&output), EXIT_OK, "{errors}");
    assert_eq!(printed.trim(), expected);
    assert!(output.stderr.is_empty(), "version output reached standard error: {errors}");
}

/// A command that does not exist exits with the documented usage code, on standard error.
///
/// The nonzero half of the contract, which is the half a `main` that ignored `run`'s answer would
/// break: a shell, a script, and a CI job all decide what happened next from this number alone, and
/// a tool that exits zero after refusing to do anything is worse than one that crashes.
///
/// Standard error rather than standard output matters for the same audience: `cargo gamma list`
/// output is meant to be piped, and a diagnostic on that stream corrupts whatever consumes it.
#[test]
fn an_unknown_command_exits_with_the_usage_code_and_explains_itself_on_standard_error() {
    let output = gamma(&["definitely-not-a-command"]);
    let complaint = String::from_utf8_lossy(&output.stderr);

    assert_eq!(code(&output), EXIT_USAGE, "an unknown command must not be reported as success");
    assert!(!complaint.trim().is_empty(), "an unknown command was refused without saying why");
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "a diagnostic reached standard output, where it would corrupt piped report output"
    );
}

#[test]
fn the_installed_binary_preserves_rustc_wrapper_status() {
    #[cfg(windows)]
    let (success, failure) = (wrapper(&["cmd", "/c", "exit 0"]), wrapper(&["cmd", "/c", "exit 7"]));
    #[cfg(not(windows))]
    let (success, failure) = (wrapper(&["sh", "-c", "exit 0"]), wrapper(&["sh", "-c", "exit 7"]));

    assert_eq!(code(&success), 0);
    assert_eq!(code(&failure), 7);
}

#[test]
#[cfg(feature = "system-tests")]
fn the_compiler_wrapper_caps_warnings_after_ancestor_target_flags_without_losing_them() {
    let directory = private_system_tempdir("gamma-ancestor-lint-cap-");
    let root = directory.path().join("workspace");
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::create_dir_all(directory.path().join(".cargo")).unwrap();
    write_project(
        &root,
        &[(
            "src/lib.rs",
            "#[cfg(not(gamma_ancestor))]\ncompile_error!(\"ancestor flags were lost\");\npub fn value() -> u32 { if (true) { 1 } else { 2 } }\n",
        )],
    );
    std::fs::write(
        directory.path().join(".cargo").join("config.toml"),
        "[target.'cfg(all())']\nrustflags = ['--cfg=gamma_ancestor', '--check-cfg=cfg(gamma_ancestor)', '-Dwarnings']\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".cargo").join("config.toml"),
        "[build]\nrustflags = ['--cap-lints=allow']\n",
    )
    .unwrap();
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .current_dir(&root)
        .args(["check", "--offline"])
        .env("CARGO_TARGET_DIR", directory.path().join("target"))
        .env("CARGO_HOME", directory.path().join("cargo-home"))
        .env("RUSTC_WRAPPER", "")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS")
        .env_remove("CARGO_GAMMA_RUSTC_CAPTURE_DIR")
        .env_remove("CARGO_GAMMA_ORIGINAL_RUSTC_WRAPPER")
        .env_remove("CARGO_GAMMA_CAP_LINTS");
    let uncapped = cargo.output().unwrap();
    assert!(
        !uncapped.status.success(),
        "target flags must override the build-table cap: {}",
        String::from_utf8_lossy(&uncapped.stderr)
    );
    assert!(String::from_utf8_lossy(&uncapped.stderr).contains("unused_parens"));
    let capped = cargo
        .env("RUSTC_WRAPPER", env!("CARGO_BIN_EXE_cargo-gamma"))
        .env("CARGO_GAMMA_CAP_LINTS", "1")
        .output()
        .unwrap();
    assert!(capped.status.success(), "{}", String::from_utf8_lossy(&capped.stderr));
}

#[test]
#[cfg(feature = "system-tests")]
fn stale_hint_nextest_campaigns_fall_back_to_current_tests_and_publish_reports() {
    use std::fs;

    use cargo_gamma_lib::internals::discover::Hints;
    use cargo_gamma_lib::internals::elements::Report;

    let directory = private_system_tempdir("gamma-stale-hint-");
    let tools = private_system_tempdir("gamma-stale-hint-tools-");
    let path = stale_hint_nextest_path(tools.path());
    let root = directory.path();
    let retained = "#[test]\nfn b_retained() { assert_eq!(subject::add_one(2), 3); }\n";
    let deleted = "#[test]\nfn a_deleted() { assert_eq!(subject::add_one(2), 3); }\n";
    let renamed = "#[test]\nfn a_renamed() { assert_eq!(subject::add_one(2), 3); }\n";
    write_project(
        root,
        &[
            ("src/lib.rs", "pub fn add_one(n: u32) -> u32 { n + 1 }\n"),
            ("tests/checks.rs", &format!("{deleted}{retained}")),
            (".gitignore", "/target/\n/cache-*/\n/artifacts-*/\n/gamma-hints.yaml\n"),
        ],
    );
    commit_stale_hint_fixture(root);

    let command = |case: &str, operation: &str| {
        let mut command = stale_hint_command(env!("CARGO_BIN_EXE_cargo-gamma"));
        command
            .current_dir(root)
            .arg(operation)
            .args(["--dir"])
            .arg(root)
            .arg("--cache-dir")
            .arg(root.join(format!("cache-{case}")))
            .args(["--color", "never"])
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("PATH", &path)
            .env("RUSTC_WRAPPER", "")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("CARGO_BUILD_RUSTFLAGS");
        command
    };
    let campaign = |case: &str, filter: Option<&str>, killers: &[&str]| {
        let artifacts = root.join(format!("artifacts-{case}"));
        let mut command = command(case, "run");
        command
            .args([
                "--nextest",
                "--mutators",
                "arith.add_to_sub",
                "--jobs",
                "1",
                "--min-score",
                "0",
                "--progress",
                "never",
                "--artifact-dir",
            ])
            .arg(&artifacts);
        if let Some(filter) = filter {
            command.args(["--", filter]);
        }
        let output = command.output().unwrap();
        assert_eq!(code(&output), EXIT_OK, "{case}: {}", String::from_utf8_lossy(&output.stderr));
        let report: Report = serde_json::from_slice(&fs::read(artifacts.join("gamma-report.json")).unwrap()).unwrap();
        let mutants = report.files.values().flat_map(|file| &file.mutants).collect::<Vec<_>>();
        assert_eq!(mutants.len(), 1, "{case}: the fixture selects exactly one arithmetic mutant");
        let mutant = mutants[0];
        assert_eq!(mutant.status, "Killed", "{case}: the empty probe must not fabricate a survivor");
        assert!(
            killers
                .iter()
                .any(|test| mutant.status_reason.as_deref() == Some(format!("failed `{test}`").as_str())),
            "{case}: a currently present test must decide the mutant: {:?}",
            mutant.status_reason
        );
    };

    campaign("seed", Some("a_deleted"), &["a_deleted"]);
    let promotion = command("seed", "hints").output().unwrap();
    assert_eq!(code(&promotion), EXIT_OK, "{}", String::from_utf8_lossy(&promotion.stderr));
    let hints_path = root.join("gamma-hints.yaml");
    let original = fs::read_to_string(&hints_path).unwrap();
    let hints = Hints::load(root.to_str().unwrap().as_ref());
    assert_eq!(hints.probes().len(), 1);
    assert!(hints.probes().values().all(|killer| killer.test == "a_deleted"));
    assert!(!hints.generalized().is_empty(), "promotion must also seed inferred probes");

    fs::write(root.join("tests/checks.rs"), retained).unwrap();
    campaign("exact-deleted", None, &["b_retained"]);

    let (header, files) = original.split_once("\nfiles:\n").unwrap();
    let (_, generalized) = files.split_once("\ngeneralized:\n").unwrap();
    fs::write(&hints_path, format!("{header}\nfiles: []\ngeneralized:\n{generalized}")).unwrap();
    let inferred = Hints::load(root.to_str().unwrap().as_ref());
    assert!(inferred.probes().is_empty(), "the inferred-only case must not retain exact hints");
    assert!(!inferred.generalized().is_empty());
    fs::write(root.join("tests/checks.rs"), format!("{renamed}{retained}")).unwrap();
    campaign("inferred-renamed", None, &["a_renamed", "b_retained"]);

    fs::remove_file(hints_path).unwrap();
    fs::write(root.join("tests/checks.rs"), retained).unwrap();
    campaign("unhinted", None, &["b_retained"]);
}

#[cfg(feature = "system-tests")]
fn commit_stale_hint_fixture(root: &std::path::Path) {
    for arguments in [
        vec!["init", "--quiet", "--template="],
        vec!["config", "--local", "core.hooksPath", ".git/fixture-hooks"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Copilot fixture",
            "-c",
            "user.email=223556219+Copilot@users.noreply.github.com",
            "commit",
            "--no-gpg-sign",
            "--quiet",
            "-m",
            "test: seed stale hint fixture",
            "-m",
            "Co-authored-by: Copilot App <223556219+Copilot@users.noreply.github.com>",
        ],
    ] {
        let output = stale_hint_command("git")
            .current_dir(root)
            .args(arguments)
            .output()
            .expect("Git must be available to commit the fixture before promoting hints");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
}

#[cfg(feature = "system-tests")]
fn stale_hint_command(executable: &str) -> Command {
    let mut command = Command::new(executable);
    // Match the private library fixture helper's `git rev-parse --local-env-vars` cleanup.
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(name);
    }
    command
}

#[test]
#[cfg(feature = "system-tests")]
fn stale_hint_fixture_git_ignores_inherited_repository_and_signing() {
    const CHILD_ROOT: &str = "CARGO_GAMMA_STALE_HINT_GIT_FIXTURE";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        commit_stale_hint_fixture(std::path::Path::new(&root));
        return;
    }
    let directory = private_system_tempdir("gamma-stale-hint-git-");
    let caller = directory.path().join("caller");
    let fixture = directory.path().join("fixture");
    std::fs::create_dir_all(&caller).unwrap();
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(caller.join("caller.txt"), "caller\n").unwrap();
    std::fs::write(fixture.join("fixture.txt"), "fixture\n").unwrap();
    commit_stale_hint_fixture(&caller);
    let git = |root: &std::path::Path, args: &[&str]| {
        let output = stale_hint_command("git").current_dir(root).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        output.stdout
    };
    let caller_head = git(&caller, &["rev-parse", "HEAD"]);
    let caller_index = std::fs::read(caller.join(".git/index")).unwrap();
    let template = directory.path().join("template");
    let hooks = template.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-commit");
    std::fs::write(&hook, "#!/bin/sh\nprintf 'inherited hook ran\\n' > fixture-hook-ran\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = directory.path().join("signing.gitconfig");
    std::fs::write(
        &config,
        format!(
            "[commit]\n\tgpgsign = true\n[gpg]\n\tprogram = fixture-missing-signer\n\
             [core]\n\thooksPath = \"{}\"\n[init]\n\ttemplateDir = \"{}\"\n",
            hooks.display().to_string().replace('\\', "\\\\"),
            template.display().to_string().replace('\\', "\\\\"),
        ),
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "stale_hint_fixture_git_ignores_inherited_repository_and_signing",
            "--nocapture",
        ])
        .env(CHILD_ROOT, &fixture)
        .env("GIT_DIR", caller.join(".git"))
        .env("GIT_WORK_TREE", &caller)
        .env("GIT_INDEX_FILE", caller.join(".git/index"))
        .env("GIT_CONFIG_GLOBAL", config)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(git(&fixture, &["ls-tree", "--name-only", "HEAD"]), b"fixture.txt\n");
    assert_eq!(git(&caller, &["rev-parse", "HEAD"]), caller_head);
    assert_eq!(std::fs::read(caller.join(".git/index")).unwrap(), caller_index);
    assert!(
        !fixture.join("fixture-hook-ran").exists(),
        "fixture commits must not execute inherited hooks"
    );
    assert!(
        !fixture.join(".git/hooks/pre-commit").exists(),
        "fixture init must not copy inherited templates"
    );
}

#[cfg(feature = "system-tests")]
fn stale_hint_nextest_path(root: &std::path::Path) -> std::ffi::OsString {
    let inherited = std::env::var_os("PATH").expect("native system tests require Cargo, rustc and Git on PATH");
    match Command::new("cargo-nextest").args(["nextest", "--version"]).output() {
        Ok(output) => {
            assert!(
                output.status.success(),
                "nextest version probe failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return inherited;
        }
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => {}
        Err(cause) => panic!("could not inspect the native nextest prerequisite: {cause}"),
    }
    let installed = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["install", "--locked", "--version", "=0.9.150", "--root"])
        .arg(root)
        .arg("--target-dir")
        .arg(root.join("build"))
        .args(["--bin", "cargo-nextest", "cargo-nextest"])
        .env("CARGO_TARGET_DIR", root.join("build"))
        .env("RUSTC_WRAPPER", "")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .output()
        .expect("the selected native Cargo must start the fixture-owned nextest restore");
    eprintln!(
        "Fixture-owned nextest restore:\n{}\n{}",
        String::from_utf8_lossy(&installed.stdout),
        String::from_utf8_lossy(&installed.stderr)
    );
    assert!(installed.status.success(), "fixture-owned nextest 0.9.150 restoration failed");
    let bin = root.join("bin");
    let executable = bin.join(format!("cargo-nextest{}", std::env::consts::EXE_SUFFIX));
    let version = Command::new(executable)
        .args(["nextest", "--version"])
        .output()
        .expect("successful installation must produce a runnable fixture-owned nextest binary");
    assert!(
        version.status.success() && String::from_utf8_lossy(&version.stdout).contains("cargo-nextest 0.9.150"),
        "restored nextest is not usable: {}",
        String::from_utf8_lossy(&version.stderr)
    );
    std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&inherited)))
        .expect("native nextest fixture PATH entries must remain representable")
}
