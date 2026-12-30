// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Integration tests for the checks that read compile evidence.
//!
//! These compile real fixtures, so they are slower than the manifest-only
//! tests and live in their own file to keep that cost visible.
//!
//! Every binary run compiles its whole fixture twice from scratch, and
//! mutation testing reruns this file for every mutant. Scenarios that only
//! need the default checks over the whole workspace therefore share one
//! workspace and one analysis (see [`Scenario`]); a separate run is reserved
//! for behavior that depends on flags, environment, selection, or failure.

// Miri cannot run these tests because they spawn subprocesses and use temp directories.
#![cfg(not(miri))]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "panic-on-failure idioms are appropriate in tests"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use tempfile::TempDir;

/// Path to the binary under test.
fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cargo-unused-deps"))
}

/// The rustdoc beside the active rustc, found without assuming rustup manages it.
///
/// Honors `RUSTC` like the implementation, so the injected rustdoc matches its compiler.
fn rustdoc() -> PathBuf {
    let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--print", "sysroot"])
        .output()
        .expect("failed to ask rustc for its sysroot");
    assert!(output.status.success(), "rustc could not report its sysroot");
    let sysroot = String::from_utf8(output.stdout).expect("the sysroot must be UTF-8");
    Path::new(sysroot.trim())
        .join("bin")
        .join(format!("rustdoc{}", std::env::consts::EXE_SUFFIX))
}

fn a_bin_only_finding_does_not_try_to_compile_doctests() {
    // Asking Cargo for a bin-only package's doctests is an error, which would
    // abort the shared analysis instead of producing this finding.
    let report = shared_findings("bin_only");

    assert!(
        report.contains("bin_only_dead: no compiled unit loaded it"),
        "the bin has an unused dependency: {report}"
    );
}

/// Command the binary under test with nightly-only rustdoc options enabled.
///
/// `RUSTC_BOOTSTRAP` is confined to synthetic fixture builds. It lets the same
/// behavioral tests run under a stable compiler.
fn command() -> Command {
    let mut command = Command::new(binary());
    command.env("RUSTC_BOOTSTRAP", "1");
    command
}

#[test]
fn wrapper_records_only_successful_compilations_with_bound_outputs() {
    let root = tempfile::tempdir().unwrap();
    let compiler = compile_wrapper(
        root.path(),
        r#"fn main() {
    if std::env::var_os("FIXTURE_FAIL").is_some() {
        std::process::exit(7);
    }
    if let Some(diagnostic) = std::env::var("FIXTURE_DIAGNOSTIC").ok().filter(|value| !value.is_empty()) {
        eprintln!("{diagnostic}");
    }
}"#,
    );
    let captures = root.path().join("captures");
    fs::create_dir(&captures).unwrap();
    let invocation = || {
        let mut invocation = command();
        invocation
            .current_dir(root.path())
            .env("CARGO_UNUSED_DEPS_RUSTC_WRAPPER", "1")
            .env("CARGO_UNUSED_DEPS_RUSTC_RECORDS", &captures)
            .env_remove("CARGO_MANIFEST_DIR")
            .arg(&compiler);
        invocation
    };
    let artifact = r#"{"$message_type":"artifact","artifact":"fixture.rmeta","emit":"metadata"}"#;
    let failed = invocation()
        .args(["--crate-name", "fixture"])
        .env("FIXTURE_FAIL", "1")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(7));
    for (args, diagnostic, expected) in [
        (&["--crate-name", "fixture", "@flags"][..], artifact, "opaque rustc response file"),
        (
            &["--crate-name", "fixture"],
            "macro progress\n{brace noise\n{\"artifact\":\"fixture.rmeta\",\"emit\":\"metadata\"}",
            "lacks an output attestation",
        ),
        (&["--crate-name", "fixture"], artifact, "missing CARGO_MANIFEST_DIR"),
    ] {
        let output = invocation().args(args).env("FIXTURE_DIAGNOSTIC", diagnostic).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected), "{output:?}");
    }
    assert_eq!(fs::read_dir(&captures).unwrap().count(), 0);

    fs::remove_dir(&captures).unwrap();
    for (create, expected) in [(false, "cannot create compiler attestation"), (true, "")] {
        if create {
            fs::create_dir(&captures).unwrap();
        }
        let output = invocation()
            .args(["--crate-name", "fixture"])
            .env("FIXTURE_DIAGNOSTIC", artifact)
            .env("CARGO_MANIFEST_DIR", root.path())
            .output()
            .unwrap();
        assert_eq!(output.status.success(), create, "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
    let records = fs::read_dir(&captures).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let [record] = records.as_slice() else {
        panic!("one successful compilation must retain one capture");
    };
    let record: serde_json::Value = serde_json::from_slice(&fs::read(record.path()).unwrap()).unwrap();
    assert_eq!(record["outputs"], serde_json::json!(["fixture.rmeta"]));
}

fn with_isolated_cargo(mut command: Command, home: &Path) -> Command {
    let rustdoc = rustdoc();
    let executable = |name| rustdoc.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    command
        .env("CARGO", executable("cargo"))
        .env("RUSTC", executable("rustc"))
        .env("RUSTDOC", rustdoc)
        .env("CARGO_HOME", home)
        .env("CARGO_NET_OFFLINE", "true");
    command
}

#[test]
fn selected_library_is_checked_and_built_for_a_build_script() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("fixture");
    let target_dir = parent.path().join("target");
    fs::create_dir(&root).unwrap();
    mode_fixture(&root);

    let check = || {
        let mut check = command();
        check
            .current_dir(&root)
            .env("CARGO_TARGET_DIR", &target_dir)
            .env_remove("CARGO_PROFILE_DEV_DEBUG")
            .args(["unused-deps", "--workspace"]);
        check
    };
    let clean = check().output().unwrap();
    assert!(clean.status.success(), "{}", String::from_utf8_lossy(&clean.stderr));

    fs::write(
        root.join("Cargo.toml"),
        format!(
            "{}\n[dependencies]\ndead = {{ path = \"dead\" }}\n",
            fs::read_to_string(root.join("Cargo.toml")).unwrap()
        ),
    )
    .unwrap();
    let unused = check().output().unwrap();
    let stderr = String::from_utf8_lossy(&unused.stderr);
    assert_eq!(unused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("[dependencies] dead: no compiled unit loaded it"), "{stderr}");
    assert!(
        stderr.contains("If only some platforms use it, declare it under [target.'cfg(...)'.dependencies] instead."),
        "an unconditional unused declaration must point at target-specific tables: {stderr}"
    );
    assert!(!stderr.contains("[build-dependencies] helper:"), "{stderr}");
}

