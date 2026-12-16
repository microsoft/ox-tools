// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Integration tests for the checks that read compile evidence.
//!
//! These compile real fixtures, so they are slower than the manifest-only
//! tests and live in their own file to keep that cost visible.

// Miri cannot run these tests because they spawn subprocesses and use temp directories.
#![cfg(not(miri))]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "panic-on-failure idioms are appropriate in tests"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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

#[test]
fn a_bin_only_finding_does_not_try_to_compile_doctests() {
    let dir = TempDir::new().expect("failed to create temp dir");
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"dead\"]\nresolver = \"2\"\n",
    )
    .expect("failed to write workspace manifest");

    for (name, body, source) in [
        ("dead", "", "pub fn f() {}\n"),
        ("app", "[dependencies]\ndead = { path = \"../dead\" }\n", "fn main() {}\n"),
    ] {
        let crate_dir = dir.path().join(name);
        fs::create_dir_all(crate_dir.join("src")).expect("failed to create source dir");
        fs::write(
            crate_dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{body}"),
        )
        .expect("failed to write manifest");
        let source_name = if name == "app" { "main.rs" } else { "lib.rs" };
        fs::write(crate_dir.join("src").join(source_name), source).expect("failed to write source");
    }

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(dir.path().join("Cargo.toml"))
        .args(["--package", "app"])
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "the bin has an unused dependency");
    assert!(String::from_utf8_lossy(&output.stderr).contains("dead: no compiled unit loaded it"));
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
fn evidence_run_requires_collection_or_reconciliation() {
    let output = command().args(["unused-deps", "--evidence-run", "fixture"]).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--evidence-run requires --collect or --reconcile"));
}

#[test]
fn wrapper_records_only_successful_compilations_with_bound_outputs() {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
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

fn targetless_plain_fixture(root: &Path) {
    for (path, content) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"integration-only\", \"example-only\", \"mixed\", \"gated\", \"helper\", \"dead\"]\nresolver = \"2\"\n",
        ),
        (
            "integration-only/Cargo.toml",
            "[package]\nname = \"integration-only\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dev-dependencies]\nused_test = { package = \"helper\", path = \"../helper\" }\n\
             unused_test = { package = \"dead\", path = \"../dead\" }\n\
             [[test]]\nname = \"integration\"\npath = \"integration.rs\"\n",
        ),
        ("integration-only/integration.rs", "#[test] fn integration() { used_test::f(); }\n"),
        (
            "example-only/Cargo.toml",
            "[package]\nname = \"example-only\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dev-dependencies]\nused_example = { package = \"helper\", path = \"../helper\" }\n\
             [[example]]\nname = \"demo\"\npath = \"demo.rs\"\n",
        ),
        ("example-only/demo.rs", "fn main() { used_example::f(); }\n"),
        (
            "mixed/Cargo.toml",
            "[package]\nname = \"mixed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [lib]\ndoctest = false\n[features]\ncli = []\n\
             [[bin]]\nname = \"cli\"\npath = \"cli.rs\"\nrequired-features = [\"cli\"]\n",
        ),
        ("mixed/src/lib.rs", "pub fn f() {}\n"),
        ("mixed/cli.rs", "fn main() {}\n"),
        (
            "gated/Cargo.toml",
            "[package]\nname = \"gated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nhelper = { path = \"../helper\" }\n\
             [[bin]]\nname = \"inactive\"\npath = \"inactive.rs\"\nrequired-features = [\"helper/off\"]\n\
             [[example]]\nname = \"active\"\npath = \"active.rs\"\n",
        ),
        ("gated/inactive.rs", "compile_error!(\"the feature-gated binary was selected\");\n"),
        ("gated/active.rs", "fn main() { helper::f(); }\n"),
        (
            "helper/Cargo.toml",
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\noff = []\n",
        ),
        ("helper/src/lib.rs", "pub fn f() {}\n"),
        (
            "dead/Cargo.toml",
            "[package]\nname = \"dead\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("dead/src/lib.rs", "pub fn f() {}\n"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

#[test]
fn targetless_plain_phases_collect_and_reconcile_without_losing_all_targets_evidence() {
    let parent = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let root = parent.path().join("fixture");
    targetless_plain_fixture(&root);
    let cargo_home = parent.path().join("cargo-home");
    let check = |command, selection: &[&str]| {
        let mut command = with_isolated_cargo(command, &cargo_home);
        command
            .current_dir(&root)
            .env("CARGO_TARGET_DIR", parent.path().join("build"))
            .args(["unused-deps"])
            .args(selection);
        command
    };
    let assert_findings = |output: &std::process::Output, unused, misplaced| {
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(i32::from(unused || misplaced)), "{report}");
        assert_eq!(report.contains("unused_test: no compiled unit loaded it"), unused, "{report}");
        assert_eq!(report.contains("helper: only development units load it"), misplaced, "{report}");
        assert!(!report.contains(" used_test:") && !report.contains(" used_example:"), "{report}");
    };
    let mixed = ["--workspace", "--exclude", "helper", "--exclude", "dead"];
    for (selection, unused, misplaced) in [
        (&["--package", "integration-only"][..], true, false),
        (&["--package", "example-only"][..], false, false),
        (&["--package", "gated"][..], false, true),
        (&mixed[..], true, true),
    ] {
        assert_findings(&check(command(), selection).output().unwrap(), unused, misplaced);
    }
    eprintln!("targetless plain ordinary fixture verified integration-only, example-only, feature-gated, and mixed selections");

    // Coverage wraps the compiler; strict legs require the unwrapped nightly.
    let Some(host) = nightly_host().filter(|_| !cfg!(coverage_nightly)) else {
        return;
    };
    initialize_strict_fixture(&root);
    let artifact = parent.path().join("leg.json");
    let restricted = |name| {
        let mut selection = vec!["--workspace"];
        for package in ["integration-only", "example-only", "mixed", "gated", "helper", "dead"] {
            if package != name {
                selection.extend(["--exclude", package]);
            }
        }
        selection
    };
    for (selection, unused, misplaced, empty) in [
        (restricted("integration-only"), true, false, true),
        (restricted("example-only"), false, false, true),
        (restricted("gated"), false, true, true),
        (mixed.to_vec(), true, true, false),
    ] {
        let strict = || {
            let mut command = check(Command::new(binary()), &selection);
            command
                .env_remove("RUSTDOC")
                .env_remove("RUSTC_WRAPPER")
                .env_remove("RUSTFLAGS")
                .args(["--evidence-run", "targetless-plain"]);
            command
        };
        let collected = collect_fixture(strict(), &artifact);
        assert!(collected.status.success(), "{}", String::from_utf8_lossy(&collected.stderr));
        let bytes = fs::read(&artifact).unwrap();
        let leg: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let [plain, all] = leg["checks"].as_array().unwrap().as_slice() else {
            panic!("both phases must be published");
        };
        assert_eq!(plain["phase"], "plain");
        for field in ["expected", "observed", "harnesses"] {
            assert_eq!(plain[field].as_array().unwrap().is_empty(), empty || field == "harnesses");
        }
        assert_eq!(all["phase"], "all-targets");
        assert_ne!(all["observed"].as_array().unwrap().len(), 0);
        assert_findings(
            &reconcile_command(strict(), &host, &artifact, &bytes).output().unwrap(),
            unused,
            misplaced,
        );

        if !empty {
            let buckets = plain["expected"].as_array().unwrap();
            assert_eq!(buckets.len(), 2);
            assert!(buckets.iter().any(|bucket| bucket["job"]["consumer"]["target"]["name"] == "cli"));
        }
        reject_targetless_leg_changes(strict, &host, &artifact, &leg, empty);
        fs::remove_file(&artifact).unwrap();
    }
    eprintln!("targetless plain native evidence fixture verified independent reconciliation and tamper rejection");
}

fn reject_targetless_leg_changes(strict: impl Fn() -> Command, host: &str, artifact: &Path, leg: &serde_json::Value, empty: bool) {
    let reject = |damaged: serde_json::Value, diagnostic| {
        let bytes = serde_json::to_vec(&damaged).unwrap();
        fs::write(artifact, &bytes).unwrap();
        let result = reconcile_command(strict(), host, artifact, &bytes).output().unwrap();
        let report = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(2), "{report}");
        assert!(report.contains(diagnostic), "{report}");
    };
    let mut damaged = leg.clone();
    if empty {
        damaged["checks"][0]["observed"] = serde_json::json!([leg["checks"][1]["observed"][0]]);
        damaged["checks"][0]["observed"][0]["phase"] = "plain".into();
        reject(damaged, "empty Cargo plain plan");
        return;
    }

    damaged["checks"][0]["expected"] = serde_json::json!([]);
    damaged["checks"][0]["observed"] = serde_json::json!([]);
    reject(damaged, "published Plain plan differs from independent Cargo target/job coverage");

    let mut damaged = leg.clone();
    damaged["checks"].as_array_mut().unwrap().pop().unwrap();
    reject(damaged, "missing or unexpected compiler phase");

    let mut damaged = leg.clone();
    damaged["checks"][1]["observed"].as_array_mut().unwrap().pop().unwrap();
    reject(damaged, "compiler jobs do not cover the AllTargets Cargo plan multiset");

    let mut damaged = leg.clone();
    damaged["checks"][1]["harnesses"].as_array_mut().unwrap().pop().unwrap();
    reject(
        damaged,
        "published AllTargets plan differs from independent Cargo target/job coverage",
    );
}

