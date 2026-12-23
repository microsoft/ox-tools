// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Write as _;
use core::ops::Range;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::error::Error as _;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt as _;
use std::process::{Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Instant;
use std::{fs, io};

use serde_json::Value;

use super::blame::AttributionEvidence;
use super::complaints::Diagnostic;
use super::invoke::{
    BuildProcess, OutputLimits, Pipe, Stream, compile, finish_readers, finish_readers_with, is_progress, read_pipe, read_pipe_with_limits,
    rendered_diagnostic, spawn_failure, supervise, supervise_with_limits, wait_for_build,
};
use super::messages::{build_evidence, dep_files};
use super::*;
use crate::discover::TargetFile;
use crate::schema::Position;
use crate::testing::Recorder;

type CompileStep = (&'static str, Option<&'static str>, Result<Option<std::process::Output>>);

pub(super) fn scripted_output(success: bool, stdout: &str, stderr: &str) -> std::process::Output {
    #[cfg(unix)]
    let status = std::process::ExitStatus::from_raw(if success { 0 } else { 256 });
    #[cfg(windows)]
    let status = std::process::ExitStatus::from_raw(u32::from(!success));
    std::process::Output {
        status,
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

fn compile_script<T>(steps: Vec<CompileStep>, body: impl FnOnce() -> T) -> T {
    let remaining = Rc::new(RefCell::new(std::collections::VecDeque::from(steps)));
    let result = native_test_util::with_compiler(
        {
            let remaining = Rc::clone(&remaining);
            move |work, arguments, budget, _events| {
                let (verb, package, output) = remaining
                    .borrow_mut()
                    .pop_front()
                    .expect("every Cargo launch must match a scripted step");
                assert_eq!(arguments[0], verb);
                assert_eq!(work.root, policy_workspace().root);
                assert!(arguments.iter().any(|argument| argument == "--message-format=json"));
                for flag in ["--no-run", "--no-fail-fast"] {
                    assert_eq!(
                        arguments.iter().filter(|argument| *argument == flag).count(),
                        usize::from(verb == "test")
                    );
                }
                assert_eq!(budget, Some(Duration::from_millis(19)));
                if let Some(package) = package {
                    assert!(arguments.windows(2).any(|pair| pair == ["--package", package]));
                    assert!(!arguments.iter().any(|argument| argument == "--workspace"));
                } else {
                    assert!(arguments.iter().any(|argument| argument == "--workspace"));
                    assert!(!arguments.iter().any(|argument| argument == "--package"));
                }
                output
            }
        },
        body,
    );
    assert!(remaining.borrow().is_empty(), "all scripted Cargo launches must occur");
    result
}

fn policy_workspace() -> Workspace {
    let root = Utf8PathBuf::from(if cfg!(windows) {
        "C:/synthetic/build-policy"
    } else {
        "/synthetic/build-policy"
    });
    Workspace::adopt(root.clone(), root.join("target"))
}

fn scripted_limits() -> BuildLimits {
    BuildLimits {
        timeout: Some(Duration::from_millis(19)),
        multiplier: Some(3.0),
        rollback_rounds: 2,
    }
}

// Supplies coherent discovery evidence to real target selection while compilation is scripted.
// Dep-info, capture output/source/extra filename and Cargo executable identity must agree.

#[test]
fn uncompiled_source_withdrawal_never_relabels_a_settled_mutant_from_the_same_uncompiled_file() {
    let work = policy_workspace();
    for outcome in [
        Outcome::Killed,
        Outcome::Survived,
        Outcome::CompileError,
        Outcome::NotBuilt,
        Outcome::NoCoverage,
    ] {
        let mut plan = empty_plan(&work);
        plan.files.push(TargetFile {
            path: "src/lib.rs".into(),
            absolute: work.root.join("src/lib.rs"),
            package: "trivial".to_owned(),
            source: None,
        });
        plan.mutants = (1..=3)
            .map(|ordinal| Mutant {
                ordinal,
                file: Utf8PathBuf::from("src/lib.rs").into(),
                outcome: Outcome::Pending,
                ..mutant()
            })
            .collect();
        plan.mutants[0].file = Utf8PathBuf::from("src/uncompiled.rs").into();
        plan.mutants[0].outcome = outcome;
        plan.mutants[2].file = Utf8PathBuf::from("src/uncompiled.rs").into();
        withdraw_uncompiled(&mut plan, &HashSet::from_iter([Utf8PathBuf::from("src/lib.rs")]));
        assert_eq!(plan.mutants[0].outcome, outcome);
        assert_eq!(plan.mutants[1].outcome, Outcome::Pending);
        assert_eq!(plan.mutants[2].outcome, Outcome::NotBuilt);
    }
}

#[test]
fn preflight_wrapper_forwards_nondefault_limits_selection_and_both_success_and_transport_error() {
    let work = policy_workspace();
    let plan = empty_plan(&work);
    for test_lib in [false, true] {
        for success in [false, true] {
            let verb = if test_lib { "test" } else { "check" };
            let result = compile_script(
                vec![(
                    verb,
                    Some("trivial"),
                    if success {
                        Ok(Some(scripted_output(true, "original discovery stream", "")))
                    } else {
                        Err(error!("wrapper transport refusal"))
                    },
                )],
                || {
                    Converger::preflight(
                        &work,
                        &plan,
                        Some(&["trivial".into()]),
                        &[],
                        test_lib,
                        scripted_limits(),
                        &mut Recorder::default(),
                    )
                },
            );
            if success {
                let preflight = result.unwrap();
                assert!(!preflight.whole_workspace);
                assert_eq!(preflight.dropped.len(), 0);
            } else {
                assert_eq!(result.unwrap_err().message(), "wrapper transport refusal");
            }
        }
    }
}

#[test]
fn settlement_preserves_conflict_members_but_clears_stale_notes_for_unqualified_withdrawals() {
    let work = policy_workspace();
    let mut plan = empty_plan(&work);
    plan.mutants = (1..=2)
        .map(|ordinal| Mutant {
            id: format!("settle-{ordinal}").into(),
            ordinal,
            outcome: Outcome::Pending,
            note: Some("stale previous note".into()),
            ..mutant()
        })
        .collect();
    let mut converger = Converger {
        withdrawn: HashSet::from_iter([1, 2]),
        abandoned: HashSet::from_iter([1]),
        ..Converger::default()
    };
    let _ = converger.interactions.insert(1, vec![1, 9]);
    converger.settle(&mut plan);
    assert_eq!(plan.mutants[0].outcome, Outcome::NotBuilt);
    assert_eq!(
        plan.mutants[0].note.as_deref(),
        Some("this mutant was excluded without blame because compiler isolation found a conflict among ordinals 1, 9")
    );
    assert_eq!(plan.mutants[1].outcome, Outcome::CompileError);
    assert_eq!(plan.mutants[1].note, None);
}

fn cross_target_proof_plan(work: &Workspace, path: &Utf8Path, source: &str) -> Plan {
    let mut plan = empty_plan(work);
    plan.files.push(TargetFile {
        absolute: work.root.join(path),
        path: path.to_owned(),
        package: "trivial".into(),
        source: None,
    });
    plan.mutants = source
        .match_indices("= 1")
        .enumerate()
        .map(|(index, (start, _matched))| {
            let ordinal = u32::try_from(index + 1).expect("the fixture contains only two mutation sites");
            Mutant {
                id: format!("mutant-{index}").into(),
                ordinal,
                file: path.to_owned().into(),
                package: "trivial".into(),
                span: start + 2..start + 3,
                replacement: format!("isolated_mutant_{ordinal}").into(),
                ..mutant()
            }
        })
        .collect();
    plan
}

fn cross_target_proof_diagnostic(target: &str) -> String {
    serde_json::json!({
        "reason": "compiler-message",
        "package_id": "trivial 0.0.0",
        "target": {"name": target, "kind": ["test"]},
        "message": {
            "level": "error",
            "message": "target-specific type error",
            "code": {"code": "E0308"},
            "spans": [{"file_name": "lib.rs", "is_primary": true}]
        }
    })
    .to_string()
}

#[test]
fn convergence_prefers_singleton_proof_to_an_earlier_cross_target_interaction_and_records_proof_time() {
    let directory = tempfile::tempdir().unwrap();
    let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).unwrap();
    let work = Workspace::adopt(root.clone(), root.join("target"));
    let source = "pub fn f0() -> i32 { let value = 1; value }\npub fn f1() -> i32 { let value = 1; value }\n";
    let path = Utf8PathBuf::from("lib.rs");
    // Overwrite requires an existing output file; pristine input is supplied only through Splices.
    drop(fs::File::create(work.root.join(&path)).unwrap());
    let mut plan = cross_target_proof_plan(&work, &path, source);
    let diagnostics = ["a_pair", "b_single"]
        .map(|target| {
            serde_json::json!({
                "reason": "compiler-message",
                "package_id": "trivial 0.0.0",
                "target": {"name": target, "kind": ["test"]},
                "message": {"level": "error", "message": "target-specific failure", "spans": []}
            })
            .to_string()
        })
        .join("\n");
    let outer_calls = Rc::new(Cell::new(0));
    let proof_time = Rc::new(Cell::new(Duration::ZERO));
    let control = tick::ClockControl::new();
    let mut converger = Converger {
        clock: Some(control.to_simple_clock()),
        splices: Splices::with_original_for_test(work.root.clone(), path, source),
        ..Converger::default()
    };
    let result = native_test_util::with_compiler(
        {
            let outer_calls = Rc::clone(&outer_calls);
            let proof_time = Rc::clone(&proof_time);
            move |work, arguments, _budget, _events| {
                let source = fs::read_to_string(work.root.join("lib.rs")).unwrap();
                let first = source.contains("isolated_mutant_1");
                let second = source.contains("isolated_mutant_2");
                let target = arguments.windows(2).find(|pair| pair[0] == "--test").map(|pair| pair[1].as_str());
                let failed = match target {
                    Some("a_pair") => first && second,
                    Some("b_single") => first,
                    Some(other) => panic!("unexpected proof target {other}"),
                    None => {
                        let call = outer_calls.get();
                        assert!(call < 2, "one failed build and one successful retry are expected");
                        outer_calls.set(call + 1);
                        first
                    }
                };
                let elapsed = if target.is_some() {
                    let elapsed = Duration::from_millis(13);
                    proof_time.set(proof_time.get() + elapsed);
                    elapsed
                } else if outer_calls.get() == 1 {
                    Duration::from_millis(7)
                } else {
                    Duration::from_millis(11)
                };
                control.advance(elapsed);
                let stdout = match (target, failed) {
                    (None, true) => diagnostics.clone(),
                    (Some(target), true) => cross_target_proof_diagnostic(target),
                    _ => String::new(),
                };
                Ok(Some(scripted_output(!failed, &stdout, "")))
            }
        },
        || {
            converger.converge(
                &work,
                &plan,
                None,
                &["check", "--tests"],
                BuildLimits::default(),
                &mut Recorder::default(),
            )
        },
    )
    .unwrap();

    assert!(matches!(result, Convergence::Built(_)));
    assert_eq!(outer_calls.get(), 2);
    assert_eq!(converger.withdrawn, HashSet::from_iter([1]));
    assert_eq!(converger.census, HashMap::from_iter([(1, CompilerReason::isolated())]));
    assert!(converger.abandoned.is_empty());
    assert!(converger.interactions.is_empty());
    assert_eq!(converger.per_round, [1]);
    assert_eq!(converger.history.len(), 2);
    assert_eq!(converger.history[0].withdrew, 1);
    assert_eq!(converger.first_round, Some(Duration::from_millis(7)));
    assert_ne!(proof_time.get(), Duration::ZERO, "isolation must execute proof builds");
    assert_eq!(converger.history[0].elapsed, Duration::from_millis(7) + proof_time.get());
    assert_eq!(converger.history[1].elapsed, Duration::from_millis(11));
    converger.settle(&mut plan);
    assert_eq!(plan.mutants[0].outcome, Outcome::CompileError);
    assert_eq!(plan.mutants[1].outcome, Outcome::Pending);
}

#[test]
fn convergence_counts_repeated_cross_target_conflicts_once() {
    let work = policy_workspace();
    let mut plan = empty_plan(&work);
    plan.mutants = [(1, "alpha"), (2, "alpha"), (3, "beta"), (4, "beta")]
        .map(|(ordinal, item)| Mutant {
            ordinal,
            package: "trivial".into(),
            file: Utf8PathBuf::from(format!("src/{item}.rs")).into(),
            item_path: item.into(),
            ..mutant()
        })
        .into();
    let diagnostics = [("a_first", "alpha"), ("b_second", "beta"), ("c_third", "alpha")]
        .map(|(target, item)| {
            serde_json::json!({
                "reason": "compiler-message",
                "package_id": "trivial 0.0.0",
                "target": {"name": target, "kind": ["test"]},
                "message": {
                    "level": "error",
                    "message": "repeated compiler conflict",
                    "spans": [{"file_name": format!("src/{item}.rs"), "is_primary": true}]
                }
            })
            .to_string()
        })
        .join("\n");
    let mut converger = Converger {
        subset_oracle: Some(|active| Some(active.contains(&1) && active.contains(&2) || active.contains(&3) && active.contains(&4))),
        ..Converger::default()
    };
    let calls = Rc::new(Cell::new(0));
    let result = native_test_util::with_compiler(
        {
            let calls = Rc::clone(&calls);
            move |_work, _arguments, _budget, _events| {
                let call = calls.get();
                assert!(call < 2, "all conflicts must be removed in one withdrawal round");
                calls.set(call + 1);
                Ok(Some(scripted_output(call == 1, if call == 0 { &diagnostics } else { "" }, "")))
            }
        },
        || {
            converger.converge(
                &work,
                &plan,
                None,
                &["check", "--tests"],
                BuildLimits::default(),
                &mut Recorder::default(),
            )
        },
    )
    .unwrap();

    assert!(matches!(result, Convergence::Built(_)));
    assert_eq!(calls.get(), 2);
    assert_eq!(converger.isolation_budget.contexts, 3);
    assert_eq!(converger.per_round, [2]);
    assert_eq!(converger.withdrawn, HashSet::from_iter([1, 3]));
    assert_eq!(converger.abandoned, HashSet::from_iter([1, 3]));
    assert_eq!(converger.interactions, HashMap::from_iter([(1, vec![1, 2]), (3, vec![3, 4])]));
    assert!(converger.census.is_empty());
    assert_eq!(converger.history.len(), 2);
    assert_eq!(converger.history[0].withdrew, 2);
    assert_eq!(converger.history[0].packages.len(), 1);
    assert_eq!(converger.history[0].packages[0].package.as_ref(), "trivial");
    assert_eq!(converger.history[0].packages[0].mutants, 2);
}

#[test]
fn foreign_compiler_census_entries_keep_empty_package_and_mutator_fallbacks() {
    let work = policy_workspace();
    let plan = empty_plan(&work);
    let mut converger = Converger::default();
    let _ = converger.census.insert(99, CompilerReason::isolated());
    let census = converger.tally(&plan);
    assert_eq!(census.len(), 1);
    assert_eq!(census[0].package, "");
    assert_eq!(census[0].mutator, "");
    assert_eq!(census[0].mutants, 1);
}

#[test]
fn rollback_limit_diagnostics_report_exactly_the_last_five_rounds() {
    let work = policy_workspace();
    let failure = Converger::rollback_limit_error(7, 7, &[1, 2, 3, 4, 5, 6, 7], &work, "");
    assert!(failure.message().contains("after 7 of the 7 rollback rounds"), "{failure}");
    assert!(failure.message().contains("28 blamed during this build"), "{failure}");
    assert!(
        failure
            .message()
            .contains("Mutants blamed in the last rounds of this build: 3, 4, 5, 6, 7.\n"),
        "{failure}"
    );
}

#[test]
fn cargo_adapter_uses_the_measured_round_when_scaling_later_invocation_budgets() {
    let work = policy_workspace();
    let plan = empty_plan(&work);
    let outcome = native_test_util::with_compiler(
        |_workspace, arguments, budget, _events| {
            assert_eq!(arguments, ["check", "--tests", "--message-format=json", "--workspace"]);
            assert_eq!(budget, Some(Duration::from_secs(40)));
            Ok(Some(scripted_output(true, "successful check stream", "captured stderr")))
        },
        || {
            invoke::run_cargo(
                &work,
                &plan,
                &["check", "--tests"],
                None,
                BuildLimits {
                    timeout: Some(Duration::from_mins(2)),
                    multiplier: Some(2.0),
                    rollback_rounds: 5,
                },
                Some(Duration::from_secs(20)),
                &mut Recorder::default(),
            )
        },
    )
    .unwrap();
    assert!(outcome.succeeded);
    assert_eq!(outcome.stdout.as_deref(), Some("successful check stream"));
    assert_eq!(outcome.stderr, "captured stderr");
}

#[test]
fn preflight_timeouts_and_missing_compiler_diagnostics_keep_their_distinct_causes() {
    for test_lib in [false, true] {
        for timed_out in [false, true] {
            let work = policy_workspace();
            let plan = empty_plan(&work);
            let verb = if test_lib { "test" } else { "check" };
            let output = if timed_out {
                None
            } else {
                Some(scripted_output(false, "", "driver stopped before diagnostics"))
            };
            let failure = compile_script(vec![(verb, None, Ok(output))], || {
                Converger::check(&work, &plan, None, &[], test_lib, scripted_limits(), &mut Recorder::default())
            })
            .expect_err("neither an expired invocation nor a missing compiler can establish a baseline");
            if timed_out {
                let stage = if test_lib {
                    "test --no-run --lib --no-fail-fast"
                } else {
                    "check --tests --keep-going"
                };
                assert!(
                    failure
                        .message()
                        .starts_with(&format!("the compiler invocation `cargo {stage}` was still running after 19ms")),
                    "{failure}"
                );
            } else {
                let command = if test_lib {
                    "cargo test --no-run --lib"
                } else {
                    "cargo check --tests"
                };
                assert!(
                    failure.message().starts_with(&format!(
                        "'{command}' failed, mutation testing cannot proceed\n\nCargo finished with "
                    )),
                    "{failure}"
                );
                assert!(
                    failure.message().ends_with("\n\nCargo Stderr\ndriver stopped before diagnostics"),
                    "{failure}"
                );
                let status = scripted_output(false, "", "").status;
                assert!(failure.message().contains(&format!("Cargo finished with {status}")), "{failure}");
                assert!(failure.message().contains(".\n\nCargo Arguments\n["), "{failure}");
                assert!(!failure.message().contains("--show-build --leak-dirs"), "{failure}");
                assert!(
                    !failure.message().contains("this tree does not compile before any mutation"),
                    "{failure}"
                );
            }
        }
    }
}

#[test]
fn preflight_silent_abnormal_exit_reports_status_arguments_and_unstructured_output() {
    let mut work = policy_workspace();
    work.cargo.features = vec!["--features".into(), "subject/special".into()];
    work.cargo.profile = Some("mutation".into());
    work.cargo.extra = vec!["--offline".into()];
    let plan = empty_plan(&work);
    #[cfg(windows)]
    let status = std::process::ExitStatus::from_raw(0xc000_0005);
    #[cfg(unix)]
    let status = std::process::ExitStatus::from_raw(9);
    let failure = native_test_util::with_compiler(
        move |_workspace, _arguments, _budget, _events| {
            Ok(Some(std::process::Output {
                status,
                stdout: b"wrapper: compiler terminated unexpectedly\n".to_vec(),
                stderr: "\x1b[2K\x1b[32m    Checking\x1b[0m h3-quinn v0.0.10\r\n\x1b[2K\r\n"
                    .repeat(40)
                    .into_bytes(),
            }))
        },
        || Converger::check(&work, &plan, None, &[], false, scripted_limits(), &mut Recorder::default()),
    )
    .unwrap_err();
    let message = failure.message();
    assert!(message.contains(&format!("Cargo finished with {status}")), "{message}");
    #[cfg(windows)]
    assert!(message.contains("(0xC0000005)"), "{message}");
    assert!(
        message.contains(
            "Cargo Arguments\n[\"check\", \"--tests\", \"--keep-going\", \"--message-format=json\", \"--workspace\", \"--features\", \"subject/special\", \"--profile\", \"mutation\", \"--offline\"]"
        ),
        "{message}"
    );
    assert!(
        message.starts_with("'cargo check --tests' failed, mutation testing cannot proceed\n\nCargo finished with "),
        "{message}"
    );
    assert!(message.contains("wrapper: compiler terminated unexpectedly"), "{message}");
    assert!(message.contains("cargo said nothing on stderr either."), "{message}");
    assert!(message.contains("\n\nCargo Stderr\n"), "{message}");
    assert!(
        message.contains("\n\nCargo Stdout\nwrapper: compiler terminated unexpectedly"),
        "{message}"
    );
    assert!(!message.contains("Checking"), "{message}");
    assert!(!message.contains("\n\n\n"), "{message}");
    assert!(!message.contains("before it reached the code"), "{message}");
}

#[test]
fn fixed_scope_transport_failures_propagate_without_changing_scope() {
    for failing_stage in ["check", "build"] {
        for timed_out in [false, true] {
            let work = policy_workspace();
            let mut plan = empty_plan(&work);
            plan.mutants.push(Mutant {
                package: "trivial".into(),
                ..mutant()
            });
            let mut steps = Vec::new();
            if failing_stage == "build" {
                steps.push(("check", Some("trivial"), Ok(Some(scripted_output(true, "", "")))));
            }
            steps.push((
                failing_stage,
                Some("trivial"),
                if timed_out {
                    Ok(None)
                } else {
                    Err(error!("wide transport failure"))
                },
            ));
            let failure = compile_script(steps, || {
                Converger::default().finish(
                    &work,
                    &mut plan,
                    Some(&["trivial".into()]),
                    scripted_limits(),
                    &mut Recorder::default(),
                )
            })
            .expect_err("failure to supervise the widening build is not a compiler verdict");
            if timed_out {
                assert!(failure.message().contains(&format!("cargo {failing_stage}")), "{failure}");
                assert!(failure.message().contains("19ms"), "{failure}");
            } else {
                assert_eq!(failure.message(), "wide transport failure");
            }
            assert_eq!(plan.mutants[0].outcome, Outcome::Pending);
        }
    }
}

#[test]
fn empty_and_explicitly_whole_scopes_keep_workspace_flags_and_do_not_widen_twice() {
    for (whole_workspace, pending) in [(true, true), (true, false), (false, false)] {
        for failing_stage in [None, Some("check"), Some("build")] {
            let work = policy_workspace();
            let mut plan = empty_plan(&work);
            if pending {
                plan.mutants.push(Mutant {
                    package: "trivial".into(),
                    ..mutant()
                });
            }
            let mut converger = Converger::default();
            if whole_workspace {
                converger.require_whole_workspace();
            }
            let build_package = (!whole_workspace).then_some("trivial");
            let mut steps = vec![(
                "check",
                build_package,
                Ok(Some(scripted_output(failing_stage != Some("check"), "checked", "check failure"))),
            )];
            if failing_stage != Some("check") {
                steps.push((
                    "build",
                    build_package,
                    Ok(Some(scripted_output(failing_stage != Some("build"), "built", "build failure"))),
                ));
            }
            let expected_rounds = u32::try_from(steps.len()).unwrap();
            let built = compile_script(steps, || {
                converger.finish(
                    &work,
                    &mut plan,
                    Some(&["trivial".into()]),
                    scripted_limits(),
                    &mut Recorder::default(),
                )
            })
            .unwrap();
            assert_eq!(built.rounds, expected_rounds);
            assert!(!built.widened);
            assert_eq!(built.stuck.is_some(), failing_stage.is_some());
            if pending {
                assert_eq!(
                    plan.mutants[0].outcome,
                    if failing_stage.is_some() {
                        Outcome::NotBuilt
                    } else {
                        Outcome::Pending
                    }
                );
            }
        }
    }
}

#[test]
fn fixed_finish_stops_at_the_original_failure_without_retrying_other_scopes() {
    for (check_fails, build_fails) in [(false, false), (true, false), (false, true)] {
        let work = policy_workspace();
        let mut plan = empty_plan(&work);
        plan.mutants.push(Mutant {
            package: "trivial".into(),
            ..mutant()
        });
        let success = |text| Ok(Some(scripted_output(true, text, "")));
        let failure = |text| Ok(Some(scripted_output(false, "", text)));
        let mut steps = vec![(
            "check",
            Some("trivial"),
            if check_fails { failure("narrow-check") } else { success("checked") },
        )];
        if !check_fails {
            steps.push((
                "build",
                Some("trivial"),
                if build_fails { failure("narrow-build") } else { success("built") },
            ));
        }
        let expected_rounds = u32::try_from(steps.len()).expect("there are at most three scripted rounds");
        let built = compile_script(steps, || {
            Converger::default().finish(
                &work,
                &mut plan,
                Some(&["trivial".into()]),
                scripted_limits(),
                &mut Recorder::default(),
            )
        })
        .unwrap();
        assert_eq!(built.rounds, expected_rounds);
        assert_eq!(built.history.len(), usize::try_from(expected_rounds).unwrap());
        assert!(!built.widened);
        assert_eq!(built.binaries.len(), 0);
        if !check_fails && !build_fails {
            assert!(built.stuck.is_none());
            assert_eq!(built.artifacts, "built");
            assert_eq!(plan.mutants[0].outcome, Outcome::Pending);
        } else {
            let stuck = built.stuck.expect("both narrow and whole scopes failed");
            let diagnostic = stuck.reason.as_str();
            assert!(
                diagnostic.contains(if check_fails { "narrow-check" } else { "narrow-build" }),
                "{diagnostic}"
            );
            assert!(
                !diagnostic.contains(if check_fails { "wide-check" } else { "wide-build" }),
                "{diagnostic}"
            );
            assert_eq!(stuck.ordinals, [plan.mutants[0].ordinal]);
            assert_eq!(plan.mutants[0].outcome, Outcome::NotBuilt);
            assert_eq!(built.artifacts.len(), 0);
        }
        assert_eq!(built.withdrawn, 0);
    }
}

#[test]
fn compiler_timeout_and_transport_errors_propagate_before_later_stages_are_started() {
    for failing_stage in ["check", "build"] {
        for timed_out in [false, true] {
            let work = policy_workspace();
            let mut plan = empty_plan(&work);
            plan.mutants.push(Mutant {
                package: "trivial".into(),
                ..mutant()
            });
            let mut steps = Vec::new();
            if failing_stage == "build" {
                steps.push(("check", Some("trivial"), Ok(Some(scripted_output(true, "checked", "")))));
            }
            steps.push((
                failing_stage,
                Some("trivial"),
                if timed_out {
                    Ok(None)
                } else {
                    Err(error!("scripted transport failure"))
                },
            ));
            let failure = compile_script(steps, || {
                Converger::default().finish(
                    &work,
                    &mut plan,
                    Some(&["trivial".into()]),
                    scripted_limits(),
                    &mut Recorder::default(),
                )
            })
            .expect_err("a failed Cargo transport or budget cannot produce a completed build");
            if timed_out {
                assert!(failure.message().contains("19ms"), "{failure}");
                assert!(failure.message().contains(failing_stage), "{failure}");
            } else {
                assert_eq!(failure.message(), "scripted transport failure");
            }
            assert_eq!(plan.mutants[0].outcome, Outcome::Pending);
        }
    }
}

#[test]
fn preflight_checks_pin_library_mode_package_selection_and_diagnostic_priority() {
    let work = policy_workspace();
    let mut plan = empty_plan(&work);
    plan.specs.insert("trivial".into(), (Utf8PathBuf::new(), "0.0.0".into()));
    let messages = [
        serde_json::json!({"reason":"compiler-message","manifest_path":work.root.join("unrelated/Cargo.toml"),"message":{"level":"error","rendered":"unrelated diagnostic\n"}}),
        serde_json::json!({"reason":"compiler-message","manifest_path":work.root.join("Cargo.toml"),"message":{"level":"error","rendered":"selected diagnostic\n"}}),
    ].map(|message| message.to_string()).join("\n");
    for test_lib in [false, true] {
        let verb = if test_lib { "test" } else { "check" };
        let failure = compile_script(vec![(verb, None, Ok(Some(scripted_output(false, &messages, "fallback"))))], || {
            Converger::check(
                &work,
                &plan,
                None,
                &["trivial".into()],
                test_lib,
                scripted_limits(),
                &mut Recorder::default(),
            )
        })
        .expect_err("both selected and unrelated compiler errors prevent preflight");
        let diagnostic = failure.message();
        let selected = diagnostic
            .find("selected diagnostic")
            .expect("the selected package diagnostic is retained");
        let unrelated = diagnostic
            .find("unrelated diagnostic")
            .expect("the unrelated package diagnostic is retained");
        assert!(selected < unrelated, "{diagnostic}");
        assert!(
            diagnostic.contains(if test_lib {
                "`cargo test --no-run --lib` reproduces it"
            } else {
                "`cargo check --tests` reproduces it"
            }),
            "{diagnostic}"
        );
        assert!(!diagnostic.contains("fallback"), "{diagnostic}");
    }
}

/// The ordinals [`blame`] attributed, without the error codes it attributed them under.
///
/// Every one of these tests predates the census and asks only which mutants were named, so
/// they say so directly rather than each spelling out a code they do not care about.
fn ordinals_blamed(stdout: &str, root: &Utf8Path, guards: &Guards) -> HashSet<u32> {
    blame(stdout, root, guards).into_keys().collect()
}

fn artifact_message(path: &Utf8Path) -> String {
    serde_json::json!({
        "reason": "compiler-artifact",
        "filenames": [path.as_str()],
    })
    .to_string()
}

#[test]
fn build_evidence_distinguishes_fresh_rebuilt_and_failed_targets() {
    let stdout = [
        serde_json::json!({
            "reason": "compiler-artifact",
            "fresh": true,
            "target": {"name": "ready", "kind": ["lib"]},
            "profile": {"test": false},
        }),
        serde_json::json!({
            "reason": "compiler-artifact",
            "fresh": false,
            "target": {"name": "subject", "kind": ["lib"]},
            "profile": {"test": true},
        }),
        serde_json::json!({
            "reason": "compiler-message",
            "target": {"name": "subject", "kind": ["lib"]},
            "message": {"level": "error", "message": "failed"},
        }),
    ]
    .map(|message| message.to_string())
    .join("\n");

    assert_eq!(
        build_evidence(&stdout, true),
        messages::BuildEvidence {
            fresh: 1,
            rebuilt: 1,
            rebuilt_targets: vec!["subject (test)".to_owned()],
            failed_targets: vec!["subject (lib)".to_owned(), "subject (test)".to_owned()],
        }
    );
}

#[test]
fn campaign_scale_transcript_decoding_counts_each_artifact_once() {
    const MESSAGES: usize = 40_000;
    let line = serde_json::json!({
        "reason": "compiler-artifact",
        "fresh": true,
        "target": {"name": "subject", "kind": ["lib"]},
        "profile": {"test": false},
    })
    .to_string();
    let transcript = core::iter::repeat_n(line, MESSAGES).collect::<Vec<_>>().join("\n");

    let evidence = build_evidence(&transcript, false);

    assert_eq!(evidence.fresh, MESSAGES);
    assert_eq!(evidence.rebuilt, 0);
    assert_eq!(evidence.rebuilt_targets.len(), 0);
    assert_eq!(evidence.failed_targets.len(), 0);
}

#[test]
fn cargo_invocation_identifies_test_harness_compilation() {
    for verb in [
        &["test", "--no-run", "--lib"][..],
        &["check", "--tests"][..],
        &["build", "--test", "cli"][..],
        &["check", "--all-targets"][..],
    ] {
        assert!(compiles_test_harnesses(verb), "{verb:?}");
    }
    for verb in [&["check", "--lib"][..], &["build", "--bin", "cli"][..]] {
        assert!(!compiles_test_harnesses(verb), "{verb:?}");
    }
}

#[derive(Default)]
struct EvidenceEvents {
    convergence: usize,
    isolation: usize,
}

impl Events for EvidenceEvents {
    fn phase(&mut self, _verb: &str, _detail: &str) {}

    fn mutant(&mut self, _mutant: &Mutant) {}

    fn wants_convergence_evidence(&self) -> bool {
        true
    }

    fn convergence_evidence(
        &mut self,
        _round: u32,
        _written: &[&std::path::Path],
        _fresh: usize,
        _rebuilt: usize,
        _rebuilt_targets: &[String],
        _failed_targets: &[String],
    ) {
        self.convergence = self.convergence.saturating_add(1);
    }

    fn wants_isolation_evidence(&self) -> bool {
        true
    }

    fn isolation_evidence(
        &mut self,
        _active: usize,
        _population: usize,
        _written: &[&std::path::Path],
        _fresh: usize,
        _rebuilt: usize,
        _failed_targets: &[String],
    ) {
        self.isolation = self.isolation.saturating_add(1);
    }
}

#[test]
fn convergence_evidence_remains_available_to_explicit_consumers() {
    let (_dir, work) = trivial_workspace("build-evidence-opt-in-");
    let plan = empty_plan(&work);
    let mut events = EvidenceEvents::default();

    let result = Converger::default()
        .converge(&work, &plan, None, &["check", "--lib"], BuildLimits::default(), &mut events)
        .expect("check");

    assert!(matches!(result, Convergence::Built(_)));
    assert_eq!(events.convergence, 1);
}

#[test]
fn mixed_test_invocations_preserve_the_exact_failed_verb() {
    let (_dir, work) = trivial_workspace("build-failure-context-");
    let plan = empty_plan(&work);
    let stdout = serde_json::json!({
        "reason": "compiler-message",
        "package_id": "path+file:///workspace#trivial@0.0.0",
        "target": {"name": "trivial", "kind": ["lib"]},
        "message": {
            "level": "error",
            "message": "failed",
            "code": {"code": "E0308"},
            "spans": [{"file_name": "src/lib.rs", "is_primary": true}],
        },
    })
    .to_string();

    assert_eq!(
        failure_contexts(&stdout, &plan, &work.root, &["check", "--tests"]),
        [FailureContext {
            package: "trivial".to_owned(),
            target: "trivial".to_owned(),
            kind: "lib".to_owned(),
            proof_verb: vec!["check".to_owned(), "--tests".to_owned()],
            files: HashSet::from_iter([Utf8PathBuf::from("src/lib.rs")]),
            codes: HashSet::from_iter(["E0308".to_owned()]),
            locations: HashMap::default(),
        }]
    );
    assert_eq!(
        failure_contexts(&stdout, &plan, &work.root, &["check", "--tests"])[0].verb(),
        ["check", "--tests"]
    );
}

#[test]
fn failure_contexts_ignore_incomplete_messages_and_preserve_outside_spans() {
    let (_dir, work) = trivial_workspace("build-failure-context-edges-");
    let plan = empty_plan(&work);
    let stdout = [
        "not JSON".to_owned(),
        serde_json::json!({
            "reason": "compiler-message",
            "message": {"level": "error", "message": "no target"},
        })
        .to_string(),
        serde_json::json!({
            "reason": "compiler-message",
            "target": {"name": "unknown", "kind": ["lib"]},
            "message": {"level": "error", "message": "no package"},
        })
        .to_string(),
        serde_json::json!({
            "reason": "compiler-message",
            "package_id": "path+file:///workspace#trivial@0.0.0",
            "target": {"name": "trivial", "kind": ["lib"]},
            "message": {
                "level": "error",
                "message": "failed",
                "spans": [
                    {"is_primary": false},
                    {"file_name": "C:/outside/lib.rs", "is_primary": true},
                ],
            },
        })
        .to_string(),
    ]
    .join("\n");

    let contexts = failure_contexts(&stdout, &plan, &work.root, &["check", "--lib"]);

    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].files, HashSet::from_iter([Utf8PathBuf::from("C:/outside/lib.rs")]));
}

