// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use camino::Utf8PathBuf;

use super::*;
use crate::exec::nextest::Harness;
use crate::exec::sweep::tests::{NARROW, one_mutant_plan, ranked_binaries, ranked_sweep};
use crate::exec::verdict::{Observation, with_binary_runner, with_observation_runner, with_shared_runner};

#[test]
fn function_coverage_excludes_every_sibling_mutant_but_preserves_unknown_and_entered_functions() {
    for (enabled, coverage, expected_calls) in [
        (true, Some(crate::HashSet::default()), 0),
        (true, Some(crate::HashSet::from_iter([5])), 1),
        (true, None, 1),
        (false, Some(crate::HashSet::default()), 1),
    ] {
        for ordinal in [7, 8] {
            let mut binaries = binaries(1);
            binaries[0].functions = coverage.clone();
            let plan = one_mutant_plan(workspace().root.clone());
            let reach =
                Reachability::build(&plan, &binaries, &NARROW).with_functions(&crate::HashMap::from_iter([(7, 5), (8, 5)]), enabled);
            let tally = Tally {
                functions: reach.functions,
                ..Tally::default()
            };
            let calls = std::rc::Rc::new(std::cell::Cell::new(0));
            let observed_calls = std::rc::Rc::clone(&calls);
            let hint = killer_for(&binaries[0], "hint");
            let candidates = [
                Candidate::Exact(hint.clone()),
                Candidate::ItemBinary(BinaryIdentity::from_killer(&hint)),
            ];
            let mut state = ProbeState::default();
            let judged = with_binary_runner(
                move |_, _| {
                    observed_calls.set(observed_calls.get() + 1);
                    passed()
                },
                || {
                    for &stage in Stage::sequence() {
                        if let Some(judged) = judge(
                            &workspace(),
                            ordinal,
                            &[&binaries[0]],
                            Some(&hint),
                            &candidates,
                            None,
                            None,
                            None,
                            ranked_sweep(),
                            &tally,
                            stage,
                            &mut state,
                        ) {
                            return judged;
                        }
                    }
                    panic!("fallback must settle the mutant");
                },
            );
            let expected = if expected_calls == 0 {
                Outcome::NoCoverage
            } else {
                Outcome::Survived
            };
            assert!(matches!(judged, Judgement::Reached(outcome, None, None) if outcome == expected));
            // An entered or unknown function requires a named probe and a whole-binary run.
            assert_eq!(calls.get(), expected_calls * 2);
            assert_eq!(tally.reach_saved.load(Ordering::Relaxed), usize::from(expected_calls == 0));
        }
    }
}

#[test]
fn oct25_inferred_cases_continue_after_a_negative_reach_exclusion() {
    let mut binaries = binaries(2);
    for (index, binary) in binaries.iter_mut().enumerate() {
        binary.path = Utf8PathBuf::from(format!(r"C:\scripted-negative\binary-{index}.exe"));
        binary.budget = None;
        binary.memory = None;
    }
    let plan = one_mutant_plan(workspace().root.clone());
    let site = SiteIdentity::from_mutant(&plan.mutants[0]);
    let negative = NegativeLearning::default();
    negative.record(&site, &binaries[0]);
    let candidates = [
        Candidate::Exact(killer_for(&binaries[0], "unreached")),
        Candidate::Exact(killer_for(&binaries[1], "later_killer")),
    ];
    let tally = Tally::default();
    let mut state = ProbeState::default();
    let calls = std::rc::Rc::new(std::cell::Cell::new(0));
    let judged = with_binary_runner(
        {
            let calls = std::rc::Rc::clone(&calls);
            move |binary, attempt| {
                calls.set(calls.get() + 1);
                assert_eq!(binary.target, "binary-1");
                assert_eq!(attempt.only, Only::One("later_killer"));
                BinaryRun {
                    verdict: Verdict::Failed(Some("later_killer".into())),
                    reach: ReachObservation::Reached,
                }
            }
        },
        || {
            judge(
                &workspace(),
                7,
                &binaries.iter().collect::<Vec<_>>(),
                None,
                &candidates,
                None,
                Some((&negative, &site, true)),
                None,
                Sweep {
                    meter: false,
                    stall: Stall { budget: None },
                    ..ranked_sweep()
                },
                &tally,
                Stage::Inferred,
                &mut state,
            )
        },
    );
    let Some(Judgement::Reached(Outcome::Killed, Some(killer), None)) = judged else {
        panic!("the second candidate must still run after the first is proved unreachable");
    };
    assert_eq!(killer, killer_for(&binaries[1], "later_killer"));
    assert_eq!(calls.get(), 1);
    assert_eq!(tally.item_probes.load(Ordering::Relaxed), 1);
}

#[test]
fn recovered_inferred_probes_preserve_case_rank_primary_tier_and_only_successful_pass_evidence() {
    let binaries = binaries(1);
    let missing = Killer {
        target: "missing-target".into(),
        ..killer_for(&binaries[0], "missing")
    };
    let candidates = [
        Candidate::Exact(missing.clone()),
        Candidate::Exact(killer_for(&binaries[0], "alpha")),
        Candidate::Exact(killer_for(&binaries[0], "beta")),
    ];
    let tally = Tally::default();
    let mut state = ProbeState::default();
    begin_selection_trace();
    EXECUTION_TIER.set((SelectionTier::Whole, true));
    let judged = with_binary_runner(
        |_, attempt| {
            assert_eq!(EXECUTION_TIER.get(), (SelectionTier::Item, false));
            let verdict = match attempt.only {
                Only::One("alpha") => Verdict::Passed,
                Only::One("beta") => Verdict::TestEnumerationFailed("retained enumeration error".into()),
                other => panic!("unexpected inferred selection: {other:?}"),
            };
            BinaryRun {
                verdict,
                reach: ReachObservation::Reached,
            }
        },
        || {
            step(
                &workspace(),
                &binaries,
                Some(&missing),
                &candidates,
                Stage::Inferred,
                &mut state,
                &tally,
            )
        },
    );
    let attempts = take_selection_trace();
    EXECUTION_TIER.set((SelectionTier::Whole, false));
    assert_eq!(
        attempts
            .iter()
            .map(|attempt| (attempt.rank, attempt.test.as_deref()))
            .collect::<Vec<_>>(),
        [(1, Some("alpha")), (2, Some("beta"))]
    );
    assert_eq!(state.binary_runs.len(), 1);
    assert_eq!(
        state.passed_tests,
        crate::HashMap::from_iter([(0, crate::HashSet::from_iter(["alpha".into()]))])
    );
    assert_eq!(tally.exact_candidates.load(Ordering::Relaxed), 0);
    let Some(Judgement::Reached(Outcome::Killed, None, Some(note))) = judged else {
        panic!("enumeration failures must retain their score and explanatory note");
    };
    assert_eq!(note, enumeration_note(&binaries[0].path, "retained enumeration error"));

    let tally = Tally::default();
    assert!(
        step(
            &workspace(),
            &binaries,
            Some(&missing),
            &[],
            Stage::Exact,
            &mut ProbeState::default(),
            &tally
        )
        .is_none()
    );
    assert_eq!(tally.exact_candidates.load(Ordering::Relaxed), 1);
}

fn workspace() -> Workspace {
    Workspace::adopt(r"C:\gamma-stage-fixture".into(), r"C:\gamma-stage-fixture\target".into())
}

fn scripted_harness(binaries: Vec<TestBinary>) -> (Workspace, Plan, Vec<TestBinary>) {
    let work = workspace();
    let plan = one_mutant_plan(work.root.clone());
    (work, plan, binaries)
}

fn passed() -> BinaryRun {
    BinaryRun {
        verdict: Verdict::Passed,
        reach: ReachObservation::Reached,
    }
}

fn step(
    work: &Workspace,
    binaries: &[TestBinary],
    hint: Option<&Killer>,
    candidates: &[Candidate],
    phase: Stage,
    state: &mut ProbeState,
    tally: &Tally,
) -> Option<Judgement> {
    judge(
        work,
        7,
        &binaries.iter().collect::<Vec<_>>(),
        hint,
        candidates,
        None,
        None,
        None,
        ranked_sweep(),
        tally,
        phase,
        state,
    )
}

fn binaries(count: usize) -> Vec<TestBinary> {
    (0..count)
        .map(|index| TestBinary {
            target: format!("binary-{index}"),
            ..ranked_binaries()[0].clone()
        })
        .collect()
}

#[test]
fn opportunistic_named_passes_learn_without_extra_launches() {
    let mut binaries = binaries(1);
    binaries[0].baseline = Duration::from_secs(10);
    binaries[0].budget = Some(Duration::from_secs(30));
    let work = workspace();
    let tally = Tally::default();
    let reachable = [&binaries[0]];
    let case = killer_for(&binaries[0], "selected");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&calls);
    let control = tick::ClockControl::new();
    let clock = control.to_simple_clock();
    let mut durations = [2, 1, 3].into_iter();
    with_binary_runner(
        move |_, attempt| {
            assert_eq!(attempt.active, Some(7));
            assert_eq!(attempt.only, Only::One("selected"));
            observed.lock().unwrap().push(attempt.timeout);
            control.advance(Duration::from_secs(durations.next().expect("only three named runs are scripted")));
            passed()
        },
        || {
            let execution = Execution {
                work: &work,
                ordinal: 7,
                reachable: &reachable,
                learning: None,
                negative: None,
                timeout_multiplier: None,
                sweep: ranked_sweep(),
                tally: &tally,
                permit_enumeration_control: false,
                clock: &clock,
            };
            for (kind, minimum) in [(ProbeKind::Exact, 2), (ProbeKind::Item, 1), (ProbeKind::Item, 1)] {
                let Ok(run) = execution.execute(0, Only::One("selected"), Some(kind), 1, &mut 0) else {
                    panic!("the scripted passing run cannot abandon execution");
                };
                assert!(matches!(
                    run,
                    BinaryRun {
                        verdict: Verdict::Passed,
                        reach: ReachObservation::Reached
                    }
                ));
                assert_eq!(tally.case_timings.minimum(&case), Some(Duration::from_secs(minimum)));
            }
            assert_eq!(
                *calls.lock().unwrap(),
                [
                    Some(Duration::from_secs(30)),
                    Some(Duration::from_secs(6)),
                    Some(Duration::from_secs(3))
                ]
            );
        },
    );
    assert_eq!(tally.launches.load(Ordering::Relaxed), 3);
}

#[test]
fn opportunistic_named_timeouts_leave_required_fallback_and_its_budget_unchanged() {
    for (verdict, expected) in [
        (Verdict::Passed, Outcome::Survived),
        (Verdict::Failed(Some("caught".into())), Outcome::Killed),
        (Verdict::TimedOut, Outcome::Timeout),
    ] {
        let mut binaries = binaries(1);
        binaries[0].baseline = Duration::from_secs(10);
        binaries[0].budget = Some(Duration::from_secs(30));
        let tally = Tally::default();
        let case = killer_for(&binaries[0], "selected");
        tally.case_timings.observe(case.clone(), &Verdict::Passed, Duration::from_secs(1));
        let candidates = [Candidate::Exact(case.clone())];
        let mut state = ProbeState::default();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        let mut fallback = Some(verdict);
        with_binary_runner(
            move |_, attempt| {
                observed.lock().unwrap().push(matches!(attempt.only, Only::All));
                let verdict = match attempt.only {
                    Only::One("selected") => {
                        assert_eq!(attempt.timeout, Some(Duration::from_secs(3)));
                        Verdict::TimedOut
                    }
                    Only::All => {
                        assert_eq!(attempt.timeout, Some(Duration::from_secs(30)));
                        fallback.take().expect("the required whole-binary fallback runs once")
                    }
                    other @ Only::One(_) => panic!("unexpected case: {other:?}"),
                };
                BinaryRun {
                    verdict,
                    reach: ReachObservation::Reached,
                }
            },
            || {
                for phase in [Stage::Exact, Stage::Inferred] {
                    assert!(step(&workspace(), &binaries, Some(&case), &candidates, phase, &mut state, &tally).is_none());
                    assert!(state.passed_tests.is_empty());
                    assert!(state.binary_runs.iter().all(Option::is_none));
                }
                let judged = step(
                    &workspace(),
                    &binaries,
                    Some(&case),
                    &candidates,
                    Stage::Fallback,
                    &mut state,
                    &tally,
                );
                assert!(matches!(judged, Some(Judgement::Reached(outcome, _, _)) if outcome == expected));
            },
        );
        assert_eq!(*calls.lock().unwrap(), [false, false, true]);
        assert_eq!(tally.case_timings.minimum(&case), Some(Duration::from_secs(1)));
    }
}