fn mode_fixture(root: &Path) {
    for (path, content) in [
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [workspace]\nmembers = [\"helper\", \"dead\"]\nresolver = \"2\"\n\
             [lib]\ndoctest = false\n\
             [profile.dev]\ndebug = 0\n\
             [profile.dev.build-override]\ndebug = 0\n\
             [build-dependencies]\nhelper = { path = \"helper\" }\n",
        ),
        ("src/lib.rs", "pub fn f() {}\n"),
        ("build.rs", "fn main() { helper::f(); }\n"),
        (
            "helper/Cargo.toml",
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\ndoctest = false\n",
        ),
        ("helper/src/lib.rs", "pub fn f() {}\n"),
        (
            "dead/Cargo.toml",
            "[package]\nname = \"dead\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\ndoctest = false\n",
        ),
        ("dead/src/lib.rs", "pub fn f() {}\n"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

fn copy_tree(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        // An actual Cargo.toml here would make Cargo omit the whole fixture subtree.
        let target = if entry.file_name() == "Cargo.toml.in" {
            destination.join("Cargo.toml")
        } else {
            destination.join(entry.file_name())
        };
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn copied_fixture(name: &str) -> TempDir {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(name);
    let destination = TempDir::new().expect("failed to create fixture directory");
    copy_tree(&source, destination.path()).expect("failed to copy checked-in fixture");
    destination
}

/// This must use real Cargo: mocked command construction cannot detect a
/// workspace-package glob becoming ambiguous with a registry dependency.
#[test]
fn cargo_package_globs_keep_evidence_on_the_workspace_member() {
    let fixture = copied_fixture("package-glob-collision");
    let output = command()
        .current_dir(fixture.path())
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.path().join("Cargo.toml"))
        .args(["--package", "twin@0.1.0"])
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", fixture.path().join("target"))
        .output()
        .expect("failed to execute the binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let diagnostics = format!("stdout:\n{stdout}\nstderr:\n{stderr}");

    let lockfile = fs::read_to_string(fixture.path().join("Cargo.lock")).expect("Cargo must resolve the fixture and write its lockfile");
    let lock = lockfile
        .parse::<toml_edit::DocumentMut>()
        .expect("Cargo's lockfile must remain valid TOML");
    let packages = lock
        .get("package")
        .and_then(toml_edit::Item::as_array_of_tables)
        .expect("Cargo's lockfile must contain package records");
    let twins = packages
        .iter()
        .filter(|package| package.get("name").and_then(toml_edit::Item::as_str) == Some("twin"))
        .filter(|package| package.get("version").and_then(toml_edit::Item::as_str) == Some("0.1.0"))
        .collect::<Vec<_>>();

    assert_eq!(twins.len(), 2, "the fixture must contain the collision: {lockfile}");
    assert_eq!(
        twins.iter().filter(|package| package.contains_key("source")).count(),
        1,
        "one twin must come from the synthetic registry and one from the workspace: {lockfile}"
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "the selected finding must fail the check: {diagnostics}"
    );
    assert!(
        stderr.contains("twin [dependencies] doc-only: only development units load it"),
        "the workspace member's doctest must provide evidence: {diagnostics}"
    );
    assert!(
        !stderr.contains("library-used:"),
        "the workspace member's compile evidence must reach the verdict: {diagnostics}"
    );
    assert!(
        !stderr.contains("failed while collecting doctest evidence"),
        "doctest collection must select the workspace member: {diagnostics}"
    );
    assert!(
        !stderr.contains("registry twin was selected"),
        "Cargo must not select the same-name registry package: {diagnostics}"
    );
    assert!(
        stderr.contains("Found 1 dependency problem"),
        "the doctest-only dependency must be the only finding: {diagnostics}"
    );
}

/// A fixture workspace: one `main` package plus a leaf crate per dependency.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    /// Build a workspace whose `main` package has `body` as its manifest tables
    /// and `source` as its library, with a leaf crate for each name in `leaves`.
    fn new(leaves: &[&str], body: &str, source: &str) -> Self {
        let dir = TempDir::new().expect("failed to create temp dir");
        let members = leaves.iter().map(|leaf| format!("\"{leaf}\"")).collect::<Vec<_>>().join(", ");

        fs::write(
            dir.path().join("Cargo.toml"),
            format!("[workspace]\nmembers = [\"main\", {members}]\nresolver = \"2\"\n"),
        )
        .expect("failed to write workspace manifest");

        for leaf in leaves {
            write_package(dir.path(), leaf, "", &[("src/lib.rs", "pub fn f() {}\n")]);
        }
        write_package(dir.path(), "main", body, &[("src/lib.rs", source)]);

        Self { dir }
    }

    /// Add a file under the `main` package.
    fn with_file(self, relative: &str, contents: &str) -> Self {
        let path = self.dir.path().join("main").join(relative);
        fs::create_dir_all(path.parent().expect("a file always has a parent")).expect("failed to create dir");
        fs::write(path, contents).expect("failed to write file");
        self
    }
}

/// A dependency reference in the manifest body, pointing at a leaf crate.
fn dep(name: &str) -> String {
    format!("{name} = {{ path = \"../{name}\" }}\n")
}

#[test]
fn cargo_config_native_sources_and_dependencies_can_be_outside_the_workspace() {
    let fixture = Fixture::new(
        &["helper"],
        &format!("[dependencies]\n{}", dep("helper")),
        "pub fn go() { helper::f(); }\n",
    );
    let root = fixture.dir.path();
    fs::remove_file(root.join("Cargo.toml")).unwrap();
    let manifest = root.join("main").join("Cargo.toml");
    let contents = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("{contents}\n[workspace]\n[lib]\npath = \"../shared.rs\"\n")).unwrap();
    fs::write(root.join("shared.rs"), "pub fn go() { helper::f(); }\n").unwrap();
    let output = command()
        .args(["unused-deps", "--package", "main", "--manifest-path"])
        .arg(&manifest)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

fn cargo_config_explicit_same_name_rename_uses_the_declared_extern() {
    for package in ["rename_explicit", "rename_plain"] {
        let report = shared_findings(package);
        assert!(report.is_empty(), "{package}: {report}");
    }
}

fn cargo_config_harnessless_library_and_binary_keep_dev_dependencies() {
    for package in ["harnessless_lib", "harnessless_bin_used"] {
        let report = shared_findings(package);
        assert!(report.is_empty(), "{package}: {report}");
    }
    let report = shared_findings("harnessless_bin_dead");
    assert!(
        report.contains("harnessless_bin_dead_helper: no compiled unit loaded it"),
        "{report}"
    );
}

fn cargo_config_shared_workspace_target_source_is_supported() {
    let report = shared_findings("shared_source");
    assert!(report.is_empty(), "{report}");
}

fn cargo_config_named_bins_sharing_source_keep_distinct_harness_options() {
    let report = shared_findings("named_bins");
    assert!(report.is_empty(), "{report}");
}

/// Write a package under `root` with `tables` after its `[package]` table.
fn write_package(root: &Path, name: &str, tables: &str, files: &[(&str, &str)]) {
    let package = root.join(name);
    fs::create_dir_all(&package).expect("failed to create package dir");
    fs::write(
        package.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{tables}"),
    )
    .expect("failed to write package manifest");
    for (relative, contents) in files {
        let path = package.join(relative);
        fs::create_dir_all(path.parent().expect("a file always has a parent")).expect("failed to create dir");
        fs::write(path, contents).expect("failed to write file");
    }
}

/// One package in the shared workspace, plus a leaf crate per name in `leaves`.
///
/// Package, leaf, and target names are unique across scenarios, so a single
/// `--workspace` analysis judges every scenario independently and each test
/// asserts only on the findings reported against its own package. A scenario
/// expecting a clean verdict therefore expects no finding for its package.
struct Scenario {
    package: &'static str,
    leaves: &'static [&'static str],
    tables: String,
    files: &'static [(&'static str, &'static str)],
}

/// Extra manifest tables for leaves whose features or library names a scenario relies on.
const LEAF_TABLES: &[(&str, &str)] = &[
    ("features_forwarded", "[features]\nforwarded-feature = []\n"),
    ("features_required", "[features]\nrequired-feature = []\n"),
    ("dev_edge_used_helper", "[features]\ndev = []\n"),
    ("dev_edge_test_helper", "[features]\ndev = []\n"),
    ("dev_edge_unused_helper", "[features]\ndev = []\n"),
    ("dev_edge_not_test_helper", "[features]\ndev = []\n"),
    ("rename_explicit_dep", "[lib]\nname = \"rename_explicit_lib\"\n"),
    ("rename_plain_dep", "[lib]\nname = \"rename_plain_lib\"\n"),
];

/// A normal edge and a target-specific dev edge to `leaf`, sharing the extern `alias`.
fn dev_edge_tables(leaf: &str) -> String {
    format!(
        "[dependencies]\nalias = {{ package = \"{leaf}\", path = \"../{leaf}\" }}\n\
         [target.'cfg(all())'.dev-dependencies]\nalias = {{ package = \"{leaf}\", path = \"../{leaf}\", features = [\"dev\"] }}\n"
    )
}

/// The dependency name the shared workspace allow-lists.
const SHARED_ALLOWED: &str = "allowed_dead";

#[expect(clippy::too_many_lines, reason = "one declarative list of independent scenarios")]
fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            package: "unused_nothing",
            leaves: &["unused_nothing_dead"],
            tables: format!("[dependencies]\n{}", dep("unused_nothing_dead")),
            files: &[("src/lib.rs", "#![allow(unused_crate_dependencies)]\npub fn go() {}\n")],
        },
        Scenario {
            package: "bin_only",
            leaves: &["bin_only_dead"],
            tables: format!("[dependencies]\n{}", dep("bin_only_dead")),
            files: &[("src/main.rs", "fn main() {}\n")],
        },
        Scenario {
            package: "target_table",
            leaves: &["target_table_dead"],
            tables: format!("[target.'cfg(all())'.dependencies]\n{}", dep("target_table_dead")),
            files: &[("src/lib.rs", "pub fn go() {}\n")],
        },
        Scenario {
            package: "target_misplaced",
            leaves: &["target_misplaced_helper"],
            tables: format!("[target.'cfg(all())'.dependencies]\n{}", dep("target_misplaced_helper")),
            files: &[
                ("src/lib.rs", "pub fn go() {}\n"),
                ("tests/target_misplaced.rs", "#[test]\nfn t() { target_misplaced_helper::f(); }\n"),
            ],
        },
        Scenario {
            package: "duplicate_target",
            leaves: &["duplicate_target_dead"],
            tables: format!(
                "[target.'cfg(all())'.dependencies]\n{}\n[target.'cfg(any())'.dependencies]\n{}",
                dep("duplicate_target_dead"),
                dep("duplicate_target_dead")
            ),
            files: &[("src/lib.rs", "pub fn go() {}\n")],
        },
        Scenario {
            package: "build_duplicate",
            leaves: &["build_duplicate_helper"],
            tables: format!(
                "[dependencies]\n{}\n[build-dependencies]\n{}",
                dep("build_duplicate_helper"),
                dep("build_duplicate_helper")
            ),
            files: &[
                ("src/lib.rs", "pub fn go() {}\n"),
                ("build.rs", "fn main() { build_duplicate_helper::f(); }\n"),
            ],
        },
        Scenario {
            package: "dev_edge_used",
            leaves: &["dev_edge_used_helper"],
            tables: dev_edge_tables("dev_edge_used_helper"),
            files: &[("src/lib.rs", "pub fn go() { alias::f(); }\n")],
        },
        Scenario {
            package: "dev_edge_test",
            leaves: &["dev_edge_test_helper"],
            tables: dev_edge_tables("dev_edge_test_helper"),
            files: &[("src/lib.rs", "#[test]\nfn t() { alias::f(); }\n")],
        },
        Scenario {
            package: "dev_edge_unused",
            leaves: &["dev_edge_unused_helper"],
            tables: dev_edge_tables("dev_edge_unused_helper"),
            files: &[("src/lib.rs", "pub fn go() {}\n")],
        },
        Scenario {
            package: "dev_edge_not_test",
            leaves: &["dev_edge_not_test_helper"],
            tables: dev_edge_tables("dev_edge_not_test_helper"),
            files: &[("src/lib.rs", "#[cfg(not(test))]\npub fn go() { alias::f(); }\n")],
        },
        Scenario {
            package: "rename_explicit",
            leaves: &["rename_explicit_dep"],
            tables: "[dependencies]\nrename_explicit_dep = { package = \"rename_explicit_dep\", path = \"../rename_explicit_dep\" }\n"
                .to_owned(),
            files: &[("src/lib.rs", "pub fn go() { rename_explicit_dep::f(); }\n")],
        },
        Scenario {
            package: "rename_plain",
            leaves: &["rename_plain_dep"],
            tables: format!("[dependencies]\n{}", dep("rename_plain_dep")),
            files: &[("src/lib.rs", "pub fn go() { rename_plain_lib::f(); }\n")],
        },
        Scenario {
            package: "harnessless_lib",
            leaves: &["harnessless_lib_helper"],
            tables: format!("[lib]\nharness = false\n[dev-dependencies]\n{}", dep("harnessless_lib_helper")),
            files: &[("src/lib.rs", "#[cfg(test)] fn main() { harnessless_lib_helper::f(); }\n")],
        },
        Scenario {
            package: "harnessless_bin_used",
            leaves: &["harnessless_bin_used_helper"],
            tables: format!(
                "[[bin]]\nname = \"harnessless_bin_used\"\nharness = false\n[dev-dependencies]\n{}",
                dep("harnessless_bin_used_helper")
            ),
            files: &[("src/main.rs", "fn main() { #[cfg(test)] harnessless_bin_used_helper::f(); }\n")],
        },
        Scenario {
            package: "harnessless_bin_dead",
            leaves: &["harnessless_bin_dead_helper"],
            tables: format!(
                "[[bin]]\nname = \"harnessless_bin_dead\"\nharness = false\n[dev-dependencies]\n{}",
                dep("harnessless_bin_dead_helper")
            ),
            files: &[("src/main.rs", "fn main() {}\n")],
        },
        Scenario {
            package: "shared_source",
            leaves: &["shared_source_helper"],
            tables: format!(
                "[lib]\npath = \"../shared_source.rs\"\n[dependencies]\n{}\n\
                 [[bin]]\nname = \"shared_source_bin\"\npath = \"../shared_source_bin.rs\"\nharness = false\n",
                dep("shared_source_helper")
            ),
            files: &[
                ("../shared_source.rs", "pub fn go() { shared_source_helper::f(); }\n"),
                ("../shared_source_bin.rs", "fn main() { shared_source_helper::f(); }\n"),
            ],
        },
        Scenario {
            package: "named_bins",
            leaves: &["named_bins_helper"],
            tables: format!(
                "[dependencies]\n{}\n[[bin]]\nname = \"named_bins_first\"\npath = \"src/shared.rs\"\nharness = false\n\
                 [[bin]]\nname = \"named_bins_second\"\npath = \"src/shared.rs\"\nharness = true\n",
                dep("named_bins_helper")
            ),
            files: &[
                ("src/lib.rs", "pub fn go() { named_bins_helper::f(); }\n"),
                ("src/shared.rs", "fn main() { named_bins_helper::f(); }\n"),
            ],
        },
        Scenario {
            package: "inactive_target",
            leaves: &["inactive_target_dep"],
            tables: format!("[target.'cfg(any())'.dependencies]\n{}", dep("inactive_target_dep")),
            files: &[("src/lib.rs", "pub fn go() {}\n")],
        },
        Scenario {
            package: "features",
            leaves: &["features_forwarded", "features_required", "features_bare"],
            tables: concat!(
                "[dependencies]\n",
                "features_forwarded = { path = \"../features_forwarded\", optional = true }\n",
                "features_required = { path = \"../features_required\" }\n",
                "features_bare = { path = \"../features_bare\", optional = true }\n\n",
                "[features]\napi = [\"features_forwarded/forwarded-feature\", \"features_required/required-feature\", \"features_bare\"]\n",
            )
            .to_owned(),
            files: &[("src/lib.rs", "pub fn go() {}\n")],
        },
        Scenario {
            package: "tests_only",
            leaves: &["tests_only_helper"],
            tables: format!("[dependencies]\n{}", dep("tests_only_helper")),
            files: &[
                ("src/lib.rs", "pub fn go() {}\n"),
                ("tests/tests_only.rs", "#[test]\nfn t() { tests_only_helper::f(); }\n"),
            ],
        },
        Scenario {
            package: "cfg_test_only",
            leaves: &["cfg_test_only_helper"],
            tables: format!("[dependencies]\n{}", dep("cfg_test_only_helper")),
            files: &[(
                "src/lib.rs",
                "pub fn go() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { cfg_test_only_helper::f(); }\n}\n",
            )],
        },
        Scenario {
            package: "per_target",
            leaves: &["per_target_lib", "per_target_bin", "per_target_bintest"],
            tables: format!(
                "[dependencies]\n{}{}{}",
                dep("per_target_lib"),
                dep("per_target_bin"),
                dep("per_target_bintest")
            ),
            files: &[
                ("src/lib.rs", "pub fn go() { per_target_lib::f(); }\n"),
                (
                    "src/bin/per_target_one.rs",
                    "fn main() { per_target_bin::f(); }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { per_target_bintest::f(); }\n}\n",
                ),
                ("src/bin/per_target_two.rs", "fn main() {}\n"),
            ],
        },
        Scenario {
            package: "dev_targets",
            leaves: &[
                "dev_targets_a",
                "dev_targets_b",
                "dev_targets_bench",
                "dev_targets_example",
                "dev_targets_dead",
            ],
            tables: format!(
                "[dev-dependencies]\n{}{}{}{}{}\n[[test]]\nname = \"dev_targets_b\"\nharness = false\n",
                dep("dev_targets_a"),
                dep("dev_targets_b"),
                dep("dev_targets_bench"),
                dep("dev_targets_example"),
                dep("dev_targets_dead")
            ),
            files: &[
                ("src/lib.rs", "pub fn go() {}\n"),
                ("tests/dev_targets_a.rs", "#[test]\nfn t() { dev_targets_a::f(); }\n"),
                ("tests/dev_targets_b.rs", "fn main() { dev_targets_b::f(); }\n"),
                ("benches/dev_targets_bench.rs", "fn main() { dev_targets_bench::f(); }\n"),
                ("examples/dev_targets_example.rs", "fn main() { dev_targets_example::f(); }\n"),
            ],
        },
        Scenario {
            package: "twice",
            leaves: &["twice_cfg"],
            tables: format!(
                "[dev-dependencies]\n{}\n[[example]]\nname = \"twice_example\"\ntest = true\n",
                dep("twice_cfg")
            ),
            files: &[
                ("src/lib.rs", "pub fn go() {}\n"),
                (
                    "examples/twice_example.rs",
                    "fn main() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { twice_cfg::f(); }\n}\n",
                ),
            ],
        },
        Scenario {
            package: "not_cfg_test",
            leaves: &["not_cfg_test_prod"],
            tables: format!("[dependencies]\n{}", dep("not_cfg_test_prod")),
            files: &[(
                "src/lib.rs",
                "#[cfg(not(test))]\npub fn go() { not_cfg_test_prod::f(); }\n\n#[cfg(test)]\npub fn go() {}\n",
            )],
        },
        Scenario {
            package: "lib_uses",
            leaves: &["lib_uses_helper"],
            tables: format!("[dependencies]\n{}", dep("lib_uses_helper")),
            files: &[("src/lib.rs", "pub fn go() { lib_uses_helper::f(); }\n")],
        },
        Scenario {
            package: "build_unused",
            leaves: &["build_unused_used", "build_unused_dead"],
            tables: format!("[build-dependencies]\n{}{}", dep("build_unused_used"), dep("build_unused_dead")),
            files: &[
                ("src/lib.rs", "pub fn go() {}\n"),
                ("build.rs", "fn main() { build_unused_used::f(); }\n"),
            ],
        },
        Scenario {
            package: "many_doctests",
            leaves: &["many_doctests_once"],
            tables: format!("[dev-dependencies]\n{}", dep("many_doctests_once")),
            files: &[("src/lib.rs", MANY_DOCTESTS)],
        },
        Scenario {
            package: "doctest_only",
            leaves: &["doctest_only_used", "doctest_only_dead"],
            tables: format!("[dev-dependencies]\n{}{}", dep("doctest_only_used"), dep("doctest_only_dead")),
            files: &[(
                "src/lib.rs",
                concat!(
                    "//! Lib.\n\n",
                    "/// ```\n/// doctest_only_used::f();\n/// ```\n",
                    "/// ```ignore\n/// doctest_only_dead::f();\n/// ```\n",
                    "/// ```compile_fail\n/// doctest_only_dead::f();\n/// let _: bool = 1;\n/// ```\n",
                    "pub fn go() {}\n",
                ),
            )],
        },
        Scenario {
            package: "allowed",
            leaves: &[SHARED_ALLOWED],
            tables: format!("[dependencies]\n{}", dep(SHARED_ALLOWED)),
            files: &[("src/lib.rs", "pub fn f() {}\n")],
        },
    ]
}