#[test]
fn type_diagnostics_try_type_affecting_mutators_before_the_complete_population() {
    let mut plan = empty_plan(&trivial_workspace("build-effect-tier-").1);
    plan.mutants = vec![
        Mutant {
            ordinal: 1,
            mutator: "relational.lt_to_le".into(),
            ..mutant()
        },
        Mutant {
            ordinal: 2,
            mutator: "fn_value.default".into(),
            ..mutant()
        },
    ];
    let mut tiers = Vec::new();

    push_isolation_tiers(
        &mut tiers,
        HashSet::from_iter([1, 2]),
        &plan,
        &HashSet::from_iter(["E0308".to_owned()]),
    );

    assert_eq!(tiers, [HashSet::from_iter([2]), HashSet::from_iter([1, 2])]);
}

#[test]
fn unattributed_isolation_expands_only_through_the_failing_packages_dependency_cone() {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the oracle matches subset_fails's Option<bool> verdict, where None is an indeterminate build"
    )]
    fn dependency_mutant_fails(active: &HashSet<u32>) -> Option<bool> {
        Some(active.contains(&2))
    }

    let (_dir, work) = trivial_workspace("build-causal-cone-");
    let mut plan = empty_plan(&work);
    plan.reach
        .insert("app".to_owned(), HashSet::from_iter(["app".to_owned(), "dependency".to_owned()]));
    plan.mutants = vec![
        Mutant {
            ordinal: 1,
            package: "app".to_owned().into(),
            file: Utf8PathBuf::from("app/src/lib.rs").into(),
            ..mutant()
        },
        Mutant {
            ordinal: 2,
            package: "dependency".to_owned().into(),
            file: Utf8PathBuf::from("dependency/src/lib.rs").into(),
            ..mutant()
        },
        Mutant {
            ordinal: 3,
            package: "unrelated".to_owned().into(),
            file: Utf8PathBuf::from("unrelated/src/lib.rs").into(),
            ..mutant()
        },
    ];
    let stdout = serde_json::json!({
        "reason": "compiler-message",
        "package_id": "path+file:///workspace#app@0.0.0",
        "target": {"name": "app", "kind": ["lib"]},
        "message": {
            "level": "error",
            "message": "failed",
            "spans": [{"file_name": "app/src/lib.rs", "is_primary": true}],
        },
    })
    .to_string();
    let mut converger = Converger {
        subset_oracle: Some(dependency_mutant_fails),
        ..Converger::default()
    };
    let failed_roots = vec!["app".to_owned(), "feature-enabler".to_owned()];
    let isolated = converger
        .isolate_scoped(
            &work,
            &plan,
            &stdout,
            &["check", "--lib"],
            Some(&failed_roots),
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the scripted proof builds ran");

    assert!(matches!(isolated.as_slice(), [Isolation::Blamed(ordinals)] if ordinals == &[2]));
    assert!(
        converger
            .proof_roots
            .iter()
            .all(|roots| roots.as_deref() == Some(failed_roots.as_slice())),
        "every proof must preserve the failed invocation's package roots"
    );

    let mut workspace_converger = Converger {
        subset_oracle: Some(dependency_mutant_fails),
        ..Converger::default()
    };
    let workspace_isolated = workspace_converger
        .isolate_scoped(
            &work,
            &plan,
            &stdout,
            &["check", "--lib"],
            None,
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the workspace proof builds ran");

    assert!(matches!(workspace_isolated.as_slice(), [Isolation::Blamed(ordinals)] if ordinals == &[2]));
    assert!(
        workspace_converger.proof_roots.iter().all(Option::is_none),
        "workspace proofs must preserve whole-workspace selection"
    );
}

#[test]
fn a_failure_mode_that_does_not_reproduce_with_the_complete_cone_is_not_unresolved() {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the oracle matches subset_fails's Option<bool> verdict, where None is an indeterminate build"
    )]
    fn mode_compiles(_active: &HashSet<u32>) -> Option<bool> {
        Some(false)
    }

    let (_dir, work) = trivial_workspace("build-non-reproducing-mode-");
    let mut plan = empty_plan(&work);
    plan.reach.insert("trivial".to_owned(), HashSet::from_iter(["trivial".to_owned()]));
    plan.mutants = vec![Mutant {
        ordinal: 1,
        package: "trivial".to_owned().into(),
        file: Utf8PathBuf::from("src/lib.rs").into(),
        ..mutant()
    }];
    let stdout = serde_json::json!({
        "reason": "compiler-message",
        "package_id": "path+file:///workspace#trivial@0.0.0",
        "target": {"name": "trivial", "kind": ["lib"]},
        "message": {
            "level": "error",
            "message": "failed",
            "spans": [{"file_name": "src/lib.rs", "is_primary": true}],
        },
    })
    .to_string();
    let mut converger = Converger {
        subset_oracle: Some(mode_compiles),
        ..Converger::default()
    };

    let isolated = converger
        .isolate_scoped(
            &work,
            &plan,
            &stdout,
            &["check", "--tests"],
            None,
            BuildLimits::default(),
            &mut Recorder::default(),
        )
        .expect("the scripted proof builds ran");

    assert!(
        isolated.is_empty(),
        "a failure context that succeeds with every candidate is not unresolved"
    );
}

#[test]
fn inconclusive_failure_modes_remain_unresolved() {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the oracle matches subset_fails's Option<bool> verdict, where None is an indeterminate build"
    )]
    fn populated_passes(_active: &HashSet<u32>) -> Option<bool> {
        Some(false)
    }

    fn populated_is_indeterminate(active: &HashSet<u32>) -> Option<bool> {
        active.is_empty().then_some(false)
    }

    let (_dir, work) = trivial_workspace("build-inconclusive-mode-");
    let mut plan = empty_plan(&work);
    plan.reach.insert("trivial".to_owned(), HashSet::from_iter(["trivial".to_owned()]));
    plan.mutants = vec![Mutant {
        ordinal: 1,
        package: "trivial".to_owned().into(),
        file: Utf8PathBuf::from("src/lib.rs").into(),
        ..mutant()
    }];
    let stdout = serde_json::json!({
        "reason": "compiler-message",
        "package_id": "path+file:///workspace#trivial@0.0.0",
        "target": {"name": "trivial", "kind": ["lib"]},
        "message": {
            "level": "error",
            "message": "failed",
            "spans": [{"file_name": "src/lib.rs", "is_primary": true}],
        },
    })
    .to_string();

    for (index, oracle) in [populated_passes as fn(&HashSet<u32>) -> Option<bool>, populated_is_indeterminate]
        .into_iter()
        .enumerate()
    {
        let mut converger = Converger {
            subset_oracle: Some(oracle),
            ..Converger::default()
        };
        let isolated = converger
            .isolate_scoped(
                &work,
                &plan,
                &stdout,
                &["check", "--tests"],
                None,
                BuildLimits::default(),
                &mut Recorder::default(),
            )
            .expect("the scripted proof builds ran");

        if index == 0 {
            assert!(
                isolated.is_empty(),
                "a passing populated schema is not an unresolved mutation interaction"
            );
            assert_eq!(converger.isolation_budget.proof_count(), 1);
            continue;
        }
        assert_eq!(isolated.len(), 1, "one exact failed invocation produces one unresolved context");
        assert!(matches!(
            isolated.as_slice(),
            [Isolation::Unresolved { ordinals, .. }] if ordinals == &[1]
        ));
        assert_eq!(
            converger.isolation_budget.proof_count(),
            1,
            "the exact failed invocation must be proved once rather than once per possible mode"
        );
    }
}

#[test]
fn isolation_with_no_candidates_has_no_result() {
    let (_dir, work) = trivial_workspace("build-empty-isolation-");
    let plan = empty_plan(&work);

    let isolated = Converger::default()
        .isolate(
            &work,
            &plan,
            None,
            &["check", "--lib"],
            BuildLimits::default(),
            &mut Recorder::default(),
        )
        .expect("the empty isolation ran");

    assert!(isolated.is_none());
}

#[test]
fn passing_bounded_partitions_leave_the_complete_context_unresolved() {
    let work = policy_workspace();
    let mut plan = empty_plan(&work);
    plan.reach.insert("trivial".to_owned(), HashSet::from_iter(["trivial".to_owned()]));
    plan.mutants = (1..=isolation::MAX_ISOLATION_CANDIDATES + 1)
        .map(|ordinal| Mutant {
            ordinal: u32::try_from(ordinal).expect("the isolation limit fits in u32"),
            package: "trivial".to_owned().into(),
            file: Utf8PathBuf::from("src/lib.rs").into(),
            ..mutant()
        })
        .collect();
    let stdout = serde_json::json!({
        "reason": "compiler-message",
        "package_id": "path+file:///workspace#trivial@0.0.0",
        "target": {"name": "trivial", "kind": ["lib"]},
        "message": {
            "level": "error",
            "message": "failed",
            "spans": [{"file_name": "src/lib.rs", "is_primary": true}],
        },
    })
    .to_string();
    let mut converger = Converger {
        subset_oracle: Some(|_| Some(false)),
        ..Converger::default()
    };

    let isolated = converger
        .isolate_scoped(
            &work,
            &plan,
            &stdout,
            &["check", "--lib"],
            None,
            BuildLimits::default(),
            &mut Recorder::default(),
        )
        .expect("bounded partitions use the in-process proof oracle");

    assert!(matches!(
        isolated.as_slice(),
        [Isolation::Unresolved { ordinals, .. }]
            if ordinals.len() == isolation::MAX_ISOLATION_CANDIDATES + 1
    ));
    assert_eq!(converger.isolation_budget.proof_count(), 2);
}

#[test]
fn one_failed_round_isolates_independent_targets_together() {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the oracle matches subset_fails's Option<bool> verdict, where None is an indeterminate build"
    )]
    fn either_mutant_fails(active: &HashSet<u32>) -> Option<bool> {
        Some(active.contains(&1) || active.contains(&2))
    }

    let work = policy_workspace();
    let mut plan = empty_plan(&work);
    plan.reach.insert("first".to_owned(), HashSet::from_iter(["first".to_owned()]));
    plan.reach.insert("second".to_owned(), HashSet::from_iter(["second".to_owned()]));
    plan.mutants = vec![
        Mutant {
            ordinal: 1,
            package: "first".to_owned().into(),
            file: Utf8PathBuf::from("first/src/lib.rs").into(),
            ..mutant()
        },
        Mutant {
            ordinal: 2,
            package: "second".to_owned().into(),
            file: Utf8PathBuf::from("second/src/lib.rs").into(),
            ..mutant()
        },
    ];
    let stdout = [
        serde_json::json!({
            "reason": "compiler-message",
            "package_id": "path+file:///workspace#first@0.0.0",
            "target": {"name": "first", "kind": ["lib"]},
            "message": {
                "level": "error",
                "message": "failed",
                "spans": [{"file_name": "first/src/lib.rs", "is_primary": true}],
            },
        })
        .to_string(),
        serde_json::json!({
            "reason": "compiler-message",
            "package_id": "path+file:///workspace#second@0.0.0",
            "target": {"name": "second", "kind": ["lib"]},
            "message": {
                "level": "error",
                "message": "failed",
                "spans": [{"file_name": "second/src/lib.rs", "is_primary": true}],
            },
        })
        .to_string(),
    ]
    .join("\n");
    let mut converger = Converger {
        subset_oracle: Some(either_mutant_fails),
        ..Converger::default()
    };

    let isolated = converger
        .isolate_scoped(
            &work,
            &plan,
            &stdout,
            &["check", "--lib"],
            None,
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the scripted proof builds ran");

    assert_eq!(isolated.len(), 2);
    assert!(
        isolated
            .iter()
            .any(|result| matches!(result, Isolation::Blamed(ordinals) if ordinals == &[1]))
    );
    assert!(
        isolated
            .iter()
            .any(|result| matches!(result, Isolation::Blamed(ordinals) if ordinals == &[2]))
    );
}

