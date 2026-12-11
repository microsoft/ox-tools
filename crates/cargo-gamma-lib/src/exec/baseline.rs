// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use cargo_gamma_process::MemoryRequest;
use serde_json::json;

use super::stall::Stall;
use super::test_binary::TestBinary;
use super::verdict::{Attempt, FailureEvidence, Observation, Only, Verdict, baseline_environment, observe_baseline, working_directory};
use super::workspace::Workspace;
use crate::Result;
use crate::error::Error;
use crate::report::encode_controls;

/// What the baseline measured.
#[derive(Debug, Clone, Copy)]
pub(super) struct Baseline {
    /// How long the suite took, as the sum of what each binary in it took.
    ///
    /// The sum rather than the wall clock, because the binaries are measured many at a time while
    /// a mutant runs its own binaries one after another: what a mutant's budget has to cover is
    /// every binary it may have to visit, so the figure that budget is derived from has to be the
    /// same total. Wall clock over a concurrent measurement would be that total divided by however
    /// many workers happened to overlap, and every budget derived from it short by the same factor.
    pub(super) elapsed: Duration,

    /// How long the concurrent baseline measurement took on the wall clock.
    pub(super) wall: Duration,

    /// The longest the suite legitimately went quiet, which calibrates the stall budget.
    pub(super) quiet: Duration,

    /// How many tests ran, or `None` if no harness said.
    ///
    /// This is what ran, not what exists: `--test-package`, `--test-workspace` and any filter
    /// passed through to the harness all narrow it. That is the useful figure, since it is exactly
    /// the set of tests that will pass judgement on every mutant.
    pub(super) tests: Option<usize>,

    /// The largest peak memory any one binary reached, when the run asked for a measurement.
    ///
    /// The whole suite's peaks are not added up, because each binary is metered inside its own
    /// accounting boundary and later judged against a ceiling of its own: what a ceiling has to
    /// admit is the most any single one of them needed, not the sum of what all of them needed at
    /// different moments.
    pub(super) peak: Option<u64>,
}

/// How long one binary gets to produce a baseline before the run gives up on it.
///
/// Generous rather than calibrated, because there is nothing to calibrate from yet: this is the
/// measurement every later budget is derived from. It only ever fires on a suite that has hung.
const BASELINE_BUDGET: Duration = Duration::from_mins(10);
const MIN_MEASURED_DURATION: Duration = Duration::from_nanos(1);
/// Bound failure artifacts while retaining a useful sample; excess failures are counted separately.
const MAX_RECORDED_FAILED_TESTS: usize = 64;

#[derive(Clone, Copy)]
struct Measurement<'work> {
    work: &'work Workspace,
    budget: Duration,
    request: MemoryRequest,
    jobs: usize,
}

/// Runs the suite with no mutant active and returns how long it took.
///
/// `jobs` is the sweep's own concurrency, and the measurement is taken at exactly that width. A
/// baseline measured one binary at a time on an otherwise idle machine describes a situation that
/// never occurs again in the run: the timeouts derived from it are then spent by `jobs` workers
/// contending for the same cores, so they are systematically too tight, and the mutants that lose
/// that race are recorded as timeouts — which count as kills, and inflate the score with detections
/// the suite never made. Calibrating and spending under the same load makes every derived quantity
/// correct by construction rather than by a fudge factor.
pub(super) fn measure_baseline(
    work: &Workspace,
    binaries: &mut [TestBinary],
    request: MemoryRequest,
    jobs: usize,
    failed: Option<&mut Option<Baseline>>,
    completed: impl FnMut(),
) -> Result<Baseline> {
    measure_baseline_with(work, binaries, request, jobs, failed, completed, observe_baseline)
}

