// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![cfg(not(miri))]

//! The `--min-score` gate's exit codes, pinned through `dispatch`.
//!
//! The gate decides a process exit code, and an exit code is the whole contract a CI job depends
//! on: a run that fell below the bar has to be distinguishable from one that cleared it, and a run
//! whose population never scored has to be distinguishable from both. These reach the gate through
//! the same public entry point CI does — `run`, which parses and dispatches — so the codes are
//! pinned end to end rather than at the command function alone. The `merge` gate is used because it
//! reaches every code without building or running a subject: it reads finished reports and grades
//! them, so a single JSON file is enough to drive each outcome.

use camino::Utf8PathBuf;
use cargo_gamma_lib::testing::{Sink, run};

const EXIT_OK: i32 = 0;
const EXIT_GATE_FAILED: i32 = 2;

/// Writes a report whose single file holds one mutant per status given, and returns its path.
fn report(dir: &Utf8PathBuf, name: &str, statuses: &[&str]) -> Utf8PathBuf {
    let outcomes = statuses.iter().map(|status| (*status, None)).collect::<Vec<_>>();
    report_outcomes(dir, name, &outcomes)
}

fn report_outcomes(dir: &Utf8PathBuf, name: &str, outcomes: &[(&str, Option<&str>)]) -> Utf8PathBuf {
    let mutants: Vec<_> = outcomes
        .iter()
        .enumerate()
        .map(|(index, (status, reason))| {
            let mut mutant = serde_json::json!({
                "id": format!("m{index}"),
                "mutatorName": "fn_value.one",
                "location": { "start": { "line": index + 1, "column": 1 }, "end": { "line": index + 1, "column": 2 } },
                "status": status,
            });
            if let Some(reason) = reason {
                mutant["statusReason"] = serde_json::Value::String((*reason).to_owned());
            }
            mutant
        })
        .collect();

    let document = serde_json::json!({
        "schemaVersion": "1.0",
        "thresholds": { "high": 80, "low": 60 },
        "framework": { "name": "cargo-gamma", "version": "0.0.0" },
        "config": { "startedAt": 100, "shard": serde_json::Value::Null },
        "files": {
            "src/lib.rs": { "source": "pub fn f() {}\n", "language": "rust", "mutants": mutants }
        }
    });

    let path = dir.join(name);
    std::fs::write(path.as_std_path(), serde_json::to_string(&document).expect("serialize")).expect("write report");
    path
}

/// Dispatches `merge` over one report and returns the exit code and everything it printed.
fn merge(report: &Utf8PathBuf, min_score: &str) -> (i32, String) {
    merge_gates(report, Some(min_score), None)
}

fn merge_gates(report: &Utf8PathBuf, min_score: Option<&str>, max_flaky: Option<&str>) -> (i32, String) {
    let mut host = Sink::default();
    let mut args = vec!["cargo-gamma", "gamma", "merge", report.as_str()];
    if let Some(min_score) = min_score {
        args.extend(["--min-score", min_score]);
    }
    if let Some(max_flaky) = max_flaky {
        args.extend(["--max-flaky", max_flaky]);
    }
    let code = run(&mut host, args);

    (code, format!("{}{}", host.out(), host.err()))
}

fn tempdir() -> (tempfile::TempDir, Utf8PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
    (dir, root)
}

/// A merge that clears the bar exits zero.
#[test]
fn a_merged_score_at_or_above_the_bar_exits_ok() {
    let (_dir, root) = tempdir();
    let path = report(&root, "a.json", &["Killed", "Killed", "Killed", "Survived"]);

    let (code, output) = merge(&path, "70");

    assert_eq!(code, EXIT_OK, "{output}");
}

/// A merge below the bar exits with the gate-failed code, not merely a non-zero one.
#[test]
fn a_merged_score_below_the_bar_exits_gate_failed() {
    let (_dir, root) = tempdir();
    let path = report(&root, "a.json", &["Killed", "Survived", "Survived", "Survived"]);

    let (code, output) = merge(&path, "80");

    assert_eq!(code, EXIT_GATE_FAILED, "{output}");
    assert!(output.contains("below the required"), "{output}");
}

/// A merge with only vacuous outcomes satisfies the minimum score.
#[test]
fn vacuous_merge_populations_exit_ok() {
    for (name, statuses) in [
        ("compile", &["CompileError"][..]),
        ("ignored", &["Ignored"][..]),
        ("mixed", &["CompileError", "Ignored"][..]),
        ("empty", &[][..]),
    ] {
        let (_dir, root) = tempdir();
        let path = report(&root, &format!("{name}.json"), statuses);

        let (code, output) = merge_gates(&path, Some("100"), Some("0"));

        assert_eq!(code, EXIT_OK, "{name}: {output}");
    }
}