#[test]
fn opportunistic_case_cost_breaks_transfer_ties_without_overriding_killing_evidence() {
    let binary = &binaries(1)[0];
    let slow = killer_for(binary, "slow");
    let fast = killer_for(binary, "fast");
    let timings = CaseTimings::default();
    timings.observe(slow.clone(), &Verdict::Passed, Duration::from_secs(5));
    timings.observe(fast.clone(), &Verdict::Passed, Duration::from_secs(1));
    for item in ["first_file", "second_file"] {
        let learning = FileLearning::new();
        learning.publish(item, &killed_by(slow.clone()));
        learning.publish(item, &killed_by(fast.clone()));
        let selected = learning.select_candidates(item, &timings);
        assert_eq!(&selected[..2], [Candidate::Exact(fast.clone()), Candidate::Exact(slow.clone())]);
        learning.observe(item, &Candidate::Exact(slow.clone()), true, Duration::from_secs(5));
        let selected = learning.select_candidates(item, &timings);
        assert_eq!(&selected[..2], [Candidate::Exact(slow.clone()), Candidate::Exact(fast.clone())]);
    }
}

#[test]
fn cost_aware_whole_binary_order_preserves_exact_hints_and_complete_survivor_fallback() {
    for killed in [false, true] {
        let binaries = binaries(3);
        let learning = FileLearning::new();
        learning.reached("function", &binaries[0], Duration::from_millis(100));
        learning.publish("neighbor", &killed_by(killer_for(&binaries[1], "caught")));
        let hint = killer_for(&binaries[0], "exact");
        let candidates = learning.candidates("function");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        let mut state = ProbeState::default();
        let tally = Tally::default();
        let judged = with_binary_runner(
            move |binary, attempt| {
                observed
                    .lock()
                    .unwrap()
                    .push((binary.target.clone(), matches!(attempt.only, Only::All)));
                if killed && binary.target == "binary-1" && matches!(attempt.only, Only::All) {
                    BinaryRun {
                        verdict: Verdict::Failed(Some("caught".to_owned())),
                        reach: ReachObservation::Reached,
                    }
                } else {
                    passed()
                }
            },
            || {
                for &stage in Stage::sequence() {
                    if let Some(judged) = judge(
                        &workspace(),
                        7,
                        &binaries.iter().collect::<Vec<_>>(),
                        Some(&hint),
                        &candidates,
                        Some((&learning, "function")),
                        None,
                        None,
                        ranked_sweep(),
                        &tally,
                        stage,
                        &mut state,
                    ) {
                        return judged;
                    }
                }
                panic!("fallback must settle the mutant");
            },
        );
        let expected = if killed { Outcome::Killed } else { Outcome::Survived };
        assert!(matches!(judged, Judgement::Reached(outcome, _, _) if outcome == expected));
        let expected_calls = if killed {
            vec![("binary-0".to_owned(), false), ("binary-1".to_owned(), true)]
        } else {
            vec![
                ("binary-0".to_owned(), false),
                ("binary-1".to_owned(), true),
                ("binary-0".to_owned(), true),
                ("binary-2".to_owned(), true),
            ]
        };
        assert_eq!(*calls.lock().unwrap(), expected_calls);
    }
}

fn learning_probe(
    learning: &FileLearning,
    binary: &TestBinary,
    only: Only<'static>,
    verdict: Verdict,
    reach: ReachObservation,
    kind: Option<ProbeKind>,
) {
    let mut scripted = Some(BinaryRun { verdict, reach });
    let mut observed = false;
    let work = workspace();
    let reachable = [binary];
    let tally = Tally::default();
    let clock = tick::ClockControl::new().to_simple_clock();
    with_binary_runner(
        move |_, attempt| {
            assert_eq!(attempt.active, Some(7));
            assert_eq!(attempt.only, only);
            scripted.take().expect("one probe must consume exactly one scripted result")
        },
        || {
            let execution = Execution {
                work: &work,
                ordinal: 7,
                reachable: &reachable,
                learning: Some((learning, "function")),
                negative: None,
                timeout_multiplier: None,
                sweep: ranked_sweep(),
                tally: &tally,
                permit_enumeration_control: false,
                clock: &clock,
            };
            let Ok(result) = execution.execute(0, only, kind, 1, &mut 0) else {
                panic!("the scripted result must not abandon containment")
            };
            assert_eq!(result.reach, reach);
            observed = true;
        },
    );
    assert!(observed);
    assert_eq!(tally.launches.load(Ordering::Relaxed), 1);
}

fn feedback<T>(candidates: &[RankedCandidate<T>]) -> Vec<(u32, u32, u32, u32)> {
    candidates
        .iter()
        .map(|candidate| (candidate.hits, candidate.misses, candidate.canonical_passes, candidate.samples))
        .collect()
}

#[test]
fn whole_binary_feedback_separates_reach_observations_passes_failures_and_timeouts() {
    use ReachObservation::{NotReached, Reached};

    let binary = &binaries(1)[0];
    for (verdict, reach, item, file, canonical) in [
        (Verdict::Passed, Reached, vec![(0, 1, 1, 2)], vec![(0, 0, 1, 1)], 1),
        (Verdict::Passed, NotReached, vec![], vec![], 1),
        (
            Verdict::Failed(Some("caught".into())),
            Reached,
            vec![(1, 0, 0, 2)],
            vec![(0, 0, 0, 1)],
            0,
        ),
        (Verdict::Failed(Some("caught".into())), NotReached, vec![], vec![], 0),
        (Verdict::TimedOut, Reached, vec![(0, 0, 0, 1)], vec![(0, 0, 0, 1)], 0),
        (Verdict::TimedOut, NotReached, vec![], vec![], 0),
    ] {
        let learning = FileLearning::new();
        learning.publish("function", &killed_by(killer_for(binary, "candidate")));
        learning_probe(&learning, binary, Only::All, verdict, reach, Some(ProbeKind::Item));
        let state = learning.locked();
        assert_eq!(feedback(&state.items["function"].reached), item);
        assert_eq!(feedback(&state.reached_file), file);
        assert_eq!(feedback(&state.binaries), [(0, 0, canonical, 0)]);
        assert_eq!(feedback(&state.items["function"].exact), [(0, 0, 0, 0)]);
    }
}

#[test]
fn full_binary_inference_updates_only_the_tier_that_selected_it() {
    let binary = &binaries(1)[0];
    for (kind, item, file, binary_feedback) in [
        (None, (0, 0, 1, 1), (0, 0, 1, 1), (0, 1, 1, 1)),
        (Some(ProbeKind::Item), (0, 1, 1, 2), (0, 0, 1, 1), (0, 0, 1, 0)),
        (Some(ProbeKind::Reach), (0, 0, 1, 1), (0, 1, 1, 2), (0, 0, 1, 0)),
        (Some(ProbeKind::File), (0, 0, 1, 1), (0, 0, 1, 1), (0, 1, 1, 1)),
    ] {
        let learning = FileLearning::new();
        learning.publish("function", &killed_by(killer_for(binary, "candidate")));
        learning_probe(&learning, binary, Only::All, Verdict::Passed, ReachObservation::Reached, kind);
        let state = learning.locked();
        assert_eq!(feedback(&state.items["function"].reached), [item]);
        assert_eq!(feedback(&state.reached_file), [file]);
        assert_eq!(feedback(&state.binaries), [binary_feedback]);
    }
}

#[test]
fn individual_probe_feedback_requires_a_conclusive_result_for_the_selected_test() {
    let binary = &binaries(1)[0];
    for (verdict, expected) in [
        (Verdict::Passed, (0, 1, 0, 1)),
        (Verdict::Failed(Some("candidate".into())), (1, 0, 0, 1)),
        (Verdict::Failed(Some("unrelated".into())), (0, 0, 0, 0)),
        (Verdict::Failed(None), (0, 0, 0, 0)),
        (Verdict::TimedOut, (0, 0, 0, 0)),
        (Verdict::Unjudged("stale named hint".into()), (0, 0, 0, 0)),
    ] {
        let learning = FileLearning::new();
        learning.publish("function", &killed_by(killer_for(binary, "candidate")));
        learning_probe(
            &learning,
            binary,
            Only::One("candidate"),
            verdict,
            ReachObservation::Reached,
            Some(ProbeKind::Item),
        );
        let state = learning.locked();
        assert_eq!(feedback(&state.items["function"].exact), [expected]);
        assert_eq!(feedback(&state.items["function"].reached), []);
        assert_eq!(feedback(&state.reached_file), []);
        assert_eq!(feedback(&state.binaries), [(0, 0, 0, 0)]);
    }
}

#[test]
fn sweep_has_four_draining_phases() {
    assert_eq!(Stage::sequence(), [Stage::Exact, Stage::Inferred, Stage::Binaries, Stage::Fallback]);
}

#[test]
fn staged_later_exact_kill_settles_without_earlier_binaries() {
    let binaries = ranked_binaries();
    let hint = killer_for(&binaries[1], "killer");
    let judged = with_binary_runner(
        |binary, attempt| {
            assert_eq!(binary.target, "later");
            assert_eq!(attempt.only, Only::One("killer"));
            BinaryRun {
                verdict: Verdict::Failed(Some("killer".into())),
                reach: ReachObservation::Reached,
            }
        },
        || {
            step(
                &workspace(),
                &binaries,
                Some(&hint),
                &[],
                Stage::Exact,
                &mut ProbeState::default(),
                &Tally::default(),
            )
        },
    );
    assert!(matches!(judged, Some(Judgement::Reached(Outcome::Killed, Some(found), None)) if found == hint));
}

#[test]
fn staged_libtest_runs_six_ranked_cases_individually_and_skips_passing_duplicates() {
    let binaries = binaries(4);
    let hint = killer_for(&binaries[1], "passed-exact");
    let candidates = [
        (1, "passed-exact"),
        (2, "best"),
        (0, "passed-exact"),
        (3, "third"),
        (2, "another"),
        (0, "tail"),
        (2, "best"),
        (1, "sixth"),
        (3, "after-six"),
        (2, "also-after-six"),
    ]
    .map(|(index, test)| Candidate::Exact(killer_for(&binaries[index], test)));
    let mut calls = Vec::new();
    let mut state = ProbeState::default();
    let tally = Tally::default();
    with_binary_runner(
        move |binary, attempt| {
            calls.push((binary.target.clone(), format!("{:?}", attempt.only)));
            if calls.len() == 7 {
                assert_eq!(
                    calls,
                    [
                        ("binary-1".into(), "One(\"passed-exact\")".into()),
                        ("binary-2".into(), "One(\"best\")".into()),
                        ("binary-0".into(), "One(\"passed-exact\")".into()),
                        ("binary-3".into(), "One(\"third\")".into()),
                        ("binary-2".into(), "One(\"another\")".into()),
                        ("binary-0".into(), "One(\"tail\")".into()),
                        ("binary-1".into(), "One(\"sixth\")".into()),
                    ]
                );
            }
            passed()
        },
        || {
            assert!(step(&workspace(), &binaries, Some(&hint), &[], Stage::Exact, &mut state, &tally).is_none());
            assert!(step(&workspace(), &binaries, None, &candidates, Stage::Inferred, &mut state, &tally).is_none());
        },
    );
    assert_eq!(tally.launches.load(Ordering::Relaxed), 7);
    assert_eq!(tally.inferred_probes.load(Ordering::Relaxed), 6);
    assert_eq!(tally.accounting.lock().unwrap().duplicate_launches_avoided, 1);
}