#[test]
fn proof_tiers_hold_unrelated_pending_mutants_inactive_and_find_cross_tier_interactions() {
    #[expect(clippy::unnecessary_wraps, reason = "the oracle type also represents indeterminate proof builds")]
    fn only_pair_fails(active: &HashSet<u32>) -> Option<bool> {
        Some(active == &HashSet::from_iter([1, 2]))
    }

    let work = policy_workspace();
    let mut plan = empty_plan(&work);
    plan.reach
        .insert("app".to_owned(), HashSet::from_iter(["app".to_owned(), "dependency".to_owned()]));
    plan.mutants = vec![
        Mutant {
            ordinal: 1,
            package: "app".to_owned().into(),
            file: Utf8PathBuf::from("app/src/lib.rs").into(),
            ..mutant()
        },
        Mutant {
            ordinal: 2,
            package: "dependency".to_owned().into(),
            file: Utf8PathBuf::from("dependency/src/lib.rs").into(),
            ..mutant()
        },
    ];
    let stdout = serde_json::json!({
        "reason": "compiler-message",
        "package_id": "path+file:///workspace#app@0.0.0",
        "target": {"name": "app", "kind": ["lib"]},
        "message": {
            "level": "error",
            "message": "failed",
            "spans": [{"file_name": "app/src/lib.rs", "is_primary": true}],
        },
    })
    .to_string();
    let mut converger = Converger {
        subset_oracle: Some(only_pair_fails),
        ..Converger::default()
    };

    let isolated = converger
        .isolate_scoped(
            &work,
            &plan,
            &stdout,
            &["check", "--lib"],
            None,
            BuildLimits::default(),
            &mut Recorder::default(),
        )
        .expect("proof builds");

    assert!(matches!(
        isolated.as_slice(),
        [Isolation::Interaction { members, .. }] if members == &[1, 2]
    ));
}

#[test]
fn interaction_minimization_reuses_halves_already_proved_clean() {
    static OBSERVED: OnceLock<Mutex<Vec<Vec<u32>>>> = OnceLock::new();

    #[expect(clippy::unnecessary_wraps, reason = "the oracle type also represents indeterminate proof builds")]
    fn only_pair_fails(active: &HashSet<u32>) -> Option<bool> {
        let mut key = active.iter().copied().collect::<Vec<_>>();
        key.sort_unstable();
        OBSERVED
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .expect("oracle observations")
            .push(key);
        Some(active == &HashSet::from_iter([1, 2]))
    }

    let observations = OBSERVED.get_or_init(|| Mutex::new(Vec::new()));
    observations.lock().expect("oracle observations").clear();
    let work = policy_workspace();
    let mut plan = empty_plan(&work);
    plan.mutants = [1, 2]
        .map(|ordinal| Mutant {
            ordinal,
            item_path: format!("subject::item_{ordinal}").into(),
            ..mutant()
        })
        .into();
    let mut converger = Converger {
        subset_oracle: Some(only_pair_fails),
        ..Converger::default()
    };

    let isolated = converger
        .isolate(&work, &plan, None, &["check"], BuildLimits::default(), &mut Recorder::default())
        .expect("proofs")
        .expect("interaction");
    let observed = observations.lock().expect("oracle observations").clone();

    assert!(matches!(isolated, Isolation::Interaction { .. }));
    assert_eq!(observed.iter().filter(|active| active.as_slice() == [1]).count(), 1);
    assert_eq!(observed.iter().filter(|active| active.as_slice() == [2]).count(), 1);
    assert_eq!(converger.isolation_budget.proof_count(), observed.len());
}

/// The bar is what a reader watches during the long silences, so it has to be recognised.
#[test]
fn cargos_progress_bar_is_told_apart_from_the_things_it_wanted_to_say() {
    assert!(is_progress("    Building [====>    ] 4/17: serde_core, quote"));
    assert!(is_progress("   Compiling [=>       ] 1/9: syn"));
    assert!(is_progress("\u{1b}[1;36m    Building\u{1b}[0m [====>    ] 4/17: serde_core, quote"));

    assert!(!is_progress("   Compiling serde v1.0.229"));
    assert!(!is_progress(
        "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 6.14s"
    ));
    assert!(!is_progress(""));
}

/// The escape valve exists to reproduce what running cargo directly would have shown, so it
/// passes the compiler's own rendering through untouched, warnings included.
#[test]
fn a_diagnostic_is_surfaced_the_way_the_compiler_rendered_it() {
    let message = |level: &str| {
        format!(
            r#"{{"reason":"compiler-message","message":{{"level":"{level}","message":"mismatched types","rendered":"error[E0308]: mismatched types\n --> src/lib.rs:2:5\n"}}}}"#
        )
    };

    assert_eq!(
        rendered_diagnostic(&message("error")).as_deref(),
        Some("error[E0308]: mismatched types\n --> src/lib.rs:2:5\n")
    );

    assert!(rendered_diagnostic(&message("warning")).is_some());
}

/// Everything else on the stream is cargo talking about its own progress, not a diagnostic.
#[test]
fn a_line_that_is_not_a_compiler_message_yields_no_diagnostic() {
    assert!(rendered_diagnostic(r#"{"reason":"compiler-artifact","target":{"name":"serde"}}"#).is_none());
    assert!(rendered_diagnostic("    Building [====>    ] 4/17: serde").is_none());
    assert!(rendered_diagnostic("").is_none());
}

/// A message cargo did not render carries nothing a reader could act on.
#[test]
fn a_message_without_a_rendering_yields_nothing() {
    let bare = r#"{"reason":"compiler-message","message":{"level":"error","message":"could not find `nope`","spans":[]}}"#;

    assert!(rendered_diagnostic(bare).is_none());
    assert!(rendered_diagnostic(r#"{"reason":"compiler-message","message":{"level":"error","rendered":"   "}}"#).is_none());
}

/// Cargo draws its bar with carriage returns and no newlines, so a reader that split only on
/// newlines would see one enormous line at the very end and nothing at all while it mattered.
#[test]
fn the_reader_splits_on_carriage_returns_as_well_as_newlines() {
    let (sender, lines) = mpsc::sync_channel(64);
    let text = "one\rtwo\nthree\r\nfour";

    let collected = read_pipe(io::Cursor::new(text), Stream::Prose, &sender)
        .expect("spawn reader")
        .join()
        .expect("reader");

    drop(sender);

    let seen: Vec<String> = lines.into_iter().map(|(_, line)| line).collect();

    assert_eq!(seen, ["one", "two", "three", "four"]);
    assert_eq!(collected.text, text.as_bytes());
    assert!(collected.complete, "a stream read to its end is the whole of it");
    assert!(collected.within_limits, "short output stays within the normal output limit");
}

/// A pipe that fails part way through is not a stream that ended.
///
/// `supervise` refuses a build whose readers are incomplete, because a truncated JSON stream loses
/// artifacts and a run that lost them reports the test binaries it could not find as ones that do
/// not exist, and excuses the mutants in files it could not see as never built. A reader that
/// stopped on an `EIO` and handed back what it had would walk in through the one door that guard
/// does not watch: the thread is finished, so the bytes look like the whole of what cargo said.
#[test]
fn a_pipe_that_fails_part_way_is_not_read_as_the_end_of_the_stream() {
    /// Yields one chunk and then refuses, the way a pipe whose writer died mid-stream does.
    struct Faltering(bool);

    impl io::Read for Faltering {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 {
                return Err(io::Error::other("the read a test asked to fail"));
            }

            self.0 = true;

            let said = b"{\"reason\":\"compiler-artifact\"}\n";
            buf[..said.len()].copy_from_slice(said);

            Ok(said.len())
        }
    }

    let (sender, _lines) = mpsc::sync_channel(64);
    let reader = read_pipe(Faltering(false), Stream::Json, &sender).expect("spawn reader");
    let stdout = reader
        .join()
        .expect("the scripted reader returns an I/O error rather than panicking");
    assert!(!stdout.complete, "a failed read must not be passed off as complete");
}

#[test]
fn build_readers_abandon_a_blocked_pipe_at_the_production_drain_deadline() {
    let (release, blocked) = mpsc::channel::<()>();
    let (ended, completion) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        blocked
            .recv()
            .expect("the test releases the blocked reader after observing the deadline");
        ended.send(()).expect("the test waits for reader cleanup");
        Pipe {
            text: Vec::new(),
            complete: true,
            within_limits: true,
        }
    });
    let (_sender, lines) = mpsc::sync_channel(1);
    let control = tick::ClockControl::new();
    let clock = control.to_clock();
    let deadline = clock.instant() + Duration::from_millis(20);
    let mut pauses = Vec::new();
    let (stdout, stderr) = finish_readers_with(
        Some(Ok(reader)),
        None,
        &lines,
        &mut crate::testing::Recorder::default(),
        deadline,
        || clock.instant(),
        |duration| {
            assert!(pauses.is_empty(), "one production backoff reaches the controlled drain deadline");
            pauses.push(duration);
            control.advance(duration);
        },
    );
    release.send(()).expect("the reader is retained until supervision stops");
    completion.recv().expect("the released reader completes");
    assert!(stdout.is_none() && stderr.is_none());
    assert_eq!(clock.instant(), deadline);
    assert_eq!(pauses, [Duration::from_millis(20)]);
}

/// A small configurable limit lets the failure path be tested without allocating megabytes.
#[test]
fn a_build_past_its_output_limit_fails_without_retaining_the_excess() {
    let directory = crate::testing::workdir("build-output-limit-");
    let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("utf8");
    let work = Workspace::adopt(root.clone(), root.join("target"));
    let mut command = Command::new(crate::testing::helper_binary_path().as_std_path());

    let _configured = command
        .arg(crate::testing::directive("print:the compiler said more than sixteen bytes"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let error = supervise_with_limits(
        command,
        &work,
        Some(Duration::from_secs(30)),
        &mut crate::testing::Recorder::default(),
        OutputLimits {
            retained: 16,
            line: 64,
            backlog: 1,
        },
    )
    .expect_err("output above the configured limit is not parsed as a complete build");

    assert!(
        error
            .to_string()
            .contains("configured 16-byte retained or 64-byte per-line build-output limit"),
        "{error}"
    );
}

/// The public defaults, rather than test-only reduced limits, exceed the historical stream and line
/// caps.
#[test]
fn default_output_limits_accept_large_streams_and_lines() {
    const OLD_STREAM_LIMIT: usize = 4 * 1024 * 1024;
    const LINE_LENGTH: usize = 128 * 1024;

    let mut output = Vec::with_capacity(OLD_STREAM_LIMIT + LINE_LENGTH);
    while output.len() <= OLD_STREAM_LIMIT {
        output.extend(std::iter::repeat_n(b'x', LINE_LENGTH - 1));
        output.push(b'\n');
    }

    let (sender, lines) = mpsc::sync_channel(64);
    let pipe = read_pipe(io::Cursor::new(output.clone()), Stream::Prose, &sender)
        .expect("spawn reader")
        .join()
        .expect("reader");
    drop(sender);
    drop(lines);

    assert_eq!(pipe.text, output);
    assert!(pipe.complete);
    assert!(pipe.within_limits, "the production defaults regressed to their old bounds");
}

/// A small retained cap records truncation while continuing to drain the pipe.
#[test]
fn an_over_limit_pipe_keeps_only_its_configured_prefix() {
    let (sender, _lines) = mpsc::sync_channel(4);
    let pipe = read_pipe_with_limits(
        io::Cursor::new("0123456789\n"),
        Stream::Prose,
        &sender,
        OutputLimits {
            retained: 4,
            line: 16,
            backlog: 4,
        },
    )
    .expect("spawn reader")
    .join()
    .expect("reader");

    assert_eq!(pipe.text, b"0123");
    assert!(pipe.complete, "the pipe was still drained to EOF");
    assert!(!pipe.within_limits, "the capped output is explicitly marked incomplete");
}

#[test]
fn reader_thread_creation_failure_is_reported_as_incomplete_output() {
    let (sender, lines) = mpsc::sync_channel(1);
    let _refused = crate::exec::faults::arm(crate::exec::faults::Fault::Thread);

    let failure = read_pipe(io::Cursor::new("cargo output"), Stream::Prose, &sender).expect_err("thread creation was asked to fail");
    drop(sender);
    let mut events = crate::testing::Recorder::default();
    let (stdout, _stderr) = finish_readers(
        Some(Err(failure)),
        None,
        &lines,
        &mut events,
        Instant::now() + Duration::from_secs(1),
    );

    assert!(stdout.is_none(), "a reader that could not be created was treated as complete");
}

/// Finishing readers continues narration, so a bounded channel never turns collection into a
/// post-build deadlock.
#[test]
fn finishing_readers_drains_a_backpressured_narration_channel() {
    let (sender, lines) = mpsc::sync_channel(0);
    let stdout = read_pipe_with_limits(
        io::Cursor::new("first\nsecond\n"),
        Stream::Prose,
        &sender,
        OutputLimits {
            retained: 64,
            line: 64,
            backlog: 0,
        },
    );
    let mut events = crate::testing::Recorder::default();

    let (stdout, stderr) = finish_readers(Some(stdout), None, &lines, &mut events, Instant::now() + Duration::from_secs(5));

    assert_eq!(stdout.expect("the reader was drained").text, b"first\nsecond\n");
    assert!(stderr.is_some(), "an absent stderr pipe is an empty complete stream");
}

use crate::ops::collect::{Shape, collect, into_mutants};
use crate::ops::registry::Selection;
use crate::parse::SourceFile;

/// The diagnostic from a build that could not be made to compile, or a panic if it did.
fn stuck_reason(convergence: Convergence) -> String {
    match convergence {
        Convergence::Built(_stdout) => panic!("the build was expected not to compile"),
        Convergence::Stuck(reason) => reason.to_string(),
    }
}

/// A workspace holding one trivial crate, so a real cargo invocation is cheap.
pub(super) fn trivial_workspace(prefix: &str) -> (tempfile::TempDir, Workspace) {
    let dir = crate::testing::workdir(prefix);
    let root = Utf8PathBuf::from_path_buf(dir.path().join("src")).expect("utf8");

    crate::testing::write_project(
        root.as_std_path(),
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"trivial\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n",
            ),
            ("src/lib.rs", "pub const A: i32 = 1;\n"),
        ],
    );

    let target = Utf8PathBuf::from_path_buf(dir.path().join("target")).expect("utf8");
    let work = Workspace::adopt(root, target);

    (dir, work)
}

#[test]
fn convergence_still_checks_a_library_without_a_test_harness() -> Result<()> {
    let (_dir, work) = trivial_workspace("build-library-without-harness-");
    fs::write(
        work.root.join("Cargo.toml").as_std_path(),
        "[package]\nname = \"trivial\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[lib]\ntest = false\n\n[workspace]\n",
    )?;
    fs::create_dir(work.root.join("tests"))?;
    fs::write(
        work.root.join("tests/library_dependency.rs"),
        "#[test] fn sees_library() { assert_eq!(trivial::A, 1); }\n",
    )?;
    let mut plan = empty_plan(&work);
    let _previous = plan.specs.insert("trivial".to_owned(), (Utf8PathBuf::new(), "0.0.0".to_owned()));
    let build = Converger::default().finish(
        &work,
        &mut plan,
        None,
        BuildLimits::default(),
        &mut crate::testing::Recorder::default(),
    )?;

    assert!(
        build.stuck.is_none() && build.artifacts.contains("\"reason\":\"compiler-artifact\""),
        "the library source was skipped by the target selectors"
    );
    assert_eq!(build.binaries.len(), 1);
    assert_eq!(build.binaries[0].target, "library_dependency");
    Ok(())
}

#[test]
fn finish_keeps_all_frozen_root_specs_when_only_one_root_produces_a_test_binary() {
    let mut work = policy_workspace();
    work.cargo.features = vec!["--all-features".to_owned()];
    let mut plan = empty_plan(&work);
    plan.specs
        .insert("selected".to_owned(), (Utf8PathBuf::from("selected"), "1.0.0".to_owned()));
    plan.specs
        .insert("feature-root".to_owned(), (Utf8PathBuf::from("feature-root"), "2.0.0".to_owned()));
    plan.mutants.push(Mutant {
        package: "selected".to_owned().into(),
        file: Utf8PathBuf::from("selected/src/lib.rs").into(),
        ..mutant()
    });

    let frozen_roots = ["selected".to_owned(), "feature-root".to_owned()];
    let selected = ["selected".to_owned()];
    let workspace_spec = if cfg!(windows) {
        "path+file:///C:/synthetic/build-policy"
    } else {
        "path+file:///synthetic/build-policy"
    };
    let expected_packages = vec![
        format!("{workspace_spec}/selected#selected@1.0.0"),
        format!("{workspace_spec}/feature-root#feature-root@2.0.0"),
    ];
    let expected_command_packages = expected_packages.clone();
    let observed_commands = Rc::new(RefCell::new(Vec::new()));
    let record_command = Rc::clone(&observed_commands);
    let executable = work.target.join("debug/deps/selected-test");
    let artifact = serde_json::json!({
        "reason": "compiler-artifact",
        "package_id": expected_packages[0].as_str(),
        "profile": {"test": true},
        "target": {"name": "selected", "kind": ["test"]},
        "executable": executable.as_str(),
    })
    .to_string();

    let build = with_compiler(
        move |_work, arguments, _budget, _events| {
            let packages = arguments
                .windows(2)
                .filter(|pair| pair[0] == "--package")
                .map(|pair| pair[1].clone())
                .collect::<Vec<_>>();
            assert_eq!(packages, expected_command_packages);
            assert!(arguments.iter().any(|argument| argument == "--all-features"));
            assert!(!arguments.iter().any(|argument| argument == "--workspace"));

            let verb = arguments[0].clone();
            let stdout = match verb.as_str() {
                "check" => "",
                "build" => artifact.as_str(),
                other => panic!("unexpected Cargo verb: {other}"),
            };
            record_command.borrow_mut().push((verb, packages));

            Ok(Some(scripted_output(true, stdout, "")))
        },
        || {
            let mut converger = Converger::default();
            converger.freeze_context(Some(&frozen_roots));
            converger.finish(&work, &mut plan, Some(&selected), BuildLimits::default(), &mut Recorder::default())
        },
    )
    .expect("the scripted build succeeds");

    assert_eq!(
        observed_commands.borrow().as_slice(),
        &[
            ("check".to_owned(), expected_packages.clone()),
            ("build".to_owned(), expected_packages.clone()),
        ]
    );
    let retained_binaries = build.binaries.iter().map(|binary| binary.package.as_str()).collect::<Vec<_>>();
    assert_eq!(
        (build.stuck.is_none(), build.packages, retained_binaries),
        (true, Some(expected_packages), vec!["selected"])
    );
}

#[test]
fn final_codegen_preserves_cargo_default_and_explicit_job_settings() {
    for extra in [
        vec![],
        vec!["-j".to_owned(), "3".to_owned()],
        vec!["-j3".to_owned()],
        vec!["--jobs".to_owned(), "3".to_owned()],
        vec!["--jobs=3".to_owned()],
        vec!["--jobs=1".to_owned()],
    ] {
        let mut work = policy_workspace();
        work.cargo.extra = extra;
        let mut plan = empty_plan(&work);
        let observed = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&observed);
        let build = with_compiler(
            move |_work, arguments, _budget, _events| {
                recorded.borrow_mut().push(arguments.to_vec());
                Ok(Some(scripted_output(true, "", "")))
            },
            || Converger::default().finish(&work, &mut plan, None, BuildLimits::default(), &mut Recorder::default()),
        )
        .unwrap();
        assert!(build.stuck.is_none());
        let commands = observed.borrow();
        assert_eq!(commands.len(), 2);
        let mut check = vec!["check", "--tests", "--keep-going", "--message-format=json", "--workspace"];
        check.extend(work.cargo.extra.iter().map(String::as_str));
        assert_eq!(commands[0], check);
        let mut codegen = vec!["build", "--tests", "--keep-going", "--message-format=json", "--workspace"];
        codegen.extend(work.cargo.extra.iter().map(String::as_str));
        assert_eq!(commands[1], codegen);
    }
}

/// A build that fails for a reason no guard explains stops rather than looping forever.
#[test]
fn a_build_that_no_guard_explains_stops_with_the_compiler_output() {
    let (_dir, work) = trivial_workspace("build-unattributed-");

    // Broken source that has nothing to do with instrumentation: no mutant can be withdrawn
    // to make it compile, so withdrawing forever would be an infinite loop.
    fs::write(
        work.root.join("src/lib.rs").as_std_path(),
        "pub const A: i32 = \"not an integer\";\n",
    )
    .expect("lib");

    let plan = empty_plan(&work);
    let limits = BuildLimits::default();
    let convergence = Converger::default()
        .converge(
            &work,
            &plan,
            None,
            &["build", "--tests", "--keep-going"],
            limits,
            &mut crate::testing::Recorder::default(),
        )
        .expect("the build ran, however badly");

    assert!(stuck_reason(convergence).contains("could not be attributed"));
}