#[test]
fn reconciliation_rejects_self_consistent_target_omissions() {
    let rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .arg("-vV")
        .output()
        .unwrap();
    assert!(rustc.status.success());
    let version = String::from_utf8(rustc.stdout).unwrap();
    let nightly = version
        .lines()
        .any(|line| line.starts_with("release: ") && line.contains("-nightly"));
    let triple = version.lines().find_map(|line| line.strip_prefix("host: ")).unwrap();
    let parent = tempfile::Builder::new()
        .prefix("strict-audit-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let fixture = parent.path().join("fixture");
    let artifacts = parent.path().join("artifacts");
    fs::create_dir(&fixture).unwrap();
    fs::create_dir(&artifacts).unwrap();
    shared_build_fixture(&fixture, triple);
    if nightly {
        let ordinary = command()
            .current_dir(&fixture)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO_TARGET_DIR", parent.path().join("ordinary-target"))
            .env("CARGO_BUILD_BUILD_DIR", parent.path().join("environment-build"))
            .args(["unused-deps", "--workspace", "--exclude", "helper"])
            .output()
            .unwrap();
        assert_eq!(ordinary.status.code(), Some(0), "{}", String::from_utf8_lossy(&ordinary.stderr));
        assert!(String::from_utf8_lossy(&ordinary.stdout).contains("No selected dependency problems"));
    }
    let artifact = artifacts.join("leg.json");
    let mut command = strict_command(&fixture);
    command.env_remove("RUSTC_WRAPPER").env_remove("CARGO_BUILD_BUILD_DIR");
    if !nightly {
        // Let Cargo report its configuration without changing rustc's stable identity.
        command.env("RUSTC_BOOTSTRAP", "1");
    }
    let collected = collect_fixture(command, &artifact);
    if !nightly {
        let stderr = String::from_utf8_lossy(&collected.stderr);
        assert_eq!(collected.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("matrix mode requires matching nightly rustc and rustdoc"),
            "{stderr}"
        );
        assert!(!artifact.exists());
        eprintln!("strict collection rejected stable rustc before publishing");
        return;
    }
    assert_eq!(collected.status.code(), Some(0), "{}", String::from_utf8_lossy(&collected.stderr));
    let original = fs::read(&artifact).unwrap();
    reconcile_fixture(&fixture, triple, &artifact, &original, 0, "No selected dependency problems");

    let evidence: serde_json::Value = serde_json::from_slice(&original).unwrap();
    assert_library_jobs_in_both_phases(&evidence);
    eprintln!("shared Cargo build directory fixture verified ordinary verdict and both strict library job multisets");
    reject_incompatible_checker_source(&fixture, triple, &artifact, evidence.clone());

    assert_native_build_script_profile(&evidence, triple);
    let harnesses = evidence["checks"][1]["harnesses"].as_array().unwrap();
    assert!(
        harnesses
            .iter()
            .any(|row| row["target"]["name"] == "app" && has_target(&row["target"], "bin"))
    );
    assert!(!harnesses.iter().any(|row| row["target"]["name"] == "no-harness"));
    for (phase, kind, expected) in [
        (0, "lib", "Plain"),
        (0, "bin", "Plain"),
        (1, "test", "AllTargets"),
        (1, "example", "AllTargets"),
        (1, "bench", "AllTargets"),
    ] {
        let mut omitted = evidence.clone();
        omit_target(&mut omitted["checks"][phase], kind);
        reconcile_fixture(
            &fixture,
            triple,
            &artifact,
            &serde_json::to_vec(&omitted).unwrap(),
            2,
            &format!("published {expected} plan differs from independent Cargo target/job coverage"),
        );
    }
    let mut omitted = evidence.clone();
    omit_library_harness(&mut omitted["checks"][1]);
    reconcile_fixture(
        &fixture,
        triple,
        &artifact,
        &serde_json::to_vec(&omitted).unwrap(),
        2,
        "published AllTargets plan differs from independent Cargo target/job coverage",
    );

    reject_missing_phases(&fixture, triple, &artifact, evidence);
    eprintln!("strict reconciliation fixture completed all assertions");
}

fn shared_build_fixture(fixture: &Path, triple: &str) {
    fs::create_dir(fixture.join(".cargo")).unwrap();
    fs::write(fixture.join(".cargo/config.toml"), "[build]\nbuild-dir = \"../configured-build\"\n").unwrap();
    strict_fixture(fixture, triple);
    fs::write(fixture.join("build.rs"), "fn main() {}\n").unwrap();
    let manifest = fixture.join("Cargo.toml");
    // Keep the normal library unit identical when the dev dependency activates.
    let contents = fs::read_to_string(&manifest).unwrap().replace(
        "alias = { package = \"helper\", path = \"helper\" }\n",
        "alias = { package = \"helper\", path = \"helper\", features = [\"dev\"] }\n",
    );
    fs::write(
        &manifest,
        format!(
            "{contents}\n[profile.dev.build-override]\ndebug = 2\nsplit-debuginfo = \"unpacked\"\n\
             [profile.test.build-override]\ndebug = 2\nsplit-debuginfo = \"unpacked\"\n",
        ),
    )
    .unwrap();
}

fn assert_library_jobs_in_both_phases(evidence: &serde_json::Value) {
    let library_jobs = evidence["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| {
            let library = |row: &&serde_json::Value| has_target(&row["job"]["consumer"]["target"], "lib");
            let mut expected = Vec::new();
            for bucket in check["expected"].as_array().unwrap().iter().filter(library) {
                let job = bucket["job"].to_string();
                for _ in 0..bucket["count"].as_u64().unwrap() {
                    expected.push(job.clone());
                }
            }
            let mut observed = check["observed"]
                .as_array()
                .unwrap()
                .iter()
                .filter(library)
                .map(|row| row["job"].to_string())
                .collect::<Vec<_>>();
            observed.sort_unstable();
            expected.sort_unstable();
            assert_eq!(observed, expected);
            observed
        })
        .collect::<Vec<_>>();
    let [plain, all_targets] = library_jobs.as_slice() else {
        panic!("expected exactly two check phases");
    };
    assert!(
        plain.iter().any(|job| all_targets.contains(job)),
        "expected the same library job to be captured in both phases"
    );
}

#[test]
fn panic_profile_jobs_keep_their_counts_and_requested_harness() {
    let Some(triple) = nightly_host() else {
        eprintln!("skipping panic profile fixture: matrix mode requires nightly rustc");
        return;
    };
    let parent = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let fixture = parent.path().join("fixture");
    let artifact = parent.path().join("leg.json");
    fs::create_dir(&fixture).unwrap();
    strict_fixture(&fixture, &triple);
    let manifest = fixture.join("Cargo.toml");
    let contents = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("{contents}\n[profile.dev]\npanic = \"abort\"\n")).unwrap();

    let ordinary = command()
        .current_dir(&fixture)
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", parent.path().join("ordinary-build"))
        .args(["unused-deps", "--workspace", "--exclude", "helper"])
        .output()
        .unwrap();
    assert_eq!(ordinary.status.code(), Some(0), "{}", String::from_utf8_lossy(&ordinary.stderr));
    assert!(String::from_utf8_lossy(&ordinary.stdout).contains("No selected dependency problems"));

    let mut strict = strict_command(&fixture);
    strict.env_remove("RUSTC_WRAPPER");
    let collected = collect_fixture(strict, &artifact);
    assert_eq!(collected.status.code(), Some(0), "{}", String::from_utf8_lossy(&collected.stderr));
    let original = fs::read(&artifact).unwrap();
    reconcile_fixture(&fixture, &triple, &artifact, &original, 0, "No selected dependency problems");
    let mut evidence: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let all_targets = &evidence["checks"][1];
    let library = |job: &serde_json::Value| has_target(&job["consumer"]["target"], "lib");
    let mut counts = all_targets["expected"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|bucket| library(&bucket["job"]))
        .map(|bucket| (job_panic(&bucket["job"]), bucket["count"].as_u64().unwrap()))
        .collect::<Vec<_>>();
    counts.sort_unstable();
    assert_eq!(counts, [("abort".into(), 1), ("unwind".into(), 2)]);

    let observed = all_targets["observed"].as_array().unwrap();
    let position = |kind, strategy, harness| {
        let matches = observed
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                has_target(&row["job"]["consumer"]["target"], kind) && job_panic(&row["job"]) == strategy && row["test_harness"] == harness
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let [index] = matches.as_slice() else {
            panic!("expected one {kind} {strategy} job with harness={harness}, got {matches:?}");
        };
        *index
    };
    let abort = position("lib", "abort", false);
    let harness = position("lib", "unwind", true);
    position("bin", "unwind", true); // This binary has test=false but is selected by --benches.
    let bench = position("bench", "unwind", false);
    assert_eq!(observed[bench]["test_compilation"], true);

    let mut omitted = evidence.clone();
    omitted["checks"][1]["observed"][harness]["test_harness"] = false.into();
    omitted["checks"][1]["harnesses"]
        .as_array_mut()
        .unwrap()
        .retain(|entry| !has_target(&entry["target"], "lib"));
    reconcile_fixture(
        &fixture,
        &triple,
        &artifact,
        &serde_json::to_vec(&omitted).unwrap(),
        2,
        "published AllTargets plan differs from independent Cargo target/job coverage",
    );

    let observed = evidence["checks"][1]["observed"].as_array_mut().unwrap();
    // Change only the role and corresponding declaration membership, not either
    // full job, its lint evidence, or any published count.
    let abort_members = observed[abort]["slots"][0]["members"].clone();
    let harness_members = observed[harness]["slots"][0]["members"].clone();
    for (index, test, members) in [(abort, true, harness_members), (harness, false, abort_members)] {
        observed[index]["test_compilation"] = test.into();
        observed[index]["test_harness"] = test.into();
        observed[index]["slots"][0]["members"] = members;
    }
    reconcile_fixture(
        &fixture,
        &triple,
        &artifact,
        &serde_json::to_vec(&evidence).unwrap(),
        2,
        "actual harness does not match the requested Cargo job bucket for app",
    );
}

fn job_panic(job: &serde_json::Value) -> String {
    let profile: serde_json::Value = serde_json::from_str(job["consumer"]["plan_profile"].as_str().unwrap()).unwrap();
    profile["panic"].as_str().unwrap().to_owned()
}

fn reject_incompatible_checker_source(fixture: &Path, triple: &str, artifact: &Path, mut leg: serde_json::Value) {
    let checker_source = leg["inputs"]["checker_source"].as_str().unwrap();
    let mut different_source = "0".repeat(64);
    if checker_source == different_source {
        different_source.replace_range(..1, "1");
    }
    leg["inputs"]["checker_source"] = different_source.into();
    reconcile_fixture(
        fixture,
        triple,
        artifact,
        &serde_json::to_vec(&leg).unwrap(),
        2,
        "incompatible dependency audit evidence",
    );
}