/// A library with three doctests, only the last of which uses its dev-dependency.
const MANY_DOCTESTS: &str = concat!(
    "//! Lib.\n\n",
    "/// One.\n///\n/// ```\n/// assert_eq!(1 + 1, 2);\n/// ```\npub fn a() {}\n\n",
    "/// Two.\n///\n/// ```\n/// assert_eq!(2 + 2, 4);\n/// ```\npub fn b() {}\n\n",
    "/// Three, the only one that needs it.\n///\n/// ```\n/// many_doctests_once::f();\n/// ```\npub fn c() {}\n",
);

/// The outcome of analyzing every [`Scenario`] in one workspace.
struct SharedReport {
    stderr: String,
    /// Each finding's first line, without indentation.
    headers: BTreeSet<String>,
    /// Each package's findings, with their remediation and manifest lines.
    findings: BTreeMap<String, String>,
}

static SHARED: LazyLock<SharedReport> = LazyLock::new(analyze_shared_workspace);

fn analyze_shared_workspace() -> SharedReport {
    let scenarios = scenarios();
    let dir = TempDir::new().expect("failed to create temp dir");
    let members = scenarios
        .iter()
        .flat_map(|scenario| std::iter::once(scenario.package).chain(scenario.leaves.iter().copied()))
        .map(|member| format!("\"{member}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        dir.path().join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = [{members}]\nresolver = \"2\"\n\n[workspace.metadata.unused-deps]\nallowed = [\"{SHARED_ALLOWED}\"]\n"
        ),
    )
    .expect("failed to write workspace manifest");
    for scenario in &scenarios {
        write_package(dir.path(), scenario.package, &scenario.tables, scenario.files);
        for leaf in scenario.leaves {
            let tables = LEAF_TABLES.iter().find(|(name, _)| name == leaf).map_or("", |(_, tables)| tables);
            write_package(dir.path(), leaf, tables, &[("src/lib.rs", "pub fn f() {}\n")]);
        }
    }

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(dir.path().join("Cargo.toml"))
        .arg("--workspace")
        .env("RUSTDOC", rustdoc())
        .output()
        .expect("failed to execute the binary");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    let mut findings = BTreeMap::<String, String>::new();
    let mut headers = BTreeSet::new();
    let mut count = 0_usize;
    for line in stderr.lines() {
        let verdict = [
            ": no compiled unit loaded it",
            ": no applicable compiled consumer loaded it",
            ": only development units load it",
        ]
        .into_iter()
        .find_map(|verdict| line.find(verdict).map(|start| start + verdict.len()));
        let Some(end) = verdict.filter(|_| !line.starts_with(' ')) else {
            continue;
        };
        let package = line.split_once(' ').expect("a finding names its package").0;
        count += 1;
        headers.insert(line[..end].to_owned());
        let entry = findings.entry(package.to_owned()).or_default();
        entry.push_str(line);
        entry.push('\n');
    }

    // Any error aborts before the report, so a complete report proves that
    // every scenario was analyzed rather than skipped by an early failure.
    assert_eq!(output.status.code(), Some(1), "the shared workspace contains findings: {stderr}");
    assert!(
        stderr.contains(&format!("Found {count} dependency problems")),
        "every reported finding must be attributed to a scenario: {stderr}"
    );
    assert_eq!(headers.len(), count, "no finding may be reported twice: {stderr}");
    SharedReport { stderr, headers, findings }
}

