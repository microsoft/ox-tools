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

use super::baseline::Baseline;
use super::cargo_options::BuildLimits;
use super::config::Config;
use super::events::Events;
use super::memory::MemoryPolicy;
use super::stall::Stall;
use super::test_binary::{TestBinary, TestScope, reaches_mutant, test_binaries_with_linkage};
use super::verdict::{Attempt, Only, Verdict};
use super::workspace::Workspace;
use crate::Result;
use crate::discover::{Killer, Plan};
use crate::error::error;
use crate::model::Outcome;
use crate::ops::collect::Shape;
use crate::parse::{BOM, strip_bom};

/// The campaign settings a const pass reads, held once instead of threaded through each phase.
///
/// Both phases — prepare the pristine tree, then judge each mutant — need the same roots, oracle,
/// and settled limits. Passing them as one value keeps every phase signature to what it actually
/// varies and stops a new setting from having to be added to each of them.
#[derive(Clone, Copy)]
struct Settings<'a> {
    /// The frozen preflight scope as bare package names, which is what Cargo's `--package` and
    /// [`Plan::spec`] both accept as input. `None` is the whole workspace.
    roots: Option<&'a [String]>,

    /// The same scope as unambiguous package IDs, which is what nextest receives. A bare name is
    /// ambiguous the moment a workspace member shares it with a registry crate, and nextest forwards
    /// each argument verbatim rather than resolving it the way gamma's build does.
    specs: Option<&'a [String]>,

    scope: &'a TestScope<'a>,
    config: &'a Config,
    memory: &'a MemoryPolicy,
    limits: BuildLimits,
}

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
    roots: Option<&[String]>,
    config: &Config,
    memory: &MemoryPolicy,
    limits: BuildLimits,
    events: &mut impl Events,
) -> Result<()> {
    let positions = pending_positions(plan);

    if positions.is_empty() {
        return Ok(());
    }

    let specs = roots.map(|roots| roots.iter().map(|package| plan.spec(&work.root, package)).collect::<Vec<_>>());

    let settings = Settings {
        roots,
        specs: specs.as_deref(),
        scope,
        config,
        memory,
        limits,
    };

    // The unmutated tree the pass measures each edit against. A suite that is already red cannot
    // distinguish a mutant it caught from a mutant it would have caught anyway, so this runs before
    // a single edit and stops the pass if it fails.
    let mut pristine = build_binaries(work, plan, &settings)?;

    // Without a binary there is nothing to admit or measure, and every const mutant is unreachable.
    if pristine.is_empty() {
        settle_all(plan, &positions, Outcome::NoCoverage);

        return Ok(());
    }

    // Arm the runner and install resource admission before anything runs, in the same order the
    // ordinary campaign uses. A `--nextest` run must judge these mutants through nextest, and a
    // binary with a `#[gamma::resource(...)]` marker must be admitted under the same capacity the
    // runtime sweep would enforce; doing either later would judge the const population by different
    // rules than the mutants beside it.
    arm_runner(work, &pristine, &settings)?;
    install_resources(work, &pristine, &settings)?;

    let baseline = observe_baseline(work, &mut pristine, &settings)?;
    let stall = if config.stall && config.baseline {
        Stall::calibrated(baseline.quiet, config.stall_factor, config.stall_floor)
    } else {
        Stall::NONE
    };

    // The pristine set and its calibrated budgets are what every mutant is judged against.
    let pristine = Judged { binaries: pristine, stall };

    for position in positions {
        // Reachability is decided from the measured pristine binaries, after calibration, because it
        // depends on facts only the baseline settles: whether a binary announced any tests at all. A
        // mutant no admitted binary executes is `uncovered`, the verdict the sweep gives a runtime
        // mutant in the same position, and never a survivor.
        if !reachable(&pristine, plan, &settings, position) {
            settle_one(plan, position, Outcome::NoCoverage, None, Duration::ZERO, None);
            continue;
        }

        judge(work, plan, &settings, &pristine, position, events)?;
    }

    Ok(())
}

/// The calibrated pristine tree every const mutant is judged against.
struct Judged {
    binaries: Vec<TestBinary>,
    stall: Stall,
}

/// The plan positions of the const-context mutants still waiting for a verdict.
fn pending_positions(plan: &Plan) -> Vec<usize> {
    plan.mutants
        .iter()
        .enumerate()
        .filter(|(_index, mutant)| mutant.shape == Shape::Const && mutant.outcome == Outcome::Pending)
        .map(|(index, _mutant)| index)
        .collect()
}

/// Whether any measured pristine binary can execute this mutant.
fn reachable(pristine: &Judged, plan: &Plan, settings: &Settings<'_>, position: usize) -> bool {
    let Some(mutant) = plan.mutants.get(position) else {
        return false;
    };

    pristine
        .binaries
        .iter()
        .any(|binary| reaches_mutant(binary, mutant, plan, settings.scope))
}