/// A build that fails before the compiler is reached says so, rather than blaming a mutant.
///
/// The two ways a build can fail unattributably are not the same failure, and the message that
/// serves one misleads about the other. `a_build_that_no_guard_explains_stops_with_the_compiler
/// _output` covers the case where rustc ran and complained about something no guard explains.
/// This one covers the case where rustc was never reached at all: cargo gave up on a build
/// script, so the JSON stream carries no diagnostics and there is nothing to attribute. Telling
/// the reader the tree "does not compile" there sends them hunting for a broken mutant that was
/// never generated.
#[test]
fn a_build_that_never_reached_the_compiler_says_so_rather_than_blaming_the_tree() {
    let (_dir, work) = trivial_workspace("build-no-diagnostics-");

    // A build script that panics fails the build with an exit status and a message on stderr,
    // and with no rustc diagnostic anywhere in the JSON stream.
    fs::write(
        work.root.join("build.rs").as_std_path(),
        "fn main() { panic!(\"the build script refused\"); }\n",
    )
    .expect("build script");

    let plan = empty_plan(&work);
    let convergence = Converger::default()
        .converge(
            &work,
            &plan,
            None,
            &["build", "--tests", "--keep-going"],
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the build ran, however badly");
    let reason = stuck_reason(convergence);

    assert!(reason.contains("Cargo emitted no structured compiler errors"), "{reason}");
    assert!(
        !reason.contains("does not compile"),
        "the message for a tree rustc rejected must not be reused here: {reason}"
    );
    assert!(
        reason.contains("the build script refused"),
        "cargo's own words are the only account of this failure: {reason}"
    );
}

/// Invalid fixed roots are not replaced by an unvalidated workspace context.
#[test]
fn a_fixed_build_that_fails_does_not_widen_to_the_whole_workspace() {
    let (_dir, work) = trivial_workspace("build-widen-");
    let mut plan = empty_plan(&work);
    let select = vec!["no-such-package".to_owned()];

    // Cargo rejects the selection outright, which is exactly the shape of failure the widen
    // path exists for: the narrowing is at fault, not the code being built.
    let build = Converger::default()
        .finish(
            &work,
            &mut plan,
            Some(&select),
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the failed fixed-scope invocation produces a build result");

    assert!(!build.widened);
    assert!(build.stuck.is_some());
}

/// Targets that cargo-gamma will not run do not belong to its compilation oracle.
#[test]
fn the_final_build_does_not_compile_examples_or_benches() {
    let (_dir, work) = trivial_workspace("build-non-test-targets-");

    fs::create_dir_all(work.root.join("examples").as_std_path()).expect("examples");
    fs::write(
        work.root.join("examples/broken.rs").as_std_path(),
        "fn main() { let _: i32 = \"not an integer\"; }\n",
    )
    .expect("example");
    fs::create_dir_all(work.root.join("benches").as_std_path()).expect("benches");
    fs::write(
        work.root.join("benches/broken.rs").as_std_path(),
        "fn main() { let _: i32 = \"not an integer\"; }\n",
    )
    .expect("bench");

    let mut plan = empty_plan(&work);
    let build = Converger::default()
        .finish(
            &work,
            &mut plan,
            Some(&["trivial".to_owned()]),
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("non-test targets are not part of the build");

    assert!(build.stuck.is_none(), "examples and benches must not affect the test oracle");
    assert!(
        !build.binaries.is_empty(),
        "the test oracle still contains its runnable test binary"
    );
    assert_eq!(
        build.history.len(),
        2,
        "one successful check and one successful build settle the schema"
    );
}

/// Library-only selection applies to preflight, staging, and the deciding build.
#[test]
fn a_library_only_oracle_never_compiles_integration_targets() {
    let (_dir, mut work) = trivial_workspace("build-test-lib-");

    fs::write(
        work.root.join("src/lib.rs").as_std_path(),
        "#[cfg(all(test, not(feature = \"library-tests\")))] compile_error!(\"selected feature is required\");\n\
         #[cfg(all(test, feature = \"library-tests\"))] mod tests { #[test] fn unit() {} }\n",
    )
    .expect("lib");
    let manifest = work.root.join("Cargo.toml");
    fs::write(
        manifest.as_std_path(),
        format!(
            "{}\n[features]\nlibrary-tests = []\n",
            fs::read_to_string(manifest.as_std_path()).expect("manifest")
        ),
    )
    .expect("feature");
    work.cargo.features = vec!["--features".to_owned(), "library-tests".to_owned()];
    fs::create_dir_all(work.root.join("tests").as_std_path()).expect("tests");
    fs::write(
        work.root.join("tests/trivial.rs").as_std_path(),
        "compile_error!(\"integration target must not compile\");\n",
    )
    .expect("integration test");
    fs::write(
        work.root.join("src/main.rs").as_std_path(),
        "compile_error!(\"binary target must not compile\");\n",
    )
    .expect("binary target");

    let mut plan = empty_plan(&work);
    let selected = ["trivial".to_owned()];
    let mut converger = Converger::default();
    converger.select_test_lib(true);
    Converger::preflight(
        &work,
        &plan,
        Some(&selected),
        &selected,
        true,
        BuildLimits::default(),
        &mut Recorder::default(),
    )
    .expect("the library harness compiles without the broken integration target");
    assert!(
        converger
            .stage(&work, &mut plan, &selected, BuildLimits::default(), &mut Recorder::default(),)
            .expect("the library-only staging build runs")
            .is_none(),
        "staging must not compile the broken binary or integration target"
    );

    let build = converger
        .finish(&work, &mut plan, Some(&selected), BuildLimits::default(), &mut Recorder::default())
        .expect("the final library-only build succeeds");

    assert!(build.stuck.is_none());
    assert_eq!(build.binaries.len(), 1);
    assert_eq!(build.binaries[0].target, "trivial");
}

/// A workspace of two members, one of which does not compile and is not being mutated.
fn split_workspace(prefix: &str) -> (tempfile::TempDir, Workspace) {
    let dir = crate::testing::workdir(prefix);
    let root = Utf8PathBuf::from_path_buf(dir.path().join("src")).expect("utf8");

    crate::testing::write_project(
        root.as_std_path(),
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"good\", \"broken\"]\nresolver = \"3\"\n"),
            ("good/src/lib.rs", "pub const A: i32 = 1;\n"),
            ("broken/src/lib.rs", "pub const B: i32 = \"gamma-broken-marker\";\n"),
        ],
    );

    for member in ["good", "broken"] {
        crate::testing::write_fixture(
            root.join(member).as_std_path(),
            &[(
                "Cargo.toml",
                &format!("[package]\nname = \"{member}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n"),
            )],
        );
    }

    let target = Utf8PathBuf::from_path_buf(dir.path().join("target")).expect("utf8");
    let work = Workspace::adopt(root, target);

    (dir, work)
}

/// A workspace whose selected member compiles only when cargo unifies features over every member.
///
/// `leaf` guards its only item behind an optional feature that nothing in `leaf` activates; `app`
/// depends on `leaf` and turns it on. A build of `leaf` alone therefore fails, and a build of both
/// succeeds — which is exactly the trap a narrowed build falls into and no mutant is responsible
/// for.
fn unified_workspace(prefix: &str) -> (tempfile::TempDir, Workspace) {
    let dir = crate::testing::workdir(prefix);
    let root = Utf8PathBuf::from_path_buf(dir.path().join("src")).expect("utf8");

    crate::testing::write_project(
        root.as_std_path(),
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"leaf\"]\nresolver = \"3\"\n"),
            (
                "app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nleaf = { path = \"../leaf\", features = [\"wide\"] }\n",
            ),
            (
                "leaf/Cargo.toml",
                "[package]\nname = \"leaf\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nwide = []\n",
            ),
            (
                "leaf/src/lib.rs",
                "#[cfg(feature = \"wide\")]\npub const WIDE: i32 = 1;\n\n\
             pub fn value() -> i32 {\n    WIDE\n}\n",
            ),
            ("app/src/lib.rs", "pub fn value() -> i32 {\n    leaf::value()\n}\n"),
        ],
    );

    let target = Utf8PathBuf::from_path_buf(dir.path().join("target")).expect("utf8");
    let work = Workspace::adopt(root, target);

    (dir, work)
}

/// A selected-package run keeps the Cargo feature graph the caller requested.
///
/// A whole-workspace retry would activate `leaf`'s missing feature through `app` and silently
/// measure a different conditional API surface from the selected-package invocation.
#[test]
fn a_check_that_only_the_whole_workspace_passes_rejects_the_selected_graph() {
    let (_dir, work) = unified_workspace("build-preflight-unified-");
    let plan = empty_plan(&work);
    let select = vec!["leaf".to_owned()];

    let error = Converger::preflight(
        &work,
        &plan,
        Some(&select),
        &select,
        false,
        BuildLimits::default(),
        &mut crate::testing::Recorder::default(),
    )
    .expect_err("preflight must not widen the selected Cargo root set");

    assert!(error.to_string().contains("cannot find value `WIDE`"), "{error}");
}

/// A converger told the tree only builds whole does not narrow again.
///
/// Without this, the staged build reruns the failure the preflight already attributed to the
/// selection, the rollback loop blames whichever mutants it can, and valid mutants are settled as
/// `NotBuilt` — withheld from the denominator and quietly raising the score.
#[test]
fn a_whole_workspace_requirement_survives_into_the_staged_builds() {
    let (_dir, work) = unified_workspace("build-stage-unified-");
    let mut plan = empty_plan(&work);
    let stage = vec!["leaf".to_owned()];

    let mut narrowing = Converger::default();

    assert!(
        narrowing
            .stage(
                &work,
                &mut plan,
                &stage,
                BuildLimits::default(),
                &mut crate::testing::Recorder::default(),
            )
            .expect("the build runs")
            .is_some(),
        "the fixture is meant to be one a narrowed build cannot compile"
    );

    let mut whole = Converger::default();

    whole.require_whole_workspace();

    assert!(
        whole
            .stage(
                &work,
                &mut plan,
                &stage,
                BuildLimits::default(),
                &mut crate::testing::Recorder::default(),
            )
            .expect("the build runs")
            .is_none(),
        "the scope the preflight validated was not carried into the staged build"
    );
}

/// Every explicitly selected package remains part of the graph preflight validates.
///
/// Silently dropping one would also remove its tests from the verdict oracle and could turn kills
/// into survivors without the caller asking for that narrower campaign.
#[test]
fn a_broken_selected_package_is_not_dropped_from_preflight() {
    let (_dir, work) = split_workspace("build-preflight-retreat-");
    let plan = empty_plan(&work);
    let select = vec!["broken".to_owned(), "good".to_owned()];
    let mutating = vec!["good".to_owned()];

    let error = Converger::preflight(
        &work,
        &plan,
        Some(&select),
        &mutating,
        false,
        BuildLimits::default(),
        &mut crate::testing::Recorder::default(),
    )
    .expect_err("preflight must preserve every explicitly selected package");

    assert!(error.to_string().contains("gamma-broken-marker"), "{error}");
}

/// The retreat is not a way to run over code that does not compile.
///
/// A failure in the package being mutated survives every narrowing there is, so the run stops
/// exactly as it did before — otherwise the preflight would stop being the thing that makes
/// later compiler errors attributable to a mutant.
#[test]
fn a_broken_package_that_is_being_mutated_still_stops_the_run() {
    let (_dir, work) = split_workspace("build-preflight-noretreat-");

    fs::write(
        work.root.join("good/src/lib.rs").as_std_path(),
        "pub const A: i32 = \"gamma-selected-marker\";\n",
    )
    .expect("good lib");

    let plan = empty_plan(&work);
    let select = vec!["broken".to_owned(), "good".to_owned()];
    let mutating = vec!["good".to_owned()];

    let error = Converger::preflight(
        &work,
        &plan,
        Some(&select),
        &mutating,
        false,
        BuildLimits::default(),
        &mut crate::testing::Recorder::default(),
    )
    .expect_err("no narrowing makes the selected package compile");

    assert!(error.to_string().contains("gamma-selected-marker"), "{error}");
}

/// When both preflight checks fail, the caller hears about the packages they selected.
///
/// The wider check is only ever asked whether feature unification explains the narrow failure.
/// Reporting its diagnostics instead would answer "your tree does not compile" with errors from
/// a crate the caller never chose to mutate, which is the wrong thing to send them to fix.
#[test]
fn a_preflight_that_fails_both_ways_reports_the_selected_packages_errors() {
    let (_dir, work) = trivial_workspace("build-preflight-both-");

    fs::write(
        work.root.join("src/lib.rs").as_std_path(),
        "pub const A: i32 = \"gamma-narrow-marker\";\n",
    )
    .expect("lib");

    let plan = empty_plan(&work);
    let select = vec!["trivial".to_owned()];

    let error = Converger::preflight(
        &work,
        &plan,
        Some(&select),
        &select,
        false,
        BuildLimits::default(),
        &mut crate::testing::Recorder::default(),
    )
    .expect_err("neither check can succeed");

    assert!(error.to_string().contains("gamma-narrow-marker"), "{error}");
}

