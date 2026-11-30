// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The opt-in pass that measures `const fn` mutants as direct source edits.
//!
//! A const context cannot hold the runtime guard every other mutant is wrapped in, so these
//! mutants never enter the guarded schema. Each one is spliced into the scratch tree by itself,
//! built, run against the suite, and then removed before the next begins. That is a build per
//! mutant rather than a build per run, which is why the whole pass is off unless `--const-fns`
//! asks for it.
//!
//! Only one edit is ever present, and nothing here sets `GAMMA_ACTIVE`: the edit is the mutation.

use core::ops::Range;
use core::time::Duration;
use std::time::Instant;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_gamma_process::MemoryRequest;

use super::cargo_options::BuildLimits;
use super::config::Config;
use super::events::Events;
use super::measure::restrict_scope_binaries;
use super::memory::MemoryPolicy;
use super::stall::Stall;
use super::test_binary::{TestBinary, TestScope, reaches, reaching_packages, test_binaries_with_linkage};
use super::verdict::{Attempt, Only, Verdict, observe};
use super::workspace::Workspace;
use crate::Result;
use crate::discover::{Killer, Plan};
use crate::error::error;
use crate::model::Outcome;
use crate::ops::collect::Shape;
use crate::parse::{BOM, strip_bom};

/// How long one unmutated const-tree baseline run, and each mutant run, may take.
///
/// The baseline uses this as a generous fixed budget because there is nothing to calibrate from
/// yet. It is not what a mutant is normally judged against: a mutant takes its binary's budget from
/// `calibrate`, and this is only the fallback for a rebuilt binary that has no pristine counterpart
/// with a measured duration.
const MINIMUM_BUDGET: Duration = Duration::from_mins(1);

/// Runs every pending const-context mutant, writing a verdict for each onto the plan in place.
///
/// # Errors
///
/// Returns an error when the tree cannot be built or its unmutated tests do not pass: every verdict
/// afterwards would be a statement about a suite that was already red rather than about the mutant.
/// A single const mutant that does not compile is not an error; it is recorded as a compile error
/// and the pass continues.
pub(super) fn run(
    work: &mut Workspace,
    plan: &mut Plan,
    scope: &TestScope<'_>,
    config: &Config,
    memory: &MemoryPolicy,
    limits: BuildLimits,
    events: &mut impl Events,
) -> Result<()> {
    let positions: Vec<usize> = plan
        .mutants
        .iter()
        .enumerate()
        .filter(|(_index, mutant)| mutant.shape == Shape::Const && mutant.outcome == Outcome::Pending)
        .map(|(index, _mutant)| index)
        .collect();

    if positions.is_empty() {
        return Ok(());
    }

    let select = const_build_packages(plan, scope);

    // The unmutated tree the pass measures each edit against. A suite that is already red cannot
    // distinguish a mutant it caught from a mutant it would have caught anyway, so this runs
    // before a single edit and stops the pass if it fails.
    let mut pristine = const_binaries(work, plan, scope, config, &select, limits)?;

    // A mutant no admitted binary can reach has no test that could execute it. That is the same
    // conclusion the sweep draws when its reachable set runs out, and it is `uncovered` rather
    // than `survived`: a survivor says the suite ran the code and missed the change, and here the
    // code never ran. An empty binary set — every package's tests excluded by `--test-package`,
    // or a library-only run of a package with no library harness — makes every const mutant
    // unreachable, so it takes this path for all of them rather than failing the whole run.
    let mut unreachable = Vec::new();
    for position in &positions {
        let Some(mutant) = plan.mutants.get(*position) else {
            continue;
        };
        if !pristine.iter().any(|binary| reaches(binary, &mutant.package, plan, scope)) {
            unreachable.push(*position);
        }
    }
    for position in unreachable {
        settle_one(plan, position, Outcome::NoCoverage, None, Duration::ZERO, None);
    }

    if pristine.is_empty() {
        return Ok(());
    }

    let baseline = observe_baseline(work, &mut pristine, config, memory)?;
    let stall = if config.stall && config.baseline {
        Stall::calibrated(baseline.quiet, config.stall_factor, config.stall_floor)
    } else {
        Stall::NONE
    };

    for position in positions {
        // Settled above as unreachable; judging it against no binary would report a survivor.
        if plan
            .mutants
            .get(position)
            .is_some_and(|mutant| mutant.outcome == Outcome::NoCoverage)
        {
            continue;
        }

        judge_one(
            work, plan, scope, &pristine, stall, config, memory, limits, events, position, &select,
        )?;
    }

    Ok(())
}