/// The shared analysis' findings against `package`, empty if it has none.
fn shared_findings(package: &str) -> &'static str {
    SHARED.findings.get(package).map_or("", String::as_str)
}

/// Every assertion over the shared analysis.
///
/// They run from one test because each test may run in its own process (as
/// under nextest), and mutation testing probes named tests one at a time:
/// separate tests would each repeat the whole shared analysis.
const SHARED_SCENARIOS: &[(&str, fn())] = &[
    (
        "the_shared_report_contains_exactly_the_expected_findings",
        the_shared_report_contains_exactly_the_expected_findings,
    ),
    (
        "a_bin_only_finding_does_not_try_to_compile_doctests",
        a_bin_only_finding_does_not_try_to_compile_doctests,
    ),
    ("a_dependency_no_unit_loads_is_unused", a_dependency_no_unit_loads_is_unused),
    (
        "inactive_target_dependencies_are_not_reported",
        inactive_target_dependencies_are_not_reported,
    ),
    (
        "dependencies_required_by_features_are_not_reported",
        dependencies_required_by_features_are_not_reported,
    ),
    (
        "target_specific_findings_name_the_manifest_table",
        target_specific_findings_name_the_manifest_table,
    ),
    (
        "target_specific_misplaced_finding_preserves_the_predicate",
        target_specific_misplaced_finding_preserves_the_predicate,
    ),
    (
        "inactive_duplicate_does_not_hide_an_active_unused_declaration",
        inactive_duplicate_does_not_hide_an_active_unused_declaration,
    ),
    (
        "normal_and_build_duplicates_are_judged_from_independent_evidence",
        normal_and_build_duplicates_are_judged_from_independent_evidence,
    ),
    (
        "shared_dev_edge_never_counts_as_plain_production_use",
        shared_dev_edge_never_counts_as_plain_production_use,
    ),
    (
        "cargo_config_explicit_same_name_rename_uses_the_declared_extern",
        cargo_config_explicit_same_name_rename_uses_the_declared_extern,
    ),
    (
        "cargo_config_harnessless_library_and_binary_keep_dev_dependencies",
        cargo_config_harnessless_library_and_binary_keep_dev_dependencies,
    ),
    (
        "cargo_config_shared_workspace_target_source_is_supported",
        cargo_config_shared_workspace_target_source_is_supported,
    ),
    (
        "cargo_config_named_bins_sharing_source_keep_distinct_harness_options",
        cargo_config_named_bins_sharing_source_keep_distinct_harness_options,
    ),
    ("a_dependency_only_tests_use_is_misplaced", a_dependency_only_tests_use_is_misplaced),
    (
        "a_dependency_only_cfg_test_code_uses_is_misplaced",
        a_dependency_only_cfg_test_code_uses_is_misplaced,
    ),
    (
        "evidence_is_counted_per_target_not_per_package",
        evidence_is_counted_per_target_not_per_package,
    ),
    (
        "several_development_targets_each_testify_separately",
        several_development_targets_each_testify_separately,
    ),
    (
        "a_development_target_compiled_twice_is_counted_like_a_library",
        a_development_target_compiled_twice_is_counted_like_a_library,
    ),
    (
        "a_dependency_used_only_outside_cfg_test_is_not_misplaced",
        a_dependency_used_only_outside_cfg_test_is_not_misplaced,
    ),
    (
        "a_dependency_the_library_uses_is_not_reported",
        a_dependency_the_library_uses_is_not_reported,
    ),
    ("an_unused_build_dependency_is_reported", an_unused_build_dependency_is_reported),
    (
        "one_doctest_among_many_is_enough_to_spare_a_dependency",
        one_doctest_among_many_is_enough_to_spare_a_dependency,
    ),
    (
        "a_dev_dependency_only_a_doctest_uses_is_not_reported",
        a_dev_dependency_only_a_doctest_uses_is_not_reported,
    ),
    ("the_allow_list_suppresses_a_finding", the_allow_list_suppresses_a_finding),
];

#[test]
fn shared_workspace_scenarios() {
    // Analyze outside the per-scenario guards so that an analysis failure is
    // reported once, with its own message, rather than as every scenario failing.
    LazyLock::force(&SHARED);

    let failed = SHARED_SCENARIOS
        .iter()
        .filter(|(_, scenario)| std::panic::catch_unwind(scenario).is_err())
        .map(|(name, _)| *name)
        .collect::<Vec<_>>();

    assert!(failed.is_empty(), "failed shared scenarios (see their panics above): {failed:?}");
}