/// A whole-workspace build that fails is reported as it stands, with nothing to widen to.
#[test]
fn a_whole_workspace_build_that_fails_is_reported_rather_than_retried() {
    let (_dir, work) = trivial_workspace("build-nowiden-");

    fs::write(
        work.root.join("src/lib.rs").as_std_path(),
        "pub const A: i32 = \"not an integer\";\n",
    )
    .expect("lib");

    let mut plan = empty_plan(&work);

    // There was no narrowing to blame, so there is no second build to try: retrying the same
    // command would only spend the time again to reach the same answer.
    let build = Converger::default()
        .finish(
            &work,
            &mut plan,
            None,
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the build ran, however badly");

    let stuck = build.stuck.expect("the build could not be made to compile");

    assert!(stuck.reason.contains("could not be attributed"), "{}", stuck.reason);
    assert!(build.binaries.is_empty(), "a build that never compiled has nothing to run");
}

/// A rollback loop that keeps hitting compile errors it can attribute has to stop somewhere,
/// or an author who mistypes `--rollback-rounds` far too low would watch the tool spin without
/// ever explaining why: the limit is reported by name, with the withdrawal history that led to
/// it, rather than the run simply hanging.
#[test]
fn hitting_the_rollback_round_limit_is_reported_rather_than_retried_forever() {
    let (_dir, work) = trivial_workspace("build-rollback-limit-");

    // A guard around a `const` initializer cannot compile: the compiler cannot call a function
    // while evaluating a constant, whatever the guard would have chosen between. That failure
    // is squarely inside the guard's own span, so it is exactly the kind of round this loop is
    // meant to withdraw and retry — which is what makes it a safe way to force a limit to bite
    // deterministically rather than relying on a build that never converges at all.
    let text = "pub const A: i32 = 1;\n";
    let start = text.find('1').expect("the literal is in the fixture");
    let mutant = Mutant {
        span: start..start + 1,
        replacement: "2".to_owned().into(),
        ..mutant()
    };
    let mut plan = empty_plan(&work);
    plan.files.push(target_file(&work.root, "src/lib.rs"));
    plan.mutants.push(mutant);

    let limits = BuildLimits {
        timeout: None,
        multiplier: None,
        rollback_rounds: 1,
    };

    let convergence = Converger::default()
        .converge(
            &work,
            &plan,
            None,
            &["build", "--keep-going"],
            limits,
            &mut crate::testing::Recorder::default(),
        )
        .expect("a guard around a const initializer cannot compile");

    assert!(stuck_reason(convergence).contains("rollback"));
}

#[test]
fn isolation_withdrawals_use_the_same_rollback_round_budget() {
    let limits = BuildLimits {
        timeout: None,
        multiplier: None,
        rollback_rounds: 1,
    };
    let mut converger = Converger {
        rounds: 1,
        ..Converger::default()
    };

    assert!(!converger.admit_withdrawal_round(2, limits));
    assert_eq!(converger.per_round, [2]);
    assert!(
        converger.withdrawn.is_empty(),
        "the budget is checked before isolation changes verdict state"
    );
}

/// Exhausting rollback rounds retains an established singleton proof rather than abandoning it.
#[test]
fn rollback_exhaustion_preserves_an_already_proven_singleton() {
    let (_dir, work) = trivial_workspace("build-stage-abandons-");
    let mut plan = unguardable_plan(&work, 1);

    plan.mutants[0].package = ("trivial".to_owned()).into();

    // Isolation withdraws the proven singleton, but the budget prevents a confirming rebuild.
    let limits = BuildLimits {
        timeout: None,
        multiplier: None,
        rollback_rounds: 1,
    };
    let mut converger = Converger::default();

    let abandoned = converger
        .stage(
            &work,
            &mut plan,
            &["trivial".to_owned()],
            limits,
            &mut crate::testing::Recorder::default(),
        )
        .expect("the stage ran, however badly")
        .expect("a budget of one round cannot survive a failing round");

    assert!(abandoned.ordinals.is_empty(), "the individually proved mutant is already withdrawn");

    // The exhaustion diagnostic still includes the proof count from the sole completed round.
    assert!(abandoned.reason.contains("rollback rounds"), "{}", abandoned.reason);
    assert!(
        abandoned.reason.contains("Mutants blamed in the last rounds of this build: 1"),
        "{}",
        abandoned.reason
    );

    converger.settle(&mut plan);

    assert_eq!(
        plan.mutants[0].outcome,
        Outcome::CompileError,
        "settling retains the singleton proof"
    );
}

/// The run carries on after a stage it could not converge, because giving up on that stage's
/// mutants puts its sources back exactly as the preflight check found them.
///
/// This is what makes continuing defensible rather than optimistic: the next build is asked of
/// a tree with no guards left in the offending package, which is the tree that was already
/// proved to compile.
#[test]
fn a_stage_the_run_gave_up_on_leaves_a_tree_the_next_build_can_still_compile() {
    let (_dir, work) = trivial_workspace("build-stage-carries-on-");
    let mut plan = unguardable_plan(&work, 1);

    plan.mutants[0].package = ("trivial".to_owned()).into();

    let limits = BuildLimits {
        timeout: None,
        multiplier: None,
        rollback_rounds: 1,
    };
    let mut converger = Converger::default();
    let packages = ["trivial".to_owned()];

    let _abandoned = converger
        .stage(&work, &mut plan, &packages, limits, &mut crate::testing::Recorder::default())
        .expect("the stage ran, however badly")
        .expect("a budget of one round cannot survive a failing round");

    let again = converger
        .stage(&work, &mut plan, &packages, limits, &mut crate::testing::Recorder::default())
        .expect("the stage ran");

    assert!(again.is_none(), "the tree compiles once the abandoned mutants are out of it");
}

#[test]
fn proof_build_candidates_exclude_pristine_withdrawn_and_unselected_mutants() {
    let mut pristine = mutant();
    pristine.ordinal = 0;
    let mut withdrawn = mutant();
    withdrawn.ordinal = 2;
    let mut other_package = mutant();
    other_package.ordinal = 3;
    other_package.package = "other".to_owned().into();
    let withdrawn_ordinals = HashSet::from_iter([2]);
    let packages = vec!["pkg".to_owned()];

    assert!(!isolation_candidate(&pristine, &withdrawn_ordinals, Some(&packages)));
    assert!(!isolation_candidate(&withdrawn, &withdrawn_ordinals, Some(&packages)));
    assert!(!isolation_candidate(&other_package, &withdrawn_ordinals, Some(&packages)));
    assert!(isolation_candidate(&mutant(), &withdrawn_ordinals, Some(&packages)));
}

#[test]
fn an_unattributed_failure_is_isolated_to_the_mutant_that_provably_breaks_the_build() {
    let (_dir, work) = trivial_workspace("build-isolates-unattributed-");
    let text = "pub fn bad() -> i32 { 1 }\n\
                pub fn good(x: i32) -> i32 { x + 1 }\n";
    let pristine = work.root.parent().expect("tree parent").join("pristine");

    fs::create_dir_all(pristine.as_std_path()).expect("pristine");
    fs::write(work.root.join("src/lib.rs").as_std_path(), text).expect("working source");
    fs::write(pristine.join("lib.rs").as_std_path(), text).expect("pristine source");

    let bad_start = text.find("{ 1 }").expect("bad body") + 2;
    let good_start = text.find("x + 1").expect("addition");
    let mut bad = mutant();
    bad.ordinal = 1;
    bad.span = bad_start..bad_start + 1;
    bad.original = "1".into();
    bad.replacement = "()".into();
    bad.item_path = ("trivial::bad".to_owned()).into();
    bad.package = ("trivial".to_owned()).into();
    let mut good = mutant();
    good.ordinal = 2;
    good.span = good_start..good_start + "x + 1".len();
    good.original = "x + 1".into();
    good.replacement = "x - 1".into();
    good.item_path = ("trivial::good".to_owned()).into();
    good.package = ("trivial".to_owned()).into();

    let mut plan = empty_plan(&work);
    plan.files.push(TargetFile {
        path: Utf8PathBuf::from("src/lib.rs"),
        absolute: pristine.join("lib.rs"),
        package: "trivial".to_owned(),
        source: None,
    });
    plan.mutants.extend([bad, good]);
    fs::create_dir_all(work.root.join("gamma-rt/src").as_std_path()).expect("runtime source");
    fs::write(
        work.root.join("gamma-rt/Cargo.toml").as_std_path(),
        "[package]\nname = \"cargo-gamma-rt\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [lib]\nname = \"gamma_rt\"\n",
    )
    .expect("runtime manifest");
    fs::write(
        work.root.join("gamma-rt/src/lib.rs").as_std_path(),
        "pub const fn a(_: u32) -> bool { false }\n",
    )
    .expect("runtime library");
    work.link_runtime("trivial", &plan.files).expect("runtime linked");

    let isolated = Converger::default()
        .isolate(
            &work,
            &plan,
            Some(&["trivial".to_owned()]),
            &["build", "--keep-going"],
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("isolation builds ran")
        .expect("the bad mutant was isolated");

    assert!(matches!(isolated, Isolation::Blamed(ordinals) if ordinals == vec![1]));
}

/// Mutants that compile alone but fail only together exclude one member without blaming either.
///
/// No cheap real fixture makes two mutations compile apart and fail together, so the proof build
/// is scripted through the test-only `subset_oracle`: each mutant compiles on its own, only the
/// pair fails.
#[test]
fn an_interaction_excludes_only_one_member_without_blame() {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the oracle matches subset_fails's Option<bool> verdict, where None is an indeterminate build"
    )]
    fn only_the_pair_fails(active: &HashSet<u32>) -> Option<bool> {
        Some(active.contains(&1) && active.contains(&2))
    }

    let (_dir, work) = trivial_workspace("build-isolates-interaction-");

    let mut plan = empty_plan(&work);
    plan.mutants = vec![Mutant { ordinal: 1, ..mutant() }, Mutant { ordinal: 2, ..mutant() }];

    let mut converger = Converger {
        subset_oracle: Some(only_the_pair_fails),
        ..Converger::default()
    };

    let isolated = converger
        .isolate(
            &work,
            &plan,
            None,
            &["build", "--keep-going"],
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the scripted proof builds ran")
        .expect("the interaction was isolated to its item");

    assert!(
        matches!(&isolated, Isolation::Interaction { excluded: 1, members } if *members == vec![1, 2]),
        "an interaction with no single culprit must identify a conflict rather than blame either member"
    );

    if let Isolation::Interaction { excluded, members } = isolated {
        let _ = converger.withdrawn.insert(excluded);
        let _ = converger.abandoned.insert(excluded);
        let _ = converger.interactions.insert(excluded, members);
    }

    converger.settle(&mut plan);

    assert_eq!(
        plan.mutants[0].outcome,
        Outcome::NotBuilt,
        "one member is excluded without being called unviable"
    );
    assert_eq!(plan.mutants[1].outcome, Outcome::Pending, "the other member remains in the schema");
}

/// A plan holding one mutant of the trivial fixture's `const`, which cannot be guarded and so
/// costs exactly one rollback round to withdraw.
fn unguardable_plan(work: &Workspace, ordinal: u32) -> Plan {
    let text = "pub const A: i32 = 1;\n";
    let start = text.find('1').expect("the literal is in the fixture");

    // Each round instruments the tree from `absolute`, so the pristine copy has to sit outside
    // the tree the rounds rewrite: reading it back out of the scratch tree would have a round
    // treat the previous round's guards as the original source, and nothing would converge.
    let pristine = work.root.parent().expect("the tree has a parent").join("pristine");

    fs::create_dir_all(pristine.as_std_path()).expect("pristine");
    fs::write(pristine.join("lib.rs").as_std_path(), text).expect("pristine source");

    let mut plan = empty_plan(work);

    plan.files.push(TargetFile {
        path: Utf8PathBuf::from("src/lib.rs"),
        absolute: pristine.join("lib.rs"),
        package: "trivial".to_owned(),
        source: None,
    });
    plan.mutants.push(Mutant {
        ordinal,
        package: "trivial".to_owned().into(),
        span: start..start + 1,
        replacement: "2".to_owned().into(),
        ..mutant()
    });

    plan
}

#[test]
fn isolation_publishes_confirmed_census_progress_immediately() {
    for publish_progress in [false, true] {
        let (_dir, work) = trivial_workspace("build-progress-publication-");
        let plan = unguardable_plan(&work, 1);
        let mut converger = Converger::default();
        let mut events = crate::testing::Recorder::default();

        let result = converger
            .converge_scoped(
                &work,
                &plan,
                BuildScope {
                    roots: None,
                    mutants: None,
                    publish_progress,
                },
                &["check", "--lib"],
                BuildLimits::default(),
                &mut events,
            )
            .expect("the compiler withdraws the unguardable mutant");

        assert!(matches!(result, Convergence::Built(_)));
        assert_eq!(converger.census.len(), 1);
        assert_eq!(events.convergence, [1]);
    }
}

/// `--rollback-rounds` caps the rounds one build may spend converging, and a run performs
/// several builds. Charging them all against one counter means a stage that converged normally
/// can leave the build that actually decides the run with no budget at all — which surfaces as
/// a rollback-limit failure on a tree that was converging perfectly well.
#[test]
fn each_build_gets_the_whole_round_budget_rather_than_what_earlier_builds_left() {
    let (_dir, work) = trivial_workspace("build-budget-per-build-");
    let limits = BuildLimits {
        timeout: None,
        multiplier: None,
        rollback_rounds: 2,
    };
    let mut converger = Converger::default();
    let first = unguardable_plan(&work, 1);

    let first_built = converger
        .converge(
            &work,
            &first,
            None,
            &["build", "--keep-going"],
            limits,
            &mut crate::testing::Recorder::default(),
        )
        .expect("one withdrawal is enough to make the tree compile");

    assert!(matches!(first_built, Convergence::Built(_)), "the tree must converge");

    assert_eq!(converger.rounds, 2, "one failed round and one that succeeded");

    // A second build, with a mutant the first one never saw, costs a round of its own. The
    // whole budget has to be available to it.
    let second = unguardable_plan(&work, 2);

    let second_built = converger
        .converge(
            &work,
            &second,
            None,
            &["build", "--keep-going"],
            limits,
            &mut crate::testing::Recorder::default(),
        )
        .expect("the second build must get a budget of its own");

    assert!(matches!(second_built, Convergence::Built(_)), "the tree must converge");

    assert_eq!(converger.rounds, 2, "the counter is per build, not per run");
    assert_eq!(converger.total_rounds, 4, "the run still reports what it spent in total");

    // The withdrawal set is the one thing that is deliberately shared: a mutant already known
    // not to compile stays withdrawn for the rest of the run.
    assert_eq!(converger.withdrawn(), 2, "withdrawals carry across builds");
}

/// A check-stage duration cannot budget a later code-generating test-target build.
#[test]
fn each_build_calibrates_its_own_timeout_reference() {
    let mut converger = Converger {
        rounds: 7,
        per_round: vec![3, 1],
        first_round: Some(Duration::from_millis(1)),
        ..Converger::default()
    };

    converger.begin_convergence();

    assert_eq!(converger.rounds, 0);
    assert_eq!(converger.per_round.len(), 0);
    assert_eq!(converger.first_round, None);
}

/// The limit error reads a series of withdrawal counts and gives falling-or-flat advice from
/// it, so the series has to describe the build that just failed. Counts left over from earlier
/// builds would have it describe work the reader is not being told about.
#[test]
fn the_rollback_limit_error_describes_only_the_build_that_hit_it() {
    let (_dir, work) = trivial_workspace("build-limit-series-");
    let mut converger = Converger {
        rounds: 9,
        total_rounds: 9,
        per_round: vec![41],
        ..Converger::default()
    };
    let limits = BuildLimits {
        timeout: None,
        multiplier: None,
        rollback_rounds: 1,
    };
    let plan = unguardable_plan(&work, 1);

    let error = stuck_reason(
        converger
            .converge(
                &work,
                &plan,
                None,
                &["build", "--keep-going"],
                limits,
                &mut crate::testing::Recorder::default(),
            )
            .expect("a budget of one round cannot survive a failing round"),
    );

    assert!(error.contains("1 of the 1 rollback rounds"), "{error}");
    assert!(!error.contains("41 blamed during this build"), "{error}");
    assert!(!error.contains("last rounds of this build: 41"), "{error}");
    assert!(!error.contains("10 of"), "{error}");
}

/// A cargo that cannot even be spawned fails inside `run_cargo`, and that failure has to climb
/// back out through `converge` rather than being swallowed as an ordinary build failure to
/// withdraw mutants over: retrying a build that can never start would spin forever, and the
/// person running it deserves to be told cargo itself could not be launched, not that every
/// mutant in the tree is somehow unviable.
#[test]
fn converging_when_the_tree_is_missing_reports_the_failure_rather_than_looping() {
    let work = Workspace::adopt(
        Utf8PathBuf::from("/gamma/definitely/not/a/directory"),
        Utf8PathBuf::from("/gamma/definitely/not/a/directory/target"),
    );
    let plan = empty_plan(&work);

    let error = Converger::default()
        .converge(
            &work,
            &plan,
            None,
            &["build", "--keep-going"],
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect_err("cargo cannot be spawned in a directory that does not exist");

    assert!(error.to_string().contains("disappeared"), "{error}");
}

/// A mutant whose span no longer fits the file it names is an internal error whether it is
/// discovered by calling the instrumenter directly or, as here, by driving a whole round of
/// `converge`: the round has to stop and report it rather than treating the file as though it
/// simply failed to compile, or the bug would surface as a baffling rollback instead of the
/// named internal error it actually is.
#[test]
fn converging_a_mutant_whose_span_no_longer_fits_the_file_reports_the_internal_error() {
    let (_dir, work) = trivial_workspace("build-converge-missing-guard-");
    let text = fs::read_to_string(work.root.join("src/lib.rs").as_std_path()).expect("lib");

    let mutant = Mutant {
        span: text.len() + 10..text.len() + 11,
        ..mutant()
    };
    let mut plan = empty_plan(&work);
    plan.files.push(target_file(&work.root, "src/lib.rs"));
    plan.mutants.push(mutant);

    let error = Converger::default()
        .converge(
            &work,
            &plan,
            None,
            &["build", "--keep-going"],
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect_err("the span is out of range");

    assert!(error.to_string().contains("no guard was emitted"), "{error}");
}

/// `stage` builds only what one stage needs, and a failure there has to surface exactly like
/// any other build failure would: this function had never been called by a unit test at all,
/// so nothing stood between it compiling and it actually reporting the right thing when the
/// tree it is given does not build.
#[test]
fn a_stage_that_fails_to_compile_reports_the_failure() {
    let (_dir, work) = trivial_workspace("build-stage-fails-");

    fs::write(
        work.root.join("src/lib.rs").as_std_path(),
        "pub const A: i32 = \"not an integer\";\n",
    )
    .expect("lib");

    let mut plan = empty_plan(&work);
    let abandoned = Converger::default()
        .stage(
            &work,
            &mut plan,
            &["trivial".to_owned()],
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the stage ran, however badly")
        .expect("the package does not compile");

    assert!(abandoned.reason.contains("could not be attributed"), "{}", abandoned.reason);
}

/// Narrowing to a package is abandoned when even the widened, whole-workspace build fails: the
/// narrowing was never the problem, the code itself does not compile, and reporting the
/// original narrow-build error rather than the widened one keeps the message about the
/// selection that was actually asked for instead of an unrelated whole-workspace retry.
#[test]
fn widening_to_the_whole_workspace_that_also_fails_reports_the_original_narrow_error() {
    let (_dir, work) = trivial_workspace("build-widen-fails-");

    fs::write(
        work.root.join("src/lib.rs").as_std_path(),
        "pub const A: i32 = \"not an integer\";\n",
    )
    .expect("lib");

    let mut plan = empty_plan(&work);
    let select = vec!["trivial".to_owned()];

    let stuck = Converger::default()
        .finish(
            &work,
            &mut plan,
            Some(&select),
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the build ran, however badly")
        .stuck
        .expect("neither the narrowed nor the widened build compiles");

    assert!(stuck.reason.contains("could not be attributed"), "{}", stuck.reason);
}

/// A mutant whose span no longer fits the file it names is dropped by the instrumenter rather
/// than spliced at a wrong offset, but it is still "live" as far as withdrawal bookkeeping is
/// concerned. If that mismatch were left unchecked, the mutant would run with nothing in the
/// tree to make it behave differently and be recorded as a survivor — a wrong verdict rather
/// than a missing one — so this invariant is caught and reported as the internal error it is.
#[test]
fn a_live_mutant_whose_span_no_longer_fits_the_file_is_an_internal_error_rather_than_a_silent_survivor() {
    let (_dir, work) = trivial_workspace("build-missing-guard-");
    let text = fs::read_to_string(work.root.join("src/lib.rs").as_std_path()).expect("lib");

    let mutant = Mutant {
        span: text.len() + 10..text.len() + 11,
        ..mutant()
    };
    let mut plan = empty_plan(&work);
    plan.files.push(target_file(&work.root, "src/lib.rs"));
    plan.mutants.push(mutant);

    let error = Splices::default()
        .instrument(&work, &plan, &HashSet::default())
        .expect_err("the span is out of range");

    assert!(error.to_string().contains("no guard was emitted"), "{error}");
}

/// A real plan carries the generation digest discovery computed. When the synchronized tree does
/// not contain that generation, an out-of-range span is environmental evidence rather than an
/// engine invariant failure: the mutant explicitly becomes `notbuilt`.
#[test]
fn a_mutant_from_another_source_generation_receives_a_non_internal_outcome() {
    let (_dir, work) = trivial_workspace("build-changed-generation-");
    let text = fs::read_to_string(work.root.join("src/lib.rs").as_std_path()).expect("lib");
    let mutant = Mutant {
        ordinal: 1,
        span: text.len() + 10..text.len() + 11,
        ..mutant()
    };
    let mut plan = empty_plan(&work);
    plan.files.push(target_file(&work.root, "src/lib.rs"));
    plan.mutants.push(mutant);
    let _digest = plan
        .digests
        .insert(Utf8PathBuf::from("src/lib.rs"), crate::discover::digest(b"a different generation"));
    let mut converger = Converger::default();

    let (guards, written) = converger
        .instrument_schema(&work, &plan, &HashSet::default())
        .expect("a generation mismatch is a recorded outcome, not an instrumentation error");

    assert!(guards.is_empty());
    assert_eq!(written.len(), 0);

    converger.settle(&mut plan);

    assert_eq!(plan.mutants[0].outcome, Outcome::NotBuilt);
    assert!(
        plan.mutants[0]
            .note
            .as_deref()
            .is_some_and(|note| note.contains("source changed between synchronization and discovery"))
    );
}

/// Every file the survey found is read while instrumenting, whether or not it has a live
/// mutant of its own, because a withdrawn file still has to be rewritten back to its original
/// text. A file that has since become unreadable — moved, deleted, permissions revoked between
/// the survey and the build — must stop the round with a named error rather than silently
/// dropping the file from the instrumented tree, which would leave stale instrumented text
/// behind for a mutant nothing further ever rewrites.
#[test]
fn a_survey_file_that_can_no_longer_be_read_stops_instrumentation_with_a_named_error() {
    let (_dir, work) = trivial_workspace("build-unreadable-file-");
    let mut plan = empty_plan(&work);

    plan.files.push(target_file(&work.root, "src/gone.rs"));

    let error = Splices::default()
        .instrument(&work, &plan, &HashSet::default())
        .expect_err("the file was never created");

    assert!(error.to_string().contains("could not read"), "{error}");
}

/// Two live mutants whose spans overlap without one nesting inside the other cannot both be
/// spliced into the same text, and the instrumenter reports that ambiguity as an error rather
/// than guessing an order. That failure has to be visible from `instrument_tree`'s own call
/// site, not merely from the schema module's tests, because a caller reading a stack trace here
/// needs to see the tree walk that actually produced it.
#[test]
fn overlapping_mutant_spans_are_reported_as_an_ambiguous_splice() {
    let (_dir, work) = trivial_workspace("build-overlap-");
    let text = "fn f(a: i32, b: i32, c: i32) -> i32 { a + b + c }";

    fs::write(work.root.join("src/lib.rs").as_std_path(), text).expect("lib");

    let left = text.find("a + b").expect("the fixture contains this text");
    let right = text.find("b + c").expect("the fixture contains this text");

    let mut plan = empty_plan(&work);
    plan.files.push(target_file(&work.root, "src/lib.rs"));
    plan.mutants.push(Mutant {
        ordinal: 1,
        span: left..left + "a + b".len(),
        ..mutant()
    });
    plan.mutants.push(Mutant {
        ordinal: 2,
        span: right..right + "b + c".len(),
        ..mutant()
    });

    let error = Splices::default()
        .instrument(&work, &plan, &HashSet::default())
        .expect_err("the spans overlap without nesting");

    assert!(error.to_string().contains("overlap"), "{error}");
}

/// Staged discovery appends mutants in package order, then the baseline sorts them into report
/// order. The splice cache stores vector positions, so the sort has to invalidate those positions
/// before a changed withdrawal set makes any file dirty again.
#[test]
fn sorting_a_staged_plan_reindexes_mutants_before_the_baseline_splice() {
    let (_dir, work) = trivial_workspace("build-sort-reindexes-");
    let a_text = "pub fn a() -> bool { true }\n";
    let b_text = "pub fn b() -> bool { true }\n";

    fs::write(work.root.join("src/a.rs").as_std_path(), a_text).expect("a");
    fs::write(work.root.join("src/b.rs").as_std_path(), b_text).expect("b");

    let mut plan = empty_plan(&work);
    plan.files
        .extend([target_file(&work.root, "src/a.rs"), target_file(&work.root, "src/b.rs")]);

    let mut b = mutant();
    b.file = Utf8PathBuf::from("src/b.rs").into();
    b.span = b_text.find("true").expect("true")..b_text.find("true").expect("true") + 4;
    plan.mutants.push(b);

    let mut splices = Splices::default();
    let _guards = splices
        .instrument(&work, &plan, &HashSet::default())
        .expect("the first stage is instrumented");

    let mut a = mutant();
    a.ordinal = 2;
    a.file = Utf8PathBuf::from("src/a.rs").into();
    a.span = a_text.find("true").expect("true")..a_text.find("true").expect("true") + 4;
    plan.mutants.push(a);

    let _guards = splices
        .instrument(&work, &plan, &HashSet::default())
        .expect("the second stage is instrumented");

    plan.sort();
    splices.plan_reordered();

    let guards = splices
        .instrument(&work, &plan, &HashSet::from_iter([1]))
        .expect("the baseline withdrawal reindexes the sorted plan");

    assert_eq!(guards.guards.get(&2).map(|(path, _guard)| path.as_str()), Some("src/a.rs"));
    assert!(!guards.guards.contains_key(&1), "the withdrawn b mutant has no guard");
    assert_eq!(guards.unavailable.len(), 0);
}

/// Instrumentation reads the synchronized scratch generation rather than falling back to the live
/// checkout, so a `TargetFile` naming a path the copy never created fails before any source can be
/// rewritten from a different generation.
#[test]
fn a_mutants_file_the_copy_never_created_reports_the_read_failure() {
    let (_dir, work) = trivial_workspace("build-uncopied-destination-");
    let mut plan = empty_plan(&work);

    // The live source is genuinely readable, but it must not substitute for the missing scratch
    // source because its contents may belong to a newer generation.
    plan.files.push(TargetFile {
        path: Utf8PathBuf::from("src/never_copied.rs"),
        absolute: work.root.join("src/lib.rs"),
        package: "trivial".to_owned(),
        source: None,
    });

    let error = Splices::default()
        .instrument(&work, &plan, &HashSet::default())
        .expect_err("the destination was never copied");

    let message = error.to_string();
    assert!(message.contains("could not read"), "{message}");
    assert!(message.contains("never_copied.rs"), "{message}");
}

/// A plan with no mutants and no files, rooted in the given workspace.
fn target_file(root: &Utf8Path, path: &str) -> TargetFile {
    TargetFile {
        path: Utf8PathBuf::from(path),
        absolute: root.join(path),
        package: "trivial".to_owned(),
        source: None,
    }
}

fn empty_plan(work: &Workspace) -> Plan {
    Plan {
        skipped: Vec::new(),
        digests: HashMap::default(),
        root: work.root.clone(),
        files: Vec::new(),
        mutants: Vec::new(),
        suppressed: 0,
        idle: Vec::new(),
        sharded_out: 0,
        settled_out: 0,
        reach: HashMap::default(),
        specs: HashMap::default(),
    }
}

/// A build that outstays its budget is killed rather than waited out.
#[test]
fn a_build_that_outstays_its_budget_is_stopped() {
    let (_dir, work) = trivial_workspace("build-budget-");

    // Zero budget: the deadline has passed before the first poll, so the child is killed on the
    // very first pass through the wait loop.
    let outcome = compile(
        &work,
        &["check".to_owned()],
        Some(Duration::ZERO),
        &mut crate::testing::Recorder::default(),
    )
    .expect("spawn");

    assert!(outcome.is_none(), "a build past its budget should report no output");
}

/// A build stopped by its budget reports no output at all, so the caller can say so.
#[test]
fn a_build_stopped_by_its_budget_reports_no_stdout() {
    let (_dir, work) = trivial_workspace("build-nostdout-");
    let limits = BuildLimits {
        timeout: Some(Duration::ZERO),
        multiplier: None,
        rollback_rounds: 0,
    };

    let compiled = run_cargo(
        &work,
        &empty_plan(&work),
        &["check"],
        None,
        limits,
        None,
        &mut crate::testing::Recorder::default(),
    )
    .expect("spawn");

    assert!(!compiled.succeeded);
    assert!(compiled.stdout.is_none());
}

/// And converging on such a build stops with an error naming the budget rather than looping.
#[test]
fn converging_on_a_build_that_never_finishes_stops_with_the_budget() {
    let (_dir, work) = trivial_workspace("build-converge-budget-");
    let plan = Plan {
        skipped: Vec::new(),
        digests: HashMap::default(),
        root: work.root.clone(),
        files: Vec::new(),
        mutants: Vec::new(),
        suppressed: 0,
        idle: Vec::new(),
        sharded_out: 0,
        settled_out: 0,
        reach: HashMap::default(),
        specs: HashMap::default(),
    };
    let limits = BuildLimits {
        timeout: Some(Duration::ZERO),
        multiplier: None,
        rollback_rounds: 0,
    };

    let error = Converger::default()
        .converge(&work, &plan, None, &["check"], limits, &mut crate::testing::Recorder::default())
        .expect_err("the build never finishes");

    assert!(error.to_string().contains("was still running"), "{error}");
    assert!(error.to_string().contains("--build-timeout"), "{error}");
}

/// A build inside its budget is collected through the same polling wait.
#[test]
fn a_build_inside_its_budget_is_collected() {
    let (_dir, work) = trivial_workspace("build-collected-");

    let outcome = compile(
        &work,
        &["--version".to_owned()],
        Some(Duration::from_mins(2)),
        &mut crate::testing::Recorder::default(),
    )
    .expect("spawn")
    .expect("cargo should finish well inside two minutes");

    assert!(outcome.status.success(), "{outcome:?}");
}

#[derive(Debug)]
struct ScriptedBuildProcess {
    observations: VecDeque<io::Result<Option<ExitStatus>>>,
    cleanup: Option<io::Result<()>>,
    calls: Vec<&'static str>,
}

impl BuildProcess for ScriptedBuildProcess {
    fn observe(&mut self) -> io::Result<Option<ExitStatus>> {
        self.calls.push("observe");
        self.observations
            .pop_front()
            .expect("every observation must have a scripted result")
    }

    fn terminate_tree(&mut self) -> io::Result<()> {
        self.calls.push("terminate-tree");
        self.cleanup.take().expect("tree termination must be scripted exactly once")
    }
}

#[test]
fn a_build_stopped_by_its_budget_takes_its_descendants_with_it() {
    for (budget, advance, observations) in [(0, 0, 1), (750, 750, 2), (750, 749, 3), (750, 751, 2)] {
        let control = tick::ClockControl::new();
        let clock = control.to_simple_clock();
        let mut subtree = ScriptedBuildProcess {
            observations: std::iter::repeat_with(|| Ok(None)).take(observations).collect(),
            cleanup: Some(Ok(())),
            calls: Vec::new(),
        };
        let narrated = Cell::new(0);
        let pauses = Cell::new(0);
        let outcome = wait_for_build(
            &mut subtree,
            "scripted-workspace",
            Some(Duration::from_millis(budget)),
            &clock,
            || narrated.set(narrated.get() + 1),
            || {
                pauses.set(pauses.get() + 1);
                control.advance(Duration::from_millis(advance));
            },
        )
        .unwrap();
        assert!(outcome.is_none());
        let mut expected = vec!["observe"; observations];
        expected.push("terminate-tree");
        assert_eq!(subtree.calls, expected);
        assert!(subtree.observations.is_empty());
        assert!(subtree.cleanup.is_none());
        assert_eq!(narrated.get(), observations);
        assert_eq!(pauses.get(), observations - 1);
    }
}

#[test]
fn scripted_build_completion_preserves_status_without_terminating_again() {
    for success in [false, true] {
        for (budget, waits) in [(None, 2), (Some(Duration::ZERO), 0), (Some(Duration::from_secs(1)), 1)] {
            let control = tick::ClockControl::new();
            let clock = control.to_simple_clock();
            let status = scripted_output(success, "", "").status;
            let mut observations = std::iter::repeat_with(|| Ok(None)).take(waits).collect::<VecDeque<_>>();
            observations.push_back(Ok(Some(status)));
            let mut subtree = ScriptedBuildProcess {
                observations,
                cleanup: None,
                calls: Vec::new(),
            };
            let narrated = Cell::new(0);
            let pauses = Cell::new(0);
            let outcome = wait_for_build(
                &mut subtree,
                "scripted-workspace",
                budget,
                &clock,
                || narrated.set(narrated.get() + 1),
                || {
                    pauses.set(pauses.get() + 1);
                    control.advance(Duration::from_millis(7));
                },
            )
            .unwrap();
            assert_eq!(outcome, Some(status));
            assert_eq!(subtree.calls, vec!["observe"; waits + 1]);
            assert!(subtree.observations.is_empty());
            assert_eq!(narrated.get(), waits + 1);
            assert_eq!(pauses.get(), waits);
        }
    }
}

#[test]
fn scripted_build_failures_collect_the_tree_and_preserve_the_relevant_error() {
    for (timeout, cleanup, expected, kind) in [
        (
            true,
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "scripted cleanup")),
            "cargo in `scripted-workspace` could not be terminated after its build budget expired: scripted cleanup",
            io::ErrorKind::PermissionDenied,
        ),
        (
            false,
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "scripted cleanup")),
            "cargo in `scripted-workspace` could not be terminated after it stopped being observable: scripted cleanup",
            io::ErrorKind::PermissionDenied,
        ),
        (
            false,
            Ok(()),
            "could not wait for cargo in `scripted-workspace`: scripted observation",
            io::ErrorKind::BrokenPipe,
        ),
    ] {
        let control = tick::ClockControl::new();
        let clock = control.to_simple_clock();
        let mut subtree = ScriptedBuildProcess {
            observations: VecDeque::from([if timeout {
                Ok(None)
            } else {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "scripted observation"))
            }]),
            cleanup: Some(cleanup),
            calls: Vec::new(),
        };
        let narrated = Cell::new(0);
        let error = wait_for_build(
            &mut subtree,
            "scripted-workspace",
            Some(Duration::ZERO),
            &clock,
            || narrated.set(narrated.get() + 1),
            || panic!("a failed or expired observation must not pause"),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert_eq!(error.source().unwrap().downcast_ref::<io::Error>().unwrap().kind(), kind);
        assert_eq!(subtree.calls, ["observe", "terminate-tree"]);
        assert!(subtree.observations.is_empty());
        assert!(subtree.cleanup.is_none());
        assert_eq!(narrated.get(), 1);
    }
}