/// Runs the unmutated const tree through the same baseline the ordinary campaign takes.
///
/// This is `baseline::measure_baseline` rather than a bare loop for one reason: it records each
/// binary's duration, peak memory and silence, and `test_binary::calibrate` turns those into the
/// per-binary timeout budget and memory ceiling the sweep judges runtime mutants against. A const
/// mutant bounded by anything else would be held to a different policy than the mutants beside it,
/// and a suite that is already red would be judged as though it were green.
fn observe_baseline(
    work: &Workspace,
    binaries: &mut [TestBinary],
    config: &Config,
    memory: &MemoryPolicy,
) -> Result<super::baseline::Baseline> {
    if !config.baseline {
        // A run that skipped the baseline has no measurement to derive a budget or a ceiling from;
        // the per-binary `None` values that leaves are what the sweep would have too.
        super::test_binary::calibrate(binaries, config, memory);

        return Ok(super::baseline::Baseline {
            elapsed: Duration::ZERO,
            wall: Duration::ZERO,
            quiet: Duration::ZERO,
            tests: None,
            peak: None,
        });
    }

    let request = MemoryRequest {
        calibrating: true,
        meter: memory.measuring(),
        limit: memory.baseline_limit,
    };
    let measured = super::baseline::measure_baseline(work, binaries, request, config.jobs, None, || {})?;

    // `measure_baseline` returns only once every binary passed; a failure is an `Err`, which
    // propagates to the caller and stops the pass before any mutant is judged.
    super::test_binary::calibrate(binaries, config, memory);

    Ok(measured)
}

/// The packages this pass builds test binaries for.
///
/// [`build_packages`] is the right rule but names only packages holding a live ordinal, and a const
/// mutant never gets one. A package whose only mutants are const-context ones would then be dropped
/// from the build, and its tests are exactly the oracle the pass needs.
fn const_build_packages(plan: &Plan, scope: &TestScope<'_>) -> Option<Vec<String>> {
    let mutated: crate::HashSet<&str> = plan
        .mutants
        .iter()
        .filter(|mutant| (mutant.ordinal > 0 || mutant.shape == Shape::Const) && mutant.outcome == Outcome::Pending)
        .map(|mutant| &*mutant.package)
        .collect();

    reaching_packages(&plan.reach, &mutated, scope)
}

/// The memory request one const run is held to for a binary whose ceiling and metering the pass
/// derived from the same pristine baseline the sweep uses.
///
/// `limit` is the binary's own ceiling, computed by `calibrate` exactly as the sweep computes it,
/// rather than the fixed campaign-wide ceiling alone. A const mutant that allocates past what its
/// binary used unmutated is stopped here just as it is in the sweep, and `meter` follows the settled
/// policy so a peak can be reported when one is asked for.
const fn request(meter: bool, limit: Option<u64>) -> MemoryRequest {
    MemoryRequest {
        calibrating: false,
        meter,
        limit,
    }
}

/// The fallback timeout for a rebuilt binary that has no pristine counterpart to take a budget
/// from, and the fixed budget the pristine baseline itself runs under.
fn budget(config: &Config) -> Duration {
    config.timeout_floor.max(MINIMUM_BUDGET)
}