fn measure_baseline_with(
    work: &Workspace,
    binaries: &mut [TestBinary],
    request: MemoryRequest,
    jobs: usize,
    failed: Option<&mut Option<Baseline>>,
    completed: impl FnMut(),
    observer: impl Fn(&Workspace, &TestBinary, Attempt<'_>) -> Observation + Sync,
) -> Result<Baseline> {
    measure_within_reporting_retaining(
        Measurement {
            work,
            budget: BASELINE_BUDGET,
            request,
            jobs,
        },
        binaries,
        observer,
        failed,
        completed,
        |_worker| Ok(()),
        #[cfg_attr(coverage_nightly, coverage(off))]
        || {},
    )
}

/// Measures the baseline under an explicit budget.
///
/// The budget is a parameter so that the paths a hung or failing suite takes can be exercised
/// without waiting out the real one.
#[cfg(all(test, unix))]
fn measure_within(
    work: &Workspace,
    binaries: &mut [TestBinary],
    budget: Duration,
    request: MemoryRequest,
    jobs: usize,
) -> Result<Baseline> {
    measure_within_reporting(work, binaries, budget, request, jobs, || {})
}

#[cfg(test)]
fn measure_within_reporting(
    work: &Workspace,
    binaries: &mut [TestBinary],
    budget: Duration,
    request: MemoryRequest,
    jobs: usize,
    completed: impl FnMut(),
) -> Result<Baseline> {
    measure_within_reporting_retaining(
        Measurement {
            work,
            budget,
            request,
            jobs,
        },
        binaries,
        observe_baseline,
        None,
        completed,
        |_worker| Ok(()),
        || {},
    )
}

#[cfg(test)]
fn measure_within_reporting_with<O>(
    work: &Workspace,
    binaries: &mut [TestBinary],
    budget: Duration,
    request: MemoryRequest,
    jobs: usize,
    observer: O,
    completed: impl FnMut(),
) -> Result<Baseline>
where
    O: Fn(&Workspace, &TestBinary, Attempt<'_>) -> Observation + Sync,
{
    measure_within_reporting_retaining(
        Measurement {
            work,
            budget,
            request,
            jobs,
        },
        binaries,
        observer,
        None,
        completed,
        |_worker| Ok(()),
        || {},
    )
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn measure_within_reporting_retaining<O>(
    measurement: Measurement<'_>,
    binaries: &mut [TestBinary],
    observer: O,
    failed: Option<&mut Option<Baseline>>,
    completed: impl FnMut(),
    admit: impl FnMut(usize) -> std::io::Result<()>,
    cancelled: impl FnMut(),
) -> Result<Baseline>
where
    O: Fn(&Workspace, &TestBinary, Attempt<'_>) -> Observation + Sync,
{
    let Measurement { work, budget, .. } = measurement;
    let started = Instant::now();
    let measured = sweep_binaries_admitting(measurement, binaries, &observer, completed, admit, cancelled)?;
    let wall = started.elapsed();
    let mut elapsed = Duration::ZERO;
    let mut quiet = Duration::ZERO;
    let mut tests: Option<usize> = None;
    let mut peak: Option<u64> = None;

    let mut baseline_failure = Error::new(String::new());
    let mut remaining_failed_test_artifacts = MAX_RECORDED_FAILED_TESTS;
    let mut omitted_failed_tests = 0;

    // Folded in binary order so the aggregate is deterministic regardless of worker completion.

    // #[gamma::skip(loop.continue_to_break, reason = "sweep_binaries_with starts at least one worker, atomically assigns every valid binary index exactly once, and each assigned index always sends its observation even for refusal/failed verdicts. Receiver remains alive and drains all sends, recording every in-bounds slot. Any spawn/observer panic unwinds thread::scope instead of returning to this fold. Therefore every measured entry is Some on normal return; this continue branch is unreachable.", tag = "equivalent")]
    for (entry, taken) in binaries.iter_mut().zip(measured) {
        let Some((took, observation)) = taken else {
            continue;
        };

        entry.baseline = took;
        entry.peak = observation.peak;
        entry.tests = observation.tests;
        entry.functions = matches!(observation.verdict, Verdict::Passed)
            .then_some(observation.functions)
            .flatten();
        elapsed = elapsed.saturating_add(took);
        quiet = quiet.max(observation.quiet);

        if let Some(measured) = observation.peak {
            peak = Some(peak.unwrap_or(0).max(measured));
        }

        // A binary with no harness contributes nothing rather than turning the total into a
        // guess, but one binary reporting is enough for the total to be worth stating.
        if let Some(counted) = observation.tests {
            tests = Some(tests.unwrap_or(0).saturating_add(counted));
        }

        let evidence = observation.failure.as_ref();

        match observation.verdict {
            Verdict::Passed => {}
            // Every non-passing observation is fatal here where some are not during the sweep:
            // there is no mutant to record it against, and a baseline binary that went unmeasured
            // leaves every mutant that binary covers without a budget to be judged against.
            verdict => {
                append_baseline_failure(
                    &mut baseline_failure,
                    &mut remaining_failed_test_artifacts,
                    &mut omitted_failed_tests,
                    work,
                    entry,
                    took,
                    budget,
                    &verdict,
                    evidence,
                );
            }
        }
    }
    set_omitted_failed_test_count(&mut baseline_failure, omitted_failed_tests);

    let baseline = Baseline {
        elapsed,
        wall,
        quiet,
        tests,
        peak,
    };

    if !baseline_failure.artifacts().is_empty() {
        if let Some(failed) = failed {
            *failed = Some(baseline);
        }
        disambiguate_artifact_directories(&mut baseline_failure);
        let count = baseline_failure.artifacts().len();
        let noun = if count == 1 { "failure" } else { "failures" };
        baseline_failure.set_message(format!(
            "baseline measurement failed with {count} baseline {noun}; see the generated baseline-failure files for details"
        ));
        return Err(baseline_failure);
    }

    Ok(baseline)
}

#[cfg(test)]
thread_local! {
    static BASELINE_WORKERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The cursor publishes only indices, so its modification order needs no synchronization of other state.
/// Claims before cancellation may finish; later claims receive an out-of-range index.
// #[gamma::skip(fn_value.none, tag = "timeout", reason = "Returning no claim for a nonempty queue prevents observers from reaching the worker-coordination barriers, leaving the other participant waiting indefinitely.")]
fn claim_binary<'a>(next: &AtomicUsize, binaries: &'a [TestBinary]) -> Option<(usize, &'a TestBinary)> {
    let index = next.fetch_add(
        // #[gamma::skip(literal.int_decrement, tag = "timeout", reason = "Zero leaves the atomic cursor unchanged, assigning the first binary forever. Direct claim tests check advancement, but worker tests can stall before reaching their assertions.")]
        1,
        Ordering::Relaxed,
    );
    binaries.get(index).map(|binary| (index, binary))
}

#[cfg(all(test, not(miri)))]
#[cfg_attr(coverage_nightly, coverage(off))]
fn sweep_binaries_with<O>(
    work: &Workspace,
    binaries: &[TestBinary],
    budget: Duration,
    request: MemoryRequest,
    jobs: usize,
    observer: O,
    completed: impl FnMut(),
) -> Result<Vec<Option<(Duration, Observation)>>>
where
    O: Fn(&Workspace, &TestBinary, Attempt<'_>) -> Observation + Sync,
{
    sweep_binaries_admitting(
        Measurement {
            work,
            budget,
            request,
            jobs,
        },
        binaries,
        observer,
        completed,
        |_worker| Ok(()),
        || {},
    )
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn sweep_binaries_admitting<O>(
    measurement: Measurement<'_>,
    binaries: &[TestBinary],
    observer: O,
    mut completed: impl FnMut(),
    mut admit: impl FnMut(usize) -> std::io::Result<()>,
    mut cancelled: impl FnMut(),
) -> Result<Vec<Option<(Duration, Observation)>>>
where
    O: Fn(&Workspace, &TestBinary, Attempt<'_>) -> Observation + Sync,
{
    let Measurement {
        work,
        budget,
        request,
        jobs,
    } = measurement;
    let mut measured: Vec<Option<(Duration, Observation)>> = (0..binaries.len()).map(|_index| None).collect();
    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel::<(usize, Duration, Observation)>();
    let notes = crate::notes::current();

    let mut spawn_error = None;
    thread::scope(|scope| {
        for worker in 0..jobs.max(1) {
            #[cfg(test)]
            BASELINE_WORKERS.set(BASELINE_WORKERS.get() + 1);
            let sender = sender.clone();
            let next = &next;
            let notes = notes.clone();
            let observer = &observer;

            let spawned = admit(worker).and_then(|()| {
                thread::Builder::new()
                    .name(
                        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "non-contract", reason = "This diagnostic worker label does not affect scheduling or baseline results.")]
                        "gamma-baseline".into(),
                    )
                    .spawn_scoped(scope, move || {
                        let _notes = crate::notes::enter(notes.as_ref());

                        while let Some((index, binary)) = claim_binary(next, binaries) {
                            // Keep the permit alive through observation. Acquisition precedes the timer so
                            // waiting for a shared resource is not charged as test execution.
                            let _resources = work.acquire_resources(binary, Only::All);
                            let began = Instant::now();
                            let observation = observer(
                                work,
                                binary,
                                Attempt {
                                    active: None,
                                    timeout: Some(budget),
                                    stall: Stall::NONE,
                                    request,
                                    only: Only::All,
                                },
                            );

                            // A closed receiver means the calling thread is gone, which cannot happen while
                            // the scope is open.
                            let took = measured_duration(began.elapsed());
                            let _sent = sender.send((index, took, observation));
                        }
                    })
            });
            if let Err(cause) = spawned {
                spawn_error = Some(cause);
                next.store(
                    // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Workers stop on binaries.get returning None; len and len+1 both prevent further work. An allocated binary vector cannot reach usize::MAX.")]
                    binaries.len(),
                    Ordering::Relaxed,
                );
                cancelled();
                break;
            }
        }

        // The workers hold the only remaining senders, so the drain ends when the last one finishes.
        drop(sender);

        for (index, took, observed) in receiver {
            if let Some(slot) = measured.get_mut(index) {
                *slot = Some((took, observed));
            }

            completed();
        }
    });

    if let Some(cause) = spawn_error {
        return Err(Error::new("could not start a baseline worker").caused_by(cause));
    }
    Ok(measured)
}

/// Zero means no baseline was measured, so a completed observation is always positive even when
/// the platform clock cannot distinguish its start and end.
fn measured_duration(elapsed: Duration) -> Duration {
    elapsed.max(MIN_MEASURED_DURATION)
}

#[cfg_attr(coverage_nightly, coverage(off))]
#[cfg(test)]
fn baseline_failure_error(
    work: &Workspace,
    binary: &TestBinary,
    elapsed: Duration,
    budget: Duration,
    verdict: &Verdict,
    evidence: Option<&FailureEvidence>,
) -> Error {
    baseline_failure_error_with_limit(work, binary, elapsed, budget, verdict, evidence, MAX_RECORDED_FAILED_TESTS).0
}

struct FailureDescription<'a> {
    kind: &'static str,
    test: Option<&'a str>,
    last_test: Option<&'a str>,
    reason: Option<&'a str>,
    limit: Option<u64>,
}

enum FailureKind<'a> {
    Test(Option<&'a str>),
    Infrastructure(&'a str),
    Enumeration(&'a str),
    Timeout,
    Stall(Option<&'a str>),
    MemoryLimit(u64),
}

// Isolate the impossible passing verdict without hiding the failure-field mappings.
#[cfg_attr(coverage_nightly, coverage(off))]
fn failure_kind(verdict: &Verdict) -> FailureKind<'_> {
    match verdict {
        Verdict::Failed(test) | Verdict::Flaky(test) => FailureKind::Test(test.as_deref()),
        Verdict::Unconfirmed(_, reason) => FailureKind::Infrastructure(reason),
        Verdict::TestEnumerationFailed(reason) => FailureKind::Enumeration(reason),
        Verdict::TimedOut => FailureKind::Timeout,
        Verdict::Stalled(test) => FailureKind::Stall(test.as_deref()),
        Verdict::MemoryLimit { limit, .. } => FailureKind::MemoryLimit(*limit),
        Verdict::Unmetered(reason) | Verdict::Unjudged(reason) => FailureKind::Infrastructure(reason),
        Verdict::Passed => unreachable!("a passing baseline never constructs a failure"),
    }
}

fn failure_description(verdict: &Verdict) -> FailureDescription<'_> {
    let (kind, test, last_test, reason, limit) = match failure_kind(verdict) {
        FailureKind::Test(test) => ("testFailure", test, None, None, None),
        FailureKind::Infrastructure(reason) => ("infrastructureFailure", None, None, Some(reason), None),
        FailureKind::Enumeration(reason) => ("enumerationFailure", None, None, Some(reason), None),
        FailureKind::Timeout => (
            "timeout",
            None,
            None,
            Some("the test binary exceeded its baseline time budget"),
            None,
        ),
        FailureKind::Stall(test) => ("stall", None, test, Some("the test binary stopped reporting progress"), None),
        FailureKind::MemoryLimit(limit) => (
            "memoryLimit",
            None,
            None,
            Some("the test workload exceeded its configured baseline memory ceiling"),
            Some(limit),
        ),
    };
    FailureDescription {
        kind,
        test,
        last_test,
        reason,
        limit,
    }
}

fn baseline_failure_error_with_limit(
    work: &Workspace,
    binary: &TestBinary,
    elapsed: Duration,
    budget: Duration,
    verdict: &Verdict,
    evidence: Option<&FailureEvidence>,
    failed_test_limit: usize,
) -> (Error, usize, usize) {
    let runner = runner_name(work.runner().is_some());
    let directory = working_directory(work, binary);
    let FailureDescription {
        kind,
        test,
        last_test,
        reason,
        limit,
    } = failure_description(verdict);

    let peak = match verdict {
        Verdict::MemoryLimit { peak, .. } => *peak,
        _other => None,
    };
    let termination = evidence.and_then(|evidence| evidence.termination);
    let stdout = evidence.map_or("", |evidence| evidence.stdout_tail.as_str());
    let stderr = evidence.map_or("", |evidence| evidence.stderr_tail.as_str());
    let artifact_stdout = encode_controls(stdout);
    let artifact_stderr = encode_controls(stderr);
    let output_truncated = evidence.is_some_and(|evidence| evidence.output_truncated);
    let elapsed_ms = duration_ms(elapsed);
    let budget_ms = duration_ms(budget);
    let mut failed_tests = evidence.map_or_else(Vec::new, |evidence| evidence.failed_tests.clone());
    if failed_tests.is_empty()
        && let Some(test) = test
    {
        failed_tests.push(test.to_owned());
    }
    let (failed_tests, retained_failed_tests, omitted_failed_test_artifacts, artifact_omitted_failed_tests) =
        retain_failed_test_evidence(failed_tests, kind == "testFailure", failed_test_limit);

    let tests: Vec<Option<&str>> = if kind != "testFailure" {
        vec![None]
    } else if failed_tests.is_empty() {
        (failed_test_limit > 0).then_some(None).into_iter().collect()
    } else {
        failed_tests.iter().map(String::as_str).map(Some).collect()
    };
    let mut failure = Error::new(String::new());

    for test in tests {
        let artifact = json!({
            "schemaVersion": 1,
            "kind": kind,
            "package": binary.package,
            "packageId": binary.package_id,
            "target": binary.target,
            "runner": runner,
            "executable": binary.path.as_str(),
            "workingDirectory": directory.as_str(),
            "environmentOverrides": baseline_environment(work, binary, Only::All),
            "test": test,
            "observedFailedTests": &failed_tests,
            "observedFailedTestsOmitted": artifact_omitted_failed_tests,
            "lastObservedTest": last_test,
            "termination": termination,
            "elapsedMs": elapsed_ms,
            "budgetMs": budget_ms,
            "peakBytes": peak,
            "memoryLimitBytes": limit,
            "reason": reason,
            "guidance": match verdict {
                Verdict::MemoryLimit { .. } => Some("Raise `--baseline-memory-limit` if this workload is expected."),
                _other => None,
            },
            "stdoutTail": artifact_stdout,
            "stderrTail": artifact_stderr,
            "outputTruncated": output_truncated,
        });
        let artifact_directory = baseline_artifact_directory(binary, kind, test);
        failure = failure.with_nested_artifact(artifact_directory, "failure.json", artifact);
    }

    (failure, retained_failed_tests, omitted_failed_test_artifacts)
}

fn retain_failed_test_evidence(
    mut failed_tests: Vec<String>,
    is_test_failure: bool,
    failed_test_limit: usize,
) -> (Vec<String>, usize, usize, usize) {
    failed_tests.sort();
    failed_tests.dedup();
    let observed_failed_tests = if is_test_failure {
        failed_tests.len().max(1)
    } else {
        failed_tests.len()
    };
    failed_tests.truncate(if is_test_failure {
        failed_test_limit
    } else {
        MAX_RECORDED_FAILED_TESTS
    });

    let retained_failed_tests = if is_test_failure {
        if failed_tests.is_empty() {
            usize::from(failed_test_limit > 0)
        } else {
            failed_tests.len()
        }
    } else {
        0
    };
    let omitted_failed_test_artifacts = if is_test_failure {
        observed_failed_tests.saturating_sub(retained_failed_tests)
    } else {
        0
    };
    let artifact_omitted_failed_tests = if is_test_failure {
        omitted_failed_test_artifacts
    } else {
        observed_failed_tests.saturating_sub(failed_tests.len())
    };
    (
        failed_tests,
        retained_failed_tests,
        omitted_failed_test_artifacts,
        artifact_omitted_failed_tests,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "aggregation forwards one complete baseline observation plus its campaign-wide budget"
)]
fn append_baseline_failure(
    aggregate: &mut Error,
    remaining_failed_test_artifacts: &mut usize,
    omitted_failed_tests: &mut usize,
    work: &Workspace,
    binary: &TestBinary,
    elapsed: Duration,
    budget: Duration,
    verdict: &Verdict,
    evidence: Option<&FailureEvidence>,
) {
    let (mut failure, retained, omitted) =
        baseline_failure_error_with_limit(work, binary, elapsed, budget, verdict, evidence, *remaining_failed_test_artifacts);
    *remaining_failed_test_artifacts = remaining_failed_test_artifacts.saturating_sub(retained);
    *omitted_failed_tests = omitted_failed_tests.saturating_add(omitted);
    aggregate.append_artifacts(&mut failure);
}

fn set_omitted_failed_test_count(failure: &mut Error, omitted: usize) {
    for artifact in failure.artifacts_mut() {
        if artifact.value["kind"] == "testFailure" {
            artifact.value["observedFailedTestsOmitted"] = json!(omitted);
        }
    }
}

/// Reserve room for nested artifact directories beneath a caller-selected cache root.
const ARTIFACT_COMPONENT_CAP: usize = 32;
/// Test names get more readable context while keeping the complete artifact path short.
const TEST_COMPONENT_CAP: usize = 56;
/// Start with a short hex suffix; collisions extend it before a filename is reused.
const INITIAL_DIGEST_LEN: usize = 8;

fn baseline_artifact_directory(binary: &TestBinary, kind: &str, test: Option<&str>) -> String {
    let package = filesystem_component(&binary.package, ARTIFACT_COMPONENT_CAP);
    let target = filesystem_component(&binary.target, ARTIFACT_COMPONENT_CAP);

    let (leaf, under_tests) = match test {
        Some(test) => {
            let test = filesystem_component(test, TEST_COMPONENT_CAP);
            (test, true)
        }
        None => (failure_category(kind).to_owned(), false),
    };
    if under_tests {
        format!("baseline-failures/{package}/{target}/tests/{leaf}")
    } else {
        format!("baseline-failures/{package}/{target}/{leaf}")
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn failure_category(kind: &str) -> &'static str {
    match kind {
        "timeout" => "timeout",
        "memoryLimit" => "out-of-memory",
        "enumerationFailure" => "enumeration-failure",
        "stall" => "stall",
        "infrastructureFailure" => "environment-failure",
        _other => "anonymous-failure",
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn filesystem_component(value: &str, cap: usize) -> String {
    let mut component = String::new();
    let mut separated = false;

    for character in value.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
            component.push(character);
            separated =
            // #[gamma::skip(assign_value.default, reason = "The assigned false is exactly the inferred primitive type's Default value.", tag = "equivalent")]
            false;
        } else if !separated {
            component.push('_');
            separated = true;
        }

        if component.len() >= cap {
            break;
        }
    }

    if component.is_empty() {
        component.push('_');
    }

    if is_reserved_windows_name(&component) {
        component.insert(0, '_');
    }

    component
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod final_survivor_tests {
    use serde_json::json;

    #[test]
    fn recovered_identical_artifact_collisions_stop_at_the_first_unused_ordinal_with_a_bounded_search() {
        let directory = "baseline-failures/package/target/tests/leaf";
        let value = json!({
            "package":"package", "target":"target", "packageId":"id",
            "executable":"path", "kind":"testFailure", "test":"test"
        });
        let mut failure = super::Error::new(String::new());
        // Fill the bare name and every digest-prefix slot, then require several ordinal fallbacks.
        for _ in 0..19 {
            failure = failure.with_nested_artifact(directory.into(), "failure.json", value.clone());
        }
        let visited = std::cell::Cell::new(0);
        super::disambiguate_artifact_directories_with(&mut failure, || (2_u64..7).inspect(|_| visited.set(visited.get() + 1)));
        let directories = failure
            .artifacts()
            .iter()
            .map(|artifact| artifact.directory.as_str())
            .collect::<Vec<_>>();
        assert_eq!(directories.len(), 19);
        assert_eq!(
            directories
                .iter()
                .map(|directory| directory.to_ascii_lowercase())
                .collect::<crate::HashSet<_>>()
                .len(),
            19
        );
        assert_eq!(
            &directories[16..],
            [
                "baseline-failures/package/target/tests/leaf--2",
                "baseline-failures/package/target/tests/leaf--3",
                "baseline-failures/package/target/tests/leaf--4",
            ]
        );
        assert_eq!(visited.get(), 6);
    }

    #[test]
    fn unsafe_runs_separated_by_safe_characters_each_get_a_separator() {
        assert_eq!(super::filesystem_component("a??b::c", 64), "a_b_c");
        assert_eq!(super::filesystem_component("??a??b??", 64), "_a_b_");
    }
}

fn is_reserved_windows_name(component: &str) -> bool {
    let upper = component.to_ascii_uppercase();

    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|number| matches!(number, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
}

fn directory_with_digest(directory: &str, identity: &str, length: usize) -> String {
    let digest = blake3::hash(identity.as_bytes()).to_hex();
    directory_with_suffix(directory, &format!("--{}", &digest[..length.min(digest.len())]))
}

fn directory_with_suffix(directory: &str, suffix: &str) -> String {
    let (parent, leaf) = directory
        .rsplit_once('/')
        .expect("baseline artifact directories always contain a parent");
    let keep = TEST_COMPONENT_CAP.saturating_sub(suffix.len());
    let leaf = &leaf[..leaf.len().min(keep)];

    format!("{parent}/{leaf}{suffix}")
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn disambiguate_artifact_directories(failure: &mut Error) {
    disambiguate_artifact_directories_with(failure, || 2_u64..);
}

/// Resolves collisions through digest prefixes, then a supplied finite ordinal source for bounded tests.
fn disambiguate_artifact_directories_with<I: Iterator<Item = u64>>(failure: &mut Error, ordinals: impl Fn() -> I) {
    let mut used = crate::HashSet::default();

    for artifact in failure.artifacts_mut() {
        let folded = artifact.directory.to_ascii_lowercase();
        if used.insert(folded) {
            continue;
        }

        let identity = format!(
            "{}\0{}\0{}\0{}\0{}\0{}",
            artifact.value["package"].as_str().unwrap_or_default(),
            artifact.value["target"].as_str().unwrap_or_default(),
            artifact.value["packageId"].as_str().unwrap_or_default(),
            artifact.value["executable"].as_str().unwrap_or_default(),
            artifact.value["kind"].as_str().unwrap_or_default(),
            artifact.value["test"].as_str().unwrap_or_default(),
        );

        let mut placed = false;
        for length in (INITIAL_DIGEST_LEN
            ..=
            // #[gamma::skip(literal.int_increment, reason = "starting at eight and stepping by four visits the same lengths through 64 whether the inclusive bound is 64 or 65")]
            64)
            .step_by(4)
        {
            let candidate = directory_with_digest(&artifact.directory, &identity, length);
            if used.insert(candidate.to_ascii_lowercase()) {
                artifact.directory = candidate;
                placed = true;
                break;
            }
        }

        if !placed {
            for ordinal in ordinals() {
                let candidate = directory_with_suffix(&artifact.directory, &format!("--{ordinal}"));
                if used.insert(candidate.to_ascii_lowercase()) {
                    artifact.directory = candidate;
                    break;
                }
            }
        }
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

const fn runner_name(nextest: bool) -> &'static str {
    if nextest { "nextest" } else { "libtest" }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod claim_tests {
    use super::*;

    #[test]
    fn binary_claims_advance_once_and_stop_at_the_inventory_end() {
        let binaries = [crate::testing::test_binary("first"), crate::testing::test_binary("second")];
        let next = AtomicUsize::new(0);
        for (expected, binary) in binaries.iter().enumerate() {
            let (index, claimed) = claim_binary(&next, &binaries).unwrap();
            assert_eq!(index, expected);
            assert_eq!(claimed.path, binary.path);
        }
        assert!(claim_binary(&next, &binaries).is_none());
        assert!(claim_binary(&AtomicUsize::new(0), &[]).is_none());
    }
}

#[cfg(all(test, not(miri)))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::cell::Cell;

    use super::*;

    #[test]
    fn an_empty_baseline_has_no_observations() {
        let work = Workspace::adopt("unused-empty-baseline".into(), "unused-empty-baseline-target".into());
        let baseline = measure_baseline(&work, &mut [], MemoryRequest::default(), 1, None, || {
            panic!("an empty inventory must not report any observation");
        })
        .unwrap();
        assert_eq!(baseline.tests, None);
        assert_eq!(baseline.elapsed, Duration::ZERO);
    }

    #[test]
    fn a_spawn_refusal_cancels_unassigned_binaries_before_joining_the_running_worker() {
        use std::sync::Barrier;

        // Queue one completion before blocking a second observation. Completion releases the worker
        // independently of cancellation, so a missing cancellation callback fails without deadlocking.
        let entered = Barrier::new(2);
        let release = Barrier::new(2);
        let cancelled = Cell::new(false);
        let work = Workspace::adopt("unused-cancelled-baseline".into(), "unused-cancelled-baseline-target".into());
        let binaries = vec![crate::testing::test_binary("unused"); 3];
        let observations = AtomicUsize::new(0);
        let mut completions = 0;
        let failure = sweep_binaries_admitting(
            Measurement {
                work: &work,
                budget: Duration::from_secs(30),
                request: MemoryRequest::default(),
                jobs: 2,
            },
            &binaries,
            |_, _, _| {
                if observations.fetch_add(1, Ordering::Relaxed) == 1 {
                    entered.wait();
                    release.wait();
                }
                Observation {
                    functions: None,
                    verdict: Verdict::Passed,
                    reach: super::super::verdict::ReachObservation::Unknown,
                    failure: None,
                    quiet: Duration::ZERO,
                    tests: Some(1),
                    peak: None,
                }
            },
            || {
                if completions == 0 {
                    release.wait();
                }
                completions += 1;
                assert!(
                    cancelled.get(),
                    "admission failure must cancel before collecting completed observations"
                );
            },
            |worker| {
                if worker == 1 {
                    entered.wait();
                    Err(std::io::Error::other("baseline worker spawn refused by a test"))
                } else {
                    Ok(())
                }
            },
            || {
                cancelled.set(true);
            },
        )
        .unwrap_err();
        assert_eq!(failure.message(), "could not start a baseline worker");
        assert_eq!(observations.load(Ordering::Relaxed), 2);
        assert_eq!(completions, 2);
    }

    #[test]
    fn refused_baseline_admission_returns_an_error_without_publishing_a_measurement() {
        let work = Workspace::adopt("unused-refused-baseline".into(), "unused-refused-baseline-target".into());
        let mut binaries = [crate::testing::test_binary("unused")];
        let mut failed = None;
        let cancelled = Cell::new(false);
        let failure = measure_within_reporting_retaining(
            Measurement {
                work: &work,
                budget: Duration::from_secs(30),
                request: MemoryRequest::default(),
                jobs: 1,
            },
            &mut binaries,
            |_, _, _| panic!("refused admission must not observe a binary"),
            Some(&mut failed),
            || panic!("refused admission has no completed binary"),
            |_worker| Err(std::io::Error::other("baseline admission refused")),
            || cancelled.set(true),
        )
        .unwrap_err();
        assert_eq!(failure.message(), "could not start a baseline worker");
        assert!(failed.is_none());
        assert!(cancelled.get());
    }

    #[test]
    fn recovered_native_baseline_wrapper_launches_exactly_the_requested_worker_width_even_for_an_empty_inventory() {
        let work = Workspace::adopt("never-read-native-baseline".into(), "never-written-native-baseline-target".into());
        let before = BASELINE_WORKERS.get();
        let measured = measure_baseline(&work, &mut [], MemoryRequest::default(), 3, None, || {
            panic!("an empty baseline has no completed binary");
        })
        .unwrap();
        assert_eq!(BASELINE_WORKERS.get() - before, 3);
        assert_eq!(measured.elapsed, Duration::ZERO);
        assert_eq!(measured.quiet, Duration::ZERO);
        assert_eq!(measured.tests, None);
        assert_eq!(measured.peak, None);
    }

    #[test]
    fn a_partial_stream_note_from_a_baseline_worker_reaches_the_parent() {
        crate::notes::alone(|| {
            let (_directory, work) = crate::testing::helper_workspace("baseline-worker-note", &[]);
            let binary = crate::testing::helper();

            let measured = sweep_binaries_with(
                &work,
                &[binary],
                Duration::from_secs(30),
                MemoryRequest::default(),
                1,
                |_work, _binary, _attempt| {
                    crate::notes::note("baseline binary produced a partial stream");

                    Observation {
                        functions: None,
                        verdict: Verdict::Passed,
                        reach: crate::exec::verdict::ReachObservation::Unknown,
                        failure: None,
                        quiet: Duration::ZERO,
                        tests: Some(1),
                        peak: None,
                    }
                },
                || {},
            )
            .expect("the baseline worker starts");

            assert_eq!(measured.len(), 1);
            assert!(
                crate::notes::drain().iter().any(|note| note.contains("partial")),
                "the worker's partial-stream diagnostic was lost"
            );
        });
    }

    /// Wraps an existing directory as a workspace whose "test binary" is `/bin/sh`.
    ///
    /// The script is passed as an argument rather than written to disk: a file made executable
    /// while other threads are forking can be refused with `ETXTBSY`, which would make these
    /// tests intermittently fail for a reason that has nothing to do with what they assert.
    #[cfg(unix)]
    fn harness(body: &str) -> (tempfile::TempDir, Workspace, Vec<TestBinary>) {
        let (directory, work) = crate::testing::shell_workspace("baseline", body);
        let binaries = vec![TestBinary {
            package: "subject".to_owned(),
            ..crate::testing::test_binary("/bin/sh")
        }];

        (directory, work, binaries)
    }

    fn diagnostic_harness() -> (tempfile::TempDir, Workspace, Vec<TestBinary>) {
        let (directory, work) = crate::testing::helper_workspace("baseline-diagnostic", &["exit:0"]);
        let binaries = vec![TestBinary {
            package: "subject".to_owned(),
            target: "unit".to_owned(),
            ..crate::testing::helper()
        }];

        (directory, work, binaries)
    }

    /// A suite that hangs before any mutant is applied stops the run.
    #[test]
    #[cfg(unix)]
    fn a_baseline_that_never_finishes_stops_the_run() {
        let (_directory, work, mut binaries) = harness("sleep 30");
        let failure = measure_within(&work, &mut binaries, Duration::from_millis(50), MemoryRequest::default(), 1)
            .expect_err("the baseline must fail");

        // Continuing would time out every mutant against a suite that never finishes and report a
        // perfect score built entirely out of false detections.
        let artifact = failure.artifact().expect("timeout record");
        assert_eq!(artifact.value["kind"], "timeout");
        assert!(artifact.value["lastObservedTest"].is_null());
    }

    /// A suite that is already failing stops the run, naming the test.
    #[test]
    #[cfg(unix)]
    fn a_red_baseline_stops_the_run_and_names_the_failing_test() {
        let (_directory, work, mut binaries) = harness(
            "echo 'test a::b ... FAILED'\n\
             echo 'assertion failed: left != right' >&2\n\
             exit 101",
        );
        let failure =
            measure_within(&work, &mut binaries, Duration::from_secs(30), MemoryRequest::default(), 1).expect_err("the baseline must fail");

        // Every verdict is a comparison against the baseline, so a red one makes every mutant
        // look killed by a failure that was there before mutation started.
        let message = failure.to_string();
        assert!(message.contains("1 baseline failure"), "{message}");
        assert!(!message.contains("a::b"), "{message}");

        let artifact = failure.artifact().expect("a baseline failure carries a durable record");

        assert_eq!(artifact.file_name, "failure.json");
        assert_eq!(artifact.value["package"], "subject");
        assert_eq!(artifact.value["executable"], binaries[0].path.as_str());
        assert_eq!(artifact.value["workingDirectory"], working_directory(&work, &binaries[0]).as_str());
        assert_eq!(artifact.value["test"], "a::b");
        assert_eq!(artifact.value["termination"]["kind"], "exitCode");
        assert_eq!(artifact.value["termination"]["value"], 101);
        assert!(
            artifact.value["environmentOverrides"]["set"].get("RUST_MIN_STACK").is_none(),
            "an inherited stack value must not be serialized"
        );
        assert_eq!(artifact.value["environmentOverrides"]["valuesOmitted"][0], "RUST_MIN_STACK");
        assert!(artifact.value["stdoutTail"].as_str().is_some_and(|text| text.contains("FAILED")));
        assert!(
            artifact.value["stderrTail"]
                .as_str()
                .is_some_and(|text| text.contains("assertion failed"))
        );
    }

    /// A green suite yields the elapsed time and the harness's own test count.
    #[test]
    #[cfg(unix)]
    fn a_green_baseline_reports_the_elapsed_time_and_the_test_count() {
        let (_directory, work, mut binaries) = harness("echo 'running 3 tests'\necho 'test a::b ... ok'\nexit 0");
        let baseline =
            measure_within(&work, &mut binaries, Duration::from_secs(30), MemoryRequest::default(), 1).expect("the baseline must pass");

        // The per-binary baseline is what apportions each mutant's budget, so it has to be
        // written back rather than merely totaled.
        assert_eq!(baseline.tests, Some(3));
        assert_eq!(binaries[0].tests, Some(3));
        assert!(binaries[0].baseline > Duration::ZERO);
    }

    /// A suite of several binaries is measured with as many running at once as the sweep will use,
    /// and the total it reports is the sum of the parts rather than the wall clock over them.
    ///
    /// Regression, issue-016. Measured one at a time on an idle machine, every budget derived from
    /// the baseline describes a machine the run never sees again — the sweep spends those budgets
    /// with `jobs` binaries contending for the same cores, and the mutants that lose the race are
    /// recorded as timeouts, which count as kills and inflate the score. Wall clock over a
    /// concurrent measurement would be wrong in the same direction for a different reason: a mutant
    /// runs its own binaries one after another, so the budget has to cover their sum.
    #[test]
    #[cfg(unix)]
    fn a_baseline_is_measured_at_the_concurrency_the_sweep_will_use() {
        let (_directory, work) = crate::testing::shell_workspace("baseline-jobs", "sleep 0.4\nexit 0");
        let mut binaries: Vec<TestBinary> = (0..4)
            .map(|_index| TestBinary {
                package: "subject".to_owned(),
                ..crate::testing::test_binary("/bin/sh")
            })
            .collect();

        let began = Instant::now();
        let mut completed = 0;
        let baseline = measure_within_reporting(&work, &mut binaries, Duration::from_secs(30), MemoryRequest::default(), 4, || {
            completed += 1;
        })
        .expect("the baseline passes");
        let wall = began.elapsed();

        let summed: Duration = binaries.iter().map(|binary| binary.baseline).sum();

        assert_eq!(baseline.elapsed, summed);
        assert_eq!(completed, binaries.len(), "each completed binary advances progress exactly once");
        assert!(binaries.iter().all(|binary| binary.baseline > Duration::ZERO));

        // Four four-hundred-millisecond sleeps run four at a time cannot take the 1.6 seconds a
        // serial measurement would; the reported total nevertheless has to be that sum.
        assert!(wall < summed, "wall {wall:?} against summed {summed:?}");
        assert!(
            baseline.wall < summed,
            "recorded wall {:?} against summed {summed:?}",
            baseline.wall
        );
        assert!(
            baseline.wall <= wall,
            "recorded wall {:?} against caller wall {wall:?}",
            baseline.wall
        );
    }

    #[test]
    fn baseline_progress_advances_once_for_every_finished_binary() {
        let (_directory, work) = crate::testing::helper_workspace("baseline-progress", &["exit:0"]);
        let mut binaries: Vec<TestBinary> = (0..3)
            .map(|_index| TestBinary {
                package: "subject".to_owned(),
                ..crate::testing::helper()
            })
            .collect();
        let mut completed = 0;

        let _baseline = measure_within_reporting(&work, &mut binaries, Duration::from_secs(30), MemoryRequest::default(), 2, || {
            completed += 1;
        })
        .expect("the baseline passes");

        assert_eq!(completed, binaries.len());
    }

    #[test]
    fn a_baseline_test_failure_is_not_retried() {
        let (_directory, work) = crate::testing::helper_workspace("baseline-no-retry", &["exit:0"]);
        let mut binaries = vec![TestBinary {
            package: "subject".to_owned(),
            target: "integration".to_owned(),
            ..crate::testing::helper()
        }];
        let attempts = AtomicUsize::new(0);

        let failure = measure_within_reporting_with(
            &work,
            &mut binaries,
            Duration::from_secs(30),
            MemoryRequest::default(),
            1,
            |_work, _binary, _attempt| {
                attempts.fetch_add(1, Ordering::Relaxed);

                Observation {
                    functions: None,
                    verdict: Verdict::Failed(Some("red".to_owned())),
                    reach: crate::exec::verdict::ReachObservation::Unknown,
                    failure: None,
                    quiet: Duration::ZERO,
                    tests: Some(1),
                    peak: None,
                }
            },
            || {},
        )
        .expect_err("the first failure rejects the baseline");

        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert_eq!(failure.artifact().expect("the failure is retained").value["test"], "red");
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn every_binary_settles_and_failures_get_distinct_artifacts() {
        let (_directory, work) = crate::testing::helper_workspace("baseline-aggregate", &["exit:0"]);
        let mut binaries: Vec<TestBinary> = ["pass-before", "red/package", "timed:package", "pass-after"]
            .into_iter()
            .map(|package| TestBinary {
                package: package.to_owned(),
                package_id: format!("path+file:///workspace/{package}#0.1.0"),
                target: "shared".to_owned(),
                ..crate::testing::helper()
            })
            .collect();
        let attempts = [AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)];

        let failure = measure_within_reporting_with(
            &work,
            &mut binaries,
            Duration::from_secs(30),
            MemoryRequest::default(),
            3,
            |_work, binary, _attempt| {
                let (index, verdict) = match binary.package.as_str() {
                    "pass-before" => (0, Verdict::Passed),
                    "red/package" => (1, Verdict::Failed(Some("red::case".to_owned()))),
                    "timed:package" => (2, Verdict::TimedOut),
                    "pass-after" => (3, Verdict::Passed),
                    other => panic!("unexpected package {other}"),
                };
                attempts[index].fetch_add(1, Ordering::Relaxed);
                Observation {
                    functions: None,
                    verdict,
                    reach: crate::exec::verdict::ReachObservation::Unknown,
                    failure: None,
                    quiet: Duration::ZERO,
                    tests: Some(1),
                    peak: None,
                }
            },
            || {},
        )
        .expect_err("terminal failures reject the baseline");

        assert_eq!(attempts.map(|count| count.load(Ordering::Relaxed)), [1, 1, 1, 1]);
        let message = failure.to_string();
        assert!(message.contains("2 baseline failures"), "{message}");
        assert!(!message.contains("red/package"), "{message}");
        assert!(!message.contains("timed:package"), "{message}");

        let artifacts = failure.artifacts();
        assert_eq!(artifacts.len(), 2);
        assert_ne!(artifacts[0].directory, artifacts[1].directory);
        assert_eq!(artifacts[0].directory, "baseline-failures/red_package/shared/tests/red_case");
        assert_eq!(artifacts[1].directory, "baseline-failures/timed_package/shared/timeout");
        assert_eq!(artifacts[0].value["kind"], "testFailure");
        assert_eq!(artifacts[1].value["kind"], "timeout");
    }

    #[test]
    fn a_resource_failure_does_not_claim_an_observed_test_caused_it() {
        let (_directory, work, binaries) = diagnostic_harness();
        let evidence = FailureEvidence {
            termination: None,
            failed_tests: vec!["first::case".to_owned(), "second::case".to_owned()],
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            output_truncated: false,
        };

        let failure = baseline_failure_error(
            &work,
            &binaries[0],
            Duration::from_secs(2),
            Duration::from_secs(1),
            &Verdict::TimedOut,
            Some(&evidence),
        );
        let artifact = failure.artifact().expect("timeout record");

        assert_eq!(failure.artifacts().len(), 1);
        assert_eq!(artifact.directory, "baseline-failures/subject/unit/timeout");
        assert!(artifact.value["test"].is_null());
        assert_eq!(artifact.value["observedFailedTests"], json!(["first::case", "second::case"]));
    }

    #[test]
    fn baseline_failure_artifacts_bound_the_failed_test_population() {
        let (_directory, work, binaries) = diagnostic_harness();
        let evidence = FailureEvidence {
            termination: None,
            failed_tests: (0..100).map(|index| format!("tests::case_{index:03}")).collect(),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            output_truncated: false,
        };

        let failure = baseline_failure_error(
            &work,
            &binaries[0],
            Duration::from_secs(1),
            Duration::from_secs(30),
            &Verdict::Failed(None),
            Some(&evidence),
        );

        assert_eq!(failure.artifacts().len(), 64);
        assert!(failure.artifacts().iter().all(|artifact| {
            artifact.value["observedFailedTests"]
                .as_array()
                .is_some_and(|tests| tests.len() == 64)
                && artifact.value["observedFailedTestsOmitted"] == 36
        }));
    }

    #[test]
    fn baseline_failure_artifact_limit_spans_test_binaries() {
        let (_directory, work, binaries) = diagnostic_harness();
        let second = TestBinary {
            target: "integration".to_owned(),
            ..binaries[0].clone()
        };
        let evidence = |prefix: &str| FailureEvidence {
            termination: None,
            failed_tests: (0..40).map(|index| format!("{prefix}::case_{index:03}")).collect(),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            output_truncated: false,
        };
        let mut aggregate = Error::new(String::new());
        let mut remaining = MAX_RECORDED_FAILED_TESTS;
        let mut omitted = 0;

        for (binary, evidence) in [(&binaries[0], evidence("first")), (&second, evidence("second"))] {
            append_baseline_failure(
                &mut aggregate,
                &mut remaining,
                &mut omitted,
                &work,
                binary,
                Duration::from_secs(1),
                Duration::from_secs(30),
                &Verdict::Failed(None),
                Some(&evidence),
            );
        }
        set_omitted_failed_test_count(&mut aggregate, omitted);

        assert_eq!(aggregate.artifacts().len(), MAX_RECORDED_FAILED_TESTS);
        assert_eq!(remaining, 0);
        assert_eq!(omitted, 16);
        assert!(
            aggregate
                .artifacts()
                .iter()
                .all(|artifact| artifact.value["observedFailedTestsOmitted"] == 16)
        );

        let timeout_evidence = FailureEvidence {
            termination: None,
            failed_tests: vec!["last::running".to_owned(), "last::failed".to_owned()],
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            output_truncated: false,
        };
        append_baseline_failure(
            &mut aggregate,
            &mut remaining,
            &mut omitted,
            &work,
            &binaries[0],
            Duration::from_secs(31),
            Duration::from_secs(30),
            &Verdict::TimedOut,
            Some(&timeout_evidence),
        );
        let timeout = aggregate
            .artifacts()
            .iter()
            .find(|artifact| artifact.value["kind"] == "timeout")
            .expect("a non-test failure remains outside the test-artifact budget");
        assert_eq!(timeout.value["observedFailedTests"], json!(["last::failed", "last::running"]));
        assert_eq!(timeout.value["observedFailedTestsOmitted"], 0);
    }

    #[test]
    fn a_baseline_collects_every_reported_failure_and_trailing_diagnostics() {
        let (_directory, work) = crate::testing::helper_workspace(
            "baseline-all-failures",
            &[
                "print:running 3 tests",
                "print:test first::case ... FAILED",
                "print:test passing::case ... ok",
                "print:test second::case ... FAILED",
                "print:failures:",
                "print:assertion details",
                "exit:101",
            ],
        );
        let mut binaries = vec![TestBinary {
            package: "subject".to_owned(),
            target: "integration".to_owned(),
            ..crate::testing::helper()
        }];

        let failure = measure_within_reporting(&work, &mut binaries, Duration::from_secs(30), MemoryRequest::default(), 1, || {})
            .expect_err("a red baseline is rejected");
        let artifacts = failure.artifacts();

        assert_eq!(artifacts.len(), 2);
        assert_eq!(artifacts[0].value["test"], "first::case");
        assert_eq!(artifacts[1].value["test"], "second::case");
        assert!(artifacts.iter().all(|artifact| {
            artifact.value["stdoutTail"]
                .as_str()
                .is_some_and(|output| output.contains("assertion details"))
        }));
    }

    #[test]
    fn readable_artifact_paths_disambiguate_sanitized_and_case_folded_collisions() {
        let (_directory, work, binaries) = diagnostic_harness();
        let evidence = FailureEvidence {
            termination: Some(super::super::verdict::Termination::ExitCode(101)),
            failed_tests: vec!["module::case".to_owned(), "module//case".to_owned(), "MODULE::CASE".to_owned()],
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            output_truncated: false,
        };
        let mut failure = baseline_failure_error(
            &work,
            &binaries[0],
            Duration::from_secs(1),
            Duration::from_secs(30),
            &Verdict::Failed(Some("module::case".to_owned())),
            Some(&evidence),
        );

        disambiguate_artifact_directories(&mut failure);

        let directories: Vec<&str> = failure.artifacts().iter().map(|artifact| artifact.directory.as_str()).collect();
        assert_eq!(directories[0], "baseline-failures/subject/unit/tests/MODULE_CASE");
        assert!(directories[1].starts_with("baseline-failures/subject/unit/tests/module_case--"));
        assert!(directories[2].starts_with("baseline-failures/subject/unit/tests/module_case--"));
        assert_eq!(
            directories
                .iter()
                .map(|directory| directory.to_ascii_lowercase())
                .collect::<crate::HashSet<_>>()
                .len(),
            directories.len()
        );
    }

    #[test]
    fn artifact_components_are_windows_safe_and_length_bounded() {
        let (_directory, _work, mut binaries) = diagnostic_harness();
        binaries[0].package = "CON".to_owned();
        binaries[0].target = "LPT1".to_owned();
        let test = "generated".repeat(32);
        let directory = baseline_artifact_directory(&binaries[0], "testFailure", Some(&test));
        let components: Vec<&str> = directory.split('/').collect();

        assert_eq!(&components[..4], &["baseline-failures", "_CON", "_LPT1", "tests"]);
        assert_eq!(components[4].len(), TEST_COMPONENT_CAP);
        assert!(
            components[4]
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        );
    }

    #[test]
    fn duplicate_readable_paths_from_distinct_binary_identities_do_not_overwrite() {
        let (_directory, work, binaries) = diagnostic_harness();
        let mut first = binaries[0].clone();
        first.package_id = "path+file:///first#0.1.0".to_owned();
        first.path = "first/unit".into();
        let mut second = binaries[0].clone();
        second.package_id = "path+file:///second#0.1.0".to_owned();
        second.path = "second/unit".into();
        let verdict = Verdict::Failed(Some("same::case".to_owned()));
        let mut aggregate = baseline_failure_error(&work, &first, Duration::from_secs(1), Duration::from_secs(30), &verdict, None);
        let mut other = baseline_failure_error(&work, &second, Duration::from_secs(1), Duration::from_secs(30), &verdict, None);
        aggregate.append_artifacts(&mut other);

        disambiguate_artifact_directories(&mut aggregate);

        assert_eq!(aggregate.artifacts()[0].directory, "baseline-failures/subject/unit/tests/same_case");
        assert!(
            aggregate.artifacts()[1]
                .directory
                .starts_with("baseline-failures/subject/unit/tests/same_case--")
        );
    }

    /// A red binary is reported whichever worker happened to reach it first.
    ///
    /// With more than one binary in flight the order results arrive in is the scheduler's business,
    /// so the failure a run reports is folded in the binaries' own order instead — otherwise the
    /// same red suite would name a different test from run to run.
    #[test]
    #[cfg(unix)]
    fn a_red_binary_is_reported_whatever_order_the_workers_finished_in() {
        let (_directory, work) = crate::testing::shell_workspace("baseline-order", "echo 'test a::b ... FAILED'\nexit 101");
        let mut binaries: Vec<TestBinary> = (0..4)
            .map(|_index| TestBinary {
                package: "subject".to_owned(),
                ..crate::testing::test_binary("/bin/sh")
            })
            .collect();

        let failure =
            measure_within(&work, &mut binaries, Duration::from_secs(30), MemoryRequest::default(), 4).expect_err("the baseline must fail");

        assert_eq!(failure.artifacts().len(), binaries.len());
        assert!(failure.artifacts().iter().all(|artifact| artifact.value["test"] == "a::b"));
    }

    /// A binary whose harness announced no tests records that, so nothing later mistakes it for a
    /// binary that could have convicted something.
    ///
    /// Regression, issue-011. Cargo emits a unit-test binary for every lib target whether or not it
    /// holds a test, so the existence of a binary says nothing; the announced count is the only
    /// evidence the run has that a package has no tests at all.
    #[test]
    #[cfg(unix)]
    fn a_binary_that_announced_no_tests_records_the_zero_rather_than_nothing() {
        let (_directory, work, mut binaries) = harness("echo 'running 0 tests'\nexit 0");
        let baseline =
            measure_within(&work, &mut binaries, Duration::from_secs(30), MemoryRequest::default(), 1).expect("the baseline passes");

        assert_eq!(binaries[0].tests, Some(0));
        assert_eq!(baseline.tests, Some(0));
    }

    /// A binary whose harness announces nothing still contributes its time.
    #[test]
    #[cfg(unix)]
    fn a_baseline_with_no_harness_count_still_measures_the_time() {
        let (_directory, work, mut binaries) = harness("echo 'custom harness'\nexit 0");
        let baseline =
            measure_within(&work, &mut binaries, Duration::from_secs(30), MemoryRequest::default(), 1).expect("the baseline must pass");

        // A custom harness is not a broken one; inventing a count would be worse than omitting it.
        assert_eq!(baseline.tests, None);
    }

    /// A suite that fails without ever printing a recognisable `test ... FAILED` line still stops
    /// the run, just without naming a specific test.
    ///
    /// A custom harness that exits non-zero has failed just as surely as one that names a test,
    /// and inventing a name for it would be worse than admitting the run only knows "a test" broke;
    /// a baseline stage that instead pressed on would judge every mutant against a suite that was
    /// already red for a reason nobody could see.
    #[test]
    #[cfg(unix)]
    fn a_baseline_that_fails_without_naming_a_test_still_stops_the_run() {
        let (_directory, work, mut binaries) = harness("exit 1");
        let failure =
            measure_within(&work, &mut binaries, Duration::from_secs(30), MemoryRequest::default(), 1).expect_err("the baseline must fail");

        let artifact = failure.artifact().expect("anonymous failure record");
        assert!(artifact.value["test"].is_null());
        assert!(artifact.directory.ends_with("/anonymous-failure"));
    }

    /// A baseline binary that outgrows the ceiling placed around the calibration itself is
    /// reported as such, not merely timed out or silently truncated.
    ///
    /// The baseline has no mutant to blame, so if this path were not wired up a runaway baseline
    /// would either hang the whole run past the timeout or, worse, get judged as if it were an
    /// ordinary passing suite while quietly starving the machine of memory.
    /// This workload relies on Linux's memory-backed `/dev/shm`; macOS breach detection is covered
    /// by the sampler tests in `cargo-gamma-process`.
    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_baseline_binary_that_outgrows_its_ceiling_is_reported_as_such() {
        if crate::testing::without_memory_support("a baseline measuring the suite's memory") {
            return;
        }

        let fill = format!("/dev/shm/gamma-baseline.{}", std::process::id());
        let (_directory, work, mut binaries) = harness(&format!("dd if=/dev/zero of={fill} bs=1M count=512 2>/dev/null"));
        let request = MemoryRequest {
            calibrating: true,
            meter: true,
            limit: Some(32 * 1024 * 1024),
        };

        let failure = measure_within(&work, &mut binaries, Duration::from_mins(1), request, 1)
            .expect_err("a baseline that outgrows its ceiling must be reported, not merely timed out");

        let _removed = std::fs::remove_file(&fill);

        assert_eq!(
            failure.artifact().expect("memory failure record").value["guidance"],
            "Raise `--baseline-memory-limit` if this workload is expected."
        );
    }

    /// A host that cannot install the memory accounting a metered baseline asked for stops the
    /// run rather than measure the suite unprotected.
    ///
    /// Reporting a "green" baseline that was never actually metered would mean every mutant
    /// afterwards is silently compared against an unprotected run, hiding the exact failure mode
    /// the ceiling was meant to catch.
    #[test]
    #[cfg(unix)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn an_undelegated_host_stops_a_metered_baseline_rather_than_measure_it_unprotected() {
        if crate::exec::memory::support().is_ok() {
            return;
        }

        let (_directory, work, mut binaries) = harness("exit 0");
        let request = MemoryRequest {
            calibrating: true,
            meter: true,
            limit: None,
        };

        let failure = measure_within(&work, &mut binaries, Duration::from_secs(30), request, 1)
            .expect_err("a host that cannot meter memory must not measure a baseline unprotected");

        let artifact = failure.artifact().expect("infrastructure failure record");
        assert!(
            artifact.value["reason"].as_str().is_some_and(|reason| reason.contains("cgroup")),
            "{artifact:?}"
        );
    }

    /// A metered baseline writes each binary's peak back, which is what a ceiling is derived from.
    #[test]
    #[cfg(unix)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_metered_baseline_records_what_each_binary_used() {
        if crate::testing::without_memory_support("a baseline measuring the suite's memory") {
            return;
        }

        let (_directory, work, mut binaries) = harness("dd if=/dev/zero of=/dev/null bs=1M count=32 2>/dev/null\nexit 0");
        let request = MemoryRequest {
            calibrating: true,
            meter: true,
            limit: None,
        };
        let baseline = measure_within(&work, &mut binaries, Duration::from_secs(30), request, 1).expect("the baseline must pass");

        // A ceiling is derived per binary, so the per-binary figure has to be written back and not
        // merely totaled; a run that only kept the total would bound every binary by the largest.
        assert!(binaries[0].peak.is_some(), "{:?}", binaries[0].peak);
        assert_eq!(baseline.peak, binaries[0].peak);
    }

    /// A baseline that outgrows its own explicit ceiling retains both measured numbers.
    #[test]
    fn a_baseline_that_outgrows_its_ceiling_names_the_ceiling() {
        let (_directory, work, binaries) = diagnostic_harness();
        let failure = baseline_failure_error(
            &work,
            &binaries[0],
            Duration::from_secs(1),
            Duration::from_secs(30),
            &Verdict::MemoryLimit {
                peak: Some(300 * 1024 * 1024),
                limit: 256 * 1024 * 1024,
            },
            None,
        );
        let artifact = failure.artifact().expect("the memory failure is retained");

        assert_eq!(artifact.value["memoryLimitBytes"], 256 * 1024 * 1024);
        assert_eq!(artifact.value["peakBytes"], 300 * 1024 * 1024);
        assert_eq!(artifact.directory, "baseline-failures/subject/unit/out-of-memory");
    }

    #[test]
    fn a_baseline_timeout_names_the_binary_that_stopped_progress() {
        let (_directory, work, binaries) = diagnostic_harness();
        let evidence = FailureEvidence {
            termination: None,
            failed_tests: Vec::new(),
            stdout_tail: "\u{1b}[31mred\u{1b}[0m".to_owned(),
            stderr_tail: String::new(),
            output_truncated: false,
        };
        let failure = baseline_failure_error(
            &work,
            &binaries[0],
            Duration::from_secs(10),
            Duration::from_mins(10),
            &Verdict::TimedOut,
            Some(&evidence),
        );
        let artifact = failure.artifact().expect("a baseline timeout carries a durable record");

        assert_eq!(artifact.directory, "baseline-failures/subject/unit/timeout");
        assert_eq!(artifact.value["budgetMs"], 600_000);
        assert_eq!(artifact.value["stdoutTail"], "\\e[31mred\\e[0m");
    }

    #[test]
    fn every_baseline_failure_variant_has_a_complete_distinct_durable_contract() {
        let (_directory, work, binaries) = diagnostic_harness();
        let cases = [
            (
                Verdict::Failed(Some("case::failed".to_owned())),
                "testFailure",
                Some("case::failed"),
                None,
                None,
            ),
            (
                Verdict::Flaky(Some("case::flaky".to_owned())),
                "testFailure",
                Some("case::flaky"),
                None,
                None,
            ),
            (
                Verdict::TestEnumerationFailed("enumerator refused".to_owned()),
                "enumerationFailure",
                None,
                Some("enumerator refused"),
                None,
            ),
            (
                Verdict::TimedOut,
                "timeout",
                None,
                Some("the test binary exceeded its baseline time budget"),
                None,
            ),
            (
                Verdict::Stalled(Some("case::last".to_owned())),
                "stall",
                None,
                Some("the test binary stopped reporting progress"),
                None,
            ),
            (
                Verdict::MemoryLimit {
                    peak: Some(300),
                    limit: 200,
                },
                "memoryLimit",
                None,
                Some("the test workload exceeded its configured baseline memory ceiling"),
                Some(200),
            ),
            (
                Verdict::Unmetered("meter unavailable".to_owned()),
                "infrastructureFailure",
                None,
                Some("meter unavailable"),
                None,
            ),
            (
                Verdict::Unjudged("host refused".to_owned()),
                "infrastructureFailure",
                None,
                Some("host refused"),
                None,
            ),
        ];

        for (verdict, kind, test, reason, limit) in cases {
            let failure = baseline_failure_error(
                &work,
                &binaries[0],
                Duration::from_millis(1_234),
                Duration::from_millis(5_678),
                &verdict,
                None,
            );
            let artifact = &failure.artifact().expect("every baseline failure is durable").value;

            assert_eq!(artifact["schemaVersion"], 1);
            assert_eq!(artifact["kind"], kind);
            assert_eq!(artifact["package"], binaries[0].package);
            assert_eq!(artifact["target"], binaries[0].target);
            assert_eq!(artifact["runner"], "libtest");
            assert_eq!(artifact["test"].as_str(), test);
            assert_eq!(artifact["reason"].as_str(), reason);
            assert_eq!(artifact["memoryLimitBytes"].as_u64(), limit);
            assert_eq!(artifact["elapsedMs"], 1_234);
            assert_eq!(artifact["budgetMs"], 5_678);
            assert_eq!(artifact["stdoutTail"], "");
            assert_eq!(artifact["stderrTail"], "");
            assert_eq!(artifact["outputTruncated"], false);
            assert!(failure.to_string().is_empty(), "{failure}");

            match verdict {
                Verdict::Stalled(_) => assert_eq!(artifact["lastObservedTest"], "case::last"),
                Verdict::MemoryLimit { .. } => assert_eq!(artifact["peakBytes"], 300),
                _ => {
                    assert!(artifact["lastObservedTest"].is_null());
                    assert!(artifact["peakBytes"].is_null());
                }
            }
        }
    }

    #[test]
    fn unfinished_baseline_confirmations_do_not_fabricate_failed_test_evidence() {
        let work = scripted_workspace();
        let binary = crate::testing::test_binary("never-launched-unfinished-baseline");
        for (test, reason) in [
            (Some("case::unfinished".to_owned()), "exceeded its time budget"),
            (None, "stopped reporting progress"),
        ] {
            let failure = baseline_failure_error(
                &work,
                &binary,
                Duration::ZERO,
                Duration::from_secs(1),
                &Verdict::Unconfirmed(test, reason),
                None,
            );
            let artifact = &failure
                .artifact()
                .expect("baseline infrastructure failures carry a durable record")
                .value;
            assert_eq!(artifact["kind"], "infrastructureFailure");
            assert_eq!(artifact["reason"], reason);
            assert!(artifact["test"].is_null());
            assert_eq!(artifact["observedFailedTests"], json!([]));
            assert!(artifact["lastObservedTest"].is_null());
            assert!(artifact["peakBytes"].is_null());
        }
    }

    #[test]
    fn runner_names_are_distinct_and_complete() {
        assert_eq!(runner_name(false), "libtest");
        assert_eq!(runner_name(true), "nextest");
    }

    #[test]
    fn baseline_folding_preserves_every_observation_field_and_attempt_contract() {
        let work = scripted_workspace();
        let mut binaries = vec![
            TestBinary {
                package: "subject".to_owned(),
                target: "first".to_owned(),
                ..crate::testing::test_binary("first")
            },
            TestBinary {
                package: "subject".to_owned(),
                target: "second".to_owned(),
                ..crate::testing::test_binary("second")
            },
        ];
        let completed = AtomicUsize::new(0);

        let baseline = measure_within_reporting_with(
            &work,
            &mut binaries,
            Duration::from_secs(17),
            MemoryRequest {
                calibrating: true,
                meter: true,
                limit: Some(999),
            },
            2,
            |_work, binary, attempt| {
                assert!(attempt.active.is_none());
                assert_eq!(attempt.timeout, Some(Duration::from_secs(17)));
                assert_eq!(attempt.stall, Stall::NONE);
                assert_eq!(attempt.request.limit, Some(999));
                assert!(matches!(attempt.only, Only::All));

                if binary.target == "first" {
                    Observation {
                        functions: None,
                        verdict: Verdict::Passed,
                        reach: crate::exec::verdict::ReachObservation::Unknown,
                        failure: None,
                        quiet: Duration::from_secs(3),
                        tests: Some(4),
                        peak: Some(100),
                    }
                } else {
                    Observation {
                        functions: None,
                        verdict: Verdict::Passed,
                        reach: crate::exec::verdict::ReachObservation::Unknown,
                        failure: None,
                        quiet: Duration::from_secs(7),
                        tests: Some(6),
                        peak: Some(300),
                    }
                }
            },
            || {
                completed.fetch_add(1, Ordering::Relaxed);
            },
        )
        .expect("both observations pass");

        assert_eq!(completed.load(Ordering::Relaxed), 2);
        assert_eq!(baseline.tests, Some(10));
        assert_eq!(baseline.peak, Some(300));
        assert_eq!(baseline.quiet, Duration::from_secs(7));
        assert_eq!(baseline.elapsed, binaries.iter().map(|binary| binary.baseline).sum());
        assert_eq!(binaries[0].tests, Some(4));
        assert_eq!(binaries[1].tests, Some(6));
        assert_eq!(binaries[0].peak, Some(100));
        assert_eq!(binaries[1].peak, Some(300));
    }

    #[test]
    fn the_public_baseline_adapter_spawns_the_requested_two_workers() {
        let work = scripted_workspace();
        let mut binaries = [crate::testing::test_binary("first"), crate::testing::test_binary("second")];
        let before = BASELINE_WORKERS.get();
        let mut completed = 0;
        let baseline = measure_baseline_with(
            &work,
            &mut binaries,
            MemoryRequest::default(),
            2,
            None,
            || completed += 1,
            |observed_work, binary, attempt| {
                assert!(core::ptr::eq(observed_work, &raw const work));
                assert!(["first", "second"].contains(&binary.path.as_str()));
                assert_eq!(attempt.timeout, Some(BASELINE_BUDGET));
                assert!(attempt.active.is_none());
                Observation {
                    functions: Some(crate::HashSet::from_iter([7, 11])),
                    verdict: Verdict::Passed,
                    reach: crate::exec::verdict::ReachObservation::Unknown,
                    failure: None,
                    quiet: Duration::ZERO,
                    tests: Some(1),
                    peak: None,
                }
            },
        )
        .expect("both scripted observations complete successfully");
        assert_eq!(
            BASELINE_WORKERS.get() - before,
            2,
            "the public jobs argument must reach actual worker creation"
        );
        assert_eq!(completed, 2);
        assert_eq!(baseline.tests, Some(2));
        assert!(
            binaries
                .iter()
                .all(|binary| binary.functions == Some(crate::HashSet::from_iter([7, 11])))
        );
    }

    #[test]
    fn the_public_baseline_adapter_retains_the_measured_partial_baseline_on_a_scripted_failure() {
        let work = scripted_workspace();
        let mut binaries = [crate::testing::test_binary("subject")];
        let mut retained = None;
        let completed = std::cell::Cell::new(0);
        let failure = measure_baseline_with(
            &work,
            &mut binaries,
            MemoryRequest::default(),
            2,
            Some(&mut retained),
            || completed.set(completed.get() + 1),
            |_, _, attempt| {
                assert_eq!(attempt.timeout, Some(BASELINE_BUDGET));
                Observation {
                    functions: None,
                    verdict: Verdict::Failed(Some("subject::broken".into())),
                    reach: crate::exec::verdict::ReachObservation::Unknown,
                    failure: Some(FailureEvidence {
                        termination: None,
                        failed_tests: vec!["subject::broken".into()],
                        stdout_tail: String::new(),
                        stderr_tail: String::new(),
                        output_truncated: false,
                    }),
                    quiet: Duration::ZERO,
                    tests: Some(4),
                    peak: None,
                }
            },
        )
        .expect_err("a failing unmodified harness observation must still stop the run");
        let retained = retained.expect("the caller explicitly requested failure measurements before diagnostics return");
        assert_eq!(completed.get(), 1);
        assert_eq!(retained.tests, Some(4));
        assert_eq!(retained.elapsed, binaries[0].baseline);
        assert_eq!(failure.artifacts().len(), 1);
        assert_eq!(failure.artifacts()[0].value["test"], "subject::broken");
        assert_eq!(failure.artifacts()[0].value["observedFailedTestsOmitted"], 0);
    }

    #[test]
    fn a_reported_zero_peak_is_not_replaced_with_a_nonzero_default() {
        let work = scripted_workspace();
        let mut binaries = [crate::testing::test_binary("subject")];
        let baseline = measure_baseline_with(
            &work,
            &mut binaries,
            MemoryRequest::default(),
            1,
            None,
            || {},
            |_, _, _| Observation {
                functions: None,
                verdict: Verdict::Passed,
                reach: crate::exec::verdict::ReachObservation::Unknown,
                failure: None,
                quiet: Duration::ZERO,
                tests: Some(0),
                peak: Some(0),
            },
        )
        .unwrap();
        assert_eq!(baseline.peak, Some(0));
        assert_eq!(binaries[0].peak, Some(0));
    }

    #[test]
    fn a_two_worker_baseline_sweep_launches_both_workers_and_preserves_positional_results() {
        let work = scripted_workspace();
        let binaries = [
            TestBinary {
                target: "first".into(),
                ..crate::testing::test_binary("first")
            },
            TestBinary {
                target: "second".into(),
                ..crate::testing::test_binary("second")
            },
        ];
        let entered = std::sync::Mutex::new(0_usize);
        let before = BASELINE_WORKERS.get();
        let completed = std::cell::Cell::new(0);
        let observations = sweep_binaries_with(
            &work,
            &binaries,
            Duration::from_secs(17),
            MemoryRequest::default(),
            2,
            |_work, binary, attempt| {
                assert_eq!(attempt.timeout, Some(Duration::from_secs(17)));
                {
                    let mut count = entered.lock().unwrap();
                    *count += 1;
                }

                Observation {
                    functions: None,
                    verdict: Verdict::Passed,
                    reach: crate::exec::verdict::ReachObservation::Unknown,
                    failure: None,
                    quiet: Duration::ZERO,
                    tests: Some(if binary.target == "first" { 1 } else { 2 }),
                    peak: None,
                }
            },
            || completed.set(completed.get() + 1),
        )
        .expect("both baseline workers start");
        let entered = *entered.lock().unwrap();
        assert_eq!(BASELINE_WORKERS.get() - before, 2);
        assert_eq!(completed.get(), 2);
        assert_eq!(entered, 2);
        for (index, observation) in observations.into_iter().enumerate() {
            let (_duration, observation) = observation.unwrap();
            assert_eq!(observation.tests, Some(index + 1));
            assert!(matches!(observation.verdict, Verdict::Passed));
        }
    }

    #[test]
    fn a_second_worker_spawn_refusal_returns_an_error_after_joining_started_workers() {
        let work = scripted_workspace();
        let before = BASELINE_WORKERS.get();
        let mut admitted = Vec::new();
        let error = sweep_binaries_admitting(
            Measurement {
                work: &work,
                budget: Duration::from_secs(1),
                request: MemoryRequest::default(),
                jobs: 3,
            },
            &[],
            |_, _, _| panic!("the empty population has no observations"),
            || {},
            |worker| {
                admitted.push(worker);
                if worker == 1 {
                    Err(std::io::Error::other("baseline worker spawn refused by a test"))
                } else {
                    Ok(())
                }
            },
            || {},
        )
        .expect_err("the second worker cannot be started");
        assert_eq!(error.message(), "could not start a baseline worker");
        assert!(error.to_string().contains("baseline worker spawn refused"), "{error}");
        assert_eq!(admitted, [0, 1]);
        assert_eq!(BASELINE_WORKERS.get() - before, 2, "a refused launch stops further launch attempts");
    }

    #[test]
    fn zero_jobs_still_measures_each_binary_once() {
        let work = scripted_workspace();
        let mut binaries = ["first", "second", "third"].map(|target| TestBinary {
            target: target.into(),
            ..crate::testing::test_binary("unused")
        });
        let seen = std::sync::Mutex::new(Vec::new());
        let before = BASELINE_WORKERS.get();
        let baseline = measure_within_reporting_with(
            &work,
            &mut binaries,
            Duration::from_secs(1),
            MemoryRequest::default(),
            0,
            |_, binary, _| {
                let mut seen = seen.lock().unwrap();
                assert!(!seen.contains(&binary.target), "one binary cannot consume multiple baseline slots");
                seen.push(binary.target.clone());
                Observation {
                    functions: None,
                    verdict: Verdict::Passed,
                    reach: super::super::verdict::ReachObservation::Unknown,
                    failure: None,
                    quiet: Duration::ZERO,
                    tests: Some(1),
                    peak: None,
                }
            },
            || {},
        )
        .unwrap();
        assert_eq!(BASELINE_WORKERS.get() - before, 1);
        assert_eq!(*seen.lock().unwrap(), ["first", "second", "third"]);
        assert_eq!(baseline.tests, Some(3));
    }

    #[test]
    fn a_first_worker_refusal_is_returned_without_panicking() {
        let work = scripted_workspace();
        let mut admitted = Vec::new();
        let error = sweep_binaries_admitting(
            Measurement {
                work: &work,
                budget: Duration::from_secs(1),
                request: MemoryRequest::default(),
                jobs: 1,
            },
            &[],
            |_, _, _| panic!("a refused worker cannot observe a binary"),
            || panic!("a refused worker cannot complete a measurement"),
            |worker| {
                admitted.push(worker);
                Err(std::io::Error::other("baseline worker spawn refused by a test"))
            },
            || {},
        )
        .unwrap_err();
        assert_eq!(error.message(), "could not start a baseline worker");
        assert!(error.to_string().contains("baseline worker spawn refused"), "{error}");
        assert_eq!(admitted, [0]);
    }

    fn scripted_workspace() -> Workspace {
        let root = camino::Utf8PathBuf::from(if cfg!(windows) {
            "C:/controlled-workspace"
        } else {
            "/controlled-workspace"
        });
        let mut work = Workspace::adopt(root.clone(), root.join("target"));
        work.set_launch(super::super::loader::Launch {
            loader: None,
            stack: "16777216".into(),
        });
        work
    }

    #[test]
    fn completed_measurements_are_distinct_from_missing_baselines() {
        assert_eq!(measured_duration(Duration::ZERO), Duration::from_nanos(1));
        assert_eq!(measured_duration(Duration::from_millis(1)), Duration::from_millis(1));
    }

    #[test]
    fn retained_evidence_truth_table_deduplicates_before_applying_either_budget() {
        for is_test_failure in [false, true] {
            for limit in [0, 1, 2, 5, 64, 65] {
                for size in [0, 1, 4, 70] {
                    let ordered: Vec<String> = (0..size).map(|index| format!("case::{index:03}")).collect();
                    let inputs: Vec<String> = ordered.iter().rev().chain(ordered.iter()).cloned().collect();
                    let actual = retain_failed_test_evidence(inputs, is_test_failure, limit);
                    let selected: Vec<String> = ordered.iter().take(if is_test_failure { limit } else { 64 }).cloned().collect();
                    let observed = if is_test_failure { size.max(1) } else { size };
                    let retained = if is_test_failure {
                        if selected.is_empty() {
                            usize::from(limit > 0)
                        } else {
                            selected.len()
                        }
                    } else {
                        0
                    };
                    let omitted = if is_test_failure { observed - retained } else { 0 };
                    let artifact_omitted = if is_test_failure { omitted } else { observed - selected.len() };
                    assert_eq!(
                        actual,
                        (selected, retained, omitted, artifact_omitted),
                        "test={is_test_failure}, limit={limit}, size={size}"
                    );
                }
            }
        }
    }

    #[test]
    fn unknown_failed_tests_obey_zero_and_one_artifact_limits_and_resource_omissions_stay_separate() {
        let (_directory, work, binaries) = diagnostic_harness();
        for limit in [0, 1, 2] {
            let (failure, retained, omitted) = baseline_failure_error_with_limit(
                &work,
                &binaries[0],
                Duration::ZERO,
                Duration::from_secs(1),
                &Verdict::Failed(None),
                None,
                limit,
            );
            assert_eq!(failure.artifacts().len(), usize::from(limit > 0));
            assert_eq!(retained, usize::from(limit > 0));
            assert_eq!(omitted, usize::from(limit == 0));
            for artifact in failure.artifacts() {
                assert_eq!(artifact.file_name, "failure.json");
                assert!(artifact.value["test"].is_null());
            }
        }
        let mut failure = Error::new(String::new())
            .with_nested_artifact(
                "baseline-failures/a/b/test".to_owned(),
                "failure.json",
                json!({"kind":"testFailure","observedFailedTestsOmitted":1}),
            )
            .with_nested_artifact(
                "baseline-failures/a/b/timeout".to_owned(),
                "failure.json",
                json!({"kind":"timeout","observedFailedTestsOmitted":2}),
            );
        set_omitted_failed_test_count(&mut failure, 7);
        assert_eq!(failure.artifacts()[0].value["observedFailedTestsOmitted"], 7);
        assert_eq!(failure.artifacts()[1].value["observedFailedTestsOmitted"], 2);
    }

    #[test]
    fn artifact_names_pin_categories_sanitization_reserved_names_caps_and_suffixes() {
        for (kind, expected) in [
            ("timeout", "timeout"),
            ("memoryLimit", "out-of-memory"),
            ("enumerationFailure", "enumeration-failure"),
            ("stall", "stall"),
            ("infrastructureFailure", "environment-failure"),
            ("unknown", "anonymous-failure"),
        ] {
            assert_eq!(failure_category(kind), expected);
        }
        for (input, cap, expected) in [
            ("", 32, "_"),
            ("a!!!b????c", 32, "a_b_c"),
            ("-__a", 32, "-__a"),
            ("界界", 32, "_"),
            ("abcd", 2, "ab"),
            ("a", 0, "a"),
            ("CON", 2, "CO"),
        ] {
            assert_eq!(filesystem_component(input, cap), expected);
        }
        for reserved in ["CON", "con", "PrN", "AUX", "nul"] {
            assert_eq!(filesystem_component(reserved, 32), format!("_{reserved}"));
        }
        for prefix in ["COM", "com", "LPT", "lpt"] {
            for digit in 1..=9 {
                let reserved = format!("{prefix}{digit}");
                assert!(is_reserved_windows_name(&reserved));
                assert_eq!(filesystem_component(&reserved, 32), format!("_{reserved}"));
            }
            for suffix in ["0", "10", "x", ""] {
                assert!(!is_reserved_windows_name(&format!("{prefix}{suffix}")));
            }
        }
        let binary = TestBinary {
            package: "p".repeat(40),
            target: "t".repeat(40),
            ..crate::testing::test_binary("binary")
        };
        assert_eq!(
            baseline_artifact_directory(&binary, "stall", None),
            format!("baseline-failures/{}/{}/stall", "p".repeat(32), "t".repeat(32))
        );
        assert_eq!(
            baseline_artifact_directory(&binary, "testFailure", Some(&"x".repeat(70))),
            format!("baseline-failures/{}/{}/tests/{}", "p".repeat(32), "t".repeat(32), "x".repeat(56))
        );
        let directory = format!("baseline-failures/p/t/tests/{}", "x".repeat(56));
        assert_eq!(
            directory_with_suffix(&directory, "--2"),
            format!("baseline-failures/p/t/tests/{}--2", "x".repeat(53))
        );
        let digest = blake3::hash(b"identity").to_hex().to_string();
        for length in [0, 8, 20, 64, 80] {
            let suffix = format!("--{}", &digest[..length.min(64)]);
            assert_eq!(
                directory_with_digest(&directory, "identity", length),
                format!(
                    "baseline-failures/p/t/tests/{}{suffix}",
                    "x".repeat(56usize.saturating_sub(suffix.len()))
                )
            );
        }
        assert_eq!(duration_ms(Duration::ZERO), 0);
        assert_eq!(duration_ms(Duration::from_nanos(999_999)), 0);
        assert_eq!(duration_ms(Duration::from_millis(17)), 17);
        assert_eq!(duration_ms(Duration::from_secs(u64::MAX)), u64::MAX);
    }

    #[test]
    fn collision_resolution_exhausts_digest_prefixes_before_ordinal_fallback_and_avoids_case_aliases() {
        crate::testing::within(Duration::from_secs(20), "artifact collision resolution", || {
            let original = "baseline-failures/p/t/tests/leaf";
            let values =
                json!({"package":"package","target":"target","packageId":"id","executable":"path","kind":"testFailure","test":"test"});
            let identity = "package\0target\0id\0path\0testFailure\0test";
            let digest = blake3::hash(identity.as_bytes()).to_hex().to_string();
            for mode in [0, 1, 2] {
                let ordinal_fallback = mode > 0;
                let mut failure =
                    Error::new(String::new()).with_nested_artifact(original.to_ascii_uppercase(), "failure.json", values.clone());
                for length in (8..=64).step_by(4) {
                    if length == 64 && !ordinal_fallback {
                        continue;
                    }
                    let suffix = format!("--{}", &digest[..length]);
                    let keep = 56usize.saturating_sub(suffix.len());
                    let leaf = &"leaf"[.."leaf".len().min(keep)];
                    let blocked = format!("baseline-failures/p/t/tests/{leaf}{suffix}");
                    failure = failure.with_nested_artifact(blocked.to_ascii_uppercase(), "failure.json", values.clone());
                }
                if mode == 2 {
                    failure = failure.with_nested_artifact(format!("{original}--2").to_ascii_uppercase(), "failure.json", values.clone());
                }
                failure = failure.with_nested_artifact(original.to_owned(), "failure.json", values.clone());
                disambiguate_artifact_directories(&mut failure);
                let directories: Vec<String> = failure.artifacts().iter().map(|artifact| artifact.directory.clone()).collect();
                assert_eq!(
                    directories
                        .iter()
                        .map(|directory| directory.to_ascii_lowercase())
                        .collect::<crate::HashSet<_>>()
                        .len(),
                    directories.len()
                );
                let expected = if mode == 2 {
                    "baseline-failures/p/t/tests/leaf--3".to_owned()
                } else if ordinal_fallback {
                    "baseline-failures/p/t/tests/leaf--2".to_owned()
                } else {
                    format!("baseline-failures/p/t/tests/--{digest}")
                };
                assert_eq!(directories.last(), Some(&expected));
            }
        });
    }

    #[test]
    fn failing_baseline_retains_aggregate_telemetry_and_reports_the_exact_singular_failure() {
        let (_directory, work, mut binaries) = diagnostic_harness();
        let mut failed = None;
        let mut completed = 0;
        let failure = measure_within_reporting_retaining(
            Measurement {
                work: &work,
                budget: Duration::from_secs(17),
                request: MemoryRequest::default(),
                jobs: 1,
            },
            &mut binaries,
            |_, _, _| Observation {
                functions: None,
                verdict: Verdict::Failed(None),
                reach: crate::exec::verdict::ReachObservation::Unknown,
                failure: None,
                quiet: Duration::from_secs(3),
                tests: Some(4),
                peak: Some(100),
            },
            Some(&mut failed),
            || completed += 1,
            |_worker| Ok(()),
            || {},
        )
        .expect_err("a non-passing baseline retains its measurement");
        assert_eq!(completed, 1);
        assert_eq!(
            failure.to_string(),
            "baseline measurement failed with 1 baseline failure; see the generated baseline-failure files for details"
        );
        assert_eq!(failure.artifacts().len(), 1);
        let measured = failed.expect("failed calibration is retained for diagnostics");
        assert_eq!(measured.tests, Some(4));
        assert_eq!(measured.quiet, Duration::from_secs(3));
        assert_eq!(measured.peak, Some(100));
        assert_eq!(measured.elapsed, binaries[0].baseline);
        assert_eq!(failure.artifacts()[0].file_name, "failure.json");
        assert_eq!(failure.artifacts()[0].value["observedFailedTestsOmitted"], 0);
        let mut duplicates = vec![binaries[0].clone(), binaries[0].clone()];
        let observations = AtomicUsize::new(0);
        let failure = measure_within_reporting_retaining(
            Measurement {
                work: &work,
                budget: Duration::from_secs(17),
                request: MemoryRequest::default(),
                jobs: 1,
            },
            &mut duplicates,
            |_, _, _| {
                let count = if observations.fetch_add(1, Ordering::Relaxed) == 0 { 2 } else { 65 };
                Observation {
                    functions: None,
                    verdict: Verdict::Failed(None),
                    reach: crate::exec::verdict::ReachObservation::Unknown,
                    failure: Some(FailureEvidence {
                        termination: None,
                        failed_tests: (0..count).map(|index| format!("case::{index:03}")).collect(),
                        stdout_tail: String::new(),
                        stderr_tail: String::new(),
                        output_truncated: false,
                    }),
                    quiet: Duration::ZERO,
                    tests: Some(count),
                    peak: None,
                }
            },
            None,
            || {},
            |_worker| Ok(()),
            || {},
        )
        .expect_err("failed-test cap is campaign-wide");
        assert_eq!(failure.artifacts().len(), 64);
        assert!(
            failure
                .artifacts()
                .iter()
                .all(|artifact| artifact.value["observedFailedTestsOmitted"] == 3)
        );
        assert_eq!(
            failure
                .artifacts()
                .iter()
                .map(|artifact| artifact.directory.to_ascii_lowercase())
                .collect::<crate::HashSet<_>>()
                .len(),
            64
        );
    }
}