/// A build that finished is collected without waiting for whatever it left running.
///
/// Cargo exiting says nothing about what it started: a build script that leaves a daemon behind
/// leaves it holding the two pipes this run is reading, and end of file arrives when the *last*
/// holder lets go. Joining the readers first would wait for the survivor rather than for the
/// build, which is a hang with a build that succeeded sitting in it.
///
/// That the output arrives at all is the proof: a pipe still held by a live descendant cannot
/// reach end of file, so a reader that finished is one whose survivors are gone.
#[test]
fn a_finished_build_is_collected_without_waiting_for_its_survivors() {
    crate::testing::within(crate::testing::WATCHDOG, "a build with a survivor", || {
        let started = crate::testing::workdir("build-survivor-");
        let root = Utf8PathBuf::from_path_buf(started.path().to_path_buf()).expect("a UTF-8 scratch path");
        let running = root.join("running");

        let mut command = Command::new(crate::testing::helper_binary_path().as_std_path());

        let _configured = command
            .arg(crate::testing::directive(format_args!("spawn:touch:{running}|sleep:20000")))
            .arg(crate::testing::directive(format_args!("wait-file:{running}|5000")))
            .arg(crate::testing::directive("print:the build said this"))
            .arg(crate::testing::directive("exit:0"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let work = Workspace::adopt(root.clone(), root.join("target"));
        let began = Instant::now();

        let output = supervise(
            command,
            &work,
            Some(Duration::from_secs(45)),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the build was supervised")
        .expect("the build finished well inside its budget");

        assert!(output.status.success(), "{output:?}");
        assert!(
            running.as_std_path().exists(),
            "the survivor never started, so this test proves nothing about outliving it"
        );
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "collecting the build waited for the survivor holding its pipes"
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("the build said this"),
            "what the build itself said has to survive the sweep: {output:?}"
        );
    });
}

/// A cargo that cannot be spawned at all names the tree it was to run in.
#[test]
fn a_missing_scratch_tree_is_named_rather_than_blamed_on_cargo() {
    let work = Workspace::adopt(
        Utf8PathBuf::from("/gamma/definitely/not/a/directory"),
        Utf8PathBuf::from("/gamma/definitely/not/a/directory/target"),
    );

    let error = compile(&work, &["--version".to_owned()], None, &mut crate::testing::Recorder::default()).expect_err("no such directory");

    assert!(error.to_string().contains("disappeared"), "{error}");
}

#[test]
fn a_cargo_that_cannot_be_found_names_the_program_and_where_it_came_from() {
    let root = tempfile::TempDir::new().expect("temp");
    let root = Utf8PathBuf::from_path_buf(root.path().to_path_buf()).expect("utf8");
    let work = Workspace::adopt(root.clone(), root.join("target"));

    let cause = io::Error::from(io::ErrorKind::NotFound);
    let error = spawn_failure("gamma-no-such-cargo-binary", &work, cause);

    assert!(error.to_string().contains("gamma-no-such-cargo-binary"), "{error}");
    assert!(error.to_string().contains("CARGO"), "{error}");
}

fn at(line: u32, column: u32) -> Position {
    Position::new(line, column).expect("a position written into a test is one-based by construction")
}

fn guard(site: Range<Position>, mutated: Option<Range<Position>>) -> Guard {
    Guard { site, mutated }
}

fn span(file: &str, line_start: u32, column_start: u32, line_end: u32, column_end: u32, primary: bool) -> Value {
    serde_json::json!({
        "file_name": file,
        "line_start": line_start,
        "column_start": column_start,
        "line_end": line_end,
        "column_end": column_end,
        "is_primary": primary,
    })
}

fn compiler_message(spans: &[Value]) -> String {
    reason_message(None, "boom", spans, &[])
}

fn reason_message(code: Option<&str>, message: &str, spans: &[Value], notes: &[Value]) -> String {
    serde_json::json!({
        "reason": "compiler-message",
        "message": {
            "level": "error",
            "message": message,
            "code": code.map(|code| serde_json::json!({ "code": code })),
            "rendered": "error: boom\n",
            "spans": spans,
            "children": [{ "level": "note", "spans": notes }],
        },
    })
    .to_string()
}

/// A diagnostic that names a code and keeps half of what it knows in its notes, which is the
/// shape every borrow-checker error has.
fn coded_message(code: &str, primary: &[Value], notes: &[Value]) -> String {
    reason_message(Some(code), "boom", primary, notes)
}

fn mutant() -> Mutant {
    Mutant {
        id: "deadbeefcafe".to_owned().into(),
        ordinal: 1,
        file: (Utf8PathBuf::from("src/lib.rs")).into(),
        package: ("pkg".to_owned()).into(),
        span: 0..1,
        line: 7,
        end_line: 7,
        column: 3,
        mutator: ("lit.true_to_false".to_owned()).into(),
        item_path: ("pkg::f".to_owned()).into(),
        occurrence: 0,
        replacement_index: 0,
        original: "true".to_owned().into(),
        replacement: "false".to_owned().into(),
        shape: Shape::Expr,
        confidence: cargo_gamma_engine::ops::collect::Confidence::Proven,
        outcome: Outcome::Pending,
        suppression: None,
        expectation: None,
        test_timeout_multiplier: None,
        elapsed_ms: 0,
        killed_by: None,
        killer: None,
        note: None,
        timeout_recheck: None,
    }
}

/// The failure this tier exists for, taken from a real tree: a deleted `continue` makes a path
/// that could not be reached statically reachable, so a value moved earlier is now seen to be
/// used again — and rustc reports that at the use, at the move and at the reinitialization,
/// none of which is where the guard sits.
#[test]
fn a_move_error_requires_proof_rather_than_blaming_a_nearby_deletion() {
    let mut guards = Guards::default();

    // The deleted `continue`, at line 396: inside the region the diagnostic talks about, but
    // named by none of its spans.
    let _ = guards.insert(7, (Utf8PathBuf::from("src/codegen.rs"), guard(at(396, 9)..at(396, 17), None)));

    // Neither this substitution nor the deletion has an individual proof.
    let _ = guards.insert(
        8,
        (
            Utf8PathBuf::from("src/codegen.rs"),
            guard(at(400, 5)..at(400, 9), Some(at(400, 5)..at(400, 9))),
        ),
    );

    let stdout = coded_message(
        "E0382",
        &[span("src/codegen.rs", 432, 9, 432, 13, true)],
        &[
            span("src/codegen.rs", 372, 5, 372, 20, false),
            span("src/codegen.rs", 383, 9, 383, 13, false),
        ],
    );

    let blamed = ordinals_blamed(&stdout, Utf8Path::new(""), &guards);

    assert!(
        blamed.is_empty(),
        "reachability hints are candidates for isolation, not proof of individual invalidity"
    );
}

/// A run can report how many mutants would not compile; without the code it cannot say whether
/// that number is a mutator emitting ill-typed code or the borrow checker objecting to the
/// schema, and those want opposite remedies.
#[test]
fn a_single_mutant_diagnostic_retains_its_normalized_reason() {
    let mut guards = Guards::default();

    let _ = guards.insert(
        7,
        (
            Utf8PathBuf::from("src/lib.rs"),
            guard(at(10, 5)..at(10, 9), Some(at(10, 5)..at(10, 9))),
        ),
    );

    let stdout = reason_message(
        Some("E0308"),
        "mismatched types for `C:\\users\\person\\project\\secret.rs` at 123",
        &[span("src/lib.rs", 10, 5, 10, 9, true)],
        &[],
    );

    assert_eq!(
        blame(&stdout, Utf8Path::new(""), &guards).get(&7),
        Some(&CompilerReason {
            code: "E0308".to_owned(),
            category: "mismatched types for <value> at #".to_owned(),
            evidence: AttributionEvidence::ReplacementPrimary,
        })
    );

    for path in [
        "/home/person/project/secret.rs",
        "/home/person/work trees/project/secret.rs",
        r"C:\users\person\project\secret.rs",
        r"C:\users\person\work trees\project\secret.rs",
    ] {
        let stdout = reason_message(
            Some("E0308"),
            &format!("mismatched types in {path} at 123"),
            &[span("src/lib.rs", 10, 5, 10, 9, true)],
            &[],
        );
        let reasons = blame(&stdout, Utf8Path::new(""), &guards);
        let reason = reasons.get(&7).expect("the diagnostic is attributed to the guard");

        assert_eq!(reason.category, "mismatched types in <path> at #");
        assert!(!reason.category.contains("person"), "{}", reason.category);
    }
}

#[test]
fn one_diagnostic_can_retain_the_same_reason_for_several_mutants() {
    let mut guards = Guards::default();
    for ordinal in [7, 8] {
        let _ = guards.insert(
            ordinal,
            (
                Utf8PathBuf::from("src/lib.rs"),
                guard(at(10, 1)..at(10, 20), Some(at(10, 5)..at(10, 9))),
            ),
        );
    }

    let stdout = reason_message(
        Some("E0277"),
        "the trait bound `Thing: Copy` is not satisfied",
        &[span("src/lib.rs", 10, 5, 10, 9, true)],
        &[],
    );
    let blamed = blame(&stdout, Utf8Path::new(""), &guards);

    assert_eq!(blamed.len(), 2);
    for ordinal in [7, 8] {
        assert_eq!(
            blamed.get(&ordinal),
            Some(&CompilerReason {
                code: "E0277".to_owned(),
                category: "the trait bound <value> is not satisfied".to_owned(),
                evidence: AttributionEvidence::ReplacementPrimary,
            })
        );
    }
}

#[test]
fn a_follow_on_without_a_mutant_span_does_not_replace_the_root_reason() {
    let mut guards = Guards::default();
    let _ = guards.insert(7, (Utf8PathBuf::from("src/lib.rs"), guard(at(10, 5)..at(10, 9), None)));

    let root = reason_message(Some("E0308"), "mismatched types", &[span("src/lib.rs", 10, 5, 10, 9, true)], &[]);
    let follow_on = reason_message(
        Some("E0382"),
        "use of moved value: `value`",
        &[span("src/lib.rs", 20, 5, 20, 9, true)],
        &[span("src/lib.rs", 5, 5, 5, 9, false)],
    );
    let blamed = blame(&format!("{root}\n{follow_on}"), Utf8Path::new(""), &guards);

    assert_eq!(
        blamed.get(&7),
        Some(&CompilerReason {
            code: "E0308".to_owned(),
            category: "mismatched types".to_owned(),
            evidence: AttributionEvidence::PositionalCandidate,
        })
    );
}

#[test]
fn a_diagnostic_without_a_code_still_retains_its_category() {
    let mut guards = Guards::default();
    let _ = guards.insert(
        7,
        (
            Utf8PathBuf::from("src/lib.rs"),
            guard(at(10, 1)..at(10, 20), Some(at(10, 5)..at(10, 9))),
        ),
    );
    let stdout = reason_message(
        None,
        "aborting due to 2 previous errors",
        &[span("src/lib.rs", 10, 5, 10, 9, true)],
        &[],
    );

    assert_eq!(
        blame(&stdout, Utf8Path::new(""), &guards).get(&7),
        Some(&CompilerReason {
            code: String::new(),
            category: "aborting due to # previous errors".to_owned(),
            evidence: AttributionEvidence::ReplacementPrimary,
        })
    );
}

#[test]
fn only_a_secondary_span_wholly_inside_generated_text_blames_that_mutant() {
    let mut guards = Guards::default();
    let _ = guards.insert(
        7,
        (
            Utf8PathBuf::from("src/lib.rs"),
            guard(at(10, 5)..at(10, 45), Some(at(10, 20)..at(10, 25))),
        ),
    );

    for (start, end, expected) in [(20, 25, true), (21, 24, true), (5, 40, false), (19, 24, false), (21, 26, false)] {
        let stdout = compiler_message(&[
            span("src/lib.rs", 12, 5, 12, 20, true),
            span("src/lib.rs", 10, start, 10, end, false),
        ]);
        assert_eq!(
            ordinals_blamed(&stdout, Utf8Path::new(""), &guards),
            if expected { HashSet::from_iter([7]) } else { HashSet::default() },
            "secondary columns {start}..{end}"
        );
    }
}

#[test]
fn a_secondary_span_on_innocent_original_text_blames_nothing() {
    let mut guards = Guards::default();
    let _ = guards.insert(
        7,
        (
            Utf8PathBuf::from("src/lib.rs"),
            guard(at(10, 5)..at(10, 45), Some(at(10, 20)..at(10, 25))),
        ),
    );

    let stdout = compiler_message(&[span("src/lib.rs", 12, 5, 12, 20, true), span("src/lib.rs", 10, 30, 10, 40, false)]);

    assert!(ordinals_blamed(&stdout, Utf8Path::new(""), &guards).is_empty());
}

/// One unviable mutant can draw a four-figure count of follow-on diagnostics, so a census that
/// tallies rows rather than distinct mutants overstates its answer by an order of magnitude —
/// and the pair that leads the list is the one a reader will act on.
#[test]
fn the_census_counts_mutants_rather_than_diagnostics_and_leads_with_the_densest_pair() {
    let mut converger = Converger::default();
    let mut plan = plan_of(&[
        (1, "loop.delete_continue"),
        (2, "loop.delete_continue"),
        (3, "loop.delete_continue"),
        (4, "loop.delete_continue"),
    ]);
    plan.mutants[3].package = "other-pkg".to_owned().into();

    let type_error = CompilerReason {
        code: "E0308".to_owned(),
        category: "mismatched types".to_owned(),
        evidence: AttributionEvidence::ReplacementPrimary,
    };
    let move_error = CompilerReason {
        code: "E0382".to_owned(),
        category: "use of moved value: <value>".to_owned(),
        evidence: AttributionEvidence::OtherDiagnostic,
    };
    let _ = converger.census.insert(1, type_error.clone());
    let _ = converger.census.insert(2, type_error.clone());
    let _ = converger.census.insert(3, move_error);
    let _ = converger.census.insert(4, type_error.clone());

    // A second sighting of a mutant already in the census is what a follow-on diagnostic looks
    // like, and must not count twice.
    let _ = converger.census.insert(1, type_error);

    assert_eq!(
        converger.tally(&plan),
        vec![
            Withdrawal {
                package: "pkg".to_owned(),
                code: "E0308".to_owned(),
                category: "mismatched types".to_owned(),
                replacement_site: true,
                mutator: "loop.delete_continue".to_owned(),
                mutants: 2,
            },
            Withdrawal {
                package: "other-pkg".to_owned(),
                code: "E0308".to_owned(),
                category: "mismatched types".to_owned(),
                replacement_site: true,
                mutator: "loop.delete_continue".to_owned(),
                mutants: 1,
            },
            Withdrawal {
                package: "pkg".to_owned(),
                code: "E0382".to_owned(),
                category: "use of moved value: <value>".to_owned(),
                replacement_site: false,
                mutator: "loop.delete_continue".to_owned(),
                mutants: 1,
            },
        ]
    );

    converger.withdrawn.extend([1, 2, 3, 4]);
    let mut settled = plan;
    converger.settle(&mut settled);
    assert_eq!(
        settled.mutants[0].note.as_deref(),
        Some("rustc E0308: mismatched types; primary span identified the replacement site")
    );
    assert_eq!(
        settled.mutants[2].note.as_deref(),
        Some("rustc E0382: use of moved value: <value>; primary span did not identify the replacement site")
    );

    assert_eq!(
        CompilerReason::isolated().note(),
        "rustc: isolated compiler failure; isolated by proof builds without diagnostic-span attribution"
    );
}

/// A plan with one mutant per ordinal and mutator, for the census.
fn plan_of(entries: &[(u32, &str)]) -> Plan {
    Plan {
        skipped: Vec::new(),
        digests: HashMap::default(),
        root: Utf8PathBuf::new(),
        files: Vec::new(),
        mutants: entries
            .iter()
            .map(|(ordinal, mutator)| Mutant {
                ordinal: *ordinal,
                mutator: ((*mutator).to_owned()).into(),
                ..mutant()
            })
            .collect(),
        suppressed: 0,
        idle: Vec::new(),
        sharded_out: 0,
        settled_out: 0,
        reach: HashMap::default(),
        specs: HashMap::default(),
    }
}

/// The gate is the whole safety of the tier. An error whose position means something must not
/// reach it, or a tree that simply does not compile would have innocent mutants withdrawn from
/// it one round at a time.
#[test]
fn an_error_that_is_not_flow_sensitive_is_never_blamed_by_region() {
    let mut guards = Guards::default();

    let _ = guards.insert(7, (Utf8PathBuf::from("src/codegen.rs"), guard(at(396, 9)..at(396, 17), None)));

    // An unresolved import is positional, and it is exactly what a tree with a broken feature
    // selection reports. Nothing here is a mutant's doing.
    let stdout = coded_message("E0432", &[span("src/codegen.rs", 432, 9, 432, 13, true)], &[]);

    assert!(ordinals_blamed(&stdout, Utf8Path::new(""), &guards).is_empty());

    // Neither is an error with no code at all, which carries nothing to gate on.
    let uncoded = compiler_message(&[span("src/codegen.rs", 432, 9, 432, 13, true)]);

    assert!(ordinals_blamed(&uncoded, Utf8Path::new(""), &guards).is_empty());
}

/// A non-empty replacement is only a candidate when a flow-sensitive diagnostic names its region.
/// The proof-build path must establish which candidate actually makes the compiler fail.
#[test]
fn a_region_with_no_deletion_requires_isolation() {
    let mut guards = Guards::default();

    let _ = guards.insert(
        3,
        (
            Utf8PathBuf::from("src/codegen.rs"),
            guard(at(400, 5)..at(400, 9), Some(at(400, 5)..at(400, 9))),
        ),
    );

    // Outside the region the diagnostic spans, so it is not a candidate however blunt the
    // fallback is.
    let _ = guards.insert(
        4,
        (
            Utf8PathBuf::from("src/codegen.rs"),
            guard(at(900, 5)..at(900, 9), Some(at(900, 5)..at(900, 9))),
        ),
    );

    let stdout = coded_message(
        "E0499",
        &[span("src/codegen.rs", 432, 9, 432, 13, true)],
        &[span("src/codegen.rs", 383, 9, 383, 13, false)],
    );

    assert!(ordinals_blamed(&stdout, Utf8Path::new(""), &guards).is_empty());
}

#[test]
fn a_flow_sensitive_path_suffix_still_requires_isolation() {
    let mut guards = Guards::default();
    let _ = guards.insert(
        3,
        (Utf8PathBuf::from("crates/pkg/src/codegen.rs"), guard(at(400, 5)..at(400, 9), None)),
    );
    let stdout = coded_message(
        "E0499",
        &[span("/other/crates/pkg/src/codegen.rs", 432, 9, 432, 13, true)],
        &[span("/other/crates/pkg/src/codegen.rs", 383, 9, 383, 13, false)],
    );

    assert!(ordinals_blamed(&stdout, Utf8Path::new("/scratch/tree"), &guards).is_empty());
}

#[test]
fn blame_ignores_messages_without_usable_spans() {
    let mut guards = Guards::default();
    let _ = guards.insert(1, (Utf8PathBuf::from("src/lib.rs"), guard(at(1, 1)..at(2, 1), None)));

    let artifact = serde_json::json!({
        "reason": "compiler-artifact",
        "message": {
            "level": "error",
            "rendered": "error: not a compiler diagnostic\n",
            "spans": [span("src/lib.rs", 1, 1, 1, 2, true)],
        },
    })
    .to_string();
    assert!(ordinals_blamed(&artifact, Utf8Path::new(""), &guards).is_empty());

    let malformed = serde_json::json!({
        "reason": "compiler-message",
        "message": {
            "level": "error",
            "rendered": "error: incomplete span\n",
            "spans": [{"file_name": "src/lib.rs", "line_start": 1}],
        },
    })
    .to_string();
    assert!(ordinals_blamed(&malformed, Utf8Path::new(""), &guards).is_empty());
}

#[test]
fn diagnostic_position_numbers_clamp_at_the_host_independent_limit() {
    assert_eq!(super::blame::clamped(0), 0);
    assert_eq!(super::blame::clamped(1), 1);
    assert_eq!(super::blame::clamped(u64::from(u32::MAX)), u32::MAX);
    assert_eq!(super::blame::clamped(u64::MAX), u32::MAX);
}

#[test]
fn source_range_boundaries_are_half_open() {
    let outer = at(1, 1)..at(1, 5);

    assert!(super::blame::covers(&outer, &(at(1, 1)..at(1, 5))));
    assert!(super::blame::covers(&outer, &(at(1, 2)..at(1, 4))));
    assert!(!super::blame::covers(&outer, &(at(1, 1)..at(1, 6))));
}

/// A generated replacement can be where another guard's ownership consequence becomes visible.
#[test]
fn a_move_diagnostic_that_lands_on_replacement_text_still_requires_proof() {
    let mut guards = Guards::default();

    let _ = guards.insert(
        5,
        (
            Utf8PathBuf::from("src/codegen.rs"),
            guard(at(432, 9)..at(432, 13), Some(at(432, 9)..at(432, 13))),
        ),
    );

    let _ = guards.insert(6, (Utf8PathBuf::from("src/codegen.rs"), guard(at(396, 9)..at(396, 17), None)));

    let stdout = coded_message(
        "E0382",
        &[span("src/codegen.rs", 432, 9, 432, 13, true)],
        &[span("src/codegen.rs", 383, 9, 383, 13, false)],
    );

    assert!(ordinals_blamed(&stdout, Utf8Path::new(""), &guards).is_empty());
}

#[test]
fn diagnostics_are_read_from_the_json_stream() {
    // Diagnostics arrive on stdout as JSON; stderr holds only a summary, so a failure report
    // built from stderr would say nothing about what actually went wrong.
    let stdout = concat!(
        r#"{"reason":"compiler-message","message":{"level":"error","rendered":"error[E0308]: boom"}}"#,
        "\n",
        r#"{"reason":"compiler-message","message":{"level":"warning","rendered":"just a warning"}}"#,
        "\n",
        r#"{"reason":"compiler-message"}"#,
        "\n",
        r#"{"reason":"compiler-message","message":{}}"#,
        "\n",
        r#"{"reason":"compiler-artifact","profile":{"test":true},"executable":"/tmp/x"}"#,
        "\n",
        // Cargo interleaves its own plain-text chatter with the JSON stream.
        "warning: unused manifest key\n",
    );
    let rendered = diagnostics(stdout).into_iter().map(|found| found.rendered).collect::<String>();

    assert!(rendered.contains("E0308"));
    assert!(!rendered.contains("just a warning"));
    assert!(!rendered.contains("unused manifest key"));
}

#[test]
fn diagnostics_skip_every_non_error_shape_before_accepting_a_later_error() {
    let stdout = [
        "not json",
        r#"{"reason":"compiler-artifact","message":{"level":"error","rendered":"artifact"}}"#,
        r#"{"reason":"compiler-message","message":{"level":"warning","rendered":"warning"}}"#,
        r#"{"reason":"compiler-message"}"#,
        r#"{"reason":"compiler-message","message":{"level":"error"}}"#,
        r#"{"reason":"compiler-message","manifest_path":"C:\\w\\Cargo.toml","message":{"level":"error","rendered":"kept"}}"#,
    ]
    .join("\n");

    let found = diagnostics(&stdout);

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].rendered, "kept");
    assert_eq!(found[0].manifest.as_deref(), Some("C:/w/Cargo.toml"));
}

#[test]
fn dependency_tokenization_ignores_empty_separators_and_flushes_the_final_path() {
    assert_eq!(
        super::messages::dependencies("  src/one.rs\t src/my\\ file.rs  C:\\src\\two.rs"),
        ["src/one.rs", "src/my file.rs", "C:\\src\\two.rs"]
    );
    assert_eq!(super::messages::dependencies(" \t ").len(), 0);
    assert_eq!(super::messages::dependencies("last.rs"), ["last.rs"]);
}

/// An error-level compiler message with no `rendered` field is not something real `rustc`
/// emits, but a future cargo could add an error kind that omits it, and treating a missing
/// field as an empty string rather than skipping it silently would make the caller's report
/// look like `rustc` said nothing at all, which is worse than the diagnostic being absent.
#[test]
fn an_error_message_with_no_rendered_text_contributes_nothing_rather_than_panicking() {
    let stdout = r#"{"reason":"compiler-message","message":{"level":"error"}}"#;

    assert!(diagnostics(stdout).is_empty());
}

/// The report quotes whole diagnostics from the front. Keeping the *last* N lines instead would
/// open the report partway through a snippet, with no error line above it to say what the
/// underlines were pointing at.
#[test]
fn a_long_diagnostic_list_keeps_the_first_errors_whole_and_counts_the_rest() {
    let rendered: Vec<Diagnostic> = (0..8)
        .map(|index| reported(None, &format!("error[E{index:04}]: something\n --> src/lib.rs:{index}\n")))
        .collect();

    let shown = leading(&rendered, 3);

    assert!(shown.starts_with("error[E0000]"), "{shown}");
    assert!(shown.contains("error[E0002]"), "{shown}");
    assert!(!shown.contains("error[E0003]"), "{shown}");
    assert!(shown.contains("and 5 further errors not shown"), "{shown}");
}

#[test]
fn a_diagnostic_list_within_the_limit_is_quoted_whole_and_counts_nothing() {
    let rendered = vec![reported(None, "error[E0001]: something\n")];

    assert_eq!(leading(&rendered, 3), "error[E0001]: something\n");
}