/// Builds the test binaries for the frozen preflight scope, admits them, and arms their runtime.
///
/// The returned binaries are restricted to the run's oracle, so every caller judges with the set
/// the sweep would.
///
/// Cargo hands a test binary the runtime environment its build scripts produced: `OUT_DIR`, their
/// `cargo:rustc-env` variables, a loader path. Cargo sets that when *it* runs the binary; gamma runs
/// the executable itself, so the environment has to be reconstructed from the build stream that just
/// succeeded. Arming here, before anything runs, is the same order the ordinary baseline uses: it
/// arms the runner and only then measures.
fn build_binaries(work: &mut Workspace, plan: &Plan, settings: &Settings<'_>) -> Result<Vec<TestBinary>> {
    let compiled = super::build::build_test_binaries(work, plan, settings.roots, settings.config.test_lib, settings.limits)?;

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

    // Drop a target whose captured sources prove it cannot reach any mutant this pass will judge,
    // with the same rule the schema build applies. Without it an unrelated failing target in the
    // build scope aborts the pristine baseline even though no const mutant depends on it. Unknown
    // linkage is kept, and an empty result stays empty: `run` settles that as `uncovered`.
    super::test_binary::retain_linked_to_population(&mut binaries, plan, |mutant| {
        mutant.shape == Shape::Const && mutant.outcome == Outcome::Pending
    });
    super::measure::restrict_scope_binaries(&mut binaries, plan, settings.scope, settings.config, false)?;
    work.arm_test_environment(&binaries, stdout)?;

    Ok(binaries)
}

/// Arms the runner the run selected, so the const binaries are launched the way the sweep would.
///
/// `specs` is the frozen preflight scope as unambiguous package IDs, which is the form nextest
/// forwards verbatim. `None` there means `--workspace`; passing the actual roots keeps a `-p a` run
/// from inventorying unrelated members and from producing a binary nextest does not know.
fn arm_runner(work: &mut Workspace, binaries: &[TestBinary], settings: &Settings<'_>) -> Result<()> {
    if settings.config.nextest {
        work.arm_nextest(binaries, settings.specs, settings.config.test_lib)?;
    }

    Ok(())
}

/// Discovers and installs the source-declared shared test resources for the const binaries.
///
/// Resource markers live in the tests, so this has to enumerate them from a built tree. Running it
/// before the baseline makes the baseline, every const mutant, and the runtime sweep that follows
/// share one admission policy.
fn install_resources(work: &mut Workspace, binaries: &[TestBinary], settings: &Settings<'_>) -> Result<()> {
    let resources = super::resources::Resources::discover(
        work,
        binaries,
        &settings.config.resources,
        super::measure::listing_memory_request(settings.memory),
    )?;
    work.set_resources(resources);

    Ok(())
}

/// Runs the unmutated tree through the same baseline the ordinary campaign takes.
///
/// Calibrating from it is what gives each binary the timeout and memory ceiling the sweep derives,
/// and running it is what proves the suite is green before a mutant is credited with breaking it.
fn observe_baseline(work: &Workspace, binaries: &mut [TestBinary], settings: &Settings<'_>) -> Result<Baseline> {
    if !settings.config.baseline {
        // A run that skipped the baseline has no measurement to derive a budget or a ceiling from;
        // the per-binary `None` values that leaves are what the sweep would have too.
        super::test_binary::calibrate(binaries, settings.config, settings.memory);

        return Ok(Baseline::skipped());
    }

    let measured = super::baseline::measure_baseline(
        work,
        binaries,
        super::measure::baseline_memory_request(settings.memory),
        settings.config.jobs,
        None,
        || {},
    )?;

    // `measure_baseline` returns only once every binary passed; a failure is an `Err`, which
    // propagates to the caller and stops the pass before any mutant is judged.
    super::test_binary::calibrate(binaries, settings.config, settings.memory);

    Ok(measured)
}

/// Applies one const mutant, builds it, runs it, records the verdict, and restores the tree.
fn judge(
    work: &mut Workspace,
    plan: &mut Plan,
    settings: &Settings<'_>,
    pristine: &Judged,
    position: usize,
    events: &mut impl Events,
) -> Result<()> {
    let started = Instant::now();
    let Some(mutant) = plan.mutants.get(position) else {
        return Ok(());
    };
    let (file, span, replacement) = (mutant.file.clone(), mutant.span.clone(), mutant.replacement.clone());

    let pristine_text = Pristine::read(work, file.as_ref())?;
    let edited = splice(&pristine_text.contents, &span, &replacement)?;

    // A write that fails partway leaves the file truncated, so the restore is what puts the tree
    // back rather than a cleanup of an edit that was never applied.
    if let Err(failure) = work.overwrite_source(&pristine_text.path, &edited) {
        let _restored = restore(work, &pristine_text);

        return Err(failure);
    }

    // The measurement is fallible, but the restore is not conditional on it succeeding.
    let measured = measure_edited(work, plan, settings, pristine, position);
    let restored = restore(work, &pristine_text);

    let (outcome, note, killer) = measured?;
    restored?;

    settle_one(plan, position, outcome, note, started.elapsed(), killer);
    events.mutant(&plan.mutants[position]);

    Ok(())
}