fn the_shared_report_contains_exactly_the_expected_findings() {
    // Per-package checks can miss a finding attributed to the wrong package or
    // added beside the expected ones, so the whole set is pinned here.
    let expected = [
        "bin_only [dependencies] bin_only_dead: no compiled unit loaded it",
        "build_duplicate [dependencies] build_duplicate_helper: no compiled unit loaded it",
        "build_unused [build-dependencies] build_unused_dead: no compiled unit loaded it",
        "cfg_test_only [dependencies] cfg_test_only_helper: only development units load it",
        "dev_edge_test [dependencies] alias: only development units load it",
        "dev_edge_unused [dependencies] alias: no compiled unit loaded it",
        "dev_edge_unused [target.'cfg(all())'.dev-dependencies] alias: no compiled unit loaded it",
        "dev_edge_not_test [target.'cfg(all())'.dev-dependencies] alias: no compiled unit loaded it",
        "dev_targets [dev-dependencies] dev_targets_dead: no compiled unit loaded it",
        "doctest_only [dev-dependencies] doctest_only_dead: no compiled unit loaded it",
        "duplicate_target [target.'cfg(all())'.dependencies] duplicate_target_dead: no compiled unit loaded it",
        "harnessless_bin_dead [dev-dependencies] harnessless_bin_dead_helper: no compiled unit loaded it",
        "per_target [dependencies] per_target_bintest: only development units load it",
        "target_misplaced [target.'cfg(all())'.dependencies] target_misplaced_helper: only development units load it",
        "target_table [target.'cfg(all())'.dependencies] target_table_dead: no compiled unit loaded it",
        "tests_only [dependencies] tests_only_helper: only development units load it",
        "unused_nothing [dependencies] unused_nothing_dead: no compiled unit loaded it",
    ]
    .map(str::to_owned);

    assert_eq!(SHARED.headers, BTreeSet::from(expected), "unexpected findings: {}", SHARED.stderr);
}

fn a_dependency_no_unit_loads_is_unused() {
    let report = shared_findings("unused_nothing");

    assert!(
        report.contains("unused_nothing_dead: no compiled unit loaded it"),
        "unexpected report: {report}"
    );
}

#[test]
fn encoded_rustflags_are_preserved_by_the_compiler_wrapper() {
    let fixture = Fixture::new(
        &["used"],
        &format!("[dependencies]\n{}", dep("used")),
        "#[cfg(custom_evidence)]\npub fn go() { used::f(); }\n",
    );

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .env("CARGO_ENCODED_RUSTFLAGS", "--cfg\u{1f}custom_evidence")
        .output()
        .expect("failed to execute the binary");

    assert!(
        output.status.success(),
        "the wrapper must preserve encoded flags that select dependency-using code: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const FORWARDING_WRAPPER: &str = r#"fn main() {
    let mut args = std::env::args_os().skip(1);
    let rustc = args.next().expect("Cargo always supplies rustc");
    let args: Vec<_> = args.collect();
    if let Some(log) = std::env::var_os("WRAPPER_LOG") {
        use std::io::Write as _;
        writeln!(
            std::fs::OpenOptions::new().create(true).append(true).open(log).expect("log must open"),
            "{args:?}"
        )
        .expect("log must be writable");
    }
    let status = std::process::Command::new(rustc).args(&args).status().expect("rustc must start");
    std::process::exit(status.code().unwrap_or(1));
}
"#;

fn compile_wrapper(root: &Path, source: &str) -> PathBuf {
    let wrapper_source = root.join("wrapper.rs");
    let wrapper = root.join(format!("wrapper{}", std::env::consts::EXE_SUFFIX));
    fs::write(&wrapper_source, source).expect("failed to write wrapper source");
    let status = Command::new("rustc")
        .arg(&wrapper_source)
        .arg("-o")
        .arg(&wrapper)
        .status()
        .expect("failed to compile wrapper");
    assert!(status.success(), "failed to compile wrapper");
    wrapper
}

#[test]
fn an_environment_workspace_wrapper_is_chained() {
    let fixture = Fixture::new(
        &["used"],
        &format!("[dependencies]\n{}", dep("used")),
        "pub fn go() { used::f(); }\n",
    );
    let wrapper = compile_wrapper(fixture.dir.path(), FORWARDING_WRAPPER);
    for variable in ["RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"] {
        let log = fixture.dir.path().join(format!("{variable}.log"));
        let output = command()
            .arg("unused-deps")
            .arg("--manifest-path")
            .arg(fixture.dir.path().join("Cargo.toml"))
            .args(["--package", "main"])
            .env(variable, &wrapper)
            .env("WRAPPER_LOG", &log)
            .output()
            .expect("failed to execute the binary");

        assert!(
            output.status.success(),
            "{variable} must remain in the compiler chain: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            fs::read_to_string(log)
                .expect("the chained wrapper must write its log")
                .contains("unused_crate_dependencies"),
            "{variable} must run behind the evidence wrapper and receive its lint arguments"
        );
    }
}

#[test]
fn a_workspace_wrapper_must_invoke_the_supplied_compiler_unchanged() {
    let fixture = Fixture::new(&[], "", "pub fn go() {}\n");
    let source = FORWARDING_WRAPPER.replace(
        "let args: Vec<_> = args.collect();",
        r#"let mut args: Vec<_> = args.collect();
    if std::env::var_os("CARGO_UNUSED_DEPS_INNER_COMPILER").is_some() {
        match std::env::var("TEST_UNUSED_DEPS_WRAPPER_MODE").as_deref() {
            Ok("skip") => return,
            Ok("alter") => args.push("--test".into()),
            _ => panic!("invalid fixture mode"),
        }
    }"#,
    );
    let wrapper = compile_wrapper(fixture.dir.path(), &source);
    for (mode, diagnostic) in [
        ("skip", "did not invoke the supplied compiler"),
        ("alter", "workspace wrapper changed compiler arguments"),
    ] {
        let output = command()
            .args(["unused-deps", "--manifest-path"])
            .arg(fixture.dir.path().join("Cargo.toml"))
            .args(["--package", "main"])
            .env("RUSTC_WORKSPACE_WRAPPER", &wrapper)
            .env("TEST_UNUSED_DEPS_WRAPPER_MODE", mode)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && stderr.contains(diagnostic), "{stderr}");
    }
}

#[test]
fn explicit_host_target_keeps_target_and_host_predicates_separate() {
    let fixture = Fixture::new(
        &["probe-on", "probe-off"],
        "[lib]\ndoctest = false\n\
         [target.'cfg(d2_probe_config)'.build-dependencies]\nprobe-on = { path = \"../probe-on\" }\n\
         [target.'cfg(not(d2_probe_config))'.build-dependencies]\nprobe-off = { path = \"../probe-off\" }\n\
         [target.'cfg(d2_probe_config)'.dependencies]\nprobe-on = { path = \"../probe-on\" }\n\
         [target.'cfg(not(d2_probe_config))'.dependencies]\nprobe-off = { path = \"../probe-off\" }\n",
        "",
    );
    let root = fixture.dir.path();
    let config = root.join(".cargo");
    fs::create_dir(&config).unwrap();
    let base = "[target.'cfg(any(unix, windows))']\nrustflags = [\"--cfg\", \"d2_probe_config\"]\n";
    let build_script = root.join("main").join("build.rs");
    let lib = root.join("main").join("src").join("lib.rs");
    let callers = "#[cfg(d2_probe_config)] probe_on::f(); #[cfg(not(d2_probe_config))] probe_off::f();";
    for (mode, build_dep, build_predicate) in [
        ("implicit", "probe-on", "cfg(d2_probe_config)"),
        ("environment", "probe-off", "cfg(not(d2_probe_config))"),
        ("file", "probe-off", "cfg(not(d2_probe_config))"),
        ("host-config", "probe-on", "cfg(d2_probe_config)"),
    ] {
        let contents = match mode {
            "file" => format!("[build]\ntarget = \"host-tuple\"\n{base}"),
            "host-config" => format!(
                "target-applies-to-host = false\n\
                 [unstable]\nhost-config = true\ntarget-applies-to-host = true\n\
                 [host]\nrustflags = [\"--cfg\", \"d2_probe_config\"]\n\
                 [build]\ntarget = \"host-tuple\"\n{base}"
            ),
            _ => base.into(),
        };
        fs::write(config.join("config.toml"), contents).unwrap();
        let check = || {
            let mut check = command();
            check
                .current_dir(root)
                .args(["unused-deps", "--package", "main"])
                .env_remove("RUSTFLAGS")
                .env_remove("CARGO_ENCODED_RUSTFLAGS")
                .env_remove("CARGO_BUILD_TARGET");
            if mode == "environment" {
                check.env("CARGO_BUILD_TARGET", "host-tuple");
            }
            check.output().unwrap()
        };
        fs::write(&build_script, format!("fn main() {{ {callers} }}")).unwrap();
        fs::write(&lib, format!("pub fn f() {{ {callers} }}")).unwrap();
        let output = check();
        assert!(output.status.success(), "{mode}: {}", String::from_utf8_lossy(&output.stderr));

        fs::write(&build_script, "fn main() {}").unwrap();
        let output = check();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{mode}: {stderr}");
        assert!(
            stderr.contains(&format!("target.'{build_predicate}'.build-dependencies] {build_dep}:")),
            "{stderr}"
        );
        assert!(stderr.contains("Found 1 dependency problem:"), "{stderr}");

        fs::write(&build_script, format!("fn main() {{ {callers} }}")).unwrap();
        fs::write(&lib, "").unwrap();
        let output = check();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{mode}: {stderr}");
        assert!(stderr.contains("target.'cfg(d2_probe_config)'.dependencies] probe-on:"), "{stderr}");
        assert!(stderr.contains("Found 1 dependency problem:"), "{stderr}");
    }
}

#[test]
fn ordinary_check_leaves_outer_wrappers_under_cargo_control() {
    let fixture = Fixture::new(&["dead"], &format!("[dependencies]\n{}", dep("dead")), "pub fn go() {}\n");
    let root = fixture.dir.path();
    let wrapper = compile_wrapper(root, FORWARDING_WRAPPER);
    let split = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--print", "split-debuginfo"])
        .output()
        .unwrap();
    assert!(split.status.success());
    let modes = String::from_utf8(split.stdout).unwrap();
    let chosen_mode = ["unpacked", "packed", "off"]
        .into_iter()
        .find(|mode| modes.lines().any(|line| line == *mode))
        .unwrap();
    let manifest = root.join("Cargo.toml");
    let contents = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!("{contents}\n[profile.dev]\nsplit-debuginfo = \"{chosen_mode}\"\n"),
    )
    .unwrap();
    for source in ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER", "config.toml"] {
        let log = root.join(format!("{source}.log"));
        let mut check = command();
        check
            .current_dir(root)
            .args(["unused-deps", "--package", "main"])
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .env("WRAPPER_LOG", &log);
        if source == "config.toml" {
            fs::create_dir(root.join(".cargo")).unwrap();
            let value = serde_json::to_string(&wrapper).unwrap();
            fs::write(root.join(".cargo").join(source), format!("[build]\nrustc-wrapper = {value}\n")).unwrap();
        } else {
            check.env(source, &wrapper);
        }
        let output = check.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{source}: {stderr}");
        assert!(stderr.contains("dead: no compiled unit loaded it"), "{source}: {stderr}");
        let forwarded = fs::read_to_string(log).unwrap();
        assert!(forwarded.contains("\"--crate-name\", \"main\""), "{source}: {forwarded}");
        assert!(
            forwarded.contains(&format!("\"split-debuginfo={chosen_mode}\"")),
            "{source}: {forwarded}"
        );
    }
}