fn assert_native_build_script_profile(evidence: &serde_json::Value, triple: &str) {
    let split = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--target", triple, "--print", "split-debuginfo"])
        .output()
        .unwrap();
    assert!(split.status.success());
    let split = String::from_utf8(split.stdout).unwrap();
    let expected_split = ["off", "packed", "unpacked"]
        .into_iter()
        .find(|mode| split.lines().any(|line| line == *mode))
        .unwrap();
    let profile = evidence["checks"][0]["expected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|bucket| &bucket["job"]["consumer"])
        .find(|consumer| consumer["mode"] == "build" && has_target(&consumer["target"], "custom-build"))
        .unwrap();
    let profile: serde_json::Value = serde_json::from_str(profile["plan_profile"].as_str().unwrap()).unwrap();
    assert_eq!(profile["debuginfo"], 2, "{profile}");
    assert_eq!(profile["split_debuginfo"], expected_split, "{profile}");
}

#[test]
fn rustc_reports_compile_time_environment_and_target_split_debuginfo() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let source = dir.path().join("probe.rs");
    let dep_info = dir.path().join("probe.d");
    fs::write(
        &source,
        "const _: &str = env!(\"AUDIT_PROBE_VALUE\");\n\
         const _: Option<&str> = option_env!(\"AUDIT_PROBE_EMPTY\");\n\
         const _: Option<&str> = option_env!(\"AUDIT_PROBE_UNSET\");\n",
    )
    .unwrap();
    let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let version = Command::new(&compiler).arg("-vV").output().unwrap();
    assert!(version.status.success());
    let version = String::from_utf8(version.stdout).unwrap();
    eprintln!("{version}");
    let host = version.lines().find_map(|line| line.strip_prefix("host: ")).unwrap();
    let output = Command::new(&compiler)
        .current_dir(dir.path())
        .args(["--crate-type=lib", "--emit=dep-info=probe.d", "probe.rs"])
        .env("AUDIT_PROBE_VALUE", "a=b\\c\nnext\rreturn")
        .env("AUDIT_PROBE_EMPTY", "")
        .env_remove("AUDIT_PROBE_UNSET")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = fs::read_to_string(dep_info).unwrap();
    for record in [
        "# env-dep:AUDIT_PROBE_VALUE=a=b\\\\c\\nnext\\rreturn",
        "# env-dep:AUDIT_PROBE_EMPTY=",
        "# env-dep:AUDIT_PROBE_UNSET",
    ] {
        assert!(text.lines().any(|line| line == record), "{text:?}");
    }
    for target in [host, "x86_64-apple-darwin", "x86_64-pc-windows-msvc"] {
        let output = Command::new(&compiler)
            .args(["--target", target, "--print", "split-debuginfo"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let modes = String::from_utf8(output.stdout).unwrap();
        assert!(modes.lines().any(|line| matches!(line, "off" | "packed" | "unpacked")));
        eprintln!("{target}: {:?}", modes.lines().collect::<Vec<_>>());
    }
}

#[test]
fn strict_sources_must_belong_to_the_git_inventory() {
    let rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .arg("-vV")
        .output()
        .unwrap();
    assert!(rustc.status.success());
    let version = String::from_utf8(rustc.stdout).unwrap();
    if !version
        .lines()
        .any(|line| line.starts_with("release: ") && line.contains("-nightly"))
        || std::env::var_os("RUSTC_WRAPPER").is_some_and(|wrapper| !wrapper.is_empty())
    {
        eprintln!("skipping strict source fixture: matrix mode requires unwrapped nightly rustc");
        return;
    }
    let triple = version.lines().find_map(|line| line.strip_prefix("host: ")).unwrap();
    let parent = tempfile::Builder::new()
        .prefix("strict-sources-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let fixture = parent.path().join("fixture");
    fs::create_dir(&fixture).unwrap();
    strict_fixture(&fixture, triple);
    let artifact = parent.path().join("leg.json");
    let collect = || {
        strict_command(&fixture)
            .arg("--collect")
            .arg(&artifact)
            .args(["--publisher-job", "native"])
            .output()
            .unwrap()
    };
    let root = fixture.join("src/lib.rs");
    let original = fs::read_to_string(&root).unwrap();
    let tracked = fixture.join("src/with spaces.txt");
    fs::write(&tracked, "initial content\n").unwrap();
    let added = Command::new("git")
        .current_dir(&fixture)
        .args(["add", "--", "src/with spaces.txt"])
        .output()
        .unwrap();
    assert!(added.status.success(), "{}", String::from_utf8_lossy(&added.stderr));
    fs::write(fixture.join(".gitignore"), "/src/ignored-*\n").unwrap();
    fs::write(fixture.join("src/ignored-input.txt"), "not inventoried").unwrap();
    let includes = format!("{original}\nconst _: &[u8] = include_bytes!(\"with spaces.txt\");\n");
    fs::write(&root, &includes).unwrap();
    let collected = collect();
    assert_eq!(collected.status.code(), Some(0), "{}", String::from_utf8_lossy(&collected.stderr));
    let bytes = fs::read(&artifact).unwrap();
    reconcile_fixture(&fixture, triple, &artifact, &bytes, 0, "No selected dependency problems");
    fs::write(&tracked, "initial content\r\n").unwrap();
    reconcile_fixture(&fixture, triple, &artifact, &bytes, 2, "incompatible dependency audit evidence");
    fs::remove_file(&artifact).unwrap();
    let recollected = collect();
    assert_eq!(
        recollected.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&recollected.stderr)
    );
    let before: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let after: serde_json::Value = serde_json::from_slice(&fs::read(&artifact).unwrap()).unwrap();
    assert_eq!(before["inputs"]["commit"], after["inputs"]["commit"]);
    assert_eq!(before["inputs"]["dirty"], true);
    assert_eq!(before["inputs"]["dirty"], after["inputs"]["dirty"]);
    assert_ne!(before["inputs"]["tree"], after["inputs"]["tree"]);
    fs::remove_file(&artifact).unwrap();

    let rejects = |path: &str, phase: &str| {
        let output = collect();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains(path) && stderr.contains(phase) && stderr.contains("is not in the Git input inventory"),
            "{stderr}"
        );
        assert!(!artifact.exists());
    };
    fs::write(
        &root,
        format!("{includes}\nconst _: &[u8] = include_bytes!(\"ignored-input.txt\");\n"),
    )
    .unwrap();
    rejects("ignored-input.txt", "source evidence for compiler target");

    fs::write(&root, &includes).unwrap();
    let manifest = fixture.join("helper/Cargo.toml");
    let original_manifest = fs::read_to_string(&manifest).unwrap();
    fs::write(fixture.join("src/ignored-lib.rs"), "pub fn use_me() {}\n").unwrap();
    fs::write(&manifest, original_manifest.replace("../shared-helper.rs", "../src/ignored-lib.rs")).unwrap();
    rejects("ignored-lib.rs", "source evidence for compiler target helper");

    fs::write(&manifest, &original_manifest).unwrap();
    let ignored = dunce::canonicalize(fixture.join("src/ignored-input.txt")).unwrap();
    let ignored = ignored.to_str().unwrap();
    fs::write(
        &root,
        format!("{includes}\n/// ```rust\n/// let _ = include_str!({ignored:?});\n/// ```\npub fn doctest_only() {{}}\n"),
    )
    .unwrap();
    rejects("ignored-input.txt", "source evidence for doctest start-");
}

#[test]
fn strict_matrix_rejects_ignored_local_manifests_before_dispatch() {
    let Some(triple) = nightly_host() else {
        return;
    };
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let root = dir.path().join("fixture");
    let switch = "[package]\nname = \"switch\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    for (path, contents) in [
        (
            "Cargo.toml",
            concat!(
                "[workspace]\nmembers = [\"switch\"]\nexclude = [\"helper\"]\nresolver = \"2\"\n",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                "[lib]\ndoctest = false\n",
                "[dependencies]\nswitch = { path = \"switch\" }\nhelper = { path = \"helper\" }\n",
            ),
        ),
        (".gitignore", "/switch/Cargo.toml\n/helper/Cargo.toml\n"),
        ("src/lib.rs", "pub fn example() { switch::choose!(_, helper::used()); }\n"),
        (
            "helper/Cargo.toml",
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("helper/src/lib.rs", "pub fn used() {}\n"),
        ("switch/Cargo.toml", switch),
        (
            "switch/src/lib.rs",
            "#[macro_export]\nmacro_rules! choose { ($value:expr, $used:expr) => { $used }; (_, $used:expr) => { () }; }\n",
        ),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    initialize_strict_fixture(&root);

    let command = || {
        let mut command = with_isolated_cargo(command(), &dir.path().join("cargo-home"));
        command
            .current_dir(&root)
            .env("CARGO_TARGET_DIR", dir.path().join("build"))
            .arg("unused-deps");
        command
    };
    let strict = || {
        let mut command = command();
        command
            .env_remove("RUSTDOC")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTFLAGS")
            .args(["--workspace", "--exclude", "switch", "--evidence-run", "coverage"]);
        command
    };
    let ordinary = || command().args(["--package", "app"]).output().unwrap();
    let control = dir.path().join("control.json");
    let collected = collect_fixture(strict(), &control);
    assert_eq!(collected.status.code(), Some(0), "{}", String::from_utf8_lossy(&collected.stderr));
    let clean = ordinary();
    assert_eq!(clean.status.code(), Some(0), "{}", String::from_utf8_lossy(&clean.stderr));

    // Keep an inventoried control leg and remove only the unselected producer's
    // manifest from the inventory. The source and locked resolution are unchanged.
    let manifest = "switch/Cargo.toml";
    let git = |args: &[&str]| {
        let output = Command::new("git").current_dir(&root).args(args).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["rm", "--cached", "--", manifest]);
    let leg = dir.path().join("ignored.json");
    let collected = collect_fixture(strict(), &leg);
    // On a regression, try reconciling the leg actually produced with the ignored manifest.
    let candidate = if leg.exists() { &leg } else { &control };

    fs::write(root.join(manifest), switch.replace("2024", "2021")).unwrap();
    let unused = ordinary();
    let stderr = String::from_utf8_lossy(&unused.stderr);
    assert_eq!(unused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("helper: no compiled unit loaded it"), "{stderr}");

    let bytes = fs::read(candidate).unwrap();
    let reconciled = reconcile_command(strict(), &triple, candidate, &bytes).output().unwrap();
    for (mode, output) in [("collect", &collected), ("reconcile", &reconciled)] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.code() == Some(2)
                && stderr.contains("switch")
                && stderr.contains("Cargo.toml")
                && stderr.contains("is not in the Git input inventory"),
            "{mode}: {} {stderr}\ncollect: {} {} \nreconcile: {} {}",
            output.status,
            collected.status,
            String::from_utf8_lossy(&collected.stderr),
            reconciled.status,
            String::from_utf8_lossy(&reconciled.stderr),
        );
    }
    assert!(!leg.exists());

    fs::write(root.join(manifest), switch).unwrap();
    git(&["add", "--force", "--", manifest]);
    git(&["rm", "--cached", "--", "helper/Cargo.toml"]);
    let collected = collect_fixture(strict(), &leg);
    let stderr = String::from_utf8_lossy(&collected.stderr);
    assert_eq!(collected.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("helper") && stderr.contains("Cargo.toml") && stderr.contains("is not in the Git input inventory"),
        "{stderr}"
    );
    assert!(!leg.exists());
}