/// Builds the test binaries the const pass judges with, and restricts them to the run's oracle.
fn const_binaries(
    work: &mut Workspace,
    plan: &Plan,
    scope: &TestScope<'_>,
    config: &Config,
    select: &Option<Vec<String>>,
    limits: BuildLimits,
) -> Result<Vec<TestBinary>> {
    let compiled = super::build::build_test_binaries(work, plan, select.as_deref(), config.test_lib, limits)?;

    let Some(stdout) = compiled.stdout.as_deref() else {
        return Err(error!(
            "the build for the const-context pass did not finish within its budget, so the tree it left behind is not evidence about any mutant\n\n{}",
            compiled.failure_context
        ));
    };
    if !compiled.succeeded {
        return Err(error!(
            "the build for the const-context pass failed on the unmutated tree\n\n{}\n\n{}",
            compiled.failure_context,
            super::build::failure_excerpt(stdout, &compiled.stderr)
        ));
    }

    let mut binaries = test_binaries_with_linkage(stdout, &work.root, work.rustc_captures().as_deref());
    restrict_scope_binaries(&mut binaries, plan, scope, config)?;

    // Cargo hands a test binary the runtime environment its build scripts produced: `OUT_DIR`,
    // their `cargo:rustc-env` variables, a loader path. Cargo sets that when *it* runs the binary;
    // gamma runs the executable itself, so the environment has to be reconstructed from the build
    // stream that just succeeded. Arming here, before anything runs, is the same order the ordinary
    // baseline uses: it arms the runner and only then measures. Without it a suite that reads
    // anything a build script produced fails exactly as it would with no mutant active, and the
    // pass would report the project as already red.
    work.arm_test_environment(&binaries, stdout)?;

    Ok(binaries)
}

/// Restores a file to the bytes it held before the pass touched it.
struct Pristine {
    path: Utf8PathBuf,
    contents: String,
}

impl Pristine {
    fn read(work: &Workspace, relative: &Utf8Path) -> Result<Self> {
        let path = work.root.join(relative);
        let contents = std::fs::read_to_string(path.as_std_path())
            .map_err(|cause| error!("could not read the scratch copy of `{relative}`").caused_by(cause))?;

        Ok(Self { path, contents })
    }
}

/// Restores a file to the bytes it held before the pass touched it.
///
/// Written as an explicit call rather than an RAII drop because arming the test environment for
/// the rebuilt binaries needs the workspace mutably, and a guard holding it would keep that borrow
/// alive across the call. Every path out of one mutant restores through here exactly once, error
/// returns included, so a later failure cannot leave the tree carrying an edit the next mutant
/// would then build on.
fn restore(work: &Workspace, pristine: &Pristine) -> Result<()> {
    // The tree is scratch space owned by this run, and the check inside the write is what keeps a
    // mistaken path from reaching the real source tree.
    let _written = work.overwrite_source(&pristine.path, &pristine.contents)?;

    Ok(())
}

/// Applies one const mutant, builds it, runs it, records the verdict, and restores the tree.
#[expect(
    clippy::too_many_arguments,
    reason = "the pass carries the plan, the oracle, and the campaign's settled limits explicitly"
)]
fn judge_one(
    work: &mut Workspace,
    plan: &mut Plan,
    scope: &TestScope<'_>,
    pristine_binaries: &[TestBinary],
    stall: Stall,
    config: &Config,
    memory: &MemoryPolicy,
    limits: BuildLimits,
    events: &mut impl Events,
    position: usize,
    select: &Option<Vec<String>>,
) -> Result<()> {
    let started = Instant::now();
    let (file, span, replacement) = {
        let Some(mutant) = plan.mutants.get(position) else {
            return Ok(());
        };

        (mutant.file.clone(), mutant.span.clone(), mutant.replacement.clone())
    };

    let pristine = Pristine::read(work, file.as_ref())?;
    let edited = splice(&pristine.contents, &span, &replacement)?;

    // A write that fails partway leaves the file truncated, so the restore is what puts the tree
    // back rather than a cleanup of an edit that was never applied.
    if let Err(failure) = work.overwrite_source(&pristine.path, &edited) {
        let _restored = restore(work, &pristine);

        return Err(failure);
    }

    // The measurement is fallible, but the restore is not conditional on it succeeding.
    let measured = measure_edited(work, plan, scope, pristine_binaries, stall, config, memory, limits, select);
    let restored = restore(work, &pristine);

    let (outcome, note, killer) = measured?;
    restored?;

    settle_one(plan, position, outcome, note, started.elapsed(), killer);
    events.mutant(&plan.mutants[position]);

    Ok(())
}