#[test]
fn ordinary_check_uses_cargo_cfg_and_environment_from_included_configuration() {
    let fixture = Fixture::new(
        &["used", "dead"],
        &format!("[target.'cfg(d2_fixture)'.dependencies]\n{}{}", dep("used"), dep("dead")),
        "pub fn go() { assert_eq!(env!(\"D2_FIXTURE_ENV\"), \"from-config\"); used::f(); }\n",
    );
    let root = fixture.dir.path();
    let config = root.join(".cargo");
    fs::create_dir(&config).unwrap();
    fs::write(config.join("config.toml"), "include = [\"fixture.toml\"]\n").unwrap();
    let included = config.join("fixture.toml");
    fs::write(
        &included,
        "[env]\nD2_FIXTURE_ENV = \"from-config\"\n[target.'cfg(any(unix, windows))']\nrustflags = [\"--cfg\", \"d2_fixture\"]\n",
    )
    .unwrap();
    let check = || {
        command()
            .current_dir(root)
            .args(["unused-deps", "--package", "main"])
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .output()
            .unwrap()
    };
    let output = check();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("dead: no compiled unit loaded it"), "{stderr}");
    assert!(!stderr.contains("used: no compiled unit loaded it"), "{stderr}");

    fs::write(included, "[build]\nrustc-workspace-wrapper = \"must-not-be-bypassed\"\n").unwrap();
    let output = check();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("effective Cargo files configure a workspace rustc wrapper"),
        "{stderr}"
    );
}

fn inactive_target_dependencies_are_not_reported() {
    let report = shared_findings("inactive_target");

    assert!(
        report.is_empty(),
        "an inactive target dependency is outside the evidence scope: {report}"
    );
}

fn dependencies_required_by_features_are_not_reported() {
    let report = shared_findings("features");

    assert!(report.is_empty(), "dependencies referenced by features are load-bearing: {report}");
}

fn target_specific_findings_name_the_manifest_table() {
    let report = shared_findings("target_table");

    assert!(
        report.contains("target_table [target.'cfg(all())'.dependencies] target_table_dead"),
        "the report must identify the target table: {report}"
    );
    assert!(
        report.contains("remove it from [target.'cfg(all())'.dependencies]"),
        "the remediation must preserve the target predicate: {report}"
    );
    assert!(
        !report.contains("If only some platforms use it"),
        "a target-specific declaration is already platform-scoped: {report}"
    );
}

fn target_specific_misplaced_finding_preserves_the_predicate() {
    let report = shared_findings("target_misplaced");

    assert!(
        report.contains("target_misplaced [target.'cfg(all())'.dependencies] target_misplaced_helper: only development units load it"),
        "the finding must identify the source target table: {report}"
    );
    assert!(
        report.contains("review the normal scope"),
        "the finding must explain the affected scope: {report}"
    );
}

fn inactive_duplicate_does_not_hide_an_active_unused_declaration() {
    let report = shared_findings("duplicate_target");

    assert!(
        report.contains("[target.'cfg(all())'.dependencies] duplicate_target_dead: no compiled unit loaded it"),
        "{report}"
    );
    assert!(!report.contains("cfg(any())"), "{report}");
}

fn normal_and_build_duplicates_are_judged_from_independent_evidence() {
    let report = shared_findings("build_duplicate");

    assert!(
        report.contains("[dependencies] build_duplicate_helper: no compiled unit loaded it"),
        "the unused normal declaration must still be reported: {report}"
    );
    assert!(
        !report.contains("[build-dependencies] build_duplicate_helper:"),
        "the used build declaration must remain clean: {report}"
    );
}

fn shared_dev_edge_never_counts_as_plain_production_use() {
    for (package, misplaced, normal_unused, dev_unused) in [
        ("dev_edge_used", false, false, false),
        ("dev_edge_test", true, false, false),
        ("dev_edge_unused", false, true, true),
        ("dev_edge_not_test", false, false, true),
    ] {
        let report = shared_findings(package);
        assert_eq!(
            report.is_empty(),
            !(misplaced || normal_unused || dev_unused),
            "{package}: {report}"
        );
        assert_eq!(
            report.contains("[dependencies] alias: only development units load it"),
            misplaced,
            "{package}: {report}"
        );
        assert_eq!(
            report.contains("[dependencies] alias: no compiled unit loaded it"),
            normal_unused,
            "{package}: {report}"
        );
        assert_eq!(
            report.contains("[target.'cfg(all())'.dev-dependencies] alias: no compiled unit loaded it"),
            dev_unused,
            "{package}: {report}"
        );
    }
}

#[test]
fn filtered_success_does_not_claim_every_dependency_is_used() {
    let fixture = Fixture::new(&["dead"], &format!("[dependencies]\n{}", dep("dead")), "pub fn go() {}\n");
    // An unused dev-dependency of a package whose doctest cannot compile: a
    // misplaced-only check must not collect doctest evidence for it.
    write_package(
        fixture.dir.path(),
        "devdead",
        &format!("[dev-dependencies]\n{}", dep("dead")),
        &[("src/lib.rs", "/// ```rust\n/// this is not rust\n/// ```\npub fn go() {}\n")],
    );
    let workspace = fixture.dir.path().join("Cargo.toml");
    fs::write(
        &workspace,
        "[workspace]\nmembers = [\"main\", \"dead\", \"devdead\"]\nresolver = \"2\"\n",
    )
    .expect("failed to add the dev-only package to the workspace");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(&workspace)
        .args(["--workspace", "--check", "misplaced"])
        .output()
        .expect("failed to execute the binary");

    assert!(
        output.status.success(),
        "the unused-only findings were filtered out without collecting doctests: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No selected dependency problems found"),
        "unexpected stdout: {stdout}"
    );
    assert!(!stdout.contains("Every declared dependency"), "unexpected stdout: {stdout}");
}

fn a_dependency_only_tests_use_is_misplaced() {
    // Used from an integration test, never from the library.
    let report = shared_findings("tests_only");

    assert!(
        report.contains("tests_only_helper: only development units load it"),
        "a dependency used only by tests belongs in [dev-dependencies]: {report}"
    );
}

fn a_dependency_only_cfg_test_code_uses_is_misplaced() {
    // The `cfg(test)` unit of the library is the only user. Distinguishing it
    // from the plain library unit is what the report depends on.
    let report = shared_findings("cfg_test_only");

    assert!(
        report.contains("cfg_test_only_helper: only development units load it"),
        "cfg(test) use is development use: {report}"
    );
}