#[test]
fn staged_case_cap_ignores_unreachable_filtered_duplicate_and_binary_candidates() {
    for nextest in [false, true] {
        let mut work = workspace();
        work.set_test_args(vec!["test-".into()]);
        if nextest {
            work.set_runner(Harness::fake(&[]));
        }
        let binaries = binaries(1);
        let mut unreachable = killer_for(&binaries[0], "unreachable");
        unreachable.package = "not-selected".into();
        let mut candidates = vec![
            Candidate::FileBinary(BinaryIdentity::from_binary(&binaries[0])),
            Candidate::Exact(unreachable),
            Candidate::Exact(killer_for(&binaries[0], "filtered")),
        ];
        for index in 0..9 {
            let candidate = Candidate::Exact(killer_for(&binaries[0], &format!("test-{index}")));
            candidates.push(candidate.clone());
            candidates.push(candidate);
        }
        let tally = Tally::default();
        let mut state = ProbeState::default();
        let mut index = 0;
        with_binary_runner(
            move |_, attempt| {
                assert!(index < 6);
                assert_eq!(attempt.only, Only::One(&format!("test-{index}")));
                index += 1;
                passed()
            },
            || {
                assert!(step(&work, &binaries, None, &candidates, Stage::Inferred, &mut state, &tally).is_none());
            },
        );
        assert_eq!(tally.launches.load(Ordering::Relaxed), 6);
    }
}

#[test]
fn empty_inferred_binary_order_does_not_rank_the_oracle() {
    let binaries = binaries(2);
    let tally = Tally::default();
    let panic = std::panic::catch_unwind(|| {
        let _guard = tally.binary_kills.lock().unwrap();
        panic!("ranking must not be consulted for an empty inferred order");
    })
    .unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"ranking must not be consulted for an empty inferred order")
    );
    let missing = Candidate::FileBinary(BinaryIdentity {
        package: "unreachable".into(),
        target: "missing".into(),
    });
    for candidates in [&[][..], core::slice::from_ref(&missing)] {
        with_binary_runner(
            |_, _| panic!("an empty inferred order must not run a binary"),
            || {
                assert!(
                    step(
                        &workspace(),
                        &binaries,
                        None,
                        candidates,
                        Stage::Binaries,
                        &mut ProbeState::default(),
                        &tally,
                    )
                    .is_none()
                );
            },
        );
    }
}

#[test]
fn staged_six_case_cap_keeps_every_candidate_for_full_binary_inference() {
    let binaries = binaries(9);
    let candidates: Vec<_> = binaries
        .iter()
        .enumerate()
        .map(|(index, binary)| Candidate::Exact(killer_for(binary, &format!("test-{index}"))))
        .collect();
    let tally = Tally::default();
    let mut state = ProbeState::default();
    let mut calls = 0;
    let judged = with_binary_runner(
        move |binary, attempt| {
            if calls < 6 {
                assert_eq!(binary.target, format!("binary-{calls}"));
                assert_eq!(attempt.only, Only::One(&format!("test-{calls}")));
            } else {
                assert_eq!(binary.target, format!("binary-{}", calls - 6));
                assert_eq!(attempt.only, Only::All);
            }
            calls += 1;
            if calls == 15 {
                BinaryRun {
                    verdict: Verdict::Failed(Some("test-8".into())),
                    reach: ReachObservation::Reached,
                }
            } else {
                passed()
            }
        },
        || {
            assert!(step(&workspace(), &binaries, None, &candidates, Stage::Inferred, &mut state, &tally).is_none());
            step(&workspace(), &binaries, None, &candidates, Stage::Binaries, &mut state, &tally)
        },
    );
    assert!(matches!(judged, Some(Judgement::Reached(Outcome::Killed, Some(found), None)) if found.test == "test-8"));
    assert_eq!(tally.launches.load(Ordering::Relaxed), 15);
}

#[test]
fn staged_nextest_runs_six_ranked_individual_cases_without_a_binary_group_limit() {
    let mut work = workspace();
    work.set_runner(Harness::fake(&[]));
    let binaries = binaries(4);
    let candidates = (0..9)
        .map(|index| Candidate::Exact(killer_for(&binaries[index % 4], &format!("test-{index}"))))
        .collect::<Vec<_>>();
    let mut index = 0;
    let expected = [(0, 0), (1, 1), (2, 2), (3, 3), (0, 4), (1, 5)];
    let tally = Tally::default();
    with_binary_runner(
        move |binary, attempt| {
            assert!(index < 6);
            let (target, test) = expected[index];
            assert_eq!(binary.target, format!("binary-{target}"));
            assert_eq!(attempt.only, Only::One(&format!("test-{test}")));
            index += 1;
            passed()
        },
        || {
            assert!(
                step(
                    &work,
                    &binaries,
                    None,
                    &candidates,
                    Stage::Inferred,
                    &mut ProbeState::default(),
                    &tally
                )
                .is_none()
            );
        },
    );
    assert_eq!(tally.launches.load(Ordering::Relaxed), 6);
}

#[test]
fn staged_inconclusive_exact_case_can_be_retried_but_inferred_kills_settle_immediately() {
    let binaries = ranked_binaries();
    let hint = killer_for(&binaries[1], "killer");
    let candidates = [
        Candidate::Exact(hint.clone()),
        Candidate::Exact(killer_for(&binaries[0], "must-not-run")),
    ];
    let mut state = ProbeState::default();
    let tally = Tally::default();
    let mut first = true;
    let judged = with_binary_runner(
        move |binary, attempt| {
            assert_eq!(binary.target, "later");
            let verdict = if first {
                first = false;
                assert_eq!(attempt.only, Only::One("killer"));
                Verdict::TimedOut
            } else {
                assert_eq!(attempt.only, Only::One("killer"));
                Verdict::Failed(Some("killer".into()))
            };
            BinaryRun {
                verdict,
                reach: ReachObservation::Reached,
            }
        },
        || {
            assert!(step(&workspace(), &binaries, Some(&hint), &[], Stage::Exact, &mut state, &tally).is_none());
            step(&workspace(), &binaries, None, &candidates, Stage::Inferred, &mut state, &tally)
        },
    );
    assert!(matches!(judged, Some(Judgement::Reached(Outcome::Killed, Some(found), None)) if found == hint));
    assert_eq!(tally.launches.load(Ordering::Relaxed), 2);
}

#[test]
fn stale_hint_probes_leave_no_pass_or_kill_evidence_but_runner_failures_still_abandon() {
    for phase in [Stage::Exact, Stage::Inferred] {
        for runner_failure in [false, true] {
            let binaries = binaries(1);
            let hint = killer_for(&binaries[0], "deleted");
            let candidates = [Candidate::Exact(hint.clone())];
            let tally = Tally::default();
            let mut state = ProbeState::default();
            let judged = with_binary_runner(
                move |_, attempt| {
                    let verdict = match attempt.only {
                        Only::One("deleted") if runner_failure => Verdict::Unmetered("runner could not start".into()),
                        Only::One("deleted") => Verdict::Unjudged("the named hint matched no tests".into()),
                        Only::All => Verdict::Failed(Some("retained".into())),
                        Only::One(other) => panic!("unexpected stale hint selection: {other:?}"),
                    };
                    BinaryRun {
                        verdict,
                        reach: ReachObservation::NotReached,
                    }
                },
                || {
                    let probe = step(&workspace(), &binaries, Some(&hint), &candidates, phase, &mut state, &tally);
                    assert!(state.passed_tests.is_empty());
                    assert!(state.binary_runs.iter().all(Option::is_none));
                    assert_eq!(tally.exact_hits.load(Ordering::Relaxed), 0);
                    assert_eq!(tally.item_hits.load(Ordering::Relaxed), 0);
                    assert_eq!(tally.launches.load(Ordering::Relaxed), 1);
                    if runner_failure {
                        probe
                    } else {
                        assert!(probe.is_none(), "a stale hint establishes no judgement");
                        step(&workspace(), &binaries, None, &[], Stage::Fallback, &mut state, &tally)
                    }
                },
            );
            if runner_failure {
                assert!(matches!(judged, Some(Judgement::Abandoned(reason)) if reason == "runner could not start"));
                assert_eq!(tally.launches.load(Ordering::Relaxed), 1);
            } else {
                assert!(matches!(judged, Some(Judgement::Reached(Outcome::Killed, Some(found), None)) if found.test == "retained"));
                assert_eq!(tally.launches.load(Ordering::Relaxed), 2);
            }
        }
    }
}

#[test]
fn staged_inferred_binary_phase_has_no_cap_and_fallback_reuses_every_full_outcome() {
    let binaries = binaries(5);
    let candidates = [3, 1, 4, 0, 3].map(|index| Candidate::FileBinary(BinaryIdentity::from_binary(&binaries[index])));
    let expected = ["binary-0", "binary-1", "binary-3", "binary-4", "binary-2"];
    let mut index = 0;
    let mut state = ProbeState::default();
    let tally = Tally::default();
    let judged = with_binary_runner(
        move |binary, attempt| {
            assert_eq!(attempt.only, Only::All);
            assert_eq!(binary.target, expected[index]);
            index += 1;
            passed()
        },
        || {
            assert!(step(&workspace(), &binaries, None, &candidates, Stage::Binaries, &mut state, &tally).is_none());
            assert_eq!(tally.launches.load(Ordering::Relaxed), 4);
            step(&workspace(), &binaries, None, &[], Stage::Fallback, &mut state, &tally)
        },
    );
    assert!(matches!(judged, Some(Judgement::Reached(Outcome::Survived, None, None))));
    assert_eq!(tally.launches.load(Ordering::Relaxed), 5);
    assert_eq!(tally.accounting.lock().unwrap().duplicate_launches_avoided, 4);
}

#[test]
fn staged_later_full_kill_overrides_an_earlier_timeout_without_repeating_the_timed_out_binary() {
    let binaries = ranked_binaries();
    let candidates = [Candidate::FileBinary(BinaryIdentity::from_binary(&binaries[0]))];
    let mut state = ProbeState::default();
    let tally = Tally::default();
    let judged = with_binary_runner(
        |binary, attempt| {
            assert_eq!(attempt.only, Only::All);
            BinaryRun {
                verdict: if binary.target == "earlier" {
                    Verdict::TimedOut
                } else {
                    Verdict::Failed(Some("killer".into()))
                },
                reach: ReachObservation::Reached,
            }
        },
        || {
            assert!(step(&workspace(), &binaries, None, &candidates, Stage::Binaries, &mut state, &tally).is_none());
            step(&workspace(), &binaries, None, &[], Stage::Fallback, &mut state, &tally)
        },
    );
    assert!(matches!(judged, Some(Judgement::Reached(Outcome::Killed, Some(found), None)) if found.target == "later"));
    assert_eq!(tally.launches.load(Ordering::Relaxed), 2);
}

#[test]
fn staged_nonpassing_full_results_do_not_become_survivors_and_do_not_block_later_kills() {
    for fail_later in [false, true] {
        let binaries = ranked_binaries();
        let candidates = binaries
            .iter()
            .map(|b| Candidate::FileBinary(BinaryIdentity::from_binary(b)))
            .collect::<Vec<_>>();
        let mut state = ProbeState::default();
        let tally = Tally::default();
        let judged = with_binary_runner(
            move |binary, _| BinaryRun {
                verdict: if binary.target == "earlier" {
                    Verdict::MemoryLimit { peak: Some(50), limit: 37 }
                } else if fail_later {
                    Verdict::Failed(Some("killer".into()))
                } else {
                    Verdict::Passed
                },
                reach: ReachObservation::Reached,
            },
            || {
                let inferred = step(&workspace(), &binaries, None, &candidates, Stage::Binaries, &mut state, &tally);
                inferred.or_else(|| step(&workspace(), &binaries, None, &[], Stage::Fallback, &mut state, &tally))
            },
        );
        assert!(
            matches!(judged, Some(Judgement::Reached(outcome, _, _)) if outcome == if fail_later { Outcome::Killed } else { Outcome::OutOfMemory })
        );
        assert_eq!(tally.launches.load(Ordering::Relaxed), 2);
    }
}