#[test]
fn strict_sources_reject_environment_selectors_without_publishing() {
    let Some(triple) = nightly_host() else {
        eprintln!("skipping strict environment fixture: matrix mode requires nightly rustc");
        return;
    };
    let parent = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let fixture = parent.path().join("fixture");
    fs::create_dir(&fixture).unwrap();
    strict_fixture(&fixture, &triple);
    fs::write(fixture.join("src/selector-used.rs"), "alias::use_me()").unwrap();
    fs::write(fixture.join("src/selector-unused.rs"), "()").unwrap();
    let added = Command::new("git")
        .current_dir(&fixture)
        .args(["add", "--", "src/selector-used.rs", "src/selector-unused.rs"])
        .output()
        .unwrap();
    assert!(added.status.success(), "{}", String::from_utf8_lossy(&added.stderr));
    let root = fixture.join("src/lib.rs");
    let artifact = parent.path().join("leg.json");
    let rejects = |value: Option<&str>, expected: &str| {
        assert!(!artifact.exists());
        let mut command = strict_command(&fixture);
        command.env_remove("AUDIT_SOURCE");
        if let Some(value) = value {
            command.env("AUDIT_SOURCE", value);
        }
        let output = collect_fixture(command, &artifact);
        let messages = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert_eq!(output.status.code(), Some(2), "{messages}");
        assert!(messages.contains(expected), "{messages}");
        for secret in ["selector-used.rs", "selector-unused.rs", "wrong-locked-package", "snippet-secret"] {
            assert!(!messages.contains(secret), "{messages}");
        }
        assert!(!messages.contains("process didn't exit successfully"), "{messages}");
        assert!(!artifact.exists(), "{messages}");
        messages
    };
    let unsupported = "rejects unsupported, malformed, or conflicting rustc environment dependencies";
    fs::write(&root, "pub fn use_me() { include!(env!(\"AUDIT_SOURCE\")); }\n").unwrap();
    for selected in ["selector-used.rs", "selector-unused.rs"] {
        rejects(Some(selected), unsupported);
    }
    fs::write(&root, "const _: Option<&str> = option_env!(\"AUDIT_SOURCE\");\n").unwrap();
    rejects(None, unsupported);
    rejects(Some(""), unsupported);

    fs::write(
        &root,
        "/// ```rust\n/// let _ = env!(\"AUDIT_SOURCE\");\n/// ```\npub fn use_me() { alias::use_me(); }\n",
    )
    .unwrap();
    rejects(Some("snippet-secret"), unsupported);

    let metadata_reads = concat!(
        "const _: &str = env!(\"CARGO_PKG_NAME\");\n",
        "const _: &str = env!(\"CARGO_PKG_VERSION\");\n",
        "pub fn use_me() { alias::use_me(); }\n",
    );
    fs::write(&root, metadata_reads).unwrap();
    let collected = collect_fixture(strict_command(&fixture), &artifact);
    assert_eq!(collected.status.code(), Some(0), "{}", String::from_utf8_lossy(&collected.stderr));
    let bytes = fs::read(&artifact).unwrap();
    reconcile_fixture(&fixture, &triple, &artifact, &bytes, 0, "No selected dependency problems");
    fs::remove_file(&artifact).unwrap();

    let script = fixture.join("build.rs");
    fs::write(&script, "fn main() { let _ = env!(\"CARGO_MANIFEST_DIR\"); }\n").unwrap();
    let ordinary = command()
        .current_dir(&fixture)
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", parent.path().join("ordinary-build"))
        .args(["unused-deps", "--package", "app"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&ordinary.stdout);
    assert_eq!(
        ordinary.status.code(),
        Some(0),
        "{stdout}\n{}",
        String::from_utf8_lossy(&ordinary.stderr)
    );
    assert!(stdout.contains("No selected dependency problems found"), "{stdout}");
    let messages = rejects(None, unsupported);
    assert!(messages.contains("`cargo check` failed"), "{messages}");

    fs::remove_file(&script).unwrap();
    fs::write(
        &root,
        "/// ```rust\n/// let _ = env!(\"CARGO_MANIFEST_DIR\");\n/// ```\npub fn use_me() { alias::use_me(); }\n",
    )
    .unwrap();
    let messages = rejects(None, unsupported);
    assert!(messages.contains("failed while collecting doctest evidence"), "{messages}");

    fs::write(&root, metadata_reads).unwrap();
    fs::write(
        &script,
        "fn main() { println!(\"cargo:rustc-env=CARGO_PKG_NAME=wrong-locked-package\"); }\n",
    )
    .unwrap();
    rejects(None, "CARGO_PKG_NAME does not match locked Cargo package metadata");
    eprintln!("strict environment fixture completed all assertions");
}

#[test]
fn selected_library_is_checked_and_built_for_a_build_script() {
    let parent = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let root = parent.path().join("fixture");
    let target_dir = parent.path().join("target");
    let artifact = parent.path().join("leg.json");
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

    // Coverage wraps the compiler; the strict artifact requires an unwrapped nightly.
    if nightly_rustc() && !cfg!(coverage_nightly) {
        initialize_strict_fixture(&root);
        let collected = check()
            .env_remove("RUSTC_BOOTSTRAP")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTFLAGS")
            .args(["--evidence-run", "compile-modes", "--publisher-job", "native", "--collect"])
            .arg(&artifact)
            .output()
            .unwrap();
        assert!(collected.status.success(), "{}", String::from_utf8_lossy(&collected.stderr));
        let leg: serde_json::Value = serde_json::from_slice(&fs::read(&artifact).unwrap()).unwrap();
        assert_mode_buckets(&leg);
        eprintln!("compile-mode fixture verified both Cargo job multisets");
    }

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

fn nightly_rustc() -> bool {
    nightly_host().is_some()
}

fn nightly_host() -> Option<String> {
    let rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .arg("-vV")
        .output()
        .unwrap();
    assert!(rustc.status.success());
    let version = String::from_utf8(rustc.stdout).unwrap();
    version
        .lines()
        .any(|line| line.starts_with("release: ") && line.contains("-nightly"))
        .then(|| version.lines().find_map(|line| line.strip_prefix("host: ")).unwrap().to_owned())
}

fn assert_mode_buckets(leg: &serde_json::Value) {
    for phase in leg["checks"].as_array().unwrap() {
        let rows = phase["observed"].as_array().unwrap();
        let buckets = phase["expected"].as_array().unwrap();
        let mut total = 0;
        let mut helper_check = 0;
        let mut helper_build = 0;
        let mut helper_checks = Vec::new();
        let mut helper_build_job = None;
        for bucket in buckets {
            let job = &bucket["job"];
            let count = rows.iter().filter(|row| row["job"] == *job).count();
            assert_eq!(count as u64, bucket["count"].as_u64().unwrap(), "{job}");
            total += count;
            if job["consumer"]["target"]["name"] == "helper" {
                match job["consumer"]["mode"].as_str().unwrap() {
                    "check" => {
                        helper_check += count;
                        helper_checks.push(job);
                    }
                    "build" => {
                        helper_build += count;
                        helper_build_job = Some(job);
                    }
                    mode => panic!("unexpected helper mode {mode}"),
                }
            }
        }
        assert_eq!(rows.len(), total);
        assert_eq!(helper_build, 1);
        let built = helper_build_job.unwrap();
        assert!(
            helper_checks.iter().any(|checked| {
                ["target", "features", "profile", "platform"]
                    .iter()
                    .all(|field| checked["consumer"][field] == built["consumer"][field])
                    && checked["edges"] == built["edges"]
            }),
            "fixture must collide on the old consumer match fields"
        );
        let all_targets = phase["phase"] == "all-targets";
        assert_eq!(helper_check, if all_targets { 2 } else { 1 }, "{phase}");
        assert_eq!(
            rows.iter()
                .filter(|row| row["job"]["consumer"]["target"]["name"] == "helper" && row["test_harness"] == true)
                .count(),
            usize::from(all_targets),
        );
    }
}

fn omit_library_harness(phase: &mut serde_json::Value) {
    // Both otherwise indistinguishable lib compilations share one bucket.
    let job = phase["observed"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["test_harness"] == true && has_target(&job["job"]["consumer"]["target"], "lib"))
        .unwrap()["job"]
        .clone();
    let bucket = phase["expected"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|bucket| bucket["job"] == job)
        .unwrap();
    assert_eq!(bucket["count"], 2);
    bucket["count"] = 1.into();
    phase["observed"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["job"] != job || row["test_harness"] != true);
    phase["harnesses"]
        .as_array_mut()
        .unwrap()
        .retain(|row| !has_target(&row["target"], "lib"));
    renumber_jobs(phase);
}

fn reject_missing_phases(fixture: &Path, triple: &str, artifact: &Path, mut evidence: serde_json::Value) {
    let mut omitted = evidence.clone();
    omitted["checks"].as_array_mut().unwrap().pop().unwrap();
    reconcile_fixture(
        fixture,
        triple,
        artifact,
        &serde_json::to_vec(&omitted).unwrap(),
        2,
        "compiler phase",
    );

    assert_eq!(evidence["doctests"][0]["completed"], 1);
    evidence["doctests"][0]["observed"] = serde_json::json!([]);
    reconcile_fixture(
        fixture,
        triple,
        artifact,
        &serde_json::to_vec(&evidence).unwrap(),
        2,
        "incomplete rustdoc coverage",
    );
    evidence["doctests"] = serde_json::json!([]);
    reconcile_fixture(
        fixture,
        triple,
        artifact,
        &serde_json::to_vec(&evidence).unwrap(),
        2,
        "doctest coverage differs",
    );
}

fn strict_fixture(root: &Path, triple: &str) {
    let manifest = format!(
        r#"
[workspace]
members = ["helper"]
resolver = "2"
[package]
name = "app"
version = "0.1.0"
edition = "2021"
[features]
extra = []
[dependencies]
alias = {{ package = "helper", path = "helper" }}
[target.{triple}.dev-dependencies]
alias = {{ package = "helper", path = "helper", features = ["dev"] }}
[[bin]]
name = "app"
test = false
[[bin]]
name = "no-harness"
test = false
bench = false
[[example]]
name = "example"
required-features = ["extra"]
[[example]]
name = "inactive"
required-features = ["alias/never"]
[[bench]]
name = "bench"
harness = false
"#
    );
    fs::write(root.join("Cargo.toml"), manifest).unwrap();
    for (path, source) in [
        (
            "helper/Cargo.toml",
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [lib]\npath = \"../shared-helper.rs\"\n[features]\ndev = []\nnever = []\n",
        ),
        ("shared-helper.rs", "pub fn use_me() {}\n"),
        (
            "src/lib.rs",
            "/// ```rust\n/// app::use_me();\n/// ```\npub fn use_me() { alias::use_me(); }\n",
        ),
        ("src/main.rs", "fn main() { alias::use_me(); }\n"),
        ("src/bin/no-harness.rs", "fn main() { alias::use_me(); }\n"),
        ("examples/example.rs", "fn main() { alias::use_me(); }\n"),
        ("examples/inactive.rs", "compile_error!(\"inactive target was selected\");\n"),
        ("tests/integration.rs", "#[test] fn integration() { alias::use_me(); }\n"),
        ("benches/bench.rs", "fn main() { alias::use_me(); }\n"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    initialize_strict_fixture(root);
}

fn initialize_strict_fixture(root: &Path) {
    let locked = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .current_dir(root)
        .args(["generate-lockfile", "--offline"])
        .output()
        .unwrap();
    assert!(locked.status.success(), "{}", String::from_utf8_lossy(&locked.stderr));

    for args in [
        &["init", "--template="][..],
        &["config", "--local", "user.name", "Strict Audit Fixture"],
        &["config", "--local", "user.email", "strict-audit@example.invalid"],
        &["config", "--local", "commit.gpgSign", "false"],
        &["remote", "add", "origin", "https://example.invalid/strict-audit.git"],
        &["add", "--force", "--", "."],
        &["-c", "core.hooksPath=.git/hooks", "commit", "-m", "Add strict audit fixture"],
    ] {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .expect("failed to launch Git for the strict audit fixture");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }
}

fn strict_command(fixture: &Path) -> Command {
    let mut command = Command::new(binary());
    command
        .current_dir(fixture)
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", fixture.with_file_name("build"))
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTFLAGS")
        .args(["unused-deps", "--workspace", "--exclude", "helper", "--evidence-run", "coverage"]);
    command
}

fn reconcile_fixture(fixture: &Path, triple: &str, artifact: &Path, bytes: &[u8], code: i32, expected: &str) {
    fs::write(artifact, bytes).unwrap();
    let mut command = strict_command(fixture);
    command.env_remove("RUSTC_WRAPPER");
    let result = reconcile_command(command, triple, artifact, bytes).output().unwrap();
    let messages = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(result.status.code(), Some(code), "{messages}");
    assert!(messages.contains(expected), "{messages}");
}

fn reconcile_command(mut command: Command, triple: &str, artifact: &Path, bytes: &[u8]) -> Command {
    use std::fmt::Write as _;

    use sha2::{Digest as _, Sha256};
    let mut checksum = String::new();
    for byte in Sha256::digest(bytes) {
        write!(checksum, "{byte:02x}").unwrap();
    }
    command.arg("--reconcile").arg(artifact).args([
        "--require-native",
        triple,
        "--require-job",
        "native",
        "--require-checksum",
        &checksum,
    ]);
    command
}

#[test]
fn matrix_rejects_unattested_cargo_host_rustflags() {
    let Some(host) = nightly_host() else {
        eprintln!("skipping host rustflags fixture: matrix mode requires nightly rustc");
        return;
    };

    let rustc = host_rustflags_rustc();
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let fixture = dir.path().join("fixture");
    let cargo_home = dir.path().join("cargo-home");
    fs::create_dir(&cargo_home).unwrap();
    host_rustflags_fixture(&fixture);

    let host_env = "CARGO_HOST_RUSTFLAGS";
    let triple_env = format!("CARGO_HOST_{}_RUSTFLAGS", host.replace('-', "_").to_ascii_uppercase());
    let command = |flags: &str| {
        let mut invocation = host_rustflags_command(&fixture, &cargo_home, &rustc, flags, &triple_env);
        invocation.env_remove("RUSTC_WRAPPER");
        invocation
    };
    let config = |host_settings: &str| write_host_rustflags_config(&cargo_home, host_settings);
    let artifact = dir.path().join("leg.json");
    let rejected = dir.path().join("rejected.json");
    let generic = "[host]\nrustflags = [\"--cfg\", \"audit_use\"]\n";
    let matching = format!("[host.{host}]\nrustflags = \"--cfg audit_use\"\n");
    let matching_table = format!("[host.{host}]\n");
    let marker = "--cfg audit_use";
    let cpu = "-C target-cpu=generic";
    let equivalent = format!("[host]\nrustflags = \"{cpu}\"\n[host.{host}]\nrustflags = [\"-C\", \"target-cpu=generic\"]\n");

    config("");
    let clean = collect_fixture(command(""), &artifact);
    assert_eq!(clean.status.code(), Some(0), "{}", String::from_utf8_lossy(&clean.stderr));
    let original = fs::read(&artifact).unwrap();

    for (settings, env, flags) in [
        (generic, None, ""),
        (&matching, None, ""),
        ("", Some((host_env, marker)), ""),
        (&matching_table, Some((triple_env.as_str(), marker)), ""),
        (&format!("{generic}{matching_table}rustflags = []\n"), None, ""),
        ("[host]\nrustflags = []\n", None, cpu),
        ("[host]\nrustflags = \"-C target-cpu=native\"\n", None, cpu),
        (&equivalent, Some((triple_env.as_str(), cpu)), cpu),
        ("[host]\nrustflags = \"-C target-cpu=generic\"\n", Some((host_env, cpu)), cpu),
    ] {
        config(settings);
        let mut invocation = command(flags);
        if let Some((key, value)) = env {
            invocation.env(key, value);
        }
        assert_unattested_host_flags(&collect_fixture(invocation, &rejected));
        assert!(!rejected.exists(), "rejected settings published an evidence artifact");
    }

    config(generic);
    assert_unattested_host_flags(&reconcile_command(command(""), &host, &artifact, &original).output().unwrap());
    config("");
    let verdict = reconcile_command(command(""), &host, &artifact, &original).output().unwrap();
    let stderr = String::from_utf8_lossy(&verdict.stderr);
    assert_eq!(verdict.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("app [build-dependencies] helper: no compiled unit loaded it"),
        "{stderr}"
    );
    assert_eq!(fs::read(&artifact).unwrap(), original);

    let foreign = if host == "x86_64-apple-darwin" {
        "aarch64-apple-darwin"
    } else {
        "x86_64-apple-darwin"
    };
    let unrelated = format!("[host.{foreign}]\nrustflags = \"--cfg audit_use\"\n");
    for (index, settings, env, flags) in [
        (0, equivalent.as_str(), None, cpu),
        (1, "", Some((host_env, cpu)), cpu),
        (2, "", Some((triple_env.as_str(), marker)), ""),
        (3, unrelated.as_str(), None, ""),
    ] {
        config(settings);
        let mut invocation = command(flags);
        if let Some((key, value)) = env {
            invocation.env(key, value);
        }
        let output = collect_fixture(invocation, &dir.path().join(format!("accepted-{index}.json")));
        assert_eq!(
            output.status.code(),
            Some(0),
            "case {index}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let bytes = synthetic_foreign_evidence(&original, foreign);
    let artifact = dir.path().join("foreign.json");
    fs::write(&artifact, &bytes).unwrap();
    let reconcile_foreign = || reconcile_command(command(""), foreign, &artifact, &bytes).output().unwrap();
    config(&matching);
    assert_unattested_host_flags(&reconcile_foreign());
    config("");
    let control = reconcile_foreign();
    let stderr = String::from_utf8_lossy(&control.stderr);
    assert!(
        (control.status.code() == Some(2) && stderr.contains("plan differs from independent Cargo target/job coverage"))
            || (control.status.code() == Some(1) && stderr.contains("app [build-dependencies] helper: no compiled unit loaded it")),
        "{stderr}"
    );
}

fn host_rustflags_rustc() -> PathBuf {
    // Resolve the compiler before isolating CARGO_HOME, which can change shim routing.
    let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--print", "sysroot"])
        .output()
        .expect("failed to run rustc --print sysroot for the host rustflags fixture");
    assert!(
        output.status.success(),
        "rustc --print sysroot failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let sysroot = String::from_utf8(output.stdout).expect("rustc --print sysroot must return a UTF-8 path");
    let sysroot = Path::new(sysroot.trim());
    assert!(
        sysroot.is_absolute(),
        "rustc reported a non-absolute sysroot: '{}'",
        sysroot.display()
    );
    sysroot.join("bin").join(format!("rustc{}", std::env::consts::EXE_SUFFIX))
}

fn host_rustflags_fixture(fixture: &Path) {
    for (path, contents) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"helper\"]\nresolver = \"2\"\n\
             [package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [lib]\ndoctest = false\n[build-dependencies]\nhelper = { path = \"helper\" }\n",
        ),
        ("build.rs", "fn main() { #[cfg(audit_use)] helper::use_me(); }\n"),
        ("src/lib.rs", "pub fn example() {}\n"),
        (
            "helper/Cargo.toml",
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("helper/src/lib.rs", "pub fn use_me() {}\n"),
    ] {
        let path = fixture.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    initialize_strict_fixture(fixture);
}

fn write_host_rustflags_config(cargo_home: &Path, host_settings: &str) {
    fs::write(
        cargo_home.join("config.toml"),
        format!(
            "target-applies-to-host = false\n\
             [unstable]\nhost-config = true\ntarget-applies-to-host = true\n{host_settings}"
        ),
    )
    .unwrap();
}

fn host_rustflags_command(fixture: &Path, cargo_home: &Path, rustc: &Path, flags: &str, triple_env: &str) -> Command {
    let mut command = strict_command(fixture);
    command
        .env("CARGO_HOME", cargo_home)
        .env("RUSTC", rustc)
        .env("RUSTFLAGS", flags)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("CARGO_TARGET_APPLIES_TO_HOST")
        .env_remove("CARGO_UNSTABLE_HOST_CONFIG")
        .env_remove("CARGO_UNSTABLE_TARGET_APPLIES_TO_HOST")
        .env_remove("CARGO_HOST_RUSTFLAGS")
        .env_remove(triple_env);
    command
}

#[test]
fn matrix_requires_the_selected_host_flags_in_host_only_mode() {
    let Some(host) = nightly_host() else {
        eprintln!("skipping host-only fixture: matrix mode requires nightly rustc");
        return;
    };
    let rustc = host_rustflags_rustc();
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let fixture = dir.path().join("fixture");
    let cargo_home = dir.path().join("cargo-home");
    fs::create_dir(&cargo_home).unwrap();
    host_rustflags_fixture(&fixture);

    let triple_env = format!("CARGO_HOST_{}_RUSTFLAGS", host.replace('-', "_").to_ascii_uppercase());
    let cpu = "-C target-cpu=generic";
    let command = || {
        let mut invocation = host_rustflags_command(&fixture, &cargo_home, &rustc, cpu, &triple_env);
        invocation.env_remove("RUSTC_WRAPPER");
        invocation
    };
    let config_file = cargo_home.join("config.toml");
    let generic = format!("[host]\nrustflags = \"{cpu}\"\n");
    let gated = "[unstable]\ntarget-applies-to-host = true\nhost-config = true\n";
    let target_gate_only = "[unstable]\ntarget-applies-to-host = true\n";
    let host_config_env = "CARGO_UNSTABLE_HOST_CONFIG";
    let target_gate_env = "CARGO_UNSTABLE_TARGET_APPLIES_TO_HOST";
    let target_applies_env = "CARGO_TARGET_APPLIES_TO_HOST";
    let masked = format!("{gated}{generic}[host.{host}]\n");
    let artifact = dir.path().join("leg.json");
    let rejected = dir.path().join("rejected.json");

    fs::write(&config_file, "").unwrap();
    assert_host_cpu_routing(&command(), "default-native", true);
    let default_native = collect_fixture(command(), &artifact);
    assert!(default_native.status.success(), "{default_native:?}");
    let original = fs::read(&artifact).unwrap();

    for (case, settings, env) in [
        ("host-only-no-flags", gated, None),
        ("matching-empty-host-table", masked.as_str(), None),
        ("triple-env-without-table", gated, Some((triple_env.as_str(), cpu))),
        (
            "host-config-disabled",
            &format!("target-applies-to-host = false\n{target_gate_only}{generic}"),
            None,
        ),
        ("target-applies-env-false", target_gate_only, Some((target_applies_env, "false"))),
        ("host-config-env-true", target_gate_only, Some((host_config_env, "true"))),
        (
            "target-gate-env-true",
            "target-applies-to-host = false\n",
            Some((target_gate_env, "true")),
        ),
    ] {
        fs::write(&config_file, settings).unwrap();
        let host_only = || {
            let mut invocation = command();
            invocation.envs(env);
            invocation
        };
        assert_host_cpu_routing(&host_only(), case, false);
        assert_unattested_host_flags(&collect_fixture(host_only(), &rejected));
        assert!(!rejected.exists(), "rejected settings published an evidence artifact");
        let result = reconcile_command(host_only(), &host, &artifact, &original).output().unwrap();
        assert_unattested_host_flags(&result);
        assert_eq!(fs::read(&artifact).unwrap(), original);
    }

    for (case, settings, env) in [
        ("generic-matching-host-flags", format!("{gated}{generic}").as_str(), None),
        ("target-applies-env-true", masked.as_str(), Some((target_applies_env, "true"))),
        ("host-config-env-false", gated, Some((host_config_env, "false"))),
        (
            "target-gate-env-false",
            &format!("target-applies-to-host = false\n{target_gate_only}"),
            Some((target_gate_env, "false")),
        ),
    ] {
        fs::write(&config_file, settings).unwrap();
        let mut target_applies = command();
        target_applies.envs(env);
        assert_host_cpu_routing(&target_applies, case, true);
        let output = collect_fixture(target_applies, &dir.path().join(format!("{case}.json")));
        assert!(output.status.success(), "{case}: {output:?}");
    }
}

fn assert_host_cpu_routing(fixture: &Command, case: &str, host_cpu: bool) {
    let root = fixture.get_current_dir().unwrap();
    let mut cargo = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cargo.current_dir(root).args(["check", "--locked", "--package", "app", "-vv"]);
    for (key, value) in fixture.get_envs() {
        if let Some(value) = value {
            cargo.env(key, value);
        } else {
            cargo.env_remove(key);
        }
    }
    cargo.env("CARGO_TARGET_DIR", root.with_file_name(case));
    let output = cargo.output().unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{case}: {log}");
    for (name, expected_cpu) in [("helper", host_cpu), ("build_script_build", host_cpu), ("app", true)] {
        let invocations: Vec<_> = log
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("Running `"))
            .map(|line| line.trim_end_matches('`').split_ascii_whitespace().collect::<Vec<_>>())
            .filter(|args| args.windows(2).any(|pair| pair == ["--crate-name", name]))
            .collect();
        let [args] = invocations.as_slice() else {
            panic!("{case}: expected one actual rustc command for {name}: {log}");
        };
        let cpu_flags: Vec<_> = args
            .windows(2)
            .filter_map(|pair| (pair[0] == "-C" && pair[1].starts_with("target-cpu=")).then_some(pair[1]))
            .collect();
        let expected = if expected_cpu { &["target-cpu=generic"][..] } else { &[] };
        assert_eq!(cpu_flags, expected, "{case} ({name}): {args:?}");
    }
}

fn collect_fixture(mut command: Command, path: &Path) -> std::process::Output {
    command
        .arg("--collect")
        .arg(path)
        .args(["--publisher-job", "native"])
        .output()
        .unwrap()
}

#[test]
fn matrix_rejects_unattested_native_cargo_config() {
    let Some(host) = nightly_host() else {
        eprintln!("skipping native config fixture: matrix mode requires nightly rustc");
        return;
    };
    let rustc = host_rustflags_rustc();
    // An isolated Cargo home does not prevent Cargo from merging ancestor configuration.
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("fixture");
    let cargo_home = dir.path().join("cargo-home");
    fs::create_dir(&cargo_home).unwrap();
    native_config_fixture(&fixture);
    let config = |settings: &str| fs::write(cargo_home.join("config.toml"), settings).unwrap();
    let command = || {
        let mut invocation = native_config_command(strict_command(&fixture), &cargo_home, &rustc, &host);
        invocation.env_remove("RUSTC_WRAPPER");
        invocation
    };
    let target_env = target_flag_env(&host, "RUSTFLAGS");
    let doc_env = target_flag_env(&host, "RUSTDOCFLAGS");
    let cpu = "-C target-cpu=generic";
    let cfg_string = "\"--cfg audit_use\"";
    let cfg_array = "[\"--cfg\", \"audit_use\"]";
    let build_error = "cannot attest combined Cargo build rustflags from files and environment for the native recipe";
    let doc_error = |key: &str| format!("cannot attest the native rustdoc recipe with {key} set");

    config("");
    let artifact = dir.path().join("leg.json");
    let absent = dir.path().join("rejected.json");
    let output = collect_fixture(command(), &artifact);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let original = fs::read(&artifact).unwrap();
    let reconcile = |invocation| reconcile_command(invocation, &host, &artifact, &original).output().unwrap();
    let original_verdict = reconcile(command());
    assert!(original_verdict.status.success(), "{original_verdict:?}");
    assert!(String::from_utf8_lossy(&original_verdict.stdout).contains("No selected dependency problems in the native matrix"));

    for (settings, env, error) in [
        (links_override(&host), None, LINKS_OVERRIDE_ERROR),
        (format!("[target.{host}.audit_native]\n"), None, LINKS_OVERRIDE_ERROR),
        (
            target_rustflags(&host, cfg_string),
            Some((target_env.as_str(), cpu)),
            TARGET_RUSTFLAGS_ERROR,
        ),
        (
            target_rustflags(&host, cfg_array),
            Some((target_env.as_str(), cpu)),
            TARGET_RUSTFLAGS_ERROR,
        ),
        (
            format!("[build]\nrustflags = {cfg_string}\n"),
            Some(("CARGO_BUILD_RUSTFLAGS", cpu)),
            build_error,
        ),
        (
            format!("[build]\nrustflags = {cfg_array}\n"),
            Some(("CARGO_BUILD_RUSTFLAGS", cpu)),
            build_error,
        ),
        (String::new(), Some((doc_env.as_str(), "--cfg audit_doc")), &doc_error(&doc_env)),
    ] {
        config(&settings);
        let changed = || {
            let mut invocation = command();
            if let Some((key, value)) = env {
                invocation.env(key, value);
            }
            invocation
        };
        assert_native_config_rejected(&collect_fixture(changed(), &absent), error);
        assert!(!absent.exists(), "rejected settings published an evidence artifact");
        assert_native_config_rejected(&collect_fixture(changed(), &artifact), error);
        assert_eq!(fs::read(&artifact).unwrap(), original);
        assert_native_config_rejected(&reconcile(changed()), error);
        assert_eq!(fs::read(&artifact).unwrap(), original);
    }

    config("");
    let restored = reconcile(command());
    assert_eq!(restored.status, original_verdict.status);
    assert_eq!(restored.stdout, original_verdict.stdout);
    assert_eq!(restored.stderr, original_verdict.stderr);
    assert_eq!(fs::read(&artifact).unwrap(), original);
    assert_native_config_routing_and_controls(command, config, dir.path(), &host, &original);

    // The override replaces build-script output in ordinary Cargo checking.
    for enabled in [false, true] {
        let override_config = links_override(&host);
        config(if enabled { &override_config } else { "" });
        let mut ordinary = Command::new(binary());
        ordinary
            .current_dir(&fixture)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO_TARGET_DIR", dir.path().join("build"))
            .args(["unused-deps", "--workspace", "--exclude", "helper"]);
        let output = native_config_command(ordinary, &cargo_home, &rustc, &host)
            .env("CARGO_BUILD_TARGET", &host)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(i32::from(enabled)), "{stderr}");
        assert_eq!(stderr.contains("helper: no compiled unit loaded it"), enabled, "{stderr}");
    }
}

#[test]
fn matrix_rejects_cargo_build_rustc_without_changing_ordinary_checking() {
    let Some(host) = nightly_host() else {
        eprintln!("skipping compiler-selector fixture: matrix mode requires nightly rustc");
        return;
    };
    let rustc = host_rustflags_rustc();
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let fixture = dir.path().join("fixture");
    let cargo_home = dir.path().join("cargo-home");
    fs::create_dir(&cargo_home).unwrap();
    native_config_fixture(&fixture);
    let command = || {
        let mut invocation = native_config_command(strict_command(&fixture), &cargo_home, &rustc, &host);
        invocation.env_remove("RUSTC_WRAPPER");
        invocation
    };
    let artifact = dir.path().join("leg.json");
    let clean = collect_fixture(command(), &artifact);
    assert!(clean.status.success(), "{clean:?}");
    let original = fs::read(&artifact).unwrap();

    let key = "CARGO_BUILD_RUSTC";
    let error = "cannot attest the native recipe with CARGO_BUILD_RUSTC set";
    let rejected = dir.path().join("rejected.json");
    let wrapper = compile_wrapper(dir.path(), FORWARDING_WRAPPER);
    for (selector, executable, diagnostic) in [
        (key, &rustc, error),
        ("RUSTC_WRAPPER", &wrapper, "cannot attest the native recipe with RUSTC_WRAPPER set"),
    ] {
        let strict_override = || {
            let mut invocation = command();
            invocation.env(selector, executable);
            invocation
        };
        assert_native_config_rejected(&collect_fixture(strict_override(), &rejected), diagnostic);
        assert!(!rejected.exists(), "rejected selector published an evidence artifact");
        let result = reconcile_command(strict_override(), &host, &artifact, &original).output().unwrap();
        assert_native_config_rejected(&result, diagnostic);
        assert_eq!(fs::read(&artifact).unwrap(), original);
    }

    let mut empty = command();
    empty.env(key, "");
    let empty = reconcile_command(empty, &host, &artifact, &original).output().unwrap();
    assert!(
        !String::from_utf8_lossy(&empty.stderr).contains(error),
        "the guard must ignore an empty selector"
    );

    let mut ordinary = Command::new(binary());
    ordinary
        .current_dir(&fixture)
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", dir.path().join("build"))
        .args(["unused-deps", "--workspace", "--exclude", "helper"]);
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(std::iter::once(rustc.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&path))).unwrap();
    let override_compiler = native_config_command(ordinary, &cargo_home, &rustc, &host)
        .env_remove("RUSTC")
        .env(key, &rustc)
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(override_compiler.status.success(), "{override_compiler:?}");
}

const LINKS_OVERRIDE_ERROR: &str = "cannot attest Cargo target build-script overrides for the native recipe";
const TARGET_RUSTFLAGS_ERROR: &str = "cannot attest combined Cargo target rustflags from files and environment for the native recipe";

fn links_override(triple: &str) -> String {
    format!("[target.{triple}.audit_native]\nrustc-cfg = [\"audit_override\"]\n")
}

fn target_rustflags(triple: &str, flags: &str) -> String {
    format!("[target.{triple}]\nrustflags = {flags}\n")
}

fn assert_native_config_routing_and_controls(
    command: impl Fn() -> Command,
    config: impl Fn(&str),
    dir: &Path,
    host: &str,
    original: &[u8],
) {
    let foreign = if host == "x86_64-apple-darwin" {
        "aarch64-apple-darwin"
    } else {
        "x86_64-apple-darwin"
    };
    let target_env = target_flag_env(host, "RUSTFLAGS");
    let doc_env = target_flag_env(host, "RUSTDOCFLAGS");
    let foreign_flags = target_flag_env(foreign, "RUSTFLAGS");
    let foreign_doc = target_flag_env(foreign, "RUSTDOCFLAGS");
    let cpu = "-C target-cpu=generic";
    let cfg_string = "\"--cfg audit_use\"";
    let cfg_array = "[\"--cfg\", \"audit_use\"]";
    for (index, (settings, env)) in [
        (links_override(foreign), vec![(&*doc_env, ""), (&*foreign_doc, "--cfg audit_doc")]),
        (format!("[target.{host}]\nrunner = \"unused-runner\"\n"), vec![]),
        (
            target_rustflags(host, cfg_string),
            vec![(&*target_env, cpu), ("CARGO_ENCODED_RUSTFLAGS", "")],
        ),
        (target_rustflags(host, cfg_array), vec![(&*target_env, cpu), ("RUSTFLAGS", "")]),
        (
            format!(
                "[build]\nrustflags = {cfg_array}\n{}",
                target_rustflags(host, &format!("\"{cpu}\""))
            ),
            vec![("CARGO_BUILD_RUSTFLAGS", cpu)],
        ),
        (target_rustflags(foreign, cfg_string), vec![(&*foreign_flags, cpu)]),
        (String::new(), vec![(&*target_env, cpu)]),
        (format!("[build]\nrustflags = \"{cpu}\"\n"), vec![]),
    ]
    .into_iter()
    .enumerate()
    {
        config(&settings);
        let mut invocation = command();
        invocation.envs(env);
        let output = collect_fixture(invocation, &dir.join(format!("accepted-{index}.json")));
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    let foreign_artifact = dir.join("foreign.json");
    let synthetic = synthetic_foreign_evidence(original, foreign);
    fs::write(&foreign_artifact, &synthetic).unwrap();
    for (triple, flags_env, rustdoc_env) in [
        (host, target_env.as_str(), doc_env.as_str()),
        (foreign, foreign_flags.as_str(), foreign_doc.as_str()),
    ] {
        for (settings, env, error) in [
            (links_override(triple), None, LINKS_OVERRIDE_ERROR),
            (target_rustflags(triple, cfg_array), Some((flags_env, cpu)), TARGET_RUSTFLAGS_ERROR),
            (
                String::new(),
                Some((rustdoc_env, "--cfg audit_doc")),
                &format!("cannot attest the native rustdoc recipe with {rustdoc_env} set"),
            ),
        ] {
            config(&settings);
            let mut invocation = command();
            if let Some((key, value)) = env {
                invocation.env(key, value);
            }
            let output = reconcile_command(invocation, foreign, &foreign_artifact, &synthetic)
                .output()
                .unwrap();
            assert_native_config_rejected(&output, error);
        }
    }
    assert_eq!(fs::read(&foreign_artifact).unwrap(), synthetic);
}

fn assert_native_config_rejected(output: &std::process::Output, error: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert_eq!(stderr.trim(), format!("Dependency audit incomplete: {error}"));
    assert!(
        output.stdout.is_empty(),
        "configuration rejection must not issue a dependency verdict"
    );
}

fn target_flag_env(triple: &str, suffix: &str) -> String {
    format!("CARGO_TARGET_{}_{suffix}", triple.replace('-', "_").to_ascii_uppercase())
}

fn native_config_command(mut command: Command, cargo_home: &Path, rustc: &Path, host: &str) -> Command {
    command.env("CARGO_HOME", cargo_home).env("RUSTC", rustc);
    for key in [
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        &target_flag_env(host, "RUSTFLAGS"),
        "RUSTDOCFLAGS",
        "CARGO_ENCODED_RUSTDOCFLAGS",
        "CARGO_BUILD_RUSTDOCFLAGS",
        &target_flag_env(host, "RUSTDOCFLAGS"),
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_TARGET",
    ] {
        command.env_remove(key);
    }
    command
}

fn native_config_fixture(fixture: &Path) {
    for (path, contents) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"helper\"]\nresolver = \"2\"\n\
             [package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\nlinks = \"audit_native\"\n\
             [dependencies]\nhelper = { path = \"helper\" }\n",
        ),
        (
            "build.rs",
            "fn main() { println!(\"cargo::rustc-check-cfg=cfg(audit_default, audit_doc, audit_use)\"); \
             println!(\"cargo::rustc-cfg=audit_default\"); }\n",
        ),
        (
            "src/lib.rs",
            "/// ```rust\n/// app::use_me();\n/// ```\n\
             pub fn use_me() { #[cfg(any(audit_default, audit_use))] helper::use_me(); }\n\
             #[cfg(audit_doc)]\n/// ```rust\n/// helper::use_me();\n/// ```\npub fn documented() {}\n",
        ),
        (
            "helper/Cargo.toml",
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("helper/src/lib.rs", "pub fn use_me() {}\n"),
    ] {
        let path = fixture.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    initialize_strict_fixture(fixture);
}

fn synthetic_foreign_evidence(original: &[u8], foreign: &str) -> Vec<u8> {
    // Rewrite the native labels only to exercise planning for a foreign-only matrix.
    // This is not evidence of a foreign compilation.
    let cfg = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--target", foreign, "--print", "cfg"])
        .output()
        .unwrap();
    assert!(cfg.status.success(), "{}", String::from_utf8_lossy(&cfg.stderr));
    let cfg = String::from_utf8(cfg.stdout).unwrap();
    let mut cfg: Vec<_> = cfg.lines().collect();
    cfg.sort_unstable();
    let mut synthetic: serde_json::Value = serde_json::from_slice(original).unwrap();
    synthetic["native"]["triple"] = foreign.into();
    synthetic["native"]["cfg"] = serde_json::json!(cfg);
    serde_json::to_vec(&synthetic).unwrap()
}

fn assert_unattested_host_flags(output: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert_eq!(
        stderr.trim(),
        "Dependency audit incomplete: cannot attest Cargo host rustflags for the portable native recipe"
    );
    assert!(output.stdout.is_empty(), "host flag rejection must not issue a dependency verdict");
}

fn has_target(target: &serde_json::Value, kind: &str) -> bool {
    target["kind"].as_array().unwrap().iter().any(|value| value == kind)
}

fn omit_target(phase: &mut serde_json::Value, kind: &str) {
    let rows = phase["observed"].as_array_mut().unwrap();
    let before = rows.len();
    rows.retain(|row| !has_target(&row["job"]["consumer"]["target"], kind));
    assert!(rows.len() < before, "fixture did not compile a {kind}");
    phase["expected"]
        .as_array_mut()
        .unwrap()
        .retain(|row| !has_target(&row["job"]["consumer"]["target"], kind));
    phase["harnesses"]
        .as_array_mut()
        .unwrap()
        .retain(|row| !has_target(&row["target"], kind));
    renumber_jobs(phase);
}

fn renumber_jobs(phase: &mut serde_json::Value) {
    let jobs = phase["observed"].as_array_mut().unwrap();
    assert!(
        jobs.iter()
            .any(|job| job["slots"].as_array().unwrap().iter().any(|slot| slot["unused"] == false))
    );
    for (index, job) in jobs.iter_mut().enumerate() {
        job["id"] = index.to_string().into();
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
            let crate_dir = dir.path().join(leaf);
            fs::create_dir_all(crate_dir.join("src")).expect("failed to create leaf dir");
            fs::write(
                crate_dir.join("Cargo.toml"),
                format!("[package]\nname = \"{leaf}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            )
            .expect("failed to write leaf manifest");
            fs::write(crate_dir.join("src").join("lib.rs"), "pub fn f() {}\n").expect("failed to write leaf source");
        }

        let main = dir.path().join("main");
        fs::create_dir_all(main.join("src")).expect("failed to create main dir");
        fs::write(
            main.join("Cargo.toml"),
            format!("[package]\nname = \"main\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{body}"),
        )
        .expect("failed to write main manifest");
        fs::write(main.join("src").join("lib.rs"), source).expect("failed to write main source");

        Self { dir }
    }

    /// Add a file under the `main` package.
    fn with_file(self, relative: &str, contents: &str) -> Self {
        let path = self.dir.path().join("main").join(relative);
        fs::create_dir_all(path.parent().expect("a file always has a parent")).expect("failed to create dir");
        fs::write(path, contents).expect("failed to write file");
        self
    }

    /// Run the tool over the fixture and return its stderr.
    fn report(&self) -> String {
        let output = command()
            .arg("unused-deps")
            .arg("--manifest-path")
            .arg(self.dir.path().join("Cargo.toml"))
            .arg("--workspace")
            .output()
            .expect("failed to execute the binary");

        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.is_empty() {
            String::from_utf8_lossy(&output.stdout).into_owned()
        } else {
            stderr.into_owned()
        }
    }
}

/// A dependency reference in the manifest body, pointing at a leaf crate.
fn dep(name: &str) -> String {
    format!("{name} = {{ path = \"../{name}\" }}\n")
}

#[test]
fn cargo_config_explicit_same_name_rename_uses_the_declared_extern() {
    for (package, alias) in [("package = \"foo\", ", "foo"), ("", "bar")] {
        let fixture = Fixture::new(
            &["foo"],
            &format!("[dependencies]\nfoo = {{ {package}path = \"../foo\" }}\n"),
            &format!("pub fn go() {{ {alias}::f(); }}\n"),
        );
        let manifest = fixture.dir.path().join("foo").join("Cargo.toml");
        let mut contents = fs::read_to_string(&manifest).unwrap();
        contents.push_str("\n[lib]\nname = \"bar\"\n");
        fs::write(manifest, contents).unwrap();
        let output = command()
            .args(["unused-deps", "--package", "main", "--manifest-path"])
            .arg(fixture.dir.path().join("Cargo.toml"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{alias}: {}", String::from_utf8_lossy(&output.stderr));
    }
}

#[test]
fn cargo_config_harnessless_library_and_binary_keep_dev_dependencies() {
    for (kind, source, code) in [
        ("lib", "#[cfg(test)] fn main() { helper::f(); }\n", 0),
        ("bin", "fn main() { #[cfg(test)] helper::f(); }\n", 0),
        ("bin", "fn main() {}\n", 1),
    ] {
        let body = format!("[{kind}]\nharness = false\n[dev-dependencies]\n{}", dep("helper"));
        let body = if kind == "bin" {
            body.replacen("[bin]", "[[bin]]\nname = \"main\"", 1)
        } else {
            body
        };
        let fixture = Fixture::new(&["helper"], &body, source);
        if kind == "bin" {
            fs::remove_file(fixture.dir.path().join("main").join("src").join("lib.rs")).unwrap();
            fs::write(fixture.dir.path().join("main").join("src").join("main.rs"), source).unwrap();
        }
        let output = command()
            .args(["unused-deps", "--package", "main", "--manifest-path"])
            .arg(fixture.dir.path().join("Cargo.toml"))
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{kind}: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        if code == 1 {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("helper: no compiled unit loaded it"),
                "{}",
                String::from_utf8_lossy(&output.stderr),
            );
        }
    }
}

#[test]
fn cargo_config_shared_workspace_target_source_is_supported() {
    let fixture = Fixture::new(
        &["helper"],
        &format!(
            "[lib]\npath = \"../shared.rs\"\n[dependencies]\n{}\n\
             [[bin]]\nname = \"shared-bin\"\npath = \"../shared-bin.rs\"\nharness = false\n",
            dep("helper")
        ),
        "",
    );
    fs::write(fixture.dir.path().join("shared.rs"), "pub fn go() { helper::f(); }\n").unwrap();
    fs::write(fixture.dir.path().join("shared-bin.rs"), "fn main() { helper::f(); }\n").unwrap();
    let output = command()
        .args(["unused-deps", "--package", "main", "--manifest-path"])
        .arg(fixture.dir.path().join("Cargo.toml"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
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

#[test]
fn cargo_config_named_bins_sharing_source_keep_distinct_harness_options() {
    let fixture = Fixture::new(
        &["helper"],
        &format!(
            "[dependencies]\n{}\n[[bin]]\nname = \"first\"\npath = \"src/shared.rs\"\nharness = false\n\
             [[bin]]\nname = \"second\"\npath = \"src/shared.rs\"\nharness = true\n",
            dep("helper")
        ),
        "pub fn go() { helper::f(); }\n",
    )
    .with_file("src/shared.rs", "fn main() { helper::f(); }\n");
    let output = command()
        .args(["unused-deps", "--package", "main", "--manifest-path"])
        .arg(fixture.dir.path().join("Cargo.toml"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn a_dependency_no_unit_loads_is_unused() {
    let fixture = Fixture::new(
        &["dead"],
        &format!("[dependencies]\n{}", dep("dead")),
        "#![allow(unused_crate_dependencies)]\npub fn go() {}\n",
    );

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .arg("--workspace")
        .env("RUSTDOC", rustdoc())
        .output()
        .expect("failed to execute the binary");
    let report = String::from_utf8_lossy(&output.stderr);

    assert!(report.contains("dead: no compiled unit loaded it"), "unexpected report: {report}");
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

#[test]
fn inactive_target_dependencies_are_not_reported() {
    let fixture = Fixture::new(
        &["inactive"],
        &format!("[target.'cfg(any())'.dependencies]\n{}", dep("inactive")),
        "pub fn go() {}\n",
    );

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary");

    assert!(
        output.status.success(),
        "an inactive target dependency is outside the evidence scope: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn dependencies_required_by_features_are_not_reported() {
    let fixture = Fixture::new(
        &["forwarded", "required", "bare"],
        concat!(
            "[dependencies]\n",
            "forwarded = { path = \"../forwarded\", optional = true }\n",
            "required = { path = \"../required\" }\n",
            "bare = { path = \"../bare\", optional = true }\n\n",
            "[features]\napi = [\"forwarded/forwarded-feature\", \"required/required-feature\", \"bare\"]\n",
        ),
        "pub fn go() {}\n",
    );
    for (name, feature) in [("forwarded", "forwarded-feature"), ("required", "required-feature")] {
        fs::write(
            fixture.dir.path().join(name).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\n{feature} = []\n"),
        )
        .expect("failed to add the forwarded feature");
    }

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary");

    assert!(
        output.status.success(),
        "dependencies referenced by features are load-bearing: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn target_specific_findings_name_the_manifest_table() {
    let fixture = Fixture::new(
        &["dead"],
        &format!("[target.'cfg(all())'.dependencies]\n{}", dep("dead")),
        "pub fn go() {}\n",
    );

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the active target dependency is unused");
    assert!(
        stderr.contains("main [target.'cfg(all())'.dependencies] dead"),
        "the report must identify the target table: {stderr}"
    );
    assert!(
        stderr.contains("remove it from [target.'cfg(all())'.dependencies]"),
        "the remediation must preserve the target predicate: {stderr}"
    );
}

#[test]
fn target_specific_misplaced_finding_preserves_the_predicate() {
    let fixture = Fixture::new(
        &["helper"],
        &format!("[target.'cfg(all())'.dependencies]\n{}", dep("helper")),
        "pub fn go() {}\n",
    )
    .with_file("tests/it.rs", "#[test]\nfn t() { helper::f(); }\n");

    let report = fixture.report();

    assert!(
        report.contains("main [target.'cfg(all())'.dependencies] helper: only development units load it"),
        "the finding must identify the source target table: {report}"
    );
    assert!(
        report.contains("review the normal scope"),
        "the finding must explain the affected scope: {report}"
    );
}

#[test]
fn inactive_duplicate_does_not_hide_an_active_unused_declaration() {
    let fixture = Fixture::new(
        &["dead"],
        &format!(
            "[target.'cfg(all())'.dependencies]\n{}\n[target.'cfg(any())'.dependencies]\n{}",
            dep("dead"),
            dep("dead")
        ),
        "pub fn go() {}\n",
    );

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[target.'cfg(all())'.dependencies] dead: no compiled unit loaded it"),
        "{stderr}"
    );
    assert!(!stderr.contains("cfg(any())"), "{stderr}");
}

#[test]
fn normal_and_build_duplicates_are_judged_from_independent_evidence() {
    let fixture = Fixture::new(
        &["helper"],
        &format!("[dependencies]\n{}\n[build-dependencies]\n{}", dep("helper"), dep("helper")),
        "pub fn go() {}\n",
    )
    .with_file("build.rs", "fn main() { helper::f(); }\n");

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary");

    assert!(!output.status.success(), "the unused normal declaration must still be reported");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[dependencies] helper: no compiled unit loaded it"),
        "unexpected report: {stderr}"
    );
    assert!(
        !stderr.contains("[build-dependencies] helper:"),
        "the used build declaration must remain clean: {stderr}"
    );
}

#[test]
fn shared_dev_edge_never_counts_as_plain_production_use() {
    let fixture = Fixture::new(
        &["helper"],
        "[dependencies]\nalias = { package = \"helper\", path = \"../helper\" }\n\
         [target.'cfg(all())'.dev-dependencies]\nalias = { package = \"helper\", path = \"../helper\", features = [\"dev\"] }\n",
        "#[cfg(test)]\n#[test]\nfn t() { alias::f(); }\n",
    );
    let dependency = fixture.dir.path().join("helper").join("Cargo.toml");
    let manifest = fs::read_to_string(&dependency).unwrap();
    fs::write(dependency, format!("{manifest}\n[features]\ndev = []\n")).unwrap();

    for (source, misplaced, normal_unused, dev_unused) in [
        ("pub fn go() { alias::f(); }\n", false, false, false),
        ("#[test]\nfn t() { alias::f(); }\n", true, false, false),
        ("pub fn go() {}\n", false, true, true),
        ("#[cfg(not(test))]\npub fn go() { alias::f(); }\n", false, false, true),
    ] {
        fs::write(fixture.dir.path().join("main").join("src").join("lib.rs"), source).unwrap();
        let output = command()
            .arg("unused-deps")
            .arg("--manifest-path")
            .arg(fixture.dir.path().join("Cargo.toml"))
            .args(["--package", "main"])
            .output()
            .expect("failed to execute the binary");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(i32::from(misplaced || normal_unused || dev_unused)),
            "{stderr}"
        );
        assert_eq!(
            stderr.contains("[dependencies] alias: only development units load it"),
            misplaced,
            "{stderr}"
        );
        assert_eq!(
            stderr.contains("[dependencies] alias: no compiled unit loaded it"),
            normal_unused,
            "{stderr}"
        );
        assert_eq!(
            stderr.contains("[target.'cfg(all())'.dev-dependencies] alias: no compiled unit loaded it"),
            dev_unused,
            "{stderr}"
        );
    }
}

#[test]
fn filtered_success_does_not_claim_every_dependency_is_used() {
    let fixture = Fixture::new(&["dead"], &format!("[dependencies]\n{}", dep("dead")), "pub fn go() {}\n");
    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main", "--check", "misplaced"])
        .output()
        .expect("failed to execute the binary");

    assert!(output.status.success(), "the unused-only finding was filtered out");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No selected dependency problems found"),
        "unexpected stdout: {stdout}"
    );
    assert!(!stdout.contains("Every declared dependency"), "unexpected stdout: {stdout}");
}

#[test]
fn a_dependency_only_tests_use_is_misplaced() {
    // Used from an integration test, never from the library.
    let fixture = Fixture::new(&["helper"], &format!("[dependencies]\n{}", dep("helper")), "pub fn go() {}\n")
        .with_file("tests/it.rs", "#[test]\nfn t() { helper::f(); }\n");

    let report = fixture.report();

    assert!(
        report.contains("helper: only development units load it"),
        "a dependency used only by tests belongs in [dev-dependencies]: {report}"
    );
}

#[test]
fn a_dependency_only_cfg_test_code_uses_is_misplaced() {
    // The `cfg(test)` unit of the library is the only user. Distinguishing it
    // from the plain library unit is what the report depends on.
    let fixture = Fixture::new(
        &["helper"],
        &format!("[dependencies]\n{}", dep("helper")),
        "pub fn go() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { helper::f(); }\n}\n",
    );

    let report = fixture.report();

    assert!(
        report.contains("helper: only development units load it"),
        "cfg(test) use is development use: {report}"
    );
}

#[test]
fn evidence_is_counted_per_target_not_per_package() {
    // A package with a library and two binaries. Each dependency is used in
    // production by exactly one target, so the *other* targets all report it
    // unused. Counting per package would convict them; counting per target and
    // taking the union does not.
    let fixture = Fixture::new(
        &["libonly", "binonly", "bintest"],
        &format!("[dependencies]\n{}{}{}", dep("libonly"), dep("binonly"), dep("bintest")),
        "pub fn go() { libonly::f(); }\n",
    )
    .with_file(
        "src/bin/one.rs",
        "fn main() { binonly::f(); }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { bintest::f(); }\n}\n",
    )
    .with_file("src/bin/two.rs", "fn main() {}\n");

    let report = fixture.report();

    assert!(
        !report.contains("libonly"),
        "used by the library, reported unused by both binaries: {report}"
    );
    assert!(
        !report.contains("binonly"),
        "used by one binary, reported unused by the library and the other binary: {report}"
    );
    assert!(
        report.contains("bintest: only development units load it"),
        "used only by one binary's cfg(test) code: {report}"
    );
}

#[test]
fn several_development_targets_each_testify_separately() {
    // Each dependency is used by exactly one development target, so every other
    // target reports it unused. Only the one nothing uses should be reported.
    let fixture = Fixture::new(
        &["bya", "byb", "bybench", "byexample", "dead"],
        &format!(
            "[dev-dependencies]\n{}{}{}{}{}\n[[test]]\nname = \"b\"\nharness = false\n",
            dep("bya"),
            dep("byb"),
            dep("bybench"),
            dep("byexample"),
            dep("dead")
        ),
        "pub fn go() {}\n",
    )
    .with_file("tests/a.rs", "#[test]\nfn t() { bya::f(); }\n")
    .with_file("tests/b.rs", "fn main() { byb::f(); }\n")
    .with_file("benches/bench.rs", "fn main() { bybench::f(); }\n")
    .with_file("examples/ex.rs", "fn main() { byexample::f(); }\n");

    let report = fixture.report();

    for used in ["bya", "byb", "bybench", "byexample"] {
        assert!(
            !report.contains(&format!("[dev-dependencies] {used}:")),
            "{used} is used by one development target: {report}"
        );
    }
    assert!(report.contains("dead: no compiled unit loaded it"), "unexpected report: {report}");
}

#[test]
fn a_development_target_compiled_twice_is_counted_like_a_library() {
    // An example declared `test = true` is compiled twice, exactly as a library
    // is. Treating any report at all as "unused" would convict a dependency its
    // `cfg(test)` code uses, because the plain unit reports while the
    // test-profile unit does not.
    let fixture = Fixture::new(
        &["excfg"],
        &format!("[dev-dependencies]\n{}\n[[example]]\nname = \"ex\"\ntest = true\n", dep("excfg")),
        "pub fn go() {}\n",
    )
    .with_file(
        "examples/ex.rs",
        "fn main() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { excfg::f(); }\n}\n",
    );

    let report = fixture.report();

    assert!(!report.contains("excfg"), "the example's cfg(test) unit loaded it: {report}");
}

#[test]
fn a_dependency_used_only_outside_cfg_test_is_not_misplaced() {
    // The `cfg(test)` unit is *not* a superset of the plain one: this
    // dependency is used from `#[cfg(not(test))]` code, so the plain unit uses
    // it and the `cfg(test)` unit reports it. Inferring "one report must be the
    // plain unit's" would move a production dependency to dev-dependencies.
    let fixture = Fixture::new(
        &["prodonly"],
        &format!("[dependencies]\n{}", dep("prodonly")),
        "#[cfg(not(test))]\npub fn go() { prodonly::f(); }\n\n#[cfg(test)]\npub fn go() {}\n",
    );

    let report = fixture.report();

    assert!(
        !report.contains("prodonly"),
        "the library itself uses it, outside cfg(test): {report}"
    );
}

#[test]
fn a_dependency_the_library_uses_is_not_reported() {
    let fixture = Fixture::new(
        &["helper"],
        &format!("[dependencies]\n{}", dep("helper")),
        "pub fn go() { helper::f(); }\n",
    );

    let report = fixture.report();

    assert!(!report.contains("helper"), "a used dependency must not be reported: {report}");
}

#[test]
fn an_unused_build_dependency_is_reported() {
    let fixture = Fixture::new(
        &["used", "dead"],
        &format!("[build-dependencies]\n{}{}", dep("used"), dep("dead")),
        "pub fn go() {}\n",
    )
    .with_file("build.rs", "fn main() { used::f(); }\n");

    let report = fixture.report();

    assert!(report.contains("dead: no compiled unit loaded it"), "unexpected report: {report}");
    assert!(!report.contains("used:"), "the build script's dependency is used: {report}");
}

#[test]
fn one_doctest_among_many_is_enough_to_spare_a_dependency() {
    // Every doctest is its own compilation with the dev-dependency in scope, so
    // the ones that do not mention it each report it unused. Treating any report
    // as proof of disuse would convict a dependency a single example needs --
    // which is what a real 175-doctest crate looked like.
    let fixture = Fixture::new(
        &["usedonce"],
        &format!("[dev-dependencies]\n{}", dep("usedonce")),
        concat!(
            "//! Lib.\n\n",
            "/// One.\n///\n/// ```\n/// assert_eq!(1 + 1, 2);\n/// ```\npub fn a() {}\n\n",
            "/// Two.\n///\n/// ```\n/// assert_eq!(2 + 2, 4);\n/// ```\npub fn b() {}\n\n",
            "/// Three, the only one that needs it.\n///\n/// ```\n/// usedonce::f();\n/// ```\npub fn c() {}\n",
        ),
    );

    let report = fixture.report();

    assert!(
        !report.contains("usedonce"),
        "one doctest out of three uses it, which is enough: {report}"
    );
    let repeated = fixture.report();
    assert!(
        !repeated.contains("usedonce"),
        "a repeated run must compile fresh doctest evidence: {repeated}"
    );
}

#[test]
fn a_dev_dependency_only_a_doctest_uses_is_not_reported() {
    // The case no other tool reaches: `--all-targets` never builds doctests, so
    // without the shim this dependency looks dead.
    let fixture = Fixture::new(
        &["doconly", "deaddev"],
        &format!("[dev-dependencies]\n{}{}", dep("doconly"), dep("deaddev")),
        concat!(
            "//! Lib.\n\n",
            "/// ```\n/// doconly::f();\n/// ```\n",
            "/// ```ignore\n/// deaddev::f();\n/// ```\n",
            "/// ```compile_fail\n/// deaddev::f();\n/// let _: bool = 1;\n/// ```\n",
            "pub fn go() {}\n",
        ),
    );

    let report = fixture.report();

    assert!(
        !report.contains("doconly"),
        "a dependency a doctest uses must not be reported: {report}"
    );
    assert!(
        report.contains("deaddev: no compiled unit loaded it"),
        "ignored and compile-fail snippets cannot establish use: {report}"
    );
}

#[test]
fn a_proc_macro_doctest_can_spare_a_dependency() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("failed to create temp dir");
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
        "unexpected report: {stderr}"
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

#[test]
fn the_allow_list_suppresses_a_finding() {
    let dir = TempDir::new().expect("failed to create temp dir");
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"main\", \"dead\"]\nresolver = \"2\"\n\n[workspace.metadata.unused-deps]\nallowed = [\"dead\"]\n",
    )
    .expect("failed to write workspace manifest");

    for (name, body) in [("dead", String::new()), ("main", format!("[dependencies]\n{}", dep("dead")))] {
        let crate_dir = dir.path().join(name);
        fs::create_dir_all(crate_dir.join("src")).expect("failed to create dir");
        fs::write(
            crate_dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{body}"),
        )
        .expect("failed to write manifest");
        fs::write(crate_dir.join("src").join("lib.rs"), "pub fn f() {}\n").expect("failed to write source");
    }

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(dir.path().join("Cargo.toml"))
        .arg("--workspace")
        .output()
        .expect("failed to execute the binary");

    let report = String::from_utf8_lossy(&output.stderr);
    assert!(
        !report.contains("dead: no compiled unit loaded"),
        "an allowed name is not reported: {report}"
    );
    assert!(
        !report.contains("allow-list entry can be removed"),
        "a declared source suppression is not stale: {report}"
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
    let fixture = Fixture::new(&["dead"], &format!("[dependencies]\n{}", dep("dead")), "pub fn go() {}\n");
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
    assert!(String::from_utf8_lossy(&main.stderr).contains("dead: no compiled unit loaded"));

    let repeated = command()
        .args(["unused-deps", "--manifest-path"])
        .arg(&manifest)
        .args(["--package", "main"])
        .output()
        .expect("failed to execute the binary again");
    assert!(!repeated.status.success(), "a repeated analysis must retain the finding");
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
fn misplaced_only_skips_doctests_for_unselected_unused_dev_findings() {
    let fixture = Fixture::new(
        &["dead"],
        &format!("[dev-dependencies]\n{}", dep("dead")),
        "/// ```rust\n/// this is not rust\n/// ```\npub fn go() {}\n",
    );

    let output = command()
        .arg("unused-deps")
        .arg("--manifest-path")
        .arg(fixture.dir.path().join("Cargo.toml"))
        .args(["--package", "main", "--check", "misplaced"])
        .output()
        .expect("failed to execute the binary");

    assert!(
        output.status.success(),
        "an unselected unused dev finding must not trigger doctest collection: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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