fn evidence_is_counted_per_target_not_per_package() {
    // A package with a library and two binaries. Each dependency is used in
    // production by exactly one target, so the *other* targets all report it
    // unused. Counting per package would convict them; counting per target and
    // taking the union does not.
    let report = shared_findings("per_target");

    assert!(
        !report.contains("per_target_lib"),
        "used by the library, reported unused by both binaries: {report}"
    );
    assert!(
        !report.contains("per_target_bin:"),
        "used by one binary, reported unused by the library and the other binary: {report}"
    );
    assert!(
        report.contains("per_target_bintest: only development units load it"),
        "used only by one binary's cfg(test) code: {report}"
    );
}

fn several_development_targets_each_testify_separately() {
    // Each dependency is used by exactly one development target, so every other
    // target reports it unused. Only the one nothing uses should be reported.
    let report = shared_findings("dev_targets");

    for used in ["dev_targets_a", "dev_targets_b", "dev_targets_bench", "dev_targets_example"] {
        assert!(
            !report.contains(&format!("[dev-dependencies] {used}:")),
            "{used} is used by one development target: {report}"
        );
    }
    assert!(
        report.contains("dev_targets_dead: no compiled unit loaded it"),
        "unexpected report: {report}"
    );
}

fn a_development_target_compiled_twice_is_counted_like_a_library() {
    // An example declared `test = true` is compiled twice, exactly as a library
    // is. Treating any report at all as "unused" would convict a dependency its
    // `cfg(test)` code uses, because the plain unit reports while the
    // test-profile unit does not.
    let report = shared_findings("twice");

    assert!(!report.contains("twice_cfg"), "the example's cfg(test) unit loaded it: {report}");
}

fn a_dependency_used_only_outside_cfg_test_is_not_misplaced() {
    // The `cfg(test)` unit is *not* a superset of the plain one: this
    // dependency is used from `#[cfg(not(test))]` code, so the plain unit uses
    // it and the `cfg(test)` unit reports it. Inferring "one report must be the
    // plain unit's" would move a production dependency to dev-dependencies.
    let report = shared_findings("not_cfg_test");

    assert!(
        !report.contains("not_cfg_test_prod"),
        "the library itself uses it, outside cfg(test): {report}"
    );
}

fn a_dependency_the_library_uses_is_not_reported() {
    let report = shared_findings("lib_uses");

    assert!(
        !report.contains("lib_uses_helper"),
        "a used dependency must not be reported: {report}"
    );
}

fn an_unused_build_dependency_is_reported() {
    let report = shared_findings("build_unused");

    assert!(
        report.contains("build_unused_dead: no compiled unit loaded it"),
        "unexpected report: {report}"
    );
    assert!(
        !report.contains("build_unused_used:"),
        "the build script's dependency is used: {report}"
    );
}

fn one_doctest_among_many_is_enough_to_spare_a_dependency() {
    // Every doctest is its own compilation with the dev-dependency in scope, so
    // the ones that do not mention it each report it unused. Treating any report
    // as proof of disuse would convict a dependency a single example needs --
    // which is what a real 175-doctest crate looked like. Repeated runs are
    // covered by `package_selection_limits_compile_evidence`.
    let report = shared_findings("many_doctests");

    assert!(
        !report.contains("many_doctests_once"),
        "one doctest out of three uses it, which is enough: {report}"
    );
}

fn a_dev_dependency_only_a_doctest_uses_is_not_reported() {
    // The case no other tool reaches: `--all-targets` never builds doctests, so
    // without the shim this dependency looks dead.
    let report = shared_findings("doctest_only");

    assert!(
        !report.contains("doctest_only_used"),
        "a dependency a doctest uses must not be reported: {report}"
    );
    assert!(
        report.contains("doctest_only_dead: no compiled unit loaded it"),
        "ignored and compile-fail snippets cannot establish use: {report}"
    );
}

#[test]
fn a_proc_macro_doctest_can_spare_a_dependency() {
    let dir = tempfile::tempdir().expect("failed to create temp dir");
    proc_macro_doctest_fixture(dir.path());
    let cargo_home = dir.path().join("cargo-home");
    assert_macro_streams(dir.path(), &cargo_home);

    let output = with_isolated_cargo(command(), &cargo_home)
        .current_dir(dir.path())
        .env("CARGO_TARGET_DIR", dir.path().join("checker"))
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(dir.path().join("Cargo.toml"))
        .args(["--package", "macro-fixture"])
        .output()
        .expect("failed to execute the binary");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("doctestdep: only development units load it"),
        "the normal dependency is used only for development: {stderr}"
    );
    assert!(
        !stderr.contains("doctestdep: no compiled unit loaded it"),
        "the proc-macro doctest used it: {stderr}"
    );
    assert!(stderr.contains("unused_alias: no compiled unit loaded it"), "{stderr}");
    assert!(!stderr.contains(" printer:"), "{stderr}");
    eprintln!("procedural macro stream fixture verified compiler noise, rustdoc extraction, and checker findings");
}

fn proc_macro_doctest_fixture(root: &Path) {
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"macro-fixture\", \"doctestdep\", \"printer\", \"unused-provider\"]\nresolver = \"2\"\n",
    )
    .expect("failed to write workspace manifest");

    let dependency = root.join("doctestdep");
    fs::create_dir_all(dependency.join("src")).expect("failed to create dependency source dir");
    fs::write(
        dependency.join("Cargo.toml"),
        "[package]\nname = \"doctestdep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("failed to write dependency manifest");
    fs::write(dependency.join("src/lib.rs"), "pub fn used() {}\n").expect("failed to write dependency source");

    let unused = root.join("unused-provider");
    fs::create_dir_all(unused.join("src")).unwrap();
    fs::write(
        unused.join("Cargo.toml"),
        "[package]\nname = \"unused-provider\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(unused.join("src/lib.rs"), "pub fn unused() {}\n").unwrap();

    let printer = root.join("printer");
    fs::create_dir_all(printer.join("src")).unwrap();
    fs::write(
        printer.join("Cargo.toml"),
        "[package]\nname = \"printer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nproc-macro = true\n",
    )
    .unwrap();
    fs::write(
        printer.join("src/lib.rs"),
        r#"extern crate proc_macro;
use proc_macro::TokenStream;
#[proc_macro_attribute]
pub fn print(context: TokenStream, item: TokenStream) -> TokenStream {
    println!("macro stdout {context}");
    println!("{{brace-leading macro stdout {context}");
    eprintln!("macro stderr {context}");
    eprintln!("{{brace-leading macro stderr {context}");
    item
}
"#,
    )
    .unwrap();

    let proc_macro = root.join("macro-fixture");
    fs::create_dir_all(proc_macro.join("src")).expect("failed to create proc-macro source dir");
    fs::write(
        proc_macro.join("Cargo.toml"),
        concat!(
            "[package]\nname = \"macro-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n",
            "[lib]\nproc-macro = true\n\n",
            "[dependencies]\ndoctestdep = { path = \"../doctestdep\" }\nprinter = { path = \"../printer\" }\n",
            "unused_alias = { package = \"unused-provider\", path = \"../unused-provider\" }\n",
        ),
    )
    .expect("failed to write proc-macro manifest");
    fs::write(
        proc_macro.join("src/lib.rs"),
        concat!(
            "extern crate proc_macro;\nuse proc_macro::TokenStream;\n\n",
            "#[cfg_attr(doc, printer::print(extraction))]\n#[cfg_attr(not(doc), printer::print(library))]\n",
            "/// ```rust\n/// #[printer::print(snippet)] fn local() { doctestdep::used(); }\n/// local();\n/// ```\n",
            "#[proc_macro]\npub fn fixture(_input: TokenStream) -> TokenStream { TokenStream::new() }\n",
        ),
    )
    .expect("failed to write proc-macro source");
}

fn assert_macro_streams(root: &Path, cargo_home: &Path) {
    let cargo = rustdoc().with_file_name(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    for (phase, args) in [("check", &["check"][..]), ("docs", &["test", "--doc"][..])] {
        let mut command = with_isolated_cargo(Command::new(&cargo), cargo_home);
        command
            .current_dir(root)
            .args(args)
            .args(["--package", "macro-fixture", "--message-format=json", "--target-dir"])
            .arg(root.join(phase));
        if phase == "docs" {
            command
                .env("RUSTC_BOOTSTRAP", "1")
                .args(["--", "-Z", "unstable-options", "--format=json"]);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{phase}: {}", String::from_utf8_lossy(&output.stderr));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let context = if phase == "docs" { "extraction" } else { "library" };
        for marker in ["macro stdout", "{brace-leading macro stdout"] {
            assert!(
                stdout.lines().any(|line| line == format!("{marker} {context}")),
                "{phase}: {stdout}"
            );
        }
        if phase == "docs" {
            assert!(
                stdout.lines().any(|line| {
                    serde_json::from_str::<serde_json::Value>(line).is_ok_and(|value| value["type"] == "suite" && value["event"] == "ok")
                }),
                "{stdout}"
            );
        }
    }
}

fn the_allow_list_suppresses_a_finding() {
    let report = shared_findings("allowed");

    assert!(
        !report.contains("allowed_dead: no compiled unit loaded"),
        "an allowed name is not reported: {report}"
    );
    assert!(
        !SHARED.stderr.contains("allow-list entry can be removed"),
        "a declared source suppression is not stale: {}",
        SHARED.stderr
    );
}

#[test]
fn no_package_selector_runs_only_the_catalog_check() {
    let fixture = Fixture::new(&["dead"], &format!("[dependencies]\n{}", dep("dead")), "pub fn go() {}\n");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .output()
        .expect("failed to execute the binary");

    // `dead` is unused, but only the manifest-only check was asked for, and it
    // has nothing to say about a member's own declarations.
    let report = String::from_utf8_lossy(&output.stderr);
    assert!(!report.contains("dead:"), "the catalog check does not judge declarations: {report}");
    assert!(output.status.success(), "the catalog is clean here");
}

#[test]
fn exclude_requires_workspace_selection() {
    let fixture = Fixture::new(&[], "", "pub fn go() {}\n");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--exclude", "main"])
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "--exclude without --workspace must be rejected");
    assert!(String::from_utf8_lossy(&output.stderr).contains("--workspace"));
}

#[test]
fn package_and_workspace_selection_conflict() {
    let fixture = Fixture::new(&[], "", "pub fn go() {}\n");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--workspace", "--package", "main"])
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "--workspace and --package must be rejected together");
}

#[test]
fn unknown_package_selection_fails_loudly() {
    let fixture = Fixture::new(&[], "", "pub fn go() {}\n");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "missing"])
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "an unknown package selector must be rejected");
    assert!(String::from_utf8_lossy(&output.stderr).contains("did not match any workspace member"));
}