/// Builds and runs the edited tree, returning the verdict the pass should record.
///
/// `run_binary_observed` confirms a suspected timeout, stall or memory verdict with a larger budget
/// before it is recorded. The edit is still installed for that rerun, so the confirmation is about
/// the same mutant rather than about the unmutated tree.
fn measure_edited(
    work: &mut Workspace,
    plan: &Plan,
    settings: &Settings<'_>,
    pristine: &Judged,
    position: usize,
) -> Result<(Outcome, Option<String>, Option<Killer>)> {
    let Some(mutant) = plan.mutants.get(position) else {
        return Ok((Outcome::NoCoverage, None, None));
    };
    let multiplier = mutant.test_timeout_multiplier;

    // The build and the tests are the two things a const mutant needs that a runtime mutant gets
    // from the schema's single build.
    let compiled = super::build::build_test_binaries(work, plan, settings.roots, settings.config.test_lib, settings.limits)?;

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
    super::measure::restrict_scope_binaries(&mut binaries, plan, settings.scope, settings.config, true)?;
    work.arm_test_environment(&binaries, stdout)?;
    arm_runner(work, &binaries, settings)?;

    // Only binaries `reaches_mutant` admits are run. Without that filter a test in another package
    // could convict a mutant the run's oracle excludes, which is exactly the case the sweep keeps
    // out with the same rule.
    //
    // An enumeration failure needs no special case here. `arm_runner` above already had nextest list
    // this binary against the edited tree, and `Harness::prepare` fails when it cannot, so a listing
    // that would have come back `Unmetered` from the verdict machinery has already stopped the pass
    // with nextest's own diagnosis. What remains here is a run whose enumeration succeeded.
    for binary in binaries
        .iter()
        .filter(|binary| reaches_mutant(binary, mutant, plan, settings.scope))
    {
        let pristine_binary = pristine.binaries.iter().find(|candidate| candidate.path == binary.path);

        // Budget and ceiling come from the binary of the same path in the pristine baseline, which
        // `calibrate` already derived from what that binary used unmutated. `budget_for` applies the
        // mutant's own timeout multiplier the way the sweep does, and a `None` budget stays `None`.
        let attempt = Attempt {
            active: None,
            timeout: pristine_binary.and_then(|pristine| pristine.budget_for(multiplier, settings.config.timeout_floor)),
            stall: pristine.stall,
            request: MemoryRequest {
                calibrating: false,
                meter: settings.memory.measuring(),
                limit: pristine_binary.and_then(|pristine| pristine.memory),
            },
            only: Only::All,
        };

        match super::verdict::run_binary_observed(work, binary, attempt).verdict {
            Verdict::Passed => {}

            Verdict::Failed(test) => {
                // The killer is the binary that failed, not the package owning the mutant. Under
                // `--test-workspace` or a cross-package `--test-package`, another package's test can
                // convict a mutant here, and a persisted identity naming the mutant's package would
                // never match the binary that actually ran.
                let killer = test.map(|test| Killer {
                    package: binary.package.clone(),
                    target: binary.killer_target(),
                    test,
                });

                return Ok((Outcome::Killed, None, killer));
            }

            Verdict::TimedOut | Verdict::Stalled(_) => return Ok((Outcome::Timeout, None, None)),

            Verdict::MemoryLimit { peak, limit } => {
                return Ok((
                    Outcome::OutOfMemory,
                    Some(super::sweep::memory_note(&binary.path, peak, limit)),
                    None,
                ));
            }

            // The machinery could not prove containment after this run, so later mutants cannot
            // safely be launched beside descendants that may still hold the scratch tree. The
            // ordinary sweep abandons the campaign for the same reason, so this is a run-level error
            // rather than a verdict: `judge` restores the source before it propagates.
            Verdict::Unmetered(reason) => return Err(error!("{reason}")),

            // Terminal, never pending: these leave the run sound but this mutant unjudged, which the
            // pass records rather than reporting unfinished work it is about to finish.
            verdict @ (Verdict::Unjudged(_) | Verdict::TestEnumerationFailed(_)) => {
                return Ok((Outcome::NotBuilt, Some(not_judged(&binary.path, &verdict)), None));
            }

            verdict @ (Verdict::Flaky(_) | Verdict::Unconfirmed(_, _)) => {
                return Ok((Outcome::Flaky, Some(not_judged(&binary.path, &verdict)), None));
            }
        }
    }

    Ok((Outcome::Survived, None, None))
}

/// Records why a mutant has no verdict, naming the binary whose run could not be read.
fn not_judged(path: &Utf8Path, verdict: &Verdict) -> String {
    format!("the const-context mutant was not judged: the run of `{path}` came back {verdict:?}")
}

/// Settles every listed position at the same outcome.
fn settle_all(plan: &mut Plan, positions: &[usize], outcome: Outcome) {
    for position in positions {
        settle_one(plan, *position, outcome, None, Duration::ZERO, None);
    }
}

/// The pristine bytes of one file, kept so every edit inside it can be undone.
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