/// The errors quoted first are the ones in the code the caller chose to mutate. A reverse
/// dependency pulled in because its tests form part of the oracle can bury the caller's own
/// crate under errors that are consequences of it.
#[test]
fn errors_in_the_mutated_packages_are_quoted_before_anyone_elses() {
    let mut found = vec![
        reported(Some("/w/other/Cargo.toml"), "error: in the reverse dependency\n"),
        reported(Some("/w/mine/Cargo.toml"), "error: in my own crate\n"),
        reported(None, "error: from nowhere in particular\n"),
    ];

    prioritize(&mut found, &core::iter::once("/w/mine/Cargo.toml".to_owned()).collect());

    assert!(leading(&found, 1).starts_with("error: in my own crate\n"), "{}", leading(&found, 1));

    // The rest keep the order the compiler emitted them in.
    assert!(
        leading(&found, 3).contains("reverse dependency\nerror: from nowhere"),
        "{}",
        leading(&found, 3)
    );
}

#[test]
fn mutated_package_manifests_include_root_and_nested_members() {
    let work = Workspace::adopt(Utf8PathBuf::from("C:/workspace"), Utf8PathBuf::from("C:/target"));
    let mut plan = empty_plan(&work);
    let _ = plan.specs.insert("root".to_owned(), (Utf8PathBuf::new(), "1.0.0".to_owned()));
    let _ = plan
        .specs
        .insert("nested".to_owned(), (Utf8PathBuf::from("crates/nested"), "1.0.0".to_owned()));

    let manifests = manifests_of(&plan, &work.root, &["root".to_owned(), "nested".to_owned()]);

    assert!(manifests.contains("C:/workspace/Cargo.toml"), "{manifests:?}");
    assert!(manifests.contains("C:/workspace/crates/nested/Cargo.toml"), "{manifests:?}");
}

fn reported(manifest: Option<&str>, rendered: &str) -> Diagnostic {
    Diagnostic {
        manifest: manifest.map(ToOwned::to_owned),
        rendered: rendered.to_owned(),
    }
}

#[test]
fn diagnostic_spans_inside_mutated_text_name_that_mutant_exactly() {
    let mut guards = Guards::default();
    let file = Utf8PathBuf::from("src/lib.rs");

    let _old = guards.insert(1, (file.clone(), guard(at(10, 1)..at(20, 1), Some(at(12, 5)..at(12, 10)))));
    let _old = guards.insert(2, (file, guard(at(10, 1)..at(20, 1), None)));

    // Exact mutated-branch hits are trusted before the broader guarded site, or shared sites
    // would withdraw innocent neighbors.
    let blamed = ordinals_blamed(
        &compiler_message(&[span("src/lib.rs", 12, 6, 12, 8, true)]),
        Utf8Path::new("/work"),
        &guards,
    );

    assert_eq!(blamed, HashSet::from_iter([1]));
}

#[test]
fn a_zero_width_deletion_uses_containment_attribution() {
    let mut guards = Guards::default();
    let file = Utf8PathBuf::from("src/lib.rs");

    let _old = guards.insert(1, (file.clone(), guard(at(12, 5)..at(12, 5), None)));
    let _old = guards.insert(2, (file, guard(at(10, 1)..at(20, 1), Some(at(15, 5)..at(19, 10)))));

    let blamed = ordinals_blamed(
        &compiler_message(&[span("src/lib.rs", 12, 5, 12, 5, true)]),
        Utf8Path::new("/work"),
        &guards,
    );

    assert_eq!(blamed, HashSet::from_iter([1]));
}

#[test]
fn a_non_empty_replacement_with_only_containment_evidence_requires_isolation() {
    let mut guards = Guards::default();
    let _old = guards.insert(
        1,
        (
            Utf8PathBuf::from("src/lib.rs"),
            guard(at(10, 1)..at(20, 1), Some(at(11, 5)..at(19, 10))),
        ),
    );

    let stdout = compiler_message(&[span("src/lib.rs", 10, 1, 20, 1, true)]);

    assert!(ordinals_blamed(&stdout, Utf8Path::new("/work"), &guards).is_empty());
}

#[test]
fn a_diagnostic_inside_a_guard_blames_the_innermost_enclosing_site() {
    let mut guards = Guards::default();

    for ordinal in [1, 2, 3] {
        let site = if ordinal == 1 { at(1, 1)..at(50, 1) } else { at(10, 1)..at(15, 1) };
        let _old = guards.insert(ordinal, (Utf8PathBuf::from("src/lib.rs"), guard(site, None)));
    }

    // When a deletion or type change breaks copied text inside the guard, the narrowest site
    // is the least destructive rollback candidate, with ties kept together.
    let blamed = ordinals_blamed(
        &compiler_message(&[span("src/lib.rs", 12, 2, 12, 4, true)]),
        Utf8Path::new("/work"),
        &guards,
    );

    assert_eq!(blamed, HashSet::from_iter([2, 3]));
}

#[test]
fn exact_replacement_blame_does_not_withdraw_a_shared_deletion_sibling() {
    let mut guards = Guards::default();
    let file = Utf8PathBuf::from("src/lib.rs");
    let site = at(10, 1)..at(20, 1);

    let _old = guards.insert(1, (file.clone(), guard(site.clone(), Some(at(12, 5)..at(12, 10)))));
    let _old = guards.insert(2, (file, guard(site, None)));

    let exact = compiler_message(&[span("src/lib.rs", 12, 6, 12, 8, true)]);
    let follow_on = coded_message(
        "E0382",
        &[span("src/lib.rs", 30, 5, 30, 10, true)],
        &[span("src/lib.rs", 10, 1, 20, 1, false)],
    );
    let blamed = ordinals_blamed(&format!("{exact}\n{follow_on}"), Utf8Path::new("/work"), &guards);

    assert_eq!(blamed, HashSet::from_iter([1]));
}

#[test]
fn a_diagnostic_that_encloses_guards_keeps_only_the_smallest_reported_region() {
    let mut guards = Guards::default();

    let _old = guards.insert(1, (Utf8PathBuf::from("src/lib.rs"), guard(at(20, 1)..at(21, 1), None)));
    let _old = guards.insert(2, (Utf8PathBuf::from("src/lib.rs"), guard(at(40, 1)..at(41, 1), None)));

    let stdout = compiler_message(&[span("src/lib.rs", 1, 1, 100, 1, false), span("src/lib.rs", 35, 1, 45, 1, false)]);

    // Borrow-checker errors can land on a construct containing a guard; the smallest such
    // diagnostic is blamed so a broad fallback does not mask a narrower one.
    let blamed = ordinals_blamed(&stdout, Utf8Path::new("/work"), &guards);

    assert_eq!(blamed, HashSet::from_iter([2]));
}

/// When a wider enclosing diagnostic is processed after a narrower one has already claimed a
/// guard, the wider one must not overwrite that narrower attribution: preferring the smaller
/// region is the whole point of keeping "the smallest reported region", and a widen-then-keep
/// bug here would silently blame — and withdraw — the wrong, unrelated guard instead.
#[test]
fn a_wider_enclosing_diagnostic_processed_after_a_narrower_one_does_not_replace_its_attribution() {
    let mut guards = Guards::default();

    let _old = guards.insert(1, (Utf8PathBuf::from("src/lib.rs"), guard(at(10, 1)..at(11, 1), None)));
    let _old = guards.insert(2, (Utf8PathBuf::from("src/lib.rs"), guard(at(60, 1)..at(61, 1), None)));

    // The narrow span (covering only guard 1) comes first in the message; the much wider span
    // (covering both guards) comes second. Message spans are read in order, so this
    // deterministically exercises the case where a later, wider candidate must be discarded
    // rather than take over from an earlier, narrower one.
    let stdout = compiler_message(&[span("src/lib.rs", 5, 1, 15, 1, false), span("src/lib.rs", 1, 1, 100, 1, false)]);

    let blamed = ordinals_blamed(&stdout, Utf8Path::new("/work"), &guards);

    assert_eq!(blamed, HashSet::from_iter([1]));
}

#[test]
fn diagnostics_are_matched_by_suffix_when_cargo_spells_paths_differently() {
    let mut guards = Guards::default();
    let base = Utf8Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = base.join("scratch/tree");
    let external = base.join("elsewhere/crates/pkg/src/lib.rs");

    let _old = guards.insert(
        1,
        (
            Utf8PathBuf::from("crates/pkg/src/lib.rs"),
            guard(at(5, 1)..at(6, 1), Some(at(5, 5)..at(5, 10))),
        ),
    );

    // Cargo can report an absolute path outside the scratch tree.
    let blamed = ordinals_blamed(&compiler_message(&[span(external.as_str(), 5, 6, 5, 8, true)]), &root, &guards);

    assert_eq!(blamed, HashSet::from_iter([1]));
}

#[test]
fn non_error_messages_and_malformed_spans_are_ignored_for_ordinals_blamed() {
    let mut guards = Guards::default();

    let _old = guards.insert(1, (Utf8PathBuf::from("src/lib.rs"), guard(at(1, 1)..at(2, 1), None)));
    let stdout = [
        "not json".to_owned(),
        serde_json::json!({"reason": "compiler-artifact"}).to_string(),
        serde_json::json!({"reason": "compiler-message", "message": {"level": "warning"}}).to_string(),
        serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "level": "warning",
                "message": "unused",
                "spans": [{
                    "file_name": "src/lib.rs",
                    "line_start": 1,
                    "line_end": 1,
                    "column_start": 1,
                    "column_end": 2,
                    "is_primary": true
                }]
            }
        })
        .to_string(),
        serde_json::json!({"reason": "compiler-message", "message": {"level": "error"}}).to_string(),
        serde_json::json!({
            "reason": "compiler-message",
            "message": {"level": "error", "spans": [{}, {"file_name": "src/lib.rs"}]},
        })
        .to_string(),
    ]
    .join("\n");

    // Ignoring incomplete compiler output is safer than guessing and withdrawing unrelated
    // mutants.
    assert!(ordinals_blamed(&stdout, Utf8Path::new("/work"), &guards).is_empty());
}

/// A span with a line but no column is exactly as unusable as one missing everything: reading a
/// half-formed position and treating it as real would blame a guard at some arbitrary column,
/// which is worse than simply not attributing the diagnostic at all.
#[test]
fn a_span_with_a_line_but_no_column_is_not_read_as_a_position() {
    let mut guards = Guards::default();

    let _old = guards.insert(1, (Utf8PathBuf::from("src/lib.rs"), guard(at(1, 1)..at(2, 1), None)));
    let span = serde_json::json!({
        "file_name": "src/lib.rs",
        "line_start": 1,
        "line_end": 1,
        "column_end": 2,
        "is_primary": true,
    });
    let stdout = compiler_message(&[span]);

    assert!(ordinals_blamed(&stdout, Utf8Path::new("/work"), &guards).is_empty());
}

/// A span whose start is complete but whose end is missing a field is just as unreadable as one
/// missing its start: the diagnostic names no coherent region at all, so it must be ignored
/// rather than blamed against whatever guard happens to sit near its start.
#[test]
fn a_span_with_a_complete_start_but_no_end_is_not_read_as_a_position() {
    let mut guards = Guards::default();

    let _old = guards.insert(1, (Utf8PathBuf::from("src/lib.rs"), guard(at(1, 1)..at(2, 1), None)));
    let span = serde_json::json!({
        "file_name": "src/lib.rs",
        "line_start": 1,
        "column_start": 1,
        "line_end": 1,
        "is_primary": true,
    });
    let stdout = compiler_message(&[span]);

    assert!(ordinals_blamed(&stdout, Utf8Path::new("/work"), &guards).is_empty());
}

#[test]
fn build_errors_are_formatted_without_running_cargo() {
    let timeout = Converger::build_timeout_error("check --tests", Duration::from_secs(2)).to_string();
    let stdout = compiler_message(&[span("src/lib.rs", 1, 1, 1, 2, true)]);
    let (_dir, mut work) = trivial_workspace("build-errors-");

    work.leak = true;

    let unattributed = Converger::unattributed_build_error(&work, &stdout, "").to_string();
    let limited = Converger::rollback_limit_error(32, 32, &[9, 5, 2], &work, &stdout).to_string();
    let missing = Converger::missing_guard_error(&mutant()).to_string();

    // These messages are the user's only explanation of build failures that happen before any
    // test binary can run, so the pure formatting paths are kept under test.
    assert!(timeout.contains("after 2s"));
    assert!(timeout.contains("cargo check --tests"));
    assert!(timeout.contains("bounded proof invocations"));
    assert!(!timeout.contains("builds once"));
    assert!(unattributed.contains("could not be attributed"));
    assert!(limited.contains("32 of the 32 rollback rounds"), "{limited}");
    assert!(limited.contains("16 blamed during this build"), "{limited}");
    assert!(limited.contains("9, 5, 2"), "{limited}");

    // The series ends with the round the limit stopped, so a budget of one round still has a
    // count to report and still gets the falling-or-flat advice. Reading the series without
    // that round would leave this message empty and claim the last round found nothing.
    let single = Converger::rollback_limit_error(1, 1, &[41], &work, &stdout).to_string();

    assert!(single.contains("1 of the 1 rollback rounds"), "{single}");
    assert!(single.contains("41 blamed during this build"), "{single}");
    assert!(single.contains("blamed in the last rounds of this build: 41"), "{single}");
    assert!(single.contains("If those counts are falling"), "{single}");
    assert!(missing.contains("no guard was emitted"));
    assert!(missing.contains("src/lib.rs:7"));

    // A leaked tree is still there to be read, so the message names it.
    assert!(unattributed.contains(work.root.as_str()), "{unattributed}");

    // One that was not leaked is gone by the time the message is read, and sending someone to
    // a path that does not exist reads as a second bug on top of the one being reported.
    work.leak = false;

    let swept = Converger::unattributed_build_error(&work, &stdout, "").to_string();

    assert!(swept.contains("--leak-dirs"), "{swept}");
    assert!(!swept.contains(work.root.as_str()), "{swept}");
}

#[test]
fn budget_exhausted_isolation_is_reported_as_not_built_with_its_context() {
    let (_dir, work) = trivial_workspace("build-budget-unresolved-");
    let mut plan = empty_plan(&work);
    let mut candidate = mutant();
    candidate.ordinal = 1;
    plan.mutants.push(candidate);
    let mut converger = Converger::default();
    let _ = converger.withdrawn.insert(1);
    let _ = converger.abandoned.insert(1);
    let _ = converger.unresolved.insert(1, "subject (test)".to_owned());

    converger.settle(&mut plan);

    assert_eq!(plan.mutants[0].outcome, Outcome::NotBuilt);
    assert!(
        plan.mutants[0]
            .note
            .as_deref()
            .is_some_and(|note| note.contains("subject (test)") && note.contains("campaign budget"))
    );
}

#[test]
fn a_build_that_reported_nothing_is_not_described_as_a_compile_failure() {
    // Cargo rejects a bad invocation — an ambiguous `--package`, an unknown feature — before it
    // compiles anything, so the failure arrives with an empty JSON stream. Calling that "does
    // not compile" sends the reader hunting for a broken mutant that was never generated.
    let (_dir, work) = trivial_workspace("silent-build-");
    let stderr = "   Compiling tonic v0.14.0\n\
                  error: failed to run custom build command for `codegen v0.1.0`\n\n\
                  Caused by:\n  \
                    process didn't exit successfully: exit status: 101\n";
    let message = Converger::unattributed_build_error(&work, "", stderr).to_string();

    assert!(message.contains("Cargo emitted no structured compiler errors"), "{message}");
    assert!(!message.contains("does not compile"), "{message}");

    // The whole point: the cause is on stderr and nowhere else, so it has to be shown.
    assert!(message.contains("failed to run custom build command"), "{message}");
    assert!(message.contains("Caused by"), "{message}");

    // Cargo narrates its progress on the same stream, and a cold build narrates thousands of
    // lines. Those must not bury the two that matter.
    assert!(!message.contains("Compiling tonic"), "{message}");
}

#[test]
fn a_failure_with_nothing_on_either_stream_says_so_rather_than_showing_a_blank() {
    // Printing an empty block reads as though the message itself is broken.
    let (_dir, work) = trivial_workspace("silent-both-");
    let message = Converger::unattributed_build_error(&work, "", "   Compiling x v0.1.0\n").to_string();

    assert!(message.contains("cargo said nothing on stderr either"), "{message}");
}

#[test]
fn cargo_progress_is_told_apart_from_a_word_that_merely_starts_the_same_way() {
    // `Compiling` is progress; `Compilation failed` is not, and dropping it would hide the
    // only line that explains the failure.
    let kept = complaints("   Compiling x v0.1.0\nCompilationfailed for a reason\n");

    assert!(kept.contains("Compilationfailed"), "{kept}");
    assert!(!kept.contains("Compiling x"), "{kept}");
}

/// A progress verb is only progress when it is followed by a space or by nothing at all; a line
/// that merely shares the verb's letters as a prefix, with real text immediately butted up
/// against it, is not cargo narrating a step and has to be kept — dropping it on the strength of
/// the prefix alone would risk hiding a genuine complaint that happened to start the same way.
#[test]
fn a_word_sharing_a_progress_verbs_prefix_but_continuing_without_a_space_is_kept() {
    let kept = complaints("Compilingx and y do not unify\n");

    assert!(kept.contains("Compilingx and y do not unify"), "{kept}");
}

/// Cargo draws its progress bar with carriage returns and no newlines, so a whole build's worth
/// of redraws arrives as a single newline-terminated line. Splitting only on newlines would
/// hand someone whose build just failed one enormous bar with the error buried inside it.
#[test]
fn a_carriage_return_progress_bar_does_not_bury_the_error_it_was_drawn_around() {
    let bar = "    Building [==>      ] 2/17: serde_core\r\
               \u{1b}[1;36m    Building\u{1b}[0m [====>    ] 4/17: quote, syn\r\
               \u{1b}[1;36m   Compiling\u{1b}[0m [======>  ] 9/17: trivial\r";
    let stderr =
        format!("   Compiling serde v1.0.229\n{bar}\rerror: linking with `cc` failed: exit status: 1\r{bar}\n    Building [=>] 1/2\r");

    let kept = complaints(&stderr);

    assert_eq!(kept, "error: linking with `cc` failed: exit status: 1\n", "{kept}");
}

/// Cargo pads its own diagnostics with a blank leading line; keeping it would show the reader
/// an empty first line before the actual complaint, which reads as though the message itself
/// is truncated or broken.
#[test]
fn a_leading_blank_line_on_stderr_is_dropped_rather_than_kept() {
    let kept = complaints("\nerror: something is wrong\n");

    assert_eq!(kept, "error: something is wrong\n");
}

/// Dep-info from an earlier run with different features is the whole reason this is keyed off
/// the build's own artifact messages, so it has to be shown that the stale file is ignored.
#[test]
fn only_the_dep_info_belonging_to_this_build_is_read() {
    let dir = crate::testing::workdir("dep-files-");
    let deps = Utf8PathBuf::from_path_buf(dir.path().join("deps")).expect("utf8");

    fs::create_dir_all(deps.as_std_path()).expect("deps");
    fs::write(deps.join("mine-aaaaaaaaaaaaaaaa.d").as_std_path(), "x: src/kept.rs\n").expect("mine");
    fs::write(deps.join("stale-bbbb.d").as_std_path(), "x: src/gone.rs\n").expect("stale");

    let stdout = artifact_message(&deps.join("libmine-aaaaaaaaaaaaaaaa.rmeta"));

    let compiled = compiled_sources(&stdout, Utf8Path::new("/nowhere")).expect("read something");

    assert!(compiled.contains(Utf8Path::new("src/kept.rs")), "{compiled:?}");
    assert!(!compiled.contains(Utf8Path::new("src/gone.rs")), "{compiled:?}");
}

/// A dependency path with an escaped space is one path, not two.
///
/// `.d` files are makefile fragments, so a space inside a path is written `\ `. Read as a
/// separator it produces two fragments that match nothing the survey found, the source looks as
/// though the compiler never opened it, and every mutant in it is excused as unbuilt — silently,
/// because the set still agrees with the survey about every space-free file beside it.
#[test]
fn a_dependency_path_containing_an_escaped_space_is_read_as_one_path() {
    let dir = crate::testing::workdir("dep-spaces-");
    let deps = Utf8PathBuf::from_path_buf(dir.path().join("deps")).expect("utf8");

    fs::create_dir_all(deps.as_std_path()).expect("deps");
    fs::write(
        deps.join("mine-aaaaaaaaaaaaaaaa.d").as_std_path(),
        "x.rmeta: src/lib.rs src/my\\ file.rs\n",
    )
    .expect("mine");

    let stdout = artifact_message(&deps.join("libmine-aaaaaaaaaaaaaaaa.rmeta"));

    let compiled = compiled_sources(&stdout, Utf8Path::new("/nowhere")).expect("read something");

    assert!(compiled.contains(Utf8Path::new("src/lib.rs")), "{compiled:?}");
    assert!(compiled.contains(Utf8Path::new("src/my file.rs")), "{compiled:?}");
    assert_eq!(compiled.len(), 2, "the escaped space split the path: {compiled:?}");
}

/// A backslash that is not escaping whitespace is a Windows separator and stays in the path.
///
/// The two emitters escape the space and nothing else, so unescaping every backslash would turn
/// `C:\src\lib.rs` into `C:srclib.rs` and lose every dependency on that platform — a far larger
/// hole than the one closed by handling the space at all.
#[test]
fn a_backslash_that_is_not_an_escape_survives_into_the_path() {
    let dir = crate::testing::workdir("dep-separators-");
    let deps = Utf8PathBuf::from_path_buf(dir.path().join("deps")).expect("utf8");

    fs::create_dir_all(deps.as_std_path()).expect("deps");
    fs::write(deps.join("mine-aaaaaaaaaaaaaaaa.d").as_std_path(), "x.rmeta: src\\my\\ file.rs\n").expect("mine");

    let stdout = artifact_message(&deps.join("libmine-aaaaaaaaaaaaaaaa.rmeta"));

    let compiled = compiled_sources(&stdout, Utf8Path::new("/nowhere")).expect("read something");

    // The separator is normalised the way every other dep-info path is, so what a Windows run
    // compares against the survey is the same shape as what a Unix run does.
    assert!(compiled.contains(Utf8Path::new("src/my file.rs")), "{compiled:?}");
}

/// A mutant in a file whose path contains a space is not excused as never built.
///
/// This is the consequence the tokenising exists to prevent, and the reason it cannot be caught
/// downstream: the whole-set agreement check passes as soon as any one space-free source is
/// recognised, so a misread path is withdrawn one file at a time with nothing in the report saying
/// so. `NotBuilt` is excluded from the score, so those mutants leave the denominator silently.
#[test]
fn a_mutant_in_a_file_whose_path_contains_a_space_is_not_excused_as_unbuilt() {
    let dir = crate::testing::workdir("withdraw-spaces-");
    let deps = Utf8PathBuf::from_path_buf(dir.path().join("deps")).expect("utf8");

    fs::create_dir_all(deps.as_std_path()).expect("deps");
    fs::write(
        deps.join("mine-aaaaaaaaaaaaaaaa.d").as_std_path(),
        "x.rmeta: src/lib.rs src/my\\ file.rs\n",
    )
    .expect("mine");

    let stdout = artifact_message(&deps.join("libmine-aaaaaaaaaaaaaaaa.rmeta"));
    let compiled = compiled_sources(&stdout, Utf8Path::new("/nowhere")).expect("read something");

    let target = |path: &str| TargetFile {
        path: Utf8PathBuf::from(path),
        absolute: Utf8PathBuf::from("/nowhere").join(path),
        package: "pkg".to_owned(),
        source: None,
    };

    let mutant_in = |path: &str, ordinal: u32| Mutant {
        ordinal,
        file: (Utf8PathBuf::from(path)).into(),
        ..mutant()
    };

    let mut plan = plan_of(&[]);

    plan.files = vec![target("src/lib.rs"), target("src/my file.rs"), target("src/absent.rs")];
    plan.mutants = vec![
        mutant_in("src/lib.rs", 1),
        mutant_in("src/my file.rs", 2),
        mutant_in("src/absent.rs", 3),
    ];

    withdraw_uncompiled(&mut plan, &compiled);

    assert_eq!(plan.mutants[0].outcome, Outcome::Pending, "the plain file was withdrawn");
    assert_eq!(plan.mutants[1].outcome, Outcome::Pending, "the spaced file was withdrawn");

    // The withdrawal still has to happen for a file the compiler genuinely never opened, or the
    // test would pass just as well against a version that concluded nothing at all.
    assert_eq!(plan.mutants[2].outcome, Outcome::NotBuilt, "an uncompiled file was kept");
}