#[test]
fn package_selection_limits_compile_evidence() {
    // `main` also carries `one_doctest_among_many_is_enough_to_spare_a_dependency`'s
    // doctests: its unused `dead` makes it accused, so every `main` run below
    // compiles doctest evidence afresh.
    let fixture = Fixture::new(
        &["dead", "usedonce"],
        &format!("[dependencies]\n{}\n[dev-dependencies]\n{}", dep("dead"), dep("usedonce")),
        &MANY_DOCTESTS.replace("many_doctests_once", "usedonce"),
    );
    let manifest = fixture.dir.path().join("Cargo.toml");

    let leaf = command()
        .args(["unused-deps", "--manifest-path"])
        .arg(&manifest)
        .args(["--package", "dead"])
        .output()
        .expect("failed to execute the binary");
    assert!(leaf.status.success(), "the unselected main package must not be judged");
    assert!(!String::from_utf8_lossy(&leaf.stderr).contains("dead: no compiled unit loaded"));
    assert!(String::from_utf8_lossy(&leaf.stdout).contains("in 1 package"));

    let main = command()
        .args(["unused-deps", "--manifest-path"])
        .arg(&manifest)
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary");
    assert!(!main.status.success(), "the selected main package contains an unused dependency");
    let report = String::from_utf8_lossy(&main.stderr);
    assert!(report.contains("dead: no compiled unit loaded"), "unexpected report: {report}");
    assert!(
        !report.contains("usedonce"),
        "one doctest out of three uses it, which is enough: {report}"
    );

    let repeated = command()
        .args(["unused-deps", "--manifest-path"])
        .arg(&manifest)
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary again");
    assert!(!repeated.status.success(), "a repeated analysis must retain the finding");
    let repeated = String::from_utf8_lossy(&repeated.stderr);
    assert!(
        repeated.contains("dead: no compiled unit loaded"),
        "a repeated analysis must retain the finding: {repeated}"
    );
    assert!(
        !repeated.contains("usedonce"),
        "a repeated run must compile fresh doctest evidence: {repeated}"
    );
}

#[test]
fn transitive_workspace_packages_are_not_treated_as_selected_roots() {
    let fixture = Fixture::new(
        &["middle", "leaf"],
        &format!("[dependencies]\n{}", dep("middle")),
        "pub fn go() { middle::f(); }\n",
    );
    fs::write(
        fixture.dir.path().join("middle/Cargo.toml"),
        concat!(
            "[package]\nname = \"middle\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n",
            "[dependencies]\nleaf = { path = \"../leaf\" }\n",
        ),
    )
    .expect("failed to add the middle package dependency");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary");

    assert!(
        output.status.success(),
        "the transitive middle package is outside the selected roots: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("middle [dependencies] leaf"));
}

#[test]
fn workspace_exclude_limits_compile_evidence() {
    let fixture = Fixture::new(&["dead"], &format!("[dependencies]\n{}", dep("dead")), "pub fn go() {}\n");
    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--workspace", "--exclude", "main", "--exclude", "optional"])
        .output()
        .expect("failed to execute the binary");

    assert!(output.status.success(), "the excluded main package must not be judged");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("dead: no compiled unit loaded"));
}

#[test]
fn package_checks_support_a_non_workspace_manifest() {
    let dir = TempDir::new().expect("failed to create temp dir");
    fs::create_dir_all(dir.path().join("src")).expect("failed to create source dir");
    fs::create_dir_all(dir.path().join("side/src")).expect("failed to create dependency source dir");
    fs::write(
        dir.path().join("Cargo.toml"),
        concat!(
            "[package]\nname = \"solo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n",
            "[package.metadata.unused-deps]\nallowed = [\"side\"]\n\n",
            "[dependencies]\nside = { path = \"side\" }\n",
        ),
    )
    .expect("failed to write manifest");
    fs::write(dir.path().join("src/lib.rs"), "pub fn go() {}\n").expect("failed to write source");
    fs::write(
        dir.path().join("side/Cargo.toml"),
        "[package]\nname = \"side\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("failed to write dependency manifest");
    fs::write(dir.path().join("side/src/lib.rs"), "pub fn side_effect() {}\n").expect("failed to write dependency source");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(dir.path().join("Cargo.toml"))
        .args(["--package", "solo"])
        .output()
        .expect("failed to execute the binary");

    assert!(output.status.success(), "package analysis should support a standalone crate");
    assert!(String::from_utf8_lossy(&output.stdout).contains("in 1 package"));
}

#[test]
fn a_failing_doctest_fails_evidence_collection() {
    let fixture = Fixture::new(
        &["dead"],
        &format!("[dependencies]\n{}", dep("dead")),
        "/// ```rust\n/// this is not rust\n/// ```\npub fn go() {}\n",
    );

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "invalid doctests must fail the check");
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed while collecting doctest evidence"));
}

#[test]
fn misplaced_finding_does_not_collect_unneeded_doctest_evidence() {
    let fixture = Fixture::new(
        &["helper"],
        &format!("[dependencies]\n{}", dep("helper")),
        "/// ```rust\n/// this is not rust\n/// ```\npub fn go() {}\n",
    )
    .with_file("tests/it.rs", "#[test]\nfn t() { helper::f(); }\n");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main", "--check", "misplaced"])
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "the selected misplaced finding fails the check");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("helper: only development units load it"),
        "unexpected report: {stderr}"
    );
    assert!(
        !stderr.contains("failed while collecting doctest evidence"),
        "doctests cannot change this verdict"
    );
}

#[test]
fn a_configured_workspace_wrapper_is_not_silently_replaced() {
    let fixture = Fixture::new(&["dead"], &format!("[dependencies]\n{}", dep("dead")), "pub fn go() {}\n");
    let caller = TempDir::new().expect("failed to create caller directory");
    fs::create_dir(caller.path().join(".cargo")).expect("failed to create caller Cargo config directory");
    fs::write(
        caller.path().join(".cargo").join("config.toml"),
        "[build]\nrustc-workspace-wrapper = \"workspace-wrapper\"\n",
    )
    .expect("failed to write caller Cargo configuration");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .current_dir(caller.path())
        .env_remove("RUSTC_BOOTSTRAP")
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "an unchainable configured wrapper must fail");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot safely interpose without bypassing it"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_cargo_home_workspace_wrapper_is_not_silently_replaced() {
    let fixture = Fixture::new(&["dead"], &format!("[dependencies]\n{}", dep("dead")), "pub fn go() {}\n");
    let caller = TempDir::new().expect("failed to create caller directory");
    let cargo_home = caller.path().join("cargo-home");
    fs::create_dir(&cargo_home).expect("failed to create Cargo home");
    fs::write(
        cargo_home.join("config.toml"),
        "[build]\nrustc-workspace-wrapper = \"workspace-wrapper\"\n",
    )
    .expect("failed to write Cargo home configuration");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .current_dir(caller.path())
        .env("CARGO_HOME", cargo_home)
        .env_remove("RUSTC_BOOTSTRAP")
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "an unchainable Cargo home wrapper must fail");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot safely interpose without bypassing it"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_package_that_does_not_compile_fails_evidence_collection() {
    let fixture = Fixture::new(&[], "", "this is not rust\n");
    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "an unbuildable package must fail the check");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("`cargo check` failed"));
    assert!(
        stderr.contains("this is not rust"),
        "the compiler diagnostic must be rendered: {stderr}"
    );
}