/// Builds and runs the edited tree, returning the verdict the pass should record.
#[expect(
    clippy::too_many_arguments,
    reason = "the measurement shares the pass's plan, oracle, and settled limits"
)]
fn measure_edited(
    work: &mut Workspace,
    plan: &Plan,
    scope: &TestScope<'_>,
    pristine_binaries: &[TestBinary],
    stall: Stall,
    config: &Config,
    memory: &MemoryPolicy,
    limits: BuildLimits,
    select: &Option<Vec<String>>,
) -> Result<(Outcome, Option<String>, Option<Killer>)> {
    // The build and the tests are the two things a const mutant needs that a runtime mutant gets
    // from the schema's single build.
    let compiled = super::build::build_test_binaries(work, plan, select.as_deref(), config.test_lib, limits)?;

    let Some(stdout) = compiled.stdout.as_deref() else {
        return Err(error!(
            "the build for a const-context mutant did not finish within its budget\n\n{}",
            compiled.failure_context
        ));
    };

    if !compiled.succeeded {
        let note = format!(
            "the const-context mutant did not compile: {}",
            super::build::first_diagnostic(stdout, &compiled.stderr)
        );

        return Ok((Outcome::CompileError, Some(note), None));
    }

    let mut binaries = test_binaries_with_linkage(stdout, &work.root, work.rustc_captures().as_deref());
    restrict_scope_binaries(&mut binaries, plan, scope, config)?;
    work.arm_test_environment(&binaries, stdout)?;

    Ok(run_binaries(work, &binaries, pristine_binaries, stall, config, memory))
}

/// Runs every binary against the edited tree until one fails, mapping the first failure to an
/// outcome.
///
/// Budget and ceiling come from the binary of the same path in the pristine baseline, which
/// `calibrate` already derived from what that binary used unmutated. A rebuilt binary matches its
/// pristine self by path: Cargo writes the same executable name for the same target, so a mutation
/// that does not add or remove a dependency produces the same paths.
fn run_binaries(
    work: &Workspace,
    binaries: &[TestBinary],
    pristine_binaries: &[TestBinary],
    stall: Stall,
    config: &Config,
    memory: &MemoryPolicy,
) -> (Outcome, Option<String>, Option<Killer>) {
    for binary in binaries {
        let pristine = pristine_binaries.iter().find(|candidate| candidate.path == binary.path);
        let attempt = Attempt {
            active: None,
            timeout: pristine.and_then(|pristine| pristine.budget).or_else(|| Some(budget(config))),
            stall,
            request: request(memory.measuring(), pristine.and_then(|pristine| pristine.memory)),
            only: Only::All,
        };

        match observe(work, binary, attempt).verdict {
            Verdict::Passed => {}

            Verdict::Failed(test) => {
                let killer = test.map(|test| Killer {
                    package: binary.package.clone(),
                    target: binary.killer_target(),
                    test,
                });

                return (Outcome::Killed, None, killer);
            }

            Verdict::TimedOut | Verdict::Stalled(_) => return (Outcome::Timeout, None, None),

            Verdict::MemoryLimit { peak, limit } => {
                return (
                    Outcome::OutOfMemory,
                    Some(super::sweep::memory_note(&binary.path, peak, limit)),
                    None,
                );
            }

            // Terminal, never pending: the machinery could not reach a verdict, and leaving the
            // mutant unresolved would make the run report unfinished work it is about to finish.
            verdict @ (Verdict::Unjudged(_) | Verdict::Unmetered(_) | Verdict::TestEnumerationFailed(_)) => {
                return (
                    Outcome::NotBuilt,
                    Some(format!(
                        "the const-context mutant was not judged: the run of `{}` came back {verdict:?}",
                        binary.path
                    )),
                    None,
                );
            }

            verdict @ (Verdict::Flaky(_) | Verdict::Unconfirmed(_, _)) => {
                return (
                    Outcome::Flaky,
                    Some(format!(
                        "the const-context mutant was not judged: the run of `{}` came back {verdict:?}",
                        binary.path
                    )),
                    None,
                );
            }
        }
    }

    (Outcome::Survived, None, None)
}