#[test]
fn fallback_uses_kill_counts_without_changing_nonpassing_outcome_precedence() {
    let binaries = ranked_binaries();
    let tally = Tally::default();
    tally.binary_kills.lock().unwrap().record(99, &binaries[1]);
    let mut calls = Vec::new();
    let judged = with_binary_runner(
        move |binary, attempt| {
            assert_eq!(attempt.only, Only::All);
            calls.push(binary.target.clone());
            if calls.len() == 2 {
                assert_eq!(calls, ["later", "earlier"]);
            }
            BinaryRun {
                verdict: if binary.target == "earlier" {
                    Verdict::MemoryLimit { peak: Some(50), limit: 37 }
                } else {
                    Verdict::TimedOut
                },
                reach: ReachObservation::Reached,
            }
        },
        || {
            step(
                &workspace(),
                &binaries,
                None,
                &[],
                Stage::Fallback,
                &mut ProbeState::default(),
                &tally,
            )
        },
    );
    assert!(matches!(judged, Some(Judgement::Reached(Outcome::OutOfMemory, None, _))));
    assert_eq!(tally.launches.load(Ordering::Relaxed), 2);
}

#[test]
fn only_confirmed_kill_verdicts_train_fallback_order_including_unnamed_kills() {
    let binaries = ranked_binaries();
    let reachable = binaries.iter().collect::<Vec<_>>();
    let hint = killer_for(&binaries[1], "probe");
    for (verdict, killed) in [
        (Verdict::Passed, false),
        (Verdict::TimedOut, false),
        (Verdict::MemoryLimit { peak: Some(50), limit: 37 }, false),
        (Verdict::Flaky(None), false),
        (Verdict::Failed(Some("probe".into())), true),
        (Verdict::Failed(None), true),
        (Verdict::TestEnumerationFailed("enumeration failed".into()), true),
    ] {
        let tally = Tally::default();
        let mut verdict = Some(verdict);
        with_binary_runner(
            move |_, _| BinaryRun {
                verdict: verdict.take().expect("the exact-hint stage launches only its one selected case"),
                reach: ReachObservation::Reached,
            },
            || {
                step(
                    &workspace(),
                    &binaries,
                    Some(&hint),
                    &[],
                    Stage::Exact,
                    &mut ProbeState::default(),
                    &tally,
                )
            },
        );
        let order = tally.binary_kills.lock().unwrap().order(8, &reachable, None);
        assert_eq!(order, if killed { [1, 0] } else { [0, 1] });
    }
}

#[test]
fn staged_unnamed_individual_failure_identifies_the_selected_case() {
    let binaries = ranked_binaries();
    let candidates = ["one", "two"].map(|test| Candidate::Exact(killer_for(&binaries[1], test)));
    let judged = with_binary_runner(
        |_, attempt| {
            assert_eq!(attempt.only, Only::One("one"));
            BinaryRun {
                verdict: Verdict::Failed(None),
                reach: ReachObservation::Reached,
            }
        },
        || {
            step(
                &workspace(),
                &binaries,
                None,
                &candidates,
                Stage::Inferred,
                &mut ProbeState::default(),
                &Tally::default(),
            )
        },
    );
    assert!(matches!(judged, Some(Judgement::Reached(Outcome::Killed, Some(found), None)) if found == killer_for(&binaries[1], "one")));
}