/// A compiled set that names not one surveyed file makes `withdraw_uncompiled` conclude nothing.
///
/// The whole-set agreement guard is what stands between a dep-info spelling regression and a
/// flattering perfect score: if `compiled_sources`/`normalize_separators`/escaping ever spelled
/// paths differently from the survey, every path would miss, every pending mutant would be excused
/// as `NotBuilt`, and the run would report approximately 100% with no sign anything went wrong. When the
/// compiled set is wholly disjoint from `plan.files`, the tool does not understand it, so it must
/// keep its hands off rather than withdraw the lot. Deleting the guard flips both mutants to
/// `NotBuilt`.
#[test]
fn a_compiled_set_disjoint_from_the_survey_withdraws_nothing() {
    let target = |path: &str| TargetFile {
        path: Utf8PathBuf::from(path),
        absolute: Utf8PathBuf::from("/nowhere").join(path),
        package: "pkg".to_owned(),
        source: None,
    };
    let mutant_in = |path: &str, ordinal: u32| Mutant {
        ordinal,
        file: (Utf8PathBuf::from(path)).into(),
        ..mutant()
    };

    let mut plan = plan_of(&[]);

    plan.files = vec![target("src/lib.rs"), target("src/main.rs")];
    plan.mutants = vec![mutant_in("src/lib.rs", 1), mutant_in("src/main.rs", 2)];

    // Every path names something the survey never produced, so nothing intersects `plan.files`.
    let mut compiled = HashSet::default();
    let _ = compiled.insert(Utf8PathBuf::from("build/generated.rs"));
    let _ = compiled.insert(Utf8PathBuf::from("vendor/other.rs"));

    withdraw_uncompiled(&mut plan, &compiled);

    assert_eq!(
        plan.mutants[0].outcome,
        Outcome::Pending,
        "a disjoint compiled set must not excuse a mutant"
    );
    assert_eq!(
        plan.mutants[1].outcome,
        Outcome::Pending,
        "a disjoint compiled set must not excuse a mutant"
    );
}

/// An unreadable tree must yield no opinion at all. Returning an empty set instead would mark
/// every mutant in the run as unbuilt and report a perfect score for a run that tested nothing.
#[test]
fn dep_info_that_cannot_be_read_yields_no_conclusion() {
    let stdout = r#"{"reason":"compiler-artifact","filenames":["/nowhere/deps/libmine-aaaaaaaaaaaaaaaa.rmeta"]}"#;

    assert!(compiled_sources(stdout, Utf8Path::new("/nowhere")).is_none());
}

/// A `.d` path that cannot be read as text — because it turned out to be a directory, not a
/// file — must not abort discovery of every other unit's dep-info; only that one entry's
/// contribution is lost.
#[test]
fn a_dep_info_path_that_cannot_be_read_as_text_is_skipped() {
    let dir = crate::testing::workdir("dep-not-a-file-");
    let deps = Utf8PathBuf::from_path_buf(dir.path().join("deps")).expect("utf8");

    fs::create_dir_all(deps.as_std_path()).expect("deps");

    // A directory happens to share the name a dep-info file would have; reading it as text
    // fails the same way an unreadable file would.
    fs::create_dir_all(deps.join("mine-aaaaaaaaaaaaaaaa.d").as_std_path()).expect("a directory standing in for the dep file");

    let stdout = artifact_message(&deps.join("libmine-aaaaaaaaaaaaaaaa.rmeta"));
    let compiled = compiled_sources(&stdout, Utf8Path::new("/nowhere"));

    // Nothing could be read at all, so the honest answer is "no opinion", not an empty set.
    assert!(compiled.is_none(), "{compiled:?}");
}

/// A dep-info line naming no rule at all — no `:` in it — carries nothing this can act on;
/// tolerating it keeps the rest of the file's entries readable instead of failing the whole
/// parse on one stray or corrupted line.
#[test]
fn a_dep_info_line_without_a_rule_separator_is_ignored() {
    let dir = crate::testing::workdir("dep-no-colon-");
    let deps = Utf8PathBuf::from_path_buf(dir.path().join("deps")).expect("utf8");

    fs::create_dir_all(deps.as_std_path()).expect("deps");
    fs::write(deps.join("mine-aaaaaaaaaaaaaaaa.d").as_std_path(), "just some text with no colon\n").expect("mine");

    let stdout = artifact_message(&deps.join("libmine-aaaaaaaaaaaaaaaa.rmeta"));
    let compiled = compiled_sources(&stdout, Utf8Path::new("/nowhere")).expect("the file was read");

    assert!(compiled.is_empty(), "{compiled:?}");
}

/// Cargo's JSON stream can be interleaved with plain text on some platforms; a line that fails
/// to parse must be skipped rather than aborting discovery of every artifact that follows it.
#[test]
fn a_line_that_is_not_json_does_not_stop_dep_file_discovery() {
    let dir = crate::testing::workdir("dep-files-bad-json-");
    let deps = Utf8PathBuf::from_path_buf(dir.path().join("deps")).expect("utf8");

    fs::create_dir_all(deps.as_std_path()).expect("deps");
    fs::write(deps.join("mine-aaaaaaaaaaaaaaaa.d").as_std_path(), "x: src/kept.rs\n").expect("mine");

    let stdout = format!(
        "not json at all\n{}\n",
        artifact_message(&deps.join("libmine-aaaaaaaaaaaaaaaa.rmeta"))
    );

    assert_eq!(dep_files(&stdout), vec![deps.join("mine-aaaaaaaaaaaaaaaa.d")]);
}

/// Only `compiler-artifact` messages name a compiled unit; a message of a different reason —
/// cargo emits many kinds on the same stream — carries no dep-info to look for and must not be
/// mistaken for one.
#[test]
fn messages_with_a_different_reason_are_not_read_as_artifacts() {
    let stdout = r#"{"reason":"build-script-executed","filenames":["/gamma/deps/libmine-aaaaaaaaaaaaaaaa.rmeta"]}"#;

    assert_eq!(dep_files(stdout).len(), 0);
}

/// A filename with no file stem — such as one that is only an extension — cannot be paired
/// with a hash, so it has to be skipped instead of panicking or fabricating one.
#[test]
fn a_filename_with_no_parent_or_stem_is_skipped() {
    let stdout = r#"{"reason":"compiler-artifact","filenames":[".rlib"]}"#;

    assert_eq!(dep_files(stdout).len(), 0);
}

/// An entirely empty filename has neither a parent directory nor a name to hash from; cargo
/// would never really emit one, but a malformed or truncated JSON stream should still be
/// tolerated rather than panicking on a path with nothing in it.
#[test]
fn a_completely_empty_filename_is_skipped() {
    let stdout = r#"{"reason":"compiler-artifact","filenames":[""]}"#;

    assert_eq!(dep_files(stdout).len(), 0);
}

/// A directory that vanished between the build finishing and this scan running must not abort
/// the whole discovery pass; the rest of the units still have dep-info worth reading.
#[test]
fn a_dep_info_directory_that_does_not_exist_is_skipped() {
    let stdout = r#"{"reason":"compiler-artifact","filenames":["/gamma/definitely/not/a/directory/libmine-aaaaaaaaaaaaaaaa.rmeta"]}"#;

    assert_eq!(dep_files(stdout).len(), 0);
}

/// A filesystem is not obliged to hand back valid UTF-8 names, even though cargo's own output
/// always is; an entry that fails that conversion has to be skipped rather than making the
/// whole discovery pass panic partway through a directory listing.
#[test]
#[cfg(unix)]
fn a_directory_entry_with_a_non_utf8_name_is_skipped_without_panicking() {
    use std::os::unix::ffi::OsStrExt;

    let dir = crate::testing::workdir("dep-files-non-utf8-");
    let deps = Utf8PathBuf::from_path_buf(dir.path().join("deps")).expect("utf8");

    fs::create_dir_all(deps.as_std_path()).expect("deps");
    fs::write(deps.join("mine-aaaaaaaaaaaaaaaa.d").as_std_path(), "x: src/kept.rs\n").expect("mine");

    let invalid_name = std::ffi::OsStr::from_bytes(b"mine-\xFF\xFE.d");
    fs::write(dir.path().join("deps").join(invalid_name), "x: src/ignored.rs\n").expect("non-utf8 entry");

    let stdout = artifact_message(&deps.join("libmine-aaaaaaaaaaaaaaaa.rmeta"));
    let found = dep_files(&stdout);

    assert_eq!(found, vec![deps.join("mine-aaaaaaaaaaaaaaaa.d")], "{found:?}");
}

/// Dep-info spells its paths absolutely for some units and relatively for others, and mutants
/// are only ever named relative to the tree, so both spellings have to arrive the same way.
#[test]
fn absolute_and_relative_dependency_paths_both_land_relative_to_the_tree() {
    let dir = crate::testing::workdir("dep-paths-");
    let deps = Utf8PathBuf::from_path_buf(dir.path().join("deps")).expect("utf8");

    fs::create_dir_all(deps.as_std_path()).expect("deps");
    fs::write(
        deps.join("mine-aaaaaaaaaaaaaaaa.d").as_std_path(),
        "x: /tree/src/one.rs src/two.rs\n",
    )
    .expect("mine");

    let stdout = artifact_message(&deps.join("mine-aaaaaaaaaaaaaaaa.rlib"));
    let compiled = compiled_sources(&stdout, Utf8Path::new("/tree")).expect("read something");

    assert!(compiled.contains(Utf8Path::new("src/one.rs")), "{compiled:?}");
    assert!(compiled.contains(Utf8Path::new("src/two.rs")), "{compiled:?}");
}

/// A diagnostic full of escapes must survive the borrowed decode intact.
///
/// The decode names the fields it wants so serde can skip the rest of a megabyte-scale stream
/// without building it, and the strings that are only ever compared point into the line. A
/// `rendered` diagnostic is the one field that cannot: it is all newlines and quotes, so it
/// needs unescaping and a plain `&str` could not hold it. This is what pins the `Cow`.
#[test]
fn a_rendered_diagnostic_survives_the_escapes_it_arrives_with() {
    let line = "{\"reason\": \"compiler-message\", \"message\": {\"level\": \"error\", \"rendered\": \"error[E0308]: mismatched types\\n  --> src/x.rs:1:5\\n   |\\n   = note: \\\"quoted\\\"\\n\"}}";

    let rendered = rendered_diagnostic(line).expect("the line carries a rendered diagnostic");

    assert!(rendered.contains('\n'), "the newlines are real ones: {rendered:?}");
    assert!(rendered.contains("= note: \"quoted\""), "the quotes came through: {rendered:?}");
    assert!(rendered.starts_with("error[E0308]"));
}

/// A second round rewrites the files it changed, and leaves every other file exactly as it was.
///
/// Between two rollback rounds only the files whose mutants were withdrawn can differ, so
/// re-reading and re-splicing the rest produces byte-identical text at a cost that multiplies
/// by the round count. The proof has to be observable rather than incidental: a sentinel is
/// written over an untouched file's instrumented copy between the rounds, and it is still there
/// afterwards precisely because the second round never wrote that file. The file whose mutant
/// was withdrawn is rewritten in the same round, which is what stops this from being a test
/// that a round does nothing at all.
#[test]
fn a_second_round_rewrites_only_the_files_it_withdrew_from() {
    let dir = crate::testing::workdir("build-incremental-splice-");
    let origin = Utf8PathBuf::from_path_buf(dir.path().join("origin")).expect("utf8");
    let root = Utf8PathBuf::from_path_buf(dir.path().join("copy")).expect("utf8");

    let source = "pub const A: i32 = 1;\n";

    for base in [&origin, &root] {
        fs::create_dir_all(base.join("src").as_std_path()).expect("src");
        fs::write(base.join("src/a.rs").as_std_path(), source).expect("a");
        fs::write(base.join("src/b.rs").as_std_path(), source).expect("b");
    }

    let target = Utf8PathBuf::from_path_buf(dir.path().join("target")).expect("utf8");
    let work = Workspace::adopt(root.clone(), target);
    let mut plan = empty_plan(&work);

    for name in ["src/a.rs", "src/b.rs"] {
        plan.files.push(TargetFile {
            path: Utf8PathBuf::from(name),
            absolute: origin.join(name),
            package: "trivial".to_owned(),
            source: None,
        });
    }

    plan.mutants.push(Mutant {
        ordinal: 1,
        file: (Utf8PathBuf::from("src/a.rs")).into(),
        span: 19..20,
        ..mutant()
    });
    plan.mutants.push(Mutant {
        ordinal: 2,
        file: (Utf8PathBuf::from("src/b.rs")).into(),
        span: 19..20,
        ..mutant()
    });

    let mut splices = Splices::default();
    let first = splices
        .instrument(&work, &plan, &HashSet::default())
        .expect("the first round splices");

    assert_eq!(first.guards.len(), 2, "both mutants were guarded");
    assert_eq!(first.unavailable.len(), 0);
    assert_eq!(
        HashSet::from_iter(first.written),
        HashSet::from_iter([Utf8PathBuf::from("src/a.rs"), Utf8PathBuf::from("src/b.rs")])
    );

    let sentinel = "// this round never touched me\n";

    fs::write(root.join("src/b.rs").as_std_path(), sentinel).expect("sentinel");

    // The first round blamed the mutant in `a.rs`, so only that file changes.
    let second = splices
        .instrument(&work, &plan, &HashSet::from_iter([1]))
        .expect("the second round splices");

    assert_eq!(
        fs::read_to_string(root.join("src/b.rs").as_std_path()).expect("b"),
        sentinel,
        "the untouched file was re-spliced"
    );

    assert_eq!(
        fs::read_to_string(root.join("src/a.rs").as_std_path()).expect("a"),
        source,
        "the withdrawn file was not put back"
    );

    // The guard for the file that did not change is still reported, since the text holding it
    // is still in the tree and a diagnostic can still land in it.
    assert!(second.guards.contains_key(&2));
    assert!(!second.guards.contains_key(&1));
    assert_eq!(second.unavailable.len(), 0);
    assert_eq!(second.written, [Utf8PathBuf::from("src/a.rs")]);
}

/// A workspace linked against the real guard runtime, so a spliced guard can actually compile.
///
/// [`trivial_workspace`] deliberately is not: every mutant spliced into it fails, which is what
/// the convergence tests want. A test of build *ordering* needs the opposite — a population the
/// compiler genuinely divides in two — because the whole claim being tested is that the hint
/// decides only which half the compiler is shown first, and never which half a mutant lands in.
///
/// The runtime is vendored beside the crate and excluded from the workspace, which is what the run
/// itself does and for the same reason: a path dependency inside a workspace directory but absent
/// from its member list makes cargo refuse to build.
fn guarded_workspace(prefix: &str) -> (tempfile::TempDir, Workspace) {
    let dir = crate::testing::workdir(prefix);
    let root = Utf8PathBuf::from_path_buf(dir.path().join("src")).expect("utf8");
    let runtime = root.join("gamma-rt");

    crate::testing::write_project(
        root.as_std_path(),
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"trivial\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\ngamma_rt = { path = \"gamma-rt\", package = \"cargo-gamma-rt\" }\n\n\
             [workspace]\nexclude = [\"gamma-rt\"]\n",
            ),
            ("src/lib.rs", "pub const A: i32 = 1;\n"),
            (
                "gamma-rt/Cargo.toml",
                "[package]\nname = \"cargo-gamma-rt\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n\
             [lib]\nname = \"gamma_rt\"\npath = \"src/lib.rs\"\n\n[workspace]\n",
            ),
        ],
    );

    // The tool's own runtime sources rather than stand-ins, so a change to the guard's signature
    // breaks this fixture rather than leaving it testing a shape nothing generates any more.
    for (name, source) in gamma_runtime::embedded::SOURCES {
        crate::testing::write_fixture(runtime.join("src").as_std_path(), &[(name, source)]);
    }

    let target = Utf8PathBuf::from_path_buf(dir.path().join("target")).expect("utf8");
    let work = Workspace::adopt(root, target);

    (dir, work)
}

#[test]
fn boolean_function_schema_uses_the_synchronized_snapshot_through_the_final_build() {
    let (_dir, work) = guarded_workspace("build-boolean-function-schema-");
    let source = r#"
pub struct AzureEgressTarget {
    pub host: String,
}

pub fn is_azure_egress_clear_request(input: &[AzureEgressTarget]) -> bool {
    input.len() == 1 && input[0].host.trim().is_empty()
}

#[test]
fn baseline_reaches_the_function() {
    assert!(is_azure_egress_clear_request(&[AzureEgressTarget { host: " ".to_owned() }]));
}
"#;
    let copied = work.root.join("src/lib.rs");

    fs::write(copied.as_std_path(), source).expect("copied source");

    let discovered = work.root.parent().expect("the work tree has a parent").join("discovered");
    fs::create_dir_all(discovered.as_std_path()).expect("discovery directory");
    let absolute = discovered.join("lib.rs");
    fs::write(absolute.as_std_path(), source).expect("discovered source");

    let parsed = SourceFile::parse("src/lib.rs", source.to_owned()).expect("the fixture parses");
    let selection = Selection::parse("fn_value,logical,relational").expect("the selectors resolve");
    let mut mutants = into_mutants(&parsed, "trivial", collect(&parsed, &selection));

    for (index, mutant) in mutants.iter_mut().enumerate() {
        mutant.ordinal = u32::try_from(index + 1).expect("the fixture has few mutants");
    }

    let whole = mutants
        .iter()
        .find(|mutant| mutant.mutator.as_ref() == "fn_value.bool_false")
        .expect("the whole-function false mutant is discovered");
    let whole_ordinal = whole.ordinal;
    let whole_span = whole.span.clone();

    assert!(
        mutants
            .iter()
            .any(|mutant| mutant.span.start > whole_span.start && mutant.span.end < whole_span.end),
        "the whole-function mutant must coexist with nested sites"
    );

    let mut plan = empty_plan(&work);
    plan.files.push(TargetFile {
        path: Utf8PathBuf::from("src/lib.rs"),
        absolute: absolute.clone(),
        package: "trivial".to_owned(),
        source: None,
    });
    plan.mutants = mutants;
    let _digest = plan
        .digests
        .insert(Utf8PathBuf::from("src/lib.rs"), crate::discover::digest(source.as_bytes()));

    // Discovery paths point into the live checkout. The synchronized work tree above is the
    // snapshot the run owns; changing the checkout afterwards must not move its mutation spans.
    fs::write(absolute.as_std_path(), "pub fn changed() -> bool { false }\n").expect("changed live source");

    let build = Converger::default()
        .finish(
            &work,
            &mut plan,
            Some(&["trivial".to_owned()]),
            BuildLimits::default(),
            &mut crate::testing::Recorder::default(),
        )
        .expect("the synchronized schema reaches the final test-binary build");

    assert!(build.stuck.is_none());
    assert_eq!(build.withdrawn, 0);
    assert!(
        !build.binaries.is_empty(),
        "the schema must reach the binaries consumed by baseline and sweep"
    );
    assert_eq!(
        plan.mutants
            .iter()
            .find(|mutant| mutant.ordinal == whole_ordinal)
            .map(|mutant| mutant.outcome),
        Some(Outcome::Pending),
        "the whole-function mutant must remain live for baseline and sweep"
    );
    assert!(
        plan.mutants.iter().filter(|mutant| mutant.outcome == Outcome::Pending).count() > 1,
        "nested boolean mutants must remain live beside the whole-function mutant"
    );
}

/// A workspace whose library holds `unviable` const items and `viable` function bodies.
///
/// The split matters: a guard is a call into the runtime, so splicing one into a `const`
/// initializer cannot compile — a const initializer may not call a function — while splicing one
/// into a function body compiles perfectly well. That gives a fixture with two populations whose
/// fate the compiler decides for real, which is what a test of build *ordering* needs: nothing here
/// may be settled by the hint itself.
pub(super) fn probe_plan(work: &Workspace, unviable: usize, viable: usize) -> Plan {
    let mut text = String::new();

    for index in 0..unviable {
        let _ = writeln!(text, "pub const C{index}: i32 = 1;");
    }

    for index in 0..viable {
        let _ = writeln!(text, "pub fn f{index}() -> i32 {{ let value = 1; value }}");
    }

    let pristine = work.root.parent().expect("the tree has a parent").join("pristine");

    fs::create_dir_all(pristine.as_std_path()).expect("pristine");
    fs::write(pristine.join("lib.rs").as_std_path(), &text).expect("pristine source");
    fs::write(work.root.join("src/lib.rs").as_std_path(), &text).expect("tree source");

    let mut plan = empty_plan(work);

    plan.files.push(TargetFile {
        path: Utf8PathBuf::from("src/lib.rs"),
        absolute: pristine.join("lib.rs"),
        package: "trivial".to_owned(),
        source: None,
    });

    // Every `1` in the fixture is a mutation site, and they appear in source order: the constants
    // first, then the function bodies. Ordinals and ids follow that order, so a test can name
    // either population by index without depending on how the plan is built.
    let mut offset = 0;

    for index in 0..unviable.saturating_add(viable) {
        // Anchored on the assignment rather than on the digit, because the item names carry digits
        // of their own and a bare search would splice the guard into `C1` instead of its value.
        let start = text
            .get(offset..)
            .and_then(|rest| rest.find("= 1"))
            .expect("every item holds a literal")
            + offset
            + 2;

        offset = start + 1;

        plan.mutants.push(Mutant {
            id: format!("mutant-{index}").into(),
            ordinal: u32::try_from(index).expect("the fixture is small") + 1,
            package: "trivial".to_owned().into(),
            span: start..start + 1,
            replacement: if index < unviable {
                "undefined_gamma_fixture_value".to_owned().into()
            } else {
                "2".to_owned().into()
            },
            ..mutant()
        });
    }

    plan
}

#[test]
fn diagnostic_blame_is_limited_to_the_stage_being_judged() {
    let (_dir, work) = guarded_workspace("build-blame-scope-");
    let mut plan = probe_plan(&work, 1, 1);
    plan.mutants[1].package = "elsewhere".to_owned().into();
    let reason = |code: &str| CompilerReason {
        code: code.to_owned(),
        ..CompilerReason::default()
    };
    let mut blamed = HashMap::from_iter([(1, reason("E0308")), (2, reason("E0277"))]);
    let packages = vec![plan.mutants[0].package.to_string()];

    retain_blamed(&mut blamed, &plan, Some(&packages));

    assert_eq!(blamed, HashMap::from_iter([(1, reason("E0308"))]));
}

/// Cargo roots and the mutant population are independent scopes.
///
/// A restricted attribution scope physically excludes other mutants, while the complete-schema
/// scope excludes only mutants the compiler already withdrew. The latter is what lets a narrowed
/// set of test roots compile mutations owned by their dependencies in the same convergence.
#[test]
fn attribution_scope_controls_which_mutants_are_instrumented() {
    let (_dir, work) = guarded_workspace("build-stage-selection-");
    let mut plan = probe_plan(&work, 0, 3);
    plan.mutants[1].package = "elsewhere".to_owned().into();
    let packages = vec![plan.mutants[0].package.to_string()];
    let mut converger = Converger::default();
    let _ = converger.withdrawn.insert(plan.mutants[2].ordinal);

    let restricted = converger.scoped_withdrawn(&plan, Some(&packages));
    let complete = converger.scoped_withdrawn(&plan, None);

    assert_eq!(restricted, HashSet::from_iter([plan.mutants[1].ordinal, plan.mutants[2].ordinal]));
    assert_eq!(complete, HashSet::from_iter([plan.mutants[2].ordinal]));
}