/// Splices a replacement into one span, preserving a leading byte-order mark.
///
/// Spans index the parsed text, which the parser normalized by dropping a leading mark, so an
/// offset into the parsed text is one character short of the same position in the original file.
fn splice(contents: &str, span: &Range<usize>, replacement: &str) -> Result<String> {
    let offset = if contents.starts_with(BOM) { BOM.len_utf8() } else { 0 };
    let text = strip_bom(contents);

    // A span inside a character cannot be sliced, and slicing it anyway panics in the middle of a
    // run that holds the workspace lock.
    let inside = span.start <= span.end && span.end <= text.len() && text.is_char_boundary(span.start) && text.is_char_boundary(span.end);

    if !inside {
        return Err(error!(
            "a const-context mutant names bytes {span:?} that are not a slice of the {} characters it was discovered in, so it cannot be spliced",
            text.len()
        ));
    }

    let mut edited = String::with_capacity(contents.len().saturating_add(replacement.len()));
    edited.push_str(&contents[..offset]);
    edited.push_str(&text[..span.start]);
    edited.push_str(replacement);
    edited.push_str(&text[span.end..]);

    Ok(edited)
}

fn settle_one(plan: &mut Plan, position: usize, outcome: Outcome, note: Option<String>, elapsed: Duration, killer: Option<Killer>) {
    let Some(mutant) = plan.mutants.get_mut(position) else {
        return;
    };

    mutant.outcome = outcome;
    mutant.elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    mutant.note = note;
    mutant.killed_by = killer.as_ref().map(|killer| killer.test.clone());
    mutant.killer = killer.as_ref().map(|killer| crate::model::KillerIdentity {
        package: killer.package.clone(),
        target: killer.target.clone(),
        test: killer.test.clone(),
    });
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn a_plain_splice_replaces_exactly_the_span_and_nothing_around_it() {
        let source = "fn f() -> bool { a && b }\n";
        let start = source.find("a && b").expect("the fixture holds the operator");
        let span = start..start + "a && b".len();

        assert_eq!(
            splice(source, &span, "(a) || (b)").expect("splices"),
            "fn f() -> bool { (a) || (b) }\n"
        );
    }

    #[test]
    fn a_leading_byte_order_mark_stays_in_place_and_the_span_still_lands_right() {
        // Spans index the parsed text, which the parser normalized by removing the mark, so every
        // offset in this file is one character short of the position it describes here.
        let source = format!("{BOM}fn f() -> bool {{ a && b }}\n");
        let start = source.find("a && b").expect("the fixture holds the operator") - BOM.len_utf8();

        let edited = splice(&source, &(start..start + "a && b".len()), "(a) || (b)").expect("splices");

        assert!(edited.starts_with(BOM), "{edited:?}");
        assert_eq!(edited, format!("{BOM}fn f() -> bool {{ (a) || (b) }}\n"));
        // Exactly one mark, not one added and one left behind.
        assert_eq!(edited.matches(BOM).count(), 1, "{edited:?}");
    }

    #[test]
    fn a_span_that_is_not_a_slice_of_the_file_is_refused_rather_than_panicking() {
        let source = "fn f() {}\n";

        for span in [0..source.len() + 1, 5..4, 0..usize::MAX] {
            let error = splice(source, &span, "x").expect_err("a bad span must be refused");

            assert!(error.to_string().contains("cannot be spliced"), "{error}");
        }
    }

    #[test]
    fn a_span_ending_inside_a_character_is_refused() {
        // `é` is two bytes. An endpoint between them has no slice, and slicing anyway would panic
        // in the middle of a run holding the workspace lock.
        let source = "fn f() { 'é' }\n";
        let inside = source.find('é').expect("the fixture holds the character") + 1;

        let error = splice(source, &(0..inside), "x").expect_err("a non-boundary endpoint must be refused");

        assert!(error.to_string().contains("cannot be spliced"), "{error}");
    }
}