#[test]
fn staged_containment_failure_aborts_in_every_phase() {
    for &stage in Stage::sequence() {
        let binaries = ranked_binaries();
        let hint = killer_for(&binaries[1], "killer");
        let candidates = [Candidate::Exact(hint.clone())];
        let tally = Tally::default();
        let judged = with_binary_runner(
            |_, _| BinaryRun {
                verdict: Verdict::Unmetered("containment lost".into()),
                reach: ReachObservation::Unknown,
            },
            || {
                step(
                    &workspace(),
                    &binaries,
                    Some(&hint),
                    &candidates,
                    stage,
                    &mut ProbeState::default(),
                    &tally,
                )
            },
        );
        assert!(matches!(judged, Some(Judgement::Abandoned(reason)) if reason == "containment lost"));
        assert_eq!(tally.launches.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn staged_candidate_ranking_keeps_all_candidates_without_legacy_admission_filters() {
    let learning = FileLearning::new();
    let binaries = binaries(10);
    for (index, binary) in binaries.iter().enumerate() {
        learning.publish("function", &killed_by(killer_for(binary, &format!("test-{index}"))));
    }
    {
        let mut state = learning.locked();
        let candidates = &mut state.items.get_mut("function").unwrap().exact;
        candidates[0].misses = 10;
        candidates[1].hits = 5;
    }
    let candidates = learning.candidates("function");
    let named = candidates
        .iter()
        .filter_map(|candidate| match candidate {
            Candidate::Exact(killer) => Some(killer),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(named.len(), 10);
    assert_eq!(named[0].test, "test-1");
    assert_eq!(named[9].test, "test-0");
    let tally = Tally::default();
    tally.item_probes.store(8, Ordering::Relaxed);
    let mut index = 1;
    with_binary_runner(
        move |binary, attempt| {
            assert_eq!(binary.target, format!("binary-{index}"));
            assert_eq!(attempt.only, Only::One(&format!("test-{index}")));
            index += 1;
            passed()
        },
        || {
            assert!(
                step(
                    &workspace(),
                    &binaries,
                    None,
                    &candidates,
                    Stage::Inferred,
                    &mut ProbeState::default(),
                    &tally
                )
                .is_none()
            );
        },
    );
    assert_eq!(tally.launches.load(Ordering::Relaxed), 6);
}

#[test]
fn inferred_shortlist_preserves_local_misses_and_cost_despite_historical_popularity() {
    for misses in [0, 8] {
        let (work, plan, binaries) = scripted_harness(binaries(1));
        let learning = FileLearning::new();
        for name in ["popular", "local-0", "local-1", "local-2", "local-3", "local-4", "local-5"] {
            learning.publish("function", &killed_by(killer_for(&binaries[0], name)));
        }
        {
            let mut state = learning.locked();
            for candidate in &mut state.items.get_mut("function").unwrap().exact {
                candidate.samples = 1;
                candidate.hits = 1;
                candidate.measured = Duration::from_millis(10);
                if candidate.identity.test == "popular" {
                    candidate.misses = misses;
                    candidate.hits = if misses == 0 { 1 } else { 1000 };
                    candidate.measured = if misses == 0 { Duration::from_secs(1) } else { Duration::ZERO };
                }
            }
        }
        let mut killers = Killers::default();
        for ordinal in 100..110 {
            killers.record(format!("history-{ordinal}").into(), killer_for(&binaries[0], "popular"));
        }
        let tally = tally_for_sweep(&plan, &killers, None, BTreeSet::new());
        let mut state = ProbeState::default();
        let mut calls = 0;
        let judged = with_binary_runner(
            move |_, attempt| {
                if calls < 6 {
                    assert_eq!(attempt.only, Only::One(&format!("local-{calls}")));
                    calls += 1;
                    passed()
                } else {
                    assert_eq!(calls, 6);
                    assert_eq!(attempt.only, Only::All);
                    calls += 1;
                    BinaryRun {
                        verdict: Verdict::Failed(Some("local-0".into())),
                        reach: ReachObservation::Reached,
                    }
                }
            },
            || {
                assert!(
                    judge_learning_step(
                        &work,
                        7,
                        &binaries.iter().collect::<Vec<_>>(),
                        None,
                        &[],
                        &learning,
                        "function",
                        &SiteIdentity::from_mutant(&plan.mutants[0]),
                        &NegativeLearning::default(),
                        true,
                        None,
                        ranked_sweep(),
                        &tally,
                        Stage::Inferred,
                        &mut state,
                        false,
                    )
                    .is_none()
                );
                step(
                    &work,
                    &binaries,
                    None,
                    &learning.candidates("function"),
                    Stage::Binaries,
                    &mut state,
                    &tally,
                )
            },
        );
        assert!(matches!(judged, Some(Judgement::Reached(Outcome::Killed, Some(killer), None)) if killer.test == "local-0"));
        assert_eq!(tally.launches.load(Ordering::Relaxed), 7);
    }
}

#[test]
fn inferred_cases_preserve_local_order_before_promoted_candidates_and_the_six_case_cap() {
    let binaries = binaries(1);
    let learning = FileLearning::new();
    for name in ["zero-c", "zero-b", "zero-a", "fresh", "tie-b", "tie-a", "z-high"] {
        learning.publish("function", &killed_by(killer_for(&binaries[0], name)));
    }
    learning.publish("unrelated-function", &killed_by(killer_for(&binaries[0], "not-eligible")));
    {
        let mut state = learning.locked();
        for candidate in &mut state.items.get_mut("function").unwrap().exact {
            candidate.seeds = u32::MAX;
            if candidate.identity.test == "z-high" {
                candidate.misses = u32::MAX;
                candidate.measured = Duration::from_secs(1000);
                candidate.samples = 1;
            } else if candidate.identity.test == "zero-c" {
                candidate.hits = u32::MAX;
                candidate.measured = Duration::ZERO;
                candidate.samples = 1;
            }
        }
    }
    let tally = Tally::default();
    let promoted = ["z-promoted", "z-high"].map(|name| Candidate::Exact(killer_for(&binaries[0], name)));
    let mut calls = Vec::new();
    with_binary_runner(
        move |_, attempt| {
            let Only::One(name) = attempt.only else {
                panic!("named inference must run individual cases")
            };
            calls.push(name.to_owned());
            if calls.len() == 6 {
                assert_eq!(calls, ["zero-c", "zero-b", "zero-a", "fresh", "tie-b", "tie-a"]);
            }
            passed()
        },
        || {
            assert!(
                judge_learning_step(
                    &workspace(),
                    7,
                    &binaries.iter().collect::<Vec<_>>(),
                    None,
                    &promoted,
                    &learning,
                    "function",
                    &SiteIdentity::from_mutant(&crate::fixtures::mutant()),
                    &NegativeLearning::default(),
                    true,
                    None,
                    ranked_sweep(),
                    &tally,
                    Stage::Inferred,
                    &mut ProbeState::default(),
                    false,
                )
                .is_none()
            );
        },
    );
    assert_eq!(tally.launches.load(Ordering::Relaxed), 6);
}

#[test]
fn every_stage_preserves_final_named_killer_attribution() {
    let binaries = ranked_binaries();
    let hint = killer_for(&binaries[1], "probe");
    for &stage in Stage::sequence() {
        for (verdict, named) in [
            (Verdict::Passed, None),
            (Verdict::TimedOut, None),
            (Verdict::MemoryLimit { peak: Some(50), limit: 37 }, None),
            (Verdict::Flaky(Some("probe".into())), None),
            (Verdict::Unmetered("containment lost".into()), None),
            (Verdict::Failed(Some("probe".into())), Some("probe")),
            (Verdict::Failed(Some("actual".into())), Some("actual")),
            (
                Verdict::Failed(None),
                matches!(stage, Stage::Exact | Stage::Inferred).then_some("probe"),
            ),
            (Verdict::TestEnumerationFailed("enumeration failed".into()), None),
        ] {
            let tally = Tally::default();
            let mut verdict = Some(verdict);
            let candidates = [Candidate::Exact(hint.clone())];
            let judged = with_binary_runner(
                move |binary, _| {
                    if binary.target == "earlier" {
                        return passed();
                    }
                    BinaryRun {
                        verdict: verdict.take().expect("each stage launches the selected binary once"),
                        reach: ReachObservation::Reached,
                    }
                },
                || {
                    step(
                        &workspace(),
                        &binaries,
                        Some(&hint),
                        &candidates,
                        stage,
                        &mut ProbeState::default(),
                        &tally,
                    )
                },
            );
            let attributed = match judged {
                Some(Judgement::Reached(outcome, Some(killer), _)) => {
                    assert!(
                        matches!(outcome, Outcome::Killed),
                        "only killed outcomes can name a killer in {stage:?}"
                    );
                    assert_eq!(killer.target, hint.target);
                    Some(killer.test)
                }
                _ => None,
            };
            assert_eq!(
                attributed.as_deref(),
                named,
                "only a final named attribution should identify a killer in {stage:?}"
            );
        }
    }
}

#[test]
fn inferred_named_order_does_not_reorder_inferred_whole_binaries() {
    let binaries = ranked_binaries();
    let candidates = [
        Candidate::ItemBinary(BinaryIdentity::from_binary(&binaries[0])),
        Candidate::Exact(killer_for(&binaries[1], "successful")),
        Candidate::Exact(killer_for(&binaries[0], "first")),
    ];
    let tally = Tally::default();
    let mut calls = Vec::new();
    let mut state = ProbeState::default();
    with_binary_runner(
        move |binary, attempt| {
            calls.push((binary.target.clone(), format!("{:?}", attempt.only)));
            if calls.len() == 4 {
                assert_eq!(
                    calls,
                    [
                        ("later".into(), "One(\"successful\")".into()),
                        ("earlier".into(), "One(\"first\")".into()),
                        ("earlier".into(), "All".into()),
                        ("later".into(), "All".into()),
                    ]
                );
            }
            passed()
        },
        || {
            assert!(step(&workspace(), &binaries, None, &candidates, Stage::Inferred, &mut state, &tally).is_none());
            assert!(step(&workspace(), &binaries, None, &candidates, Stage::Binaries, &mut state, &tally).is_none());
        },
    );
    assert_eq!(tally.launches.load(Ordering::Relaxed), 4);
}

#[test]
fn restored_named_kills_preserve_local_candidate_order_before_the_next_inferred_selection() {
    let (work, mut plan, binaries) = scripted_harness(ranked_binaries().to_vec());
    plan.mutants = (1..=2)
        .map(|ordinal| Mutant {
            ordinal,
            id: format!("restored-{ordinal}").into(),
            item_path: "shared".into(),
            ..plan.mutants[0].clone()
        })
        .collect();
    let successful = killer_for(&binaries[1], "z-successful");
    let learning = FileLearning::new();
    learning.publish("shared", &killed_by(killer_for(&binaries[0], "a-uncredited")));
    learning.publish("shared", &killed_by(successful.clone()));
    let mut generalized = GeneralizedHints::empty_supported();
    learning.persist(&plan.mutants[0].file, &mut generalized);
    let mut killers = Killers::default();
    killers.replace_generalized(generalized);
    let reach = Reachability::build(&plan, &binaries, &NARROW);
    let mut events = Recorder::default();
    let calls = Arc::new(AtomicUsize::new(0));
    with_shared_runner(
        Arc::new({
            let calls = Arc::clone(&calls);
            move |binary, attempt| {
                assert_eq!(attempt.active, Some(2));
                let index = calls.fetch_add(1, Ordering::Relaxed);
                if index == 0 {
                    assert_eq!(binary.target, "earlier");
                    assert_eq!(attempt.only, Only::One("a-uncredited"));
                    return passed();
                }
                assert_eq!(index, 1);
                assert_eq!(binary.target, "later");
                assert_eq!(attempt.only, Only::One("z-successful"));
                BinaryRun {
                    verdict: Verdict::Failed(Some("z-successful".into())),
                    reach: ReachObservation::Reached,
                }
            }
        }),
        || {
            test_all_with_accounting_hooks(
                &work,
                &mut plan,
                &reach,
                ranked_sweep(),
                true,
                &mut killers,
                &mut events,
                (
                    |_, _, _| Ok(()),
                    |ordinal| (ordinal == 1).then(|| killed_by(successful.clone())),
                    || {},
                ),
            )
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert!(plan.mutants.iter().all(|mutant| mutant.outcome == Outcome::Killed));
    assert_eq!(killers.hint(&plan.mutants[1].id), Some(&successful));
}

#[derive(Default)]
struct Recorder {
    starts: usize,
    completed: usize,
    active: usize,
    phases: Vec<String>,
}

impl Events for Recorder {
    fn phase(&mut self, verb: &str, detail: &str) {
        assert_eq!(verb, "Testing");
        self.phases.push(detail.to_owned());
    }
    fn mutant_started(&mut self) {
        self.starts += 1;
        self.mutant_activity(true);
    }
    fn mutant(&mut self, _: &Mutant) {
        self.completed += 1;
        self.mutant_activity(false);
    }
    fn mutant_activity(&mut self, active: bool) {
        self.active = if active { self.active + 1 } else { self.active - 1 };
    }
}

#[test]
fn staged_campaign_publishes_phase_one_kills_before_inference_and_never_revisits_killed_mutants() {
    let (work, mut plan, binaries) = scripted_harness(ranked_binaries().to_vec());
    plan.mutants = (1..=4)
        .map(|ordinal| Mutant {
            ordinal,
            id: format!("phase-{ordinal}").into(),
            item_path: if ordinal == 1 || ordinal == 3 {
                "shared".into()
            } else {
                format!("function-{ordinal}").into()
            },
            ..plan.mutants[0].clone()
        })
        .collect();
    let mut killers = Killers::default();
    killers.record(plan.mutants[0].id.clone(), killer_for(&binaries[1], "killer"));
    killers.record(plan.mutants[1].id.clone(), killer_for(&binaries[0], "passes"));
    let reach = Reachability::build(&plan, &binaries, &NARROW);
    // This observes runner order, not a scheduler gate or a publication flag for other data.
    // SeqCst gives callback increments and later-phase assertions one global observation order.
    let exact_done = Arc::new(AtomicUsize::new(0));
    let mut events = Recorder::default();
    with_shared_runner(
        Arc::new({
            let exact_done = Arc::clone(&exact_done);
            move |binary, attempt| {
                match (attempt.active.unwrap(), attempt.only) {
                    (1, Only::One("killer")) => {
                        assert_eq!(binary.target, "later");
                        exact_done.fetch_add(1, Ordering::SeqCst);
                        return BinaryRun {
                            verdict: Verdict::Failed(Some("killer".into())),
                            reach: ReachObservation::Reached,
                        };
                    }
                    (2, Only::One("passes")) => {
                        exact_done.fetch_add(1, Ordering::SeqCst);
                    }
                    (3, Only::One("killer")) => {
                        assert_eq!(exact_done.load(Ordering::SeqCst), 2, "phase one must drain before inferred cases");
                        return BinaryRun {
                            verdict: Verdict::Failed(Some("killer".into())),
                            reach: ReachObservation::Reached,
                        };
                    }
                    (2 | 4, Only::All) => {
                        assert_eq!(exact_done.load(Ordering::SeqCst), 2, "exact hints must drain before full binaries");
                    }
                    unexpected => panic!("unexpected probe: {unexpected:?}"),
                }
                passed()
            }
        }),
        || {
            test_all(
                &work,
                &mut plan,
                &reach,
                Sweep { jobs: 2, ..ranked_sweep() },
                true,
                &mut killers,
                &mut events,
            )
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        plan.mutants.iter().map(|m| m.outcome).collect::<Vec<_>>(),
        [Outcome::Killed, Outcome::Survived, Outcome::Killed, Outcome::Survived]
    );
    assert_eq!((events.starts, events.completed, events.active), (4, 4, 0));
    assert!(events.phases.is_empty(), "internal testing stages must not emit phase messages");
    assert_eq!(killers.hint(&plan.mutants[2].id).unwrap().test, "killer");
}

#[test]
fn full_binary_discovery_teaches_queued_siblings_before_another_function_is_explored() {
    let (work, mut plan, binaries) = scripted_harness(ranked_binaries().to_vec());
    plan.mutants = (1..=4)
        .map(|ordinal| Mutant {
            ordinal,
            id: format!("learning-{ordinal}").into(),
            item_path: if ordinal < 4 { "shared".into() } else { "unexplored".into() },
            file: Utf8PathBuf::from(if ordinal < 4 { "src/a.rs" } else { "src/other.rs" }).into(),
            ..plan.mutants[0].clone()
        })
        .collect();
    let reach = Reachability::build(&plan, &binaries, &NARROW);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut killers = Killers::default();
    let mut events = Recorder::default();
    with_shared_runner(
        Arc::new({
            let calls = Arc::clone(&calls);
            move |binary, attempt| {
                let ordinal = attempt.active.unwrap();
                calls
                    .lock()
                    .unwrap()
                    .push((ordinal, binary.target.clone(), format!("{:?}", attempt.only)));
                match (ordinal, binary.target.as_str(), attempt.only) {
                    (1, "earlier", Only::All) | (4, _, Only::All) => passed(),
                    (1, "later", Only::All) | (2 | 3, "later", Only::One("discovered")) => BinaryRun {
                        verdict: Verdict::Failed(Some("discovered".into())),
                        reach: ReachObservation::Reached,
                    },
                    unexpected => panic!("unexpected selection: {unexpected:?}"),
                }
            }
        }),
        || {
            test_all(
                &work,
                &mut plan,
                &reach,
                Sweep { jobs: 1, ..ranked_sweep() },
                true,
                &mut killers,
                &mut events,
            )
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [
            (1, "earlier".into(), "All".into()),
            (1, "later".into(), "All".into()),
            (2, "later".into(), "One(\"discovered\")".into()),
            (3, "later".into(), "One(\"discovered\")".into()),
            (4, "later".into(), "All".into()),
            (4, "earlier".into(), "All".into()),
        ]
    );
    assert_eq!(
        plan.mutants.iter().map(|mutant| mutant.outcome).collect::<Vec<_>>(),
        [Outcome::Killed, Outcome::Killed, Outcome::Killed, Outcome::Survived]
    );
    for mutant in &plan.mutants[..3] {
        assert_eq!(killers.hint(&mutant.id).unwrap().test, "discovered");
    }
    assert_eq!((events.starts, events.completed, events.active), (4, 4, 0));
}

#[test]
fn end_to_end_work_reuses_exact_passes_after_the_global_hint_pass() {
    let (work, mut plan, binaries) = scripted_harness(ranked_binaries().to_vec());
    plan.mutants = (1..=3)
        .map(|ordinal| Mutant {
            ordinal,
            id: format!("exact-first-{ordinal}").into(),
            ..plan.mutants[0].clone()
        })
        .collect();
    let mut killers = Killers::default();
    for mutant in &plan.mutants[..2] {
        killers.record(mutant.id.clone(), killer_for(&binaries[1], "hinted"));
    }
    let reach = Reachability::build(&plan, &binaries, &NARROW);
    let calls = Arc::new(Mutex::new(Vec::new()));
    with_shared_runner(
        Arc::new({
            let calls = Arc::clone(&calls);
            move |binary, attempt| {
                let ordinal = attempt.active.unwrap();
                calls
                    .lock()
                    .unwrap()
                    .push((ordinal, binary.target.clone(), format!("{:?}", attempt.only)));
                match (ordinal, attempt.only) {
                    (2 | 3, Only::One("hinted")) => BinaryRun {
                        verdict: Verdict::Failed(Some("hinted".into())),
                        reach: ReachObservation::Reached,
                    },
                    (1, _) => passed(),
                    unexpected => panic!("unexpected selection: {unexpected:?}"),
                }
            }
        }),
        || {
            test_all(
                &work,
                &mut plan,
                &reach,
                Sweep { jobs: 1, ..ranked_sweep() },
                true,
                &mut killers,
                &mut Recorder::default(),
            )
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [
            (1, "later".into(), "One(\"hinted\")".into()),
            (2, "later".into(), "One(\"hinted\")".into()),
            (3, "later".into(), "One(\"hinted\")".into()),
            (1, "later".into(), "All".into()),
            (1, "earlier".into(), "All".into()),
        ]
    );
    assert_eq!(
        plan.mutants.iter().map(|mutant| mutant.outcome).collect::<Vec<_>>(),
        [Outcome::Survived, Outcome::Killed, Outcome::Killed]
    );
}

#[test]
fn staged_same_item_admission_and_probe_ownership_allow_independent_progress() {
    let binaries = Arc::new(ranked_binaries());
    let scheduler = Arc::new(Scheduler::new(
        (0..2)
            .map(|index| ScheduledWork {
                file: 0,
                item: "shared".into(),
                package: "subject".into(),
                cost: Duration::from_millis(1),
                sibling_benefit: 1,
                hinted: false,
                transfer: false,
                stable_order: index,
                resources: Vec::new(),
            })
            .collect(),
        1,
    ));
    let first = scheduler.reserve_next(&mut scheduler.state.lock().unwrap()).unwrap();
    assert_eq!(first, 0);
    let states = Arc::new([Mutex::new(PendingState::default()), Mutex::new(PendingState::default())]);
    let active = Arc::new(Mutex::new(crate::HashSet::default()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tally = Arc::new(Tally::default());
    with_shared_runner(
        Arc::new({
            let scheduler = Arc::clone(&scheduler);
            let states = Arc::clone(&states);
            let binaries = Arc::clone(&binaries);
            let active = Arc::clone(&active);
            let calls = Arc::clone(&calls);
            let tally = Arc::clone(&tally);
            move |binary, attempt| {
                let ordinal = attempt.active.unwrap();
                let index = usize::try_from(ordinal - 1).unwrap();
                assert!(matches!(states[index].try_lock(), Err(std::sync::TryLockError::WouldBlock)));
                assert!(active.lock().unwrap().insert(ordinal), "a mutant cannot overlap its own probes");
                calls.lock().unwrap().push((ordinal, binary.target.clone()));
                if ordinal == 1 && binary.target == "earlier" {
                    let second = {
                        let mut state = scheduler.state.lock().unwrap();
                        let second = scheduler.reserve_next(&mut state).expect("same-item work remains admissible");
                        assert_eq!(second, 1);
                        assert_eq!(state.active_items.get(&(0, Arc::from("shared"))), Some(&2));
                        assert_eq!(scheduler.reserve_next(&mut state), None);
                        second
                    };
                    let judged = judge(
                        &workspace(),
                        2,
                        &binaries.iter().collect::<Vec<_>>(),
                        None,
                        &[],
                        None,
                        None,
                        None,
                        ranked_sweep(),
                        &tally,
                        Stage::Fallback,
                        &mut lock_pending(states.as_slice(), second).probes,
                    );
                    assert!(matches!(judged, Some(Judgement::Reached(Outcome::Survived, None, None))));
                    assert_eq!(*active.lock().unwrap(), crate::HashSet::from_iter([1]));
                    scheduler.release(second, false);
                }
                assert!(active.lock().unwrap().remove(&ordinal));
                passed()
            }
        }),
        || {
            let judged = judge(
                &workspace(),
                1,
                &binaries.iter().collect::<Vec<_>>(),
                None,
                &[],
                None,
                None,
                None,
                ranked_sweep(),
                &tally,
                Stage::Fallback,
                &mut lock_pending(states.as_slice(), first).probes,
            );
            assert!(matches!(judged, Some(Judgement::Reached(Outcome::Survived, None, None))));
        },
    );
    scheduler.release(first, false);
    assert_eq!(
        *calls.lock().unwrap(),
        [
            (1, "earlier".into()),
            (2, "earlier".into()),
            (2, "later".into()),
            (1, "later".into()),
        ]
    );
    assert!(active.lock().unwrap().is_empty());
    assert_eq!(tally.launches.load(Ordering::Relaxed), 4);
    assert_eq!(scheduler.state.lock().unwrap().active_files, [0]);
}

#[test]
fn staged_fallback_uses_linkage_and_never_discards_unknown_links_as_proven_absent() {
    let mut binaries = binaries(3);
    binaries[0].linked_sources = Some(crate::HashSet::from_iter([Utf8PathBuf::from("src/a.rs")]));
    binaries[1].linked_sources = Some(crate::HashSet::from_iter([Utf8PathBuf::from("src/other.rs")]));
    binaries[2].linked_sources = None;
    let (work, mut plan, binaries) = scripted_harness(binaries);
    let reach = Reachability::build(&plan, &binaries, &NARROW);
    let spent = with_shared_runner(
        Arc::new(|binary, _| {
            assert_ne!(binary.target, "binary-1", "compiler-proven unlinked binaries must not run");
            passed()
        }),
        || {
            test_all(
                &work,
                &mut plan,
                &reach,
                ranked_sweep(),
                true,
                &mut Killers::default(),
                &mut Recorder::default(),
            )
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.mutants[0].outcome, Outcome::Survived);
    assert_eq!(spent.accounting.unwrap().fallback.launches, 2);
}

#[test]
fn sweep_fallback_processes_all_17_mutants_without_hints_or_memory_reservations() {
    let mut binaries = binaries(1);
    binaries[0].memory = Some(1_000);
    let (work, mut plan, binaries) = scripted_harness(binaries);
    plan.mutants = (1..=17)
        .map(|ordinal| Mutant {
            ordinal,
            id: format!("parallel-fallback-{ordinal}").into(),
            ..plan.mutants[0].clone()
        })
        .collect();
    let reach = Reachability::build(&plan, &binaries, &NARROW);
    let mut events = Recorder::default();
    let spent = with_shared_runner(
        Arc::new(|_, attempt| {
            assert_eq!(attempt.only, Only::All);
            assert_eq!(attempt.request.limit, Some(1_000));
            BinaryRun {
                verdict: Verdict::Failed(Some("killer".into())),
                reach: ReachObservation::Reached,
            }
        }),
        || {
            test_all(
                &work,
                &mut plan,
                &reach,
                Sweep {
                    jobs: 17,
                    ..ranked_sweep()
                },
                false,
                &mut Killers::default(),
                &mut events,
            )
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!((events.starts, events.completed, events.active), (17, 17, 0));
    assert!(plan.mutants.iter().all(|mutant| mutant.outcome == Outcome::Killed));
    assert_eq!(spent.accounting.unwrap().fallback.launches, 17);
}

#[test]
fn all_phases_run_for_17_admitted_mutants_without_aggregate_memory_reservations() {
    let mut binaries = binaries(1);
    binaries[0].memory = Some(1_000);
    let binary = &binaries[0];
    let reachable = [binary];
    let hint = killer_for(binary, "killer");
    let candidates = [Candidate::Exact(hint.clone())];
    for &phase in Stage::sequence() {
        let tally = Tally::default();
        let scheduler = Arc::new(Scheduler::new(
            (0..17)
                .map(|index| ScheduledWork {
                    file: 0,
                    item: "subject::f".into(),
                    package: "subject".into(),
                    cost: Duration::from_millis(1),
                    sibling_benefit: 16,
                    hinted: false,
                    transfer: false,
                    stable_order: index,
                    resources: Vec::new(),
                })
                .collect(),
            1,
        ));
        let mut admitted = Vec::new();
        launch_workers(17, || {
            let next = scheduler.reserve_next(&mut scheduler.state.lock().unwrap());
            admitted.push(next.expect("all configured mutants must be admitted without waiting"));
            Ok(())
        })
        .expect("all scripted worker launches succeed");
        assert_eq!(admitted, (0..17).collect::<Vec<_>>());
        let runner = Arc::new({
            let scheduler = Arc::clone(&scheduler);
            move |_: &TestBinary, attempt: Attempt<'_>| {
                assert_eq!(
                    attempt.only,
                    match phase {
                        Stage::Exact | Stage::Inferred => Only::One("killer"),
                        Stage::Binaries | Stage::Fallback => Only::All,
                    }
                );
                assert_eq!(attempt.request.limit, Some(1_000));
                let state = scheduler.state.lock().unwrap();
                assert_eq!(state.remaining_count, 0);
                assert_eq!(state.active_files, [17]);
                assert_eq!(state.active_items.get(&(0, Arc::from("subject::f"))), Some(&17));
                assert!(state.active_resources.is_empty());
                BinaryRun {
                    verdict: Verdict::Failed(Some("killer".into())),
                    reach: ReachObservation::Reached,
                }
            }
        });
        with_shared_runner(runner, || {
            for &index in &admitted {
                let judged = judge(
                    &workspace(),
                    u32::try_from(index + 1).unwrap(),
                    &reachable,
                    Some(&hint),
                    &candidates,
                    None,
                    None,
                    None,
                    ranked_sweep(),
                    &tally,
                    phase,
                    &mut ProbeState::default(),
                );
                assert!(matches!(judged, Some(Judgement::Reached(Outcome::Killed, _, _))));
            }
        });
        assert_eq!(tally.launches.load(Ordering::Relaxed), 17);
        for index in admitted {
            scheduler.release(index, false);
        }
        let state = scheduler.state.lock().unwrap();
        assert_eq!(state.active_files, [0]);
        assert!(state.active_items.is_empty());
        assert!(state.active_resources.is_empty());
    }
}

#[test]
fn staged_no_coverage_requires_no_binary() {
    let judged = step(
        &workspace(),
        &[],
        None,
        &[],
        Stage::Fallback,
        &mut ProbeState::default(),
        &Tally::default(),
    );
    assert!(matches!(judged, Some(Judgement::Reached(Outcome::NoCoverage, None, None))));
}

#[test]
fn stop_on_timeout_ends_probing_after_first_confirmed_timeout() {
    let binaries = binaries(2);
    let reachable = [&binaries[0], &binaries[1]];
    let hint = killer_for(&binaries[0], "exact_test");
    let candidates = [
        Candidate::Exact(killer_for(&binaries[0], "first_inferred")),
        Candidate::Exact(killer_for(&binaries[1], "second_inferred")),
    ];

    for stop_on_timeout in [true, false] {
        let sweep = Sweep {
            stop_on_timeout,
            ..ranked_sweep()
        };
        for (phase, exact_hint, when_on, when_off) in [
            (Stage::Exact, Some(&hint), 1, 1),
            (Stage::Inferred, None, 1, 2),
            (Stage::Binaries, None, 1, 2),
            (Stage::Fallback, None, 1, 2),
        ] {
            let calls = std::rc::Rc::new(std::cell::Cell::new(0_usize));
            let judged = with_binary_runner(
                {
                    let calls = std::rc::Rc::clone(&calls);
                    move |_, _| {
                        calls.set(calls.get() + 1);
                        BinaryRun {
                            verdict: Verdict::TimedOut,
                            reach: ReachObservation::Reached,
                        }
                    }
                },
                || {
                    judge(
                        &workspace(),
                        1,
                        &reachable,
                        exact_hint,
                        &candidates,
                        None,
                        None,
                        None,
                        sweep,
                        &Tally::default(),
                        phase,
                        &mut ProbeState::default(),
                    )
                },
            );
            assert_eq!(calls.get(), if stop_on_timeout { when_on } else { when_off });
            let expected_timeout = stop_on_timeout || phase == Stage::Fallback;
            assert_eq!(
                matches!(judged, Some(Judgement::Reached(Outcome::Timeout, None, None))),
                expected_timeout
            );
        }
    }
}

#[test]
fn stop_on_timeout_ends_probing_on_stalled_verdict() {
    let binaries = binaries(2);
    let reachable = [&binaries[0], &binaries[1]];
    let hint = killer_for(&binaries[0], "exact_test");
    let candidates = [
        Candidate::Exact(killer_for(&binaries[0], "first_inferred")),
        Candidate::Exact(killer_for(&binaries[1], "second_inferred")),
    ];
    let sweep = Sweep {
        stop_on_timeout: true,
        ..ranked_sweep()
    };

    for (phase, exact_hint) in [(Stage::Exact, Some(&hint)), (Stage::Binaries, None)] {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0_usize));
        let judged = with_binary_runner(
            {
                let calls = std::rc::Rc::clone(&calls);
                move |_, _| {
                    calls.set(calls.get() + 1);
                    BinaryRun {
                        verdict: Verdict::Stalled(Some("hung_test".to_owned())),
                        reach: ReachObservation::Reached,
                    }
                }
            },
            || {
                judge(
                    &workspace(),
                    1,
                    &reachable,
                    exact_hint,
                    &candidates,
                    None,
                    None,
                    None,
                    sweep,
                    &Tally::default(),
                    phase,
                    &mut ProbeState::default(),
                )
            },
        );
        assert_eq!(calls.get(), 1);
        assert!(matches!(judged, Some(Judgement::Reached(Outcome::Timeout, None, Some(_)))));
    }
}

#[test]
fn max_confirmations_budget_accumulates_across_execute_calls() {
    let mut binaries = binaries(2);
    for binary in &mut binaries {
        binary.budget = Some(std::time::Duration::from_secs(5));
    }
    let reachable = [&binaries[0], &binaries[1]];
    let candidates = [
        Candidate::Exact(killer_for(&binaries[0], "first_inferred")),
        Candidate::Exact(killer_for(&binaries[1], "second_inferred")),
    ];
    let sweep = Sweep {
        max_confirmations: Some(1),
        ..ranked_sweep()
    };

    let launches = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let judged = with_observation_runner(
        {
            let launches = std::rc::Rc::clone(&launches);
            move |binary, attempt| {
                launches.borrow_mut().push((binary.target.clone(), attempt.timeout));
                Observation {
                    verdict: Verdict::TimedOut,
                    functions: None,
                    reach: ReachObservation::Reached,
                    failure: None,
                    quiet: std::time::Duration::ZERO,
                    tests: None,
                    peak: None,
                }
            }
        },
        || {
            judge(
                &workspace(),
                1,
                &reachable,
                None,
                &candidates,
                None,
                None,
                None,
                sweep,
                &Tally::default(),
                Stage::Inferred,
                &mut ProbeState::default(),
            )
        },
    );

    assert!(judged.is_none());
    // First probe uses 1 confirmation (initial 5s + lengthened 15s); second probe has 0
    // confirmation budget left and runs only its initial 5s launch.
    assert_eq!(
        *launches.borrow(),
        vec![
            ("binary-0".to_owned(), Some(std::time::Duration::from_secs(5))),
            ("binary-0".to_owned(), Some(std::time::Duration::from_secs(15))),
            ("binary-1".to_owned(), Some(std::time::Duration::from_secs(5))),
        ]
    );
}

fn run_recheck_case(
    make_verdict: impl Fn() -> Verdict + Send + Sync + 'static,
) -> (crate::model::Mutant, Vec<Option<std::time::Duration>>) {
    let mut binaries = binaries(1);
    binaries[0].budget = Some(std::time::Duration::from_secs(5));
    let (work, mut plan, binaries) = scripted_harness(binaries);
    plan.mutants[0].outcome = Outcome::Timeout;

    let sweep = Sweep {
        timeout_ceiling: Some(std::time::Duration::from_secs(5)),
        max_confirmations: Some(0),
        stop_on_timeout: true,
        ..ranked_sweep()
    };
    let recheck_budget = std::time::Duration::from_secs(30);
    let budgets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new({
        let budgets = std::sync::Arc::clone(&budgets);
        move |_, attempt| {
            budgets.lock().expect("test lock").push(attempt.timeout);
            BinaryRun {
                verdict: make_verdict(),
                reach: ReachObservation::Reached,
            }
        }
    });

    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let mut killers = Killers::default();
    let mut events = crate::testing::Recorder::default();

    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            sweep,
            recheck_budget,
            false,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    let recorded_budgets = budgets.lock().expect("test lock").clone();
    (plan.mutants.remove(0), recorded_budgets)
}

#[test]
fn recheck_timeouts_kills_mutant_when_recheck_fails() {
    let (mutant, budgets) = run_recheck_case(|| Verdict::Failed(Some("tests::caught".to_owned())));
    assert_eq!(mutant.outcome, Outcome::Killed);
    assert_eq!(mutant.timeout_recheck, Some(crate::model::TimeoutRecheck::Killed));
    assert_eq!(mutant.killed_by.as_deref(), Some("tests::caught"));
    assert_eq!(budgets, vec![Some(std::time::Duration::from_secs(30))]);
}

#[test]
fn recheck_timeouts_tags_hang_when_recheck_times_out() {
    let (mutant, budgets) = run_recheck_case(|| Verdict::TimedOut);
    assert_eq!(mutant.outcome, Outcome::Timeout);
    assert_eq!(mutant.timeout_recheck, Some(crate::model::TimeoutRecheck::Hang));
    assert_eq!(budgets, vec![Some(std::time::Duration::from_secs(30))]);
}

#[test]
fn recheck_timeouts_tags_slow_when_recheck_passes() {
    let (mutant, budgets) = run_recheck_case(|| Verdict::Passed);
    assert_eq!(mutant.outcome, Outcome::Survived);
    assert_eq!(mutant.timeout_recheck, Some(crate::model::TimeoutRecheck::Slow));
    assert_eq!(budgets, vec![Some(std::time::Duration::from_secs(30))]);
}

#[test]
fn recheck_timeouts_caps_larger_binary_budget_to_recheck_budget() {
    let mut binaries = binaries(1);
    binaries[0].budget = Some(std::time::Duration::from_secs(120));
    let (work, mut plan, binaries) = scripted_harness(binaries);
    plan.mutants[0].outcome = Outcome::Timeout;
    let budgets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new({
        let budgets = std::sync::Arc::clone(&budgets);
        move |_, attempt| {
            budgets.lock().expect("test lock").push(attempt.timeout);
            BinaryRun {
                verdict: Verdict::Passed,
                reach: ReachObservation::Reached,
            }
        }
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let mut killers = Killers::default();
    let mut events = crate::testing::Recorder::default();

    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            ranked_sweep(),
            std::time::Duration::from_secs(30),
            false,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    assert_eq!(*budgets.lock().expect("test lock"), vec![Some(std::time::Duration::from_secs(30))]);
    assert_eq!(plan.mutants[0].timeout_recheck, Some(crate::model::TimeoutRecheck::Slow));
}

#[test]
fn recheck_timeouts_leaves_existing_pending_mutants_untouched() {
    let mut binaries = binaries(1);
    binaries[0].budget = Some(std::time::Duration::from_secs(5));
    let (work, mut plan, binaries) = scripted_harness(binaries);
    plan.mutants[0].outcome = Outcome::Timeout;
    let mut untouched = plan.mutants[0].clone();
    untouched.ordinal = 2;
    untouched.outcome = Outcome::Pending;
    plan.mutants.push(untouched);

    let launches = std::sync::Arc::new(std::sync::Mutex::new(0usize));
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new({
        let launches = std::sync::Arc::clone(&launches);
        move |_, _| {
            let mut count = launches.lock().expect("test lock");
            *count = count.saturating_add(1);
            BinaryRun {
                verdict: Verdict::Passed,
                reach: ReachObservation::Reached,
            }
        }
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let mut killers = Killers::default();
    let mut events = crate::testing::Recorder::default();

    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            ranked_sweep(),
            std::time::Duration::from_secs(30),
            false,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    assert_eq!(*launches.lock().expect("test lock"), 1);
    assert_eq!(plan.mutants[0].outcome, Outcome::Survived);
    assert_eq!(plan.mutants[0].timeout_recheck, Some(crate::model::TimeoutRecheck::Slow));
    assert_eq!(plan.mutants[1].outcome, Outcome::Pending);
    assert_eq!(plan.mutants[1].timeout_recheck, None);
}

#[test]
fn recheck_timeouts_checkpoints_timeout_recheck_tag() {
    let mut binaries = binaries(1);
    binaries[0].budget = Some(std::time::Duration::from_secs(5));
    let (mut work, mut plan, binaries) = scripted_harness(binaries);
    work.set_live_sweep_publisher_for_test(|_, _| Ok(()));
    let (journal, entries) = crate::exec::testing_state::TestingJournal::memory_for_test(false);
    work.set_journal_for_test(journal);
    plan.mutants[0].outcome = Outcome::Timeout;

    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new(|_, _| BinaryRun {
        verdict: Verdict::Failed(Some("tests::caught".to_owned())),
        reach: ReachObservation::Reached,
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let mut killers = Killers::default();
    let mut events = crate::testing::Recorder::default();

    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            ranked_sweep(),
            std::time::Duration::from_secs(30),
            false,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    assert!(
        entries
            .lock()
            .expect("test lock")
            .iter()
            .any(|entry| String::from_utf8_lossy(entry).contains(r#""timeout_recheck":"killed""#))
    );
}

#[test]
fn recheck_timeouts_disables_stall_detection() {
    let mut binaries = binaries(1);
    binaries[0].budget = Some(std::time::Duration::from_secs(5));
    let (work, mut plan, binaries) = scripted_harness(binaries);
    plan.mutants[0].outcome = Outcome::Timeout;
    let sweep = Sweep {
        stall: Stall {
            budget: Some(std::time::Duration::from_secs(2)),
        },
        ..ranked_sweep()
    };
    let stalls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new({
        let stalls = std::sync::Arc::clone(&stalls);
        move |_, attempt| {
            stalls.lock().expect("test lock").push(attempt.stall);
            BinaryRun {
                verdict: Verdict::Passed,
                reach: ReachObservation::Reached,
            }
        }
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let mut killers = Killers::default();
    let mut events = crate::testing::Recorder::default();

    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            sweep,
            std::time::Duration::from_secs(30),
            false,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    assert_eq!(*stalls.lock().expect("test lock"), vec![Stall::NONE]);
}

#[test]
fn recheck_timeouts_continues_after_timeout_and_kills_on_later_binary() {
    let (work, mut plan, binaries) = scripted_harness(binaries(2));
    plan.mutants[0].outcome = Outcome::Timeout;
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new(move |binary, _| BinaryRun {
        verdict: if binary.target == "binary-0" {
            Verdict::TimedOut
        } else {
            Verdict::Failed(Some("suite::late_kill".to_owned()))
        },
        reach: ReachObservation::Reached,
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let mut killers = Killers::default();
    let mut events = crate::testing::Recorder::default();

    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            ranked_sweep(),
            std::time::Duration::from_secs(30),
            false,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    assert_eq!(plan.mutants[0].outcome, Outcome::Killed);
    assert_eq!(plan.mutants[0].timeout_recheck, Some(crate::model::TimeoutRecheck::Killed));
}

#[test]
fn recheck_timeouts_publishes_timeout_recheck_tag_to_events() {
    #[derive(Default)]
    struct TagRecorder {
        tags: Vec<Option<crate::model::TimeoutRecheck>>,
    }

    impl Events for TagRecorder {
        fn phase(&mut self, _verb: &str, _detail: &str) {}
        fn mutant(&mut self, mutant: &Mutant) {
            self.tags.push(mutant.timeout_recheck);
        }
    }

    let (work, mut plan, binaries) = scripted_harness(binaries(1));
    plan.mutants[0].outcome = Outcome::Timeout;
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new(|_, _| BinaryRun {
        verdict: Verdict::Passed,
        reach: ReachObservation::Reached,
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let mut killers = Killers::default();
    let mut events = TagRecorder::default();

    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            ranked_sweep(),
            std::time::Duration::from_secs(30),
            false,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    assert_eq!(events.tags, vec![Some(crate::model::TimeoutRecheck::Slow)]);
}

#[test]
fn recheck_timeouts_restores_timeout_without_tag_when_unjudged() {
    let (mutant, budgets) = run_recheck_case(|| Verdict::Unjudged("enumeration failed".to_owned()));
    assert_eq!(mutant.outcome, Outcome::Timeout);
    assert_eq!(mutant.timeout_recheck, None);
    assert_eq!(budgets, vec![Some(std::time::Duration::from_secs(30))]);
}

fn prepared_recheck_workspace() -> (Workspace, Plan, Vec<TestBinary>, crate::exec::testing_state::JournalEntries) {
    let mut binaries = binaries(1);
    binaries[0].budget = Some(std::time::Duration::from_secs(5));
    let (mut work, plan, binaries) = scripted_harness(binaries);
    let (journal, entries) = crate::exec::testing_state::TestingJournal::memory_for_test(false);
    work.set_journal_for_test(journal);
    work.set_live_sweep_publisher_for_test(|_, _| Ok(()));
    (work, plan, binaries, entries)
}

#[test]
fn recheck_timeouts_unjudged_recheck_checkpoints_accounting_and_replays_timeout() {
    use std::time::Duration;

    use crate::exec::session::SweepCost;

    let (work, mut plan, binaries, entries) = prepared_recheck_workspace();
    plan.mutants[0].outcome = Outcome::Timeout;
    work.checkpoint_mutant(&plan.mutants[0], &Killers::default(), &SweepCost::default())
        .expect("checkpoint timeout");

    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new(|_, _| BinaryRun {
        verdict: Verdict::Unjudged("spawn refused".to_owned()),
        reach: ReachObservation::Reached,
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let (mut killers, mut events) = (Killers::default(), crate::testing::Recorder::default());
    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            ranked_sweep(),
            Duration::from_secs(30),
            false,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    assert_eq!(plan.mutants[0].outcome, Outcome::Timeout);
    assert_eq!(plan.mutants[0].timeout_recheck, None);

    // `replay_verdicts` in `exec/testing_state.rs` is module-private; replay of Timeout -> recheck
    // transitions is covered there by `journal_replay_allows_timeout_to_recheck_transition_and_restores_tag`.
    let captured = entries.lock().expect("journal capture lock");
    let decoded: Vec<serde_json::Value> = captured
        .iter()
        .map(|bytes| serde_json::from_slice(bytes).expect("valid journal json"))
        .collect();
    assert!(decoded.len() > 1, "expected initial verdict plus recheck accounting entries");
    assert_eq!(
        decoded[0]["mutant"]["outcome"],
        serde_json::to_value(Outcome::Timeout).expect("serialize timeout")
    );
    assert!(decoded[0]["mutant"].get("timeout_recheck").is_none());
    assert!(decoded[1..].iter().all(|entry| entry.get("mutant").is_none()));
    assert!(decoded[1..].iter().all(|entry| entry.get("sweep").is_some()));
}

#[test]
fn recheck_timeouts_adds_prior_elapsed_ms_to_recheck_elapsed_ms() {
    use std::time::Duration;

    let (work, mut plan, binaries, entries) = prepared_recheck_workspace();
    plan.mutants[0].outcome = Outcome::Timeout;
    plan.mutants[0].elapsed_ms = 5_000;

    let control = std::sync::Arc::new(tick::ClockControl::new());
    let clock = control.to_simple_clock();
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new({
        let control = std::sync::Arc::clone(&control);
        move |_, _| {
            control.advance(Duration::from_secs(30));
            BinaryRun {
                verdict: Verdict::Passed,
                reach: ReachObservation::Reached,
            }
        }
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let (mut killers, mut events) = (Killers::default(), crate::testing::Recorder::default());
    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts_with_clock(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            ranked_sweep(),
            Duration::from_secs(30),
            false,
            &mut killers,
            &mut events,
            &clock,
        )
        .expect("recheck succeeds");
    });

    assert_eq!(plan.mutants[0].outcome, Outcome::Survived);
    assert_eq!(plan.mutants[0].timeout_recheck, Some(crate::model::TimeoutRecheck::Slow));
    assert_eq!(plan.mutants[0].elapsed_ms, 35_000);

    let captured = entries.lock().expect("journal capture lock");
    let decoded: Vec<serde_json::Value> = captured
        .iter()
        .map(|bytes| serde_json::from_slice(bytes).expect("valid journal json"))
        .collect();
    let checkpointed = decoded
        .iter()
        .find_map(|entry| entry.get("mutant"))
        .expect("recheck checkpoints mutant verdict");
    assert_eq!(checkpointed["elapsed_ms"], 35_000);
}

#[test]
fn recheck_timeouts_does_not_double_count_package_mutants() {
    use std::time::Duration;

    use crate::exec::session::{PackageSweepCost, SweepCost};

    let (mut work, mut plan, binaries, entries) = prepared_recheck_workspace();
    plan.mutants[0].outcome = Outcome::Timeout;
    let package = std::sync::Arc::clone(&plan.mutants[0].package);
    let main = SweepCost {
        elapsed: Duration::from_millis(10),
        launches: 1,
        packages: vec![PackageSweepCost {
            package: std::sync::Arc::clone(&package),
            mutants: 1,
            first_started_ms: 1,
            settled_ms: 5,
        }],
        ..SweepCost::default()
    };
    work.retain_sweep_cost(Some(main.clone()));

    let control = std::sync::Arc::new(tick::ClockControl::new());
    let clock = control.to_simple_clock();
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new({
        let control = std::sync::Arc::clone(&control);
        move |_, _| {
            control.advance(Duration::from_millis(25));
            passed()
        }
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let (mut killers, mut events) = (Killers::default(), crate::testing::Recorder::default());
    let recheck_spent = with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts_with_clock(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            ranked_sweep(),
            Duration::from_secs(30),
            false,
            &mut killers,
            &mut events,
            &clock,
        )
        .expect("recheck succeeds")
    });

    let recheck_cost = crate::exec::measure::sweep_cost(recheck_spent, Duration::from_millis(25));
    let recheck_pkg = recheck_cost
        .as_ref()
        .expect("recheck cost")
        .packages
        .iter()
        .find(|entry| entry.package == package)
        .expect("recheck package entry");
    assert_eq!(recheck_pkg.mutants, 0);

    let combined = SweepCost::combine(Some(main), recheck_cost).expect("combined cost");
    assert_eq!(combined.launches, 2);
    let combined_pkg = combined
        .packages
        .iter()
        .find(|entry| entry.package == package)
        .expect("combined package entry");
    assert_eq!(combined_pkg.mutants, 1);
    assert_eq!(combined_pkg.first_started_ms, 1);
    assert!(combined_pkg.settled_ms >= 10);

    let captured = entries.lock().expect("journal capture lock");
    let sweep_entries: Vec<serde_json::Value> = captured
        .iter()
        .map(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).expect("valid journal json"))
        .filter(|entry| entry.get("sweep").is_some())
        .collect();
    assert_ne!(sweep_entries.len(), 0);
    for entry in &sweep_entries {
        let packages = entry["sweep"]["packages"].as_array().expect("sweep packages array");
        let pkg = packages
            .iter()
            .find(|item| item["package"] == package.as_ref())
            .expect("retained main package entry");
        assert_eq!(pkg["mutants"], 1);
    }
}

#[test]
fn recheck_timeouts_launches_binary_once_when_learned_hint_is_present() {
    let (work, mut plan, binaries, _entries) = prepared_recheck_workspace();
    plan.mutants[0].outcome = Outcome::Timeout;
    let learning = FileLearning::new();
    learning.publish(&plan.mutants[0].item_path, &killed_by(killer_for(&binaries[0], "hanging_test")));
    let mut generalized = GeneralizedHints::empty_supported();
    learning.persist(&plan.mutants[0].file, &mut generalized);
    let mut killers = Killers::default();
    killers.replace_generalized(generalized);

    let launches = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new({
        let launches = std::sync::Arc::clone(&launches);
        move |_, attempt| {
            let selected = match attempt.only {
                Only::All => None,
                Only::One(name) => Some(name.to_owned()),
            };
            launches.lock().expect("test lock").push(selected);
            BinaryRun {
                verdict: Verdict::TimedOut,
                reach: ReachObservation::Reached,
            }
        }
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let mut events = crate::testing::Recorder::default();

    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &crate::HashMap::default(),
            &scope,
            ranked_sweep(),
            std::time::Duration::from_secs(30),
            true,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    assert_eq!(*launches.lock().expect("test lock"), vec![None]);
    assert_eq!(plan.mutants[0].outcome, Outcome::Timeout);
    assert_eq!(plan.mutants[0].timeout_recheck, Some(crate::model::TimeoutRecheck::Hang));
}

#[test]
fn recheck_timeouts_skips_uncovered_binary_and_tags_slow_under_narrowed_probing() {
    let mut binaries = binaries(2);
    binaries[0].functions = Some(crate::HashSet::from_iter([5]));
    binaries[1].functions = Some(crate::HashSet::default());
    let (work, mut plan, binaries) = scripted_harness(binaries);
    plan.mutants[0].outcome = Outcome::Timeout;
    let functions = crate::HashMap::from_iter([(plan.mutants[0].ordinal, 5)]);

    let launches = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner: crate::exec::verdict::SharedRunner = std::sync::Arc::new({
        let launches = std::sync::Arc::clone(&launches);
        move |binary, _| {
            launches.lock().expect("test lock").push(binary.target.clone());
            BinaryRun {
                verdict: if binary.target == "binary-0" {
                    Verdict::Passed
                } else {
                    Verdict::TimedOut
                },
                reach: ReachObservation::Reached,
            }
        }
    });
    let scope = crate::exec::test_binary::TestScope {
        packages: &[],
        package_local: false,
        whole_workspace: true,
    };
    let mut killers = Killers::default();
    let mut events = crate::testing::Recorder::default();

    with_shared_runner(runner, || {
        crate::exec::sweep::recheck_timeouts(
            &work,
            &mut plan,
            &binaries,
            &functions,
            &scope,
            ranked_sweep(),
            std::time::Duration::from_secs(30),
            true,
            &mut killers,
            &mut events,
        )
        .expect("recheck succeeds");
    });

    assert_eq!(*launches.lock().expect("test lock"), vec!["binary-0".to_owned()]);
    assert_eq!(plan.mutants[0].outcome, Outcome::Survived);
    assert_eq!(plan.mutants[0].timeout_recheck, Some(crate::model::TimeoutRecheck::Slow));
}

#[test]
fn recheck_enumeration_control_runs_with_zero_resource_retries() {
    let binaries = binaries(1);
    let reachable = [&binaries[0]];
    let candidates = [Candidate::Exact(killer_for(&binaries[0], "exact"))];
    let sweep = Sweep {
        max_confirmations: Some(0),
        ..ranked_sweep()
    };
    let launches = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let judged = with_observation_runner(
        {
            let launches = std::rc::Rc::clone(&launches);
            move |_, attempt| {
                launches.borrow_mut().push(attempt.active);
                Observation {
                    verdict: if attempt.active.is_some() {
                        Verdict::TestEnumerationFailed("mutant broke enumeration".to_owned())
                    } else {
                        Verdict::Passed
                    },
                    functions: None,
                    reach: ReachObservation::Reached,
                    failure: None,
                    quiet: std::time::Duration::ZERO,
                    tests: None,
                    peak: None,
                }
            }
        },
        || {
            judge_with_enumeration_control(
                &workspace(),
                1,
                &reachable,
                None,
                &candidates,
                None,
                None,
                None,
                sweep,
                &Tally::default(),
                Stage::Inferred,
                &mut ProbeState::default(),
                true,
            )
        },
    );

    assert!(matches!(judged, Some(Judgement::Reached(Outcome::Killed, None, _))));
    assert_eq!(*launches.borrow(), vec![Some(1), None]);
}