#[test]
fn ungradeable_merge_populations_exit_gate_failed() {
    for (name, outcomes) in [
        ("not-built", &[("Ignored", Some("not built: script"))][..]),
        ("runtime", &[("RuntimeError", None)][..]),
        ("flaky", &[("Ignored", Some("flaky: script"))][..]),
    ] {
        let (_dir, root) = tempdir();
        let path = report_outcomes(&root, &format!("{name}.json"), outcomes);

        let (code, output) = merge_gates(&path, Some("100"), None);
        assert_eq!(code, EXIT_GATE_FAILED, "{name}: {output}");
        assert_eq!(
            output,
            "      Merged 0 detected, 0 not detected, score 100.0%\n\
             \x20  Freshness 0 fresh, 1 older than 30 days, 0 never tested\n\
             \x20       Note withdrawals unchecked for 1 file: no input supplied a complete population\n\
             error: no mutant counted toward the merged score, so the `--min-score` gate was never evaluated; check that the inputs cover a population that was actually run\n",
            "{name}"
        );

        if name != "flaky" {
            let (code, output) = merge_gates(&path, None, Some("0"));
            assert_eq!(code, EXIT_GATE_FAILED, "{name}: {output}");
            assert_eq!(
                output,
                "      Merged 0 detected, 0 not detected, score 100.0%\n\
                 \x20  Freshness 0 fresh, 1 older than 30 days, 0 never tested\n\
                 \x20       Note withdrawals unchecked for 1 file: no input supplied a complete population\n\
                 error: unresolved `NotBuilt`, `RuntimeError`, or unrecognized outcomes left no scored population to verify the `--max-flaky` gate; check why those mutants did not produce a verdict\n",
                "{name}"
            );
        }
    }
}

#[test]
fn in_budget_flakes_do_not_mask_ungradeable_merge_populations() {
    let flaky = ("Ignored", Some("flaky: failed without a mutant"));
    for (name, ungradeable) in [
        ("not-built", ("Ignored", Some("not built: script"))),
        ("runtime", ("RuntimeError", None)),
    ] {
        let (_dir, root) = tempdir();
        let path = report_outcomes(&root, &format!("{name}.json"), &[flaky, ungradeable]);

        for (maximum, diagnostic) in [
            (
                "0",
                "error: m0 in src/lib.rs: flaky: failed without a mutant\n\
                 error: 1 unresolved flaky outcome exceed the configured maximum of 0\n",
            ),
            (
                "1",
                "error: unresolved `NotBuilt`, `RuntimeError`, or unrecognized outcomes left no scored population to verify the `--max-flaky` gate; check why those mutants did not produce a verdict\n",
            ),
        ] {
            let (code, output) = merge_gates(&path, None, Some(maximum));

            assert_eq!(code, EXIT_GATE_FAILED, "{name}: {output}");
            assert_eq!(
                output,
                format!(
                    "      Merged 0 detected, 0 not detected, score 100.0%\n\
                     \x20  Freshness 0 fresh, 2 older than 30 days, 0 never tested\n\
                     \x20       Note withdrawals unchecked for 1 file: no input supplied a complete population\n\
                     {diagnostic}"
                ),
                "{name}"
            );
        }
    }

    let (_dir, root) = tempdir();
    let path = report_outcomes(&root, "flaky.json", &[flaky]);
    let (code, output) = merge_gates(&path, None, Some("1"));
    assert_eq!(code, EXIT_OK, "{output}");
}

#[test]
fn combined_merge_gates_report_an_over_budget_flaky_verdict() {
    let (_dir, root) = tempdir();
    let path = report_outcomes(&root, "flaky.json", &[("Ignored", Some("flaky: recorded reason"))]);

    let (code, output) = merge_gates(&path, Some("100"), Some("0"));

    assert_eq!(code, EXIT_GATE_FAILED, "{output}");
    assert_eq!(
        output,
        "      Merged 0 detected, 0 not detected, score 100.0%\n\
         \x20  Freshness 0 fresh, 1 older than 30 days, 0 never tested\n\
         \x20       Note withdrawals unchecked for 1 file: no input supplied a complete population\n\
         error: m0 in src/lib.rs: flaky: recorded reason\n\
         error: 1 unresolved flaky outcome exceed the configured maximum of 0\n"
    );
}
