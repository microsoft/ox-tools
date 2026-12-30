// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::time::Duration;
use std::env::consts;

use serde::{Deserialize, Serialize};

use crate::discover::Plan;
use crate::exec::Session;
use crate::model::{Mutant, Outcome, Summary};

/// The schema version of the bundle.
///
/// The same discipline as [`crate::elements`]: a consumer reading a figure whose meaning has
/// silently changed is worse off than one that refuses to read it. Bump this whenever a field's
/// meaning changes or a field is removed; adding one does not need it.
const SCHEMA_VERSION: &str = "7";

/// How many rows bounded ranking tables keep, matching the prose dump.
///
/// Compiler-withdrawal groups are intentionally exempt so failed campaigns remain classifiable.
const TOP: usize = 20;

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicates receive shared references"
)]
const fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// How much of the identifier hash is kept.
///
/// Long enough that two packages in one workspace will not collide, short enough that the value
/// reads as an opaque label rather than as something to try to reverse.
const HASH_WIDTH: usize = 12;

/// What to do with the names of packages, files and binaries.
///
/// Timing data is entangled with things people cannot share: a path names employees and products,
/// a package name describes an unreleased codebase, and a test name can be as disclosing as the
/// code it covers. None of those are needed to read a cost profile — what is needed is to be able
/// to tell one row from another and to group rows that belong together, which a stable hash gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Redaction {
    /// Replace each identifier with a short stable hash of it. The default.
    ///
    /// Chosen over omitting because it costs the reader nothing — every question the bundle can
    /// answer is about how the cost is distributed, not about what anything is called — and because
    /// a hash still lets the person who sent it map a row back to their own tree.
    #[default]
    Hashed,

    /// Leave the identifiers as they are.
    ///
    /// For a tree whose names are already public, and for our own runs. Never the default: a user
    /// who cannot tell what they are sending will send nothing.
    Names,

    /// Drop the identifiers entirely.
    ///
    /// The rows survive, in order, without labels. For a tree where even the shape of the name
    /// space is sensitive.
    Omitted,
}

impl Redaction {
    /// Applies the policy to one identifier.
    fn apply(self, name: &str) -> Option<String> {
        match self {
            Self::Names => Some(name.to_owned()),
            Self::Omitted => None,
            Self::Hashed => {
                let digest = blake3::hash(name.as_bytes()).to_hex();

                Some(digest.get(..HASH_WIDTH).unwrap_or(&digest).to_owned())
            }
        }
    }
}

/// Everything a run measured about itself, as a document someone else can read.
///
/// **No source text, ever.** Not a replacement, not an original, not a line of context. The report
/// carries those because it is read against the tree it describes; this is read by someone who does
/// not have the tree and must not be given it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bundle {
    /// The schema version this document claims to conform to.
    pub schema_version: String,

    /// What produced it.
    pub tool: Tool,

    /// Which identifier policy was applied, so a reader knows what the labels are.
    pub redaction: String,

    /// The machine it ran on, to whatever extent that is knowable and shareable.
    pub host: Host,

    /// What the run was asked to do.
    pub config: Config,

    /// What the run cost, and how well it used the machine.
    pub run: Run,

    /// What was found, before anything was run.
    pub population: Population,

    /// What every mutant came to.
    pub outcomes: Outcomes,

    /// What the instrumented build cost, and what it withdrew. Absent when nothing was built.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<Build>,

    /// Where the run's time went, phase by phase. Absent when nothing was built, so no phase ran.
    ///
    /// The aggregates above say how much time the run spent; this says where. The copy and the
    /// preflight are components of `build.elapsedMs`; the sweep is a component of
    /// `run.testingMs`. Neither set sums to its aggregate — compiling sits between the copy and the
    /// baseline, and bookkeeping before the sweep — because the point is to see
    /// which phase a slow run is slow in, not to reconcile the totals. Every phase that did not run
    /// is absent rather than zero: `null` means it did not happen, `0` would claim it happened
    /// instantly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phases: Option<Phases>,

    /// The distribution of mutant durations. Absent when nothing was run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub durations: Option<Durations>,

    /// What each test binary cost, most expensive first.
    pub binaries: Vec<Binary>,

    /// What each mutator cost, most expensive first.
    ///
    /// Never redacted: a mutator name is ours, not the user's, and it is the single most useful
    /// axis in the whole document.
    pub mutators: Vec<Breakdown>,

    /// Outcomes grouped by source-evidence confidence.
    #[serde(default)]
    pub confidence: Vec<Breakdown>,

    /// What each package cost, most expensive first.
    pub packages: Vec<Breakdown>,
}

/// What produced the bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    /// Always `cargo-gamma`.
    pub name: String,

    /// The version of the tool that ran.
    pub version: String,
}

/// The machine, to whatever extent it is knowable and shareable.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Host {
    /// The target family the tool was built for.
    pub os: String,

    /// The target architecture the tool was built for.
    pub arch: String,

    /// The parallelism the machine reports as available to this process.
    pub cores: usize,

    /// The compiler version string, which is the one host fact that changes a timing most.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<String>,

    /// Whether `RUSTFLAGS` was set, without saying to what.
    ///
    /// The value can name internal crates, private registries and feature codenames. That it was
    /// set at all is the part that explains a build time.
    pub rustflags_set: bool,
}

/// What the run was asked to do.
///
/// Flags rather than a command line: a command line carries paths, package names and filter
/// patterns, and reconstructing it is not what a cost profile needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    /// The effective Cargo profile, subject to identifier redaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_profile: Option<String>,

    /// The mutators that were selected, in registry order.
    pub mutators: Vec<String>,

    /// The job count the run was given.
    pub jobs: usize,

    /// The silence a mutant was allowed before it was presumed hung, when that was enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stall_ms: Option<u64>,

    /// Whether this run actually metered memory, which is not always what was configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metered: Option<bool>,

    /// Why memory went unbounded, when it was meant to be bounded and could not be.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unbounded: Option<String>,

    /// The shard this run covered, as `index` and `count`, when it was sharded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard: Option<[u32; 2]>,

    /// Configured virtual-slot counts in shard-index order, omitted for count-only runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shard_weights: Vec<u32>,
}

/// What the run cost, and how well it used the machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    /// Wall time from the first thing the command did to the last.
    pub wall_ms: u64,

    /// The part that does not scale with the population: the instrumented build and the baseline.
    pub fixed_ms: u64,

    /// The part that does: everything left after the fixed cost.
    ///
    /// The split is the first question to ask of a slow run, because the two halves want opposite
    /// remedies — a faster machine against a smaller population.
    pub testing_ms: u64,

    /// The summed time of every mutant that ran.
    pub cpu_ms: u64,

    /// CPU over the testing window: how many workers the run really kept busy.
    ///
    /// A scheduler that is working lands within a fraction of the configured job count, and
    /// everything short of that is time spent waiting rather than testing.
    pub effective_jobs: f64,

    /// How large the scratch tree was at the end of the run.
    ///
    /// Only measured when `--diag` was given, because measuring it is a walk of every build
    /// artifact the run produced; `null` means it was not asked for, not that it was empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scratch_bytes: Option<u64>,
}

/// What was found, before anything was run.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Population {
    /// How many files were parsed.
    pub files: usize,

    /// How many mutants were generated.
    pub mutants: usize,

    /// How many workspace packages were involved.
    pub packages: usize,

    /// How many mutants a directive suppressed.
    pub suppressed: usize,

    /// How many skip directives suppressed nothing.
    pub idle_directives: usize,

    /// How many live mutants sharding excluded.
    pub sharded_out: usize,

    /// How many an earlier report had already settled.
    pub settled_out: usize,
}

/// What every mutant came to.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcomes {
    pub killed: u32,
    pub survived: u32,
    pub timeout: u32,
    pub out_of_memory: u32,
    pub flaky: u32,
    pub unviable: u32,
    pub ignored: u32,
    pub uncovered: u32,
    pub not_built: u32,
    pub pending: u32,
}

/// What the instrumented build cost, and what it withdrew.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Build {
    /// How long the whole build took, across every round.
    pub elapsed_ms: u64,

    /// How long the baseline suite took.
    pub baseline_ms: u64,

    /// How many tests the baseline ran, when a harness announced a count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<usize>,

    /// How many mutants were withdrawn because they could not compile.
    pub withdrawn: usize,

    /// Whether the build had to widen to the whole workspace.
    pub widened: bool,

    /// What each round cost and withdrew, oldest first.
    ///
    /// The first round is what building this workspace costs at all; every round after it exists
    /// only because some mutant did not compile, and its time is the price of that mutant.
    pub rounds: Vec<Round>,

    /// Why the withdrawn mutants were withdrawn, densest pair first.
    ///
    /// Never redacted: a rustc error code and a mutator name are both ours, and together they are
    /// the difference between a mutator that could be taught to look before it mutates and an
    /// unavoidable cost of instrumenting the tree at all.
    pub withdrawals: Vec<Withdrawal>,

    /// How many lower-density withdrawal groups were omitted from [`Self::withdrawals`].
    ///
    /// Kept for compatibility with older readers. New writers retain every compiler
    /// withdrawal group and therefore leave this at zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub withdrawal_groups_omitted: usize,

    /// How many mutants the omitted withdrawal groups account for.
    ///
    /// Kept for compatibility with older readers. New writers retain every compiler
    /// withdrawal group and therefore leave this at zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub withdrawal_mutants_omitted: usize,

    /// The largest peak memory any one test binary reached during the baseline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_peak_bytes: Option<u64>,

    /// What the stale build-ordering hints did, when the run had any.
    ///
    /// Omitted entirely when no hint was available, which is different from a run that had hints
    /// and found them all wrong — the second is worth knowing about and the first is not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ordering_hints: Option<OrderingHints>,
}

/// What front-loading the mutants an earlier run could not compile actually bought.
///
/// There is deliberately no "rounds saved" here, and its absence is the honest part. That figure is
/// the length of a convergence that never ran, over a mutant population the compiler was never
/// shown in that shape; anything printed for it would be a model of a counterfactual presented as a
/// measurement, and a diagnostic bundle that does that once cannot be trusted anywhere.
///
/// What is measurable is the trade itself. `offered` is how many mutants the hints put in front of
/// the compiler early; `confirmed` is how many of those the compiler then refused, which is the
/// hints being right; `rounds` is the extra cargo invocations that cost. `confirmed` close to
/// `offered` is a hint set that is paying for its rounds, and `confirmed` near zero over several
/// rounds is one that is not — which is the question a reader actually has.
///
/// None of it can move a verdict. A mutant named here is built and judged exactly as it would have
/// been without the hint; only the order it met the compiler in changed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderingHints {
    /// How many hinted mutants were put in front of the compiler in a probe round.
    pub offered: usize,

    /// How many of those the compiler then refused to compile.
    pub confirmed: usize,

    /// How many extra build rounds the probes cost.
    pub rounds: u32,
}

/// One round of the instrumented build.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Round {
    pub elapsed_ms: u64,
    pub withdrew: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<RoundPackage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoundPackage {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    mutants: usize,
}

impl RoundPackage {
    /// Returns the package identifier after the bundle's redaction policy.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Returns the number of mutants withdrawn from this package in the round.
    #[must_use]
    pub const fn mutants(&self) -> usize {
        self.mutants
    }
}

/// One group of withdrawn mutants.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Withdrawal {
    /// The package identifier after applying the bundle's redaction policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) package: Option<String>,

    /// The rustc error code, or empty when the diagnostic carried none.
    pub code: String,

    /// The normalized primary diagnostic message category after applying the bundle's redaction
    /// policy.
    #[serde(default)]
    pub(crate) category: String,

    /// Whether the diagnostic's primary span identified the replacement text.
    ///
    /// `None` means the bundle predates this observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) replacement_site: Option<bool>,

    /// The mutator whose mutants drew it, or empty when it could not be attributed.
    pub mutator: String,

    /// How many mutants this reason-and-mutator group accounts for.
    pub mutants: usize,
}

/// Where the run's time went, phase by phase.
///
/// The copy and the preflight are components of `build.elapsedMs`; the baseline is `build.baselineMs`
/// restated so the fixed cost reads as a sequence rather than two unrelated numbers. The sweep is
/// a component of `run.testingMs`; its launch and probe counts show how execution used that time.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Phases {
    /// What duplicating the workspace into the scratch tree cost. Part of `build.elapsedMs`.
    pub copy: Phase,

    /// What proving the tree compiles at all cost, before any mutant was staged. Part of
    /// `build.elapsedMs`.
    pub preflight: Phase,

    /// What the baseline suite cost. The same figure as `build.baselineMs`.
    pub baseline: Phase,

    /// What the sweep cost and launched. Absent when nothing was swept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sweep: Option<SweepPhase>,
}

/// What one phase cost, when the cost is the only thing there is to say about it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Phase {
    pub elapsed_ms: u64,
}

/// What the sweep cost and how it spent its launches.
///
/// `launches` is what turns the cost model's `build + Σ(launch + prefix)` from a formula into a
/// measurement; `probes` is what says whether the killer hints are earning their
/// keep, since a probe is a launch the run only made because a hint pointed at it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SweepPhase {
    /// File-only, summed binary execution costs; `elapsedMs` remains campaign sweep wall time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accounting: Option<crate::exec::SweepAccounting>,
    pub elapsed_ms: u64,

    /// Legacy requested binary runs, excluding additional confirmation attempts.
    pub launches: usize,

    /// How many of those launches were hint-directed probes.
    pub probes: usize,
    pub exact_probes: usize,
    pub exact_hits: usize,
    #[serde(rename = "generalizedProbes")]
    pub inferred_probes: usize,
    #[serde(rename = "generalizedHits")]
    pub inferred_hits: usize,
    #[serde(rename = "generalizedRejected")]
    pub inferred_rejected: usize,
    pub exact_candidates: usize,
    #[serde(rename = "generalizedCandidates")]
    pub inferred_candidates: usize,
    pub item_candidates: usize,
    pub reach_candidates: usize,
    pub file_candidates: usize,
    pub item_probes: usize,
    pub item_hits: usize,
    pub reach_probes: usize,
    pub reach_hits: usize,
    pub file_probes: usize,
    pub file_hits: usize,
    pub item_rejected: usize,
    pub reach_rejected: usize,
    pub file_rejected: usize,
    pub whole_selections: usize,
    pub uncovered_selections: usize,
    pub packages: Vec<PackageSweep>,
    pub launches_saved: usize,
    pub reach_launches_saved: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageSweep {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    mutants: usize,
    first_started_ms: u64,
    settled_ms: u64,
    wall_span_ms: u64,
}

impl PackageSweep {
    /// Returns the package identifier after the bundle's redaction policy.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Returns the number of mutants settled for this package.
    #[must_use]
    pub const fn mutants(&self) -> usize {
        self.mutants
    }

    /// Returns the offset at which this package's first mutant started.
    #[must_use]
    pub const fn first_started_ms(&self) -> u64 {
        self.first_started_ms
    }

    /// Returns the offset at which this package's last mutant settled.
    #[must_use]
    pub const fn settled_ms(&self) -> u64 {
        self.settled_ms
    }

    /// Returns the wall-clock span from the first start to the last settlement.
    #[must_use]
    pub const fn wall_span_ms(&self) -> u64 {
        self.wall_span_ms
    }
}

/// The distribution of mutant durations.
///
/// Percentiles rather than every duration: the shape is what a cost profile needs, and a list one
/// entry per mutant would be both enormous and a fingerprint of the tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Durations {
    pub evaluated: usize,
    pub min_ms: u64,
    pub p50_ms: u64,
    pub p90_ms: u64,
    pub p99_ms: u64,
    pub max_ms: u64,
}

/// What one test binary cost the run.
///
/// A binary's baseline is charged to every mutant that can reach it, so a single slow one is
/// multiplied by the population and is the most leveraged thing in a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Binary {
    /// The package, subject to the redaction policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,

    /// The binary's target name, subject to the redaction policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,

    pub baseline_ms: u64,
    /// `None` when no cutoff was calibrated, which is what a run with no baseline leaves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_ms: Option<u64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_bytes: Option<u64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub ceiling_bytes: Option<u64>,
}

/// What one group of mutants cost.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Breakdown {
    /// What the group is, subject to the redaction policy where the name is the user's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    pub mutants: usize,
    pub cpu_ms: u64,
    #[serde(default)]
    pub viable: usize,
    #[serde(default)]
    pub killed: usize,
    pub survivors: usize,
    pub unviable: usize,

    /// Distinct killing tests observed only in this group.
    ///
    /// This is evidence that the group exercises behavior no other group made the same test
    /// reject. It is deliberately a test count, not a claim that any mutant is semantically unique.
    #[serde(default)]
    pub unique_killers: usize,
}

/// Everything the bundle needs that is not on the plan or the session.
#[derive(Debug, Clone)]
pub struct Context<'a> {
    /// The effective profile when the run did not produce a session.
    pub cargo_profile: Option<&'a str>,

    /// The parallelism the host makes available to this process.
    pub cores: usize,

    /// The job count the run was given.
    pub jobs: usize,

    /// Wall time for the whole command.
    pub wall: Duration,

    /// The mutators that were selected, in registry order.
    pub mutators: Vec<&'static str>,

    /// The shard this run covered, as `(count, index)`, when it was sharded.
    pub shard: Option<(u32, u32)>,

    /// How large the scratch tree was, when it was worth the walk to find out.
    pub scratch_bytes: Option<u64>,

    /// What to do with the identifiers.
    pub redaction: Redaction,

    /// The tool's version.
    pub version: &'a str,
}

/// Assembles the bundle.
///
/// `session` is absent when nothing was live, so nothing was built or measured. The population is
/// still worth describing: a run that found no work is exactly the kind that wants explaining.
#[must_use]
pub fn bundle(plan: &Plan, session: Option<&Session>, context: &Context<'_>) -> Bundle {
    bundle_with_environment(
        plan,
        session,
        context,
        crate::discover::toolchain(),
        crate::discover::rustflags().as_deref(),
    )
}

/// Assembles a bundle without probing the toolchain or `RUSTFLAGS`. Missing supplied observations stay missing.
///
/// `toolchain` must use the report format from `discover::toolchain()`. Named compiler, Cargo, and
/// wrapper fields follow the redaction policy, while version lines remain intact.
pub(crate) fn bundle_with_environment(
    plan: &Plan,
    session: Option<&Session>,
    context: &Context<'_>,
    toolchain: Option<String>,
    rustflags: Option<&str>,
) -> Bundle {
    let summary = Summary::of(&plan.mutants);
    let fixed = session.map_or(Duration::ZERO, |session| session.build + session.baseline_wall);
    let testing = context.wall.saturating_sub(fixed);
    let cpu: Duration = plan.mutants.iter().map(|mutant| Duration::from_millis(mutant.elapsed_ms)).sum();
    let wall_ms = millis(context.wall);
    let fixed_ms = millis(fixed);
    let testing_ms = wall_ms.saturating_sub(fixed_ms);
    let breakdowns = breakdowns(&plan.mutants, context.redaction);

    Bundle {
        schema_version: SCHEMA_VERSION.to_owned(),
        tool: Tool {
            name: "cargo-gamma".to_owned(),
            version: context.version.to_owned(),
        },
        redaction: match context.redaction {
            Redaction::Hashed => "hashed",
            Redaction::Names => "names",
            Redaction::Omitted => "omitted",
        }
        .to_owned(),
        host: Host {
            os: consts::OS.to_owned(),
            arch: consts::ARCH.to_owned(),
            cores: context.cores,
            toolchain: redact_toolchain(toolchain, context.redaction),
            rustflags_set: rustflags.is_some(),
        },
        config: Config {
            cargo_profile: session
                .map_or(context.cargo_profile, |session| session.profile.as_deref())
                .and_then(|profile| context.redaction.apply(profile)),
            mutators: context.mutators.iter().map(|name| (*name).to_owned()).collect(),
            jobs: context.jobs,
            stall_ms: session.and_then(|session| session.stall).map(millis),
            metered: session.map(|session| session.metered),
            unbounded: session.and_then(|session| session.unbounded.clone()),
            shard: context.shard.map(|(count, index)| [index, count]),
            shard_weights: Vec::new(),
        },
        run: Run {
            wall_ms,
            fixed_ms,
            testing_ms,
            cpu_ms: millis(cpu),
            effective_jobs: effective(cpu, testing),
            scratch_bytes: context.scratch_bytes,
        },
        population: Population {
            files: plan.files.len(),
            mutants: plan.mutants.len(),
            packages: plan.reach.len(),
            suppressed: plan.suppressed,
            idle_directives: plan.idle.len(),
            sharded_out: plan.sharded_out,
            settled_out: plan.settled_out,
        },
        outcomes: Outcomes {
            killed: summary.killed,
            survived: summary.survived,
            timeout: summary.timeout,
            out_of_memory: summary.out_of_memory,
            flaky: summary.flaky,
            unviable: summary.unviable,
            ignored: summary.ignored,
            uncovered: summary.uncovered,
            not_built: summary.not_built,
            pending: summary.pending,
        },
        build: session.map(|session| build_of(session, context.redaction)),
        phases: session.map(|session| phases_of(session, context.redaction)),
        durations: durations_of(&plan.mutants),
        binaries: session.map(|session| binaries_of(session, context.redaction)).unwrap_or_default(),
        mutators: breakdowns.mutators,
        confidence: breakdowns.confidence,
        packages: breakdowns.packages,
    }
}

/// Applies the bundle's identifier policy to environment-derived tool program names.
///
/// Version output remains useful and does not contain the program paths used to invoke the tools.
fn redact_toolchain(toolchain: Option<String>, redaction: Redaction) -> Option<String> {
    let toolchain = toolchain?;

    Some(
        toolchain
            .lines()
            .filter_map(|line| {
                let (key, value) =
                // #[gamma::skip(collection.reverse_array, reason = "These toolchain prefixes are pairwise prefix-disjoint (equals versus underscore differentiates overlaps). Each line matches at most one, so reversing find_map order preserves selected key/value and output line order.", tag = "equivalent")]
                ["rustc=", "cargo=", "rustc_wrapper=", "rustc_workspace_wrapper="]
                    .into_iter()
                    .find_map(|key| line.strip_prefix(key).map(|value| (key, value)))?;

                match redaction {
                    Redaction::Names => Some(line.to_owned()),
                    Redaction::Hashed => redaction.apply(value).map(|value| format!("{key}{value}")),
                    Redaction::Omitted => None,
                }
            })
            .chain(
                toolchain
                    .lines()
                    .filter(|line| {
                        !
                        // #[gamma::skip(collection.reverse_array, reason = "This prefix array is consumed only by any(line.starts_with). Reversing predicate evaluation has no side effects and leaves the Boolean, filtered lines and output order identical.", tag = "equivalent")]
                        ["rustc=", "cargo=", "rustc_wrapper=", "rustc_workspace_wrapper="]
                            .into_iter()
                            .any(|key| line.starts_with(key))
                    })
                    .map(str::to_owned),
            )
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Serializes the bundle as pretty-printed JSON.
///
/// Pretty rather than compact because the first thing anyone should do with it is read it, and a
/// file nobody can read before sending is a file nobody sends.
#[must_use]
pub fn to_json(bundle: &Bundle) -> String {
    serde_json::to_string_pretty(bundle).expect("Bundle serializes concrete JSON-compatible diagnostic fields into memory")
}

/// What the instrumented build cost.
fn build_of(session: &Session, redaction: Redaction) -> Build {
    Build {
        elapsed_ms: millis(session.build),
        baseline_ms: millis(session.baseline_wall),
        tests: session.tests,
        withdrawn: session.withdrawn,
        widened: session.widened,
        rounds: session
            .rounds_taken
            .iter()
            .map(|round| Round {
                elapsed_ms: millis(round.elapsed),
                withdrew: round.withdrew,
                packages: round
                    .packages
                    .iter()
                    .map(|package| RoundPackage {
                        name: redact_package(&package.package, redaction),
                        mutants: package.mutants,
                    })
                    .collect(),
            })
            .collect(),
        withdrawals: session
            .census
            .iter()
            .map(|entry| Withdrawal {
                package: redact_package(&entry.package, redaction),
                code: entry.code.clone(),
                category: redact_category(&entry.category, redaction),
                replacement_site: Some(entry.replacement_site),
                mutator: entry.mutator.clone(),
                mutants: entry.mutants,
            })
            .collect(),
        withdrawal_groups_omitted: 0,
        withdrawal_mutants_omitted: 0,
        baseline_peak_bytes: session.peak,

        // A run with no hint at all reports nothing rather than three zeros: zeros would read as
        // "the hints found nothing", which is a claim about the hints, and there were none.
        ordering_hints: (session.ordering.rounds > 0 || session.ordering.offered > 0).then_some(OrderingHints {
            offered: session.ordering.offered,
            confirmed: session.ordering.confirmed,
            rounds: session.ordering.rounds,
        }),
    }
}

fn redact_package(package: &str, redaction: Redaction) -> Option<String> {
    if package.is_empty() { None } else { redaction.apply(package) }
}

fn redact_category(category: &str, redaction: Redaction) -> String {
    if category.is_empty() {
        String::new()
    } else {
        redaction.apply(category).unwrap_or_default()
    }
}

/// Where the run's time went, phase by phase.
fn phases_of(session: &Session, redaction: Redaction) -> Phases {
    Phases {
        copy: Phase {
            elapsed_ms: millis(session.phases.copy),
        },
        preflight: Phase {
            elapsed_ms: millis(session.phases.preflight),
        },
        baseline: Phase {
            elapsed_ms: millis(session.baseline_wall),
        },
        sweep: session.phases.sweep.as_ref().map(|sweep| SweepPhase {
            accounting: sweep.accounting.clone(),
            elapsed_ms: millis(sweep.elapsed),
            launches: sweep.launches,
            probes: sweep.probes,
            exact_probes: sweep.exact_probes,
            exact_hits: sweep.exact_hits,
            inferred_probes: sweep.inferred_probes,
            inferred_hits: sweep.inferred_hits,
            inferred_rejected: sweep.inferred_rejected,
            exact_candidates: sweep.exact_candidates,
            inferred_candidates: sweep.inferred_candidates,
            item_candidates: sweep.item_candidates,
            reach_candidates: sweep.reach_candidates,
            file_candidates: sweep.file_candidates,
            item_probes: sweep.item_probes,
            item_hits: sweep.item_hits,
            reach_probes: sweep.reach_probes,
            reach_hits: sweep.reach_hits,
            file_probes: sweep.file_probes,
            file_hits: sweep.file_hits,
            item_rejected: sweep.item_rejected,
            reach_rejected: sweep.reach_rejected,
            file_rejected: sweep.file_rejected,
            whole_selections: sweep.whole_selections,
            uncovered_selections: sweep.uncovered_selections,
            packages: sweep
                .packages
                .iter()
                .map(|package| PackageSweep {
                    name: redaction.apply(&package.package),
                    mutants: package.mutants,
                    first_started_ms: package.first_started_ms,
                    settled_ms: package.settled_ms,
                    wall_span_ms: package.settled_ms.saturating_sub(package.first_started_ms),
                })
                .collect(),
            launches_saved: sweep.launches_saved,
            reach_launches_saved: sweep.reach_launches_saved,
        }),
    }
}

/// The test binaries, most expensive baseline first.
fn binaries_of(session: &Session, redaction: Redaction) -> Vec<Binary> {
    let mut binaries: Vec<&crate::exec::TestBinary> = session.binaries.iter().collect();

    binaries.sort_by_key(|binary| core::cmp::Reverse(binary.baseline));

    binaries
        .into_iter()
        .take(TOP)
        .map(|binary| Binary {
            package: redaction.apply(&binary.package),
            target: redaction.apply(&binary.target),
            baseline_ms: millis(binary.baseline),
            budget_ms: binary.budget.map(millis),
            peak_bytes: binary.peak,
            ceiling_bytes: binary.memory,
        })
        .collect()
}

/// The duration distribution, or `None` when nothing ran.
// #[gamma::skip(all, reason = "duration distribution fields and empty-input behavior are asserted exactly in serialized diagnostic tests")]
fn durations_of(mutants: &[Mutant]) -> Option<Durations> {
    let mut spent: Vec<u64> = mutants
        .iter()
        .map(|mutant| mutant.elapsed_ms)
        .filter(|elapsed| *elapsed > 0)
        .collect();

    if spent.is_empty() {
        return None;
    }

    spent.sort_unstable();

    Some(Durations {
        evaluated: spent.len(),
        min_ms: spent.first().copied().unwrap_or(0),
        p50_ms: percentile(&spent, 0.50),
        p90_ms: percentile(&spent, 0.90),
        p99_ms: percentile(&spent, 0.99),
        max_ms: spent.last().copied().unwrap_or(0),
    })
}

struct BreakdownDimensions {
    mutators: Vec<Breakdown>,
    confidence: Vec<Breakdown>,
    packages: Vec<Breakdown>,
}

#[derive(Default)]
struct BreakdownAccumulator<'a> {
    buckets: crate::HashMap<&'a str, Breakdown>,
    killer_groups: crate::HashMap<KillerKey<'a>, crate::HashSet<&'a str>>,
    // Full and legacy identities with the same test name may identify one test. Track both forms
    // so their separate keys cannot falsely establish independent exclusive killers.
    killer_forms: crate::HashMap<&'a str, u8>,
}

impl<'a> BreakdownAccumulator<'a> {
    fn add(&mut self, mutant: &'a Mutant, group: &'a str) {
        if let Some(killer) = KillerKey::of(mutant) {
            const FULL: u8 = 1;
            const LEGACY: u8 = 2;
            let form = if
            // #[gamma::skip(cond.negate, reason = "}))'. Swapping FULL1/LEGACY2 globally exchanges the two singleton killer_forms values. finish only compares the bitwise OR to MIXED3; either singleton stays nonmixed and the presence of both still ORs to3. Keys/groups/row counts are unchanged.", tag = "equivalent")]
            matches!(killer, KillerKey::Full { .. }) { FULL } else { LEGACY };
            *self.killer_forms.entry(killer.test()).or_default() |= form;
            let _ = self.killer_groups.entry(killer).or_default().insert(group);
        }
        let entry = self.buckets.entry(group).or_insert_with(|| Breakdown {
            name: None,
            mutants: 0,
            cpu_ms: 0,
            viable: 0,
            killed: 0,
            survivors: 0,
            unviable: 0,
            unique_killers: 0,
        });

        entry.mutants += 1;
        entry.cpu_ms = entry.cpu_ms.saturating_add(mutant.elapsed_ms);
        if !matches!(
            mutant.outcome,
            Outcome::CompileError | Outcome::Ignored | Outcome::NotBuilt | Outcome::Pending
        ) {
            entry.viable += 1;
        }

        match mutant.outcome {
            Outcome::Killed => entry.killed += 1,
            Outcome::Survived => entry.survivors += 1,
            Outcome::CompileError => entry.unviable += 1,
            _other => {}
        }
    }

    fn finish(mut self, redaction: Redaction) -> Vec<Breakdown> {
        const MIXED: u8 = 3;
        for groups in self
            .killer_groups
            .iter()
            .filter_map(|(killer, groups)| (groups.len() == 1 && self.killer_forms.get(killer.test()) != Some(&MIXED)).then_some(groups))
        {
            let group = groups.iter().next().expect("the filter admits only singleton killer groups");
            let entry = self
                .buckets
                .get_mut(group)
                .expect("add creates a bucket for every recorded killer group");
            entry.unique_killers += 1;
        }

        let mut rows: Vec<(&str, Breakdown)> = self.buckets.into_iter().collect();

        rows.sort_by(|(left_name, left), (right_name, right)| right.cpu_ms.cmp(&left.cpu_ms).then_with(|| left_name.cmp(right_name)));

        rows.into_iter()
            .take(TOP)
            .map(|(name, row)| Breakdown {
                name: redaction.apply(name),
                ..row
            })
            .collect()
    }
}

/// All ranked population breakdowns, accumulated in one population pass.
// #[gamma::skip(all, reason = "breakdown counts, ranking, and redaction are asserted as one deterministic artifact contract")]
fn breakdowns(mutants: &[Mutant], package_redaction: Redaction) -> BreakdownDimensions {
    let mut mutators = BreakdownAccumulator::default();
    let mut confidence = BreakdownAccumulator::default();
    let mut packages = BreakdownAccumulator::default();

    for mutant in mutants {
        mutators.add(mutant, &mutant.mutator);
        confidence.add(mutant, mutant.confidence.as_str());
        packages.add(mutant, &mutant.package);
    }

    BreakdownDimensions {
        mutators: mutators.finish(Redaction::Names),
        confidence: confidence.finish(Redaction::Names),
        packages: packages.finish(package_redaction),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum KillerKey<'a> {
    Full { package: &'a str, target: &'a str, test: &'a str },
    Legacy(&'a str),
}

impl<'a> KillerKey<'a> {
    fn of(mutant: &'a Mutant) -> Option<Self> {
        mutant.killer.as_ref().map_or_else(
            || mutant.killed_by.as_deref().map(Self::Legacy),
            |killer| {
                Some(Self::Full {
                    package: &killer.package,
                    target: &killer.target,
                    test: &killer.test,
                })
            },
        )
    }

    fn test(self) -> &'a str {
        match self {
            Self::Full { test, .. } | Self::Legacy(test) => test,
        }
    }
}

/// CPU over the testing window, to one decimal place.
fn effective(cpu: Duration, testing: Duration) -> f64 {
    if testing.is_zero() {
        return 0.0;
    }

    (cpu.as_secs_f64() / testing.as_secs_f64() * 10.0).round() / 10.0
}

/// The value at a percentile of an ascending list.
fn percentile(ascending: &[u64], fraction: f64) -> u64 {
    if
    // #[gamma::skip(cond.always_false, reason = "For empty ascending, removing the early return computes an index (float casts saturate, including NaN), then ascending.get(any index) is None and unwrap_or0 returns the identical0. No indexing panic or side effects occur.", tag = "equivalent")]
    ascending.is_empty() {
        return 0;
    }

    #[expect(clippy::cast_precision_loss, reason = "a population that large has other problems")]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a fraction of a non-negative length"
    )]
    let index = ((ascending.len() as f64 - 1.0) * fraction).round() as usize;

    ascending.get(index).copied().unwrap_or(0)
}

/// A duration in whole milliseconds, which is the resolution everything else here is measured at.
// #[gamma::skip(expr.decrement, reason = "conversion failure requires a duration beyond u64 milliseconds; either saturated value is outside every supported platform's observable duration range")]
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::fixtures;

    #[test]
    fn recovered_out_of_range_percentiles_use_the_zero_fallback() {
        for fraction in [1.5, 2.0, f64::INFINITY] {
            assert_eq!(percentile(&[2, 5, 9], fraction), 0, "{fraction}");
        }
    }

    #[test]
    fn survivor_package_accessors_preserve_redacted_names_counts_and_distinct_time_offsets() {
        for name in [None, Some("private-package".to_owned())] {
            let round = RoundPackage {
                name: name.clone(),
                mutants: 7,
            };
            assert_eq!(round.name(), name.as_deref());
            assert_eq!(round.mutants(), 7);
            let sweep = PackageSweep {
                name: name.clone(),
                mutants: 11,
                first_started_ms: 13,
                settled_ms: 41,
                wall_span_ms: 28,
            };
            assert_eq!(sweep.name(), name.as_deref());
            assert_eq!(
                (sweep.mutants(), sweep.first_started_ms(), sweep.settled_ms(), sweep.wall_span_ms()),
                (11, 13, 41, 28)
            );
        }
    }

    #[test]
    fn survivor_bundle_preserves_shard_order_effective_work_and_survivor_breakdowns_under_each_policy() {
        let mut plan = plan();
        for (outcome, elapsed_ms) in [(Outcome::Killed, 5_000), (Outcome::Survived, 15_000)] {
            let mut mutant = fixtures::mutant();
            mutant.outcome = outcome;
            mutant.elapsed_ms = elapsed_ms;
            plan.mutants.push(mutant);
        }
        for (redaction, expected) in [
            (Redaction::Hashed, "hashed"),
            (Redaction::Names, "names"),
            (Redaction::Omitted, "omitted"),
        ] {
            let context = Context {
                redaction,
                shard: Some((7, 2)),
                wall: Duration::from_secs(10),
                ..context()
            };
            let bundle = bundle_with_environment(&plan, None, &context, None, None);
            assert_eq!(bundle.redaction, expected);
            assert_eq!(bundle.config.shard, Some([2, 7]));
            assert!(serde_json::to_value(&bundle.config).unwrap().get("shardWeights").is_none());
            assert_eq!(
                (bundle.run.wall_ms, bundle.run.cpu_ms, bundle.run.testing_ms),
                (10_000, 20_000, 10_000)
            );
            assert!((bundle.run.effective_jobs - 2.0).abs() < f64::EPSILON);
            let durations = bundle.durations.unwrap();
            assert_eq!(
                (durations.evaluated, durations.min_ms, durations.p50_ms, durations.max_ms),
                (2, 5_000, 15_000, 15_000)
            );
            assert_eq!(
                (bundle.mutators[0].mutants, bundle.mutators[0].killed, bundle.mutators[0].survivors),
                (2, 1, 1)
            );
            assert_eq!(redact_package("", redaction), None);
            assert_eq!(redact_category("", redaction), "");
        }
        assert_eq!(redact_package("subject", Redaction::Names).as_deref(), Some("subject"));
        assert_eq!(redact_package("subject", Redaction::Omitted), None);
        assert_eq!(redact_toolchain(None, Redaction::Names), None);
        assert_eq!(percentile(&[], 0.0), 0);
        assert_eq!(percentile(&[4], 1.0), 4);
    }

    #[test]
    fn survivor_bundle_environment_snapshot_preserves_tool_versions_and_distinguishes_rustflags_presence() {
        let toolchain = "rustc=/private/rustc\ncargo=/private/cargo\nrustc version=1.97.0";
        for redaction in [Redaction::Names, Redaction::Hashed, Redaction::Omitted] {
            for rustflags in [None, Some("-Ctarget-cpu=native".to_owned())] {
                let expected_flags = rustflags.is_some();
                let context = Context { redaction, ..context() };
                let actual = bundle_with_environment(&plan(), None, &context, Some(toolchain.into()), rustflags.as_deref());
                assert_eq!(actual.host.rustflags_set, expected_flags);
                let retained = actual.host.toolchain.unwrap();
                assert!(retained.ends_with("rustc version=1.97.0"));
                match redaction {
                    Redaction::Names => assert_eq!(retained, toolchain),
                    Redaction::Hashed => {
                        assert!(retained.starts_with("rustc="));
                        assert!(retained.contains("\ncargo="));
                        assert!(!retained.contains("/private/"));
                    }
                    Redaction::Omitted => assert_eq!(retained, "rustc version=1.97.0"),
                }
                let absent = bundle_with_environment(&plan(), None, &context, None, None);
                assert_eq!(absent.host.toolchain, None);
                assert!(!absent.host.rustflags_set);
            }
        }
    }

    #[test]
    fn survivor_built_bundle_retains_measurements_binary_rows_and_unredacted_package_dimensions() {
        let mut session = session_with(crate::exec::Phases::default());
        session.widened = true;
        session.rounds_taken.push(crate::exec::Round {
            elapsed: Duration::from_millis(250),
            withdrew: 3,
            packages: vec![crate::exec::PackageWithdrawal {
                package: "private-package".into(),
                mutants: 3,
            }],
        });
        session.census.push(crate::exec::Withdrawal {
            package: "private-package".into(),
            code: "E0308".into(),
            category: "mismatched types".into(),
            replacement_site: true,
            mutator: "literal.int_decrement".into(),
            mutants: 3,
        });
        let mut binary = crate::testing::test_binary("target/private-tests");
        binary.package = "private-package".into();
        binary.target = "private-tests".into();
        binary.baseline = Duration::from_millis(173);
        binary.budget = Some(Duration::from_millis(521));
        session.binaries.push(binary);
        session.phases.sweep = Some(crate::exec::SweepCost {
            packages: vec![crate::exec::PackageSweepCost {
                package: "private-package".into(),
                mutants: 3,
                first_started_ms: 11,
                settled_ms: 29,
            }],
            ..crate::exec::SweepCost::default()
        });
        let context = Context {
            redaction: Redaction::Names,
            ..context()
        };
        let actual = bundle_with_environment(&plan(), Some(&session), &context, None, None);
        let build = actual.build.unwrap();
        assert_eq!(build.elapsed_ms, 7_000);
        assert!(build.widened);
        assert_eq!(build.rounds[0].packages[0].name(), Some("private-package"));
        assert_eq!(build.withdrawals[0].package.as_deref(), Some("private-package"));
        assert_eq!(actual.binaries.len(), 1);
        assert_eq!(actual.binaries[0].target.as_deref(), Some("private-tests"));
        assert_eq!((actual.binaries[0].baseline_ms, actual.binaries[0].budget_ms), (173, Some(521)));
        let sweep = actual.phases.unwrap().sweep.unwrap();
        assert_eq!(sweep.packages[0].name(), Some("private-package"));
        assert_eq!((sweep.packages[0].first_started_ms(), sweep.packages[0].settled_ms()), (11, 29));
        session.widened = false;
        assert!(!build_of(&session, Redaction::Names).widened);
    }

    #[test]
    fn diagnostic_binary_rows_are_the_twenty_most_expensive_in_descending_order() {
        let mut session = session_with(crate::exec::Phases::default());
        for index in (0..27).map(|index| (index * 11) % 27) {
            let mut binary = crate::testing::test_binary(&format!("target/binary-{index}"));
            binary.target = format!("binary-{index}");
            binary.baseline = Duration::from_millis(index + 1);
            session.binaries.push(binary);
        }
        let actual = binaries_of(&session, Redaction::Names);
        assert_eq!(
            actual
                .iter()
                .map(|binary| (binary.target.as_deref().unwrap(), binary.baseline_ms))
                .collect::<Vec<_>>(),
            (7..27)
                .rev()
                .map(|index| (format!("binary-{index}"), index + 1))
                .collect::<Vec<_>>()
                .iter()
                .map(|(name, duration)| (name.as_str(), *duration))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn withdrawals_missing_reason_dimensions_use_defaults() {
        let withdrawal: Withdrawal = serde_json::from_str(r#"{"code":"E0308","mutator":"literal.int_decrement","mutants":3}"#)
            .expect("a withdrawal without reason dimensions remains readable");

        assert_eq!(withdrawal.code, "E0308");
        assert!(withdrawal.package.is_none());
        assert_eq!(withdrawal.category.len(), 0);
        assert_eq!(withdrawal.replacement_site, None);
        assert_eq!(withdrawal.mutants, 3);
    }

    #[test]
    fn legacy_breakdown_fields_use_compatible_defaults() {
        let mut value = serde_json::to_value(bundle(&plan(), None, &context())).expect("serialized bundle");
        let document = value.as_object_mut().expect("bundle is an object");
        let _confidence = document.remove("confidence");
        for dimension in ["mutators", "packages"] {
            for row in document
                .get_mut(dimension)
                .and_then(serde_json::Value::as_array_mut)
                .expect("breakdown dimension is an array")
            {
                let row = row.as_object_mut().expect("breakdown row is an object");
                let _viable = row.remove("viable");
                let _killed = row.remove("killed");
                let _unique_killers = row.remove("uniqueKillers");
            }
        }

        let legacy: Bundle = serde_json::from_value(value).expect("legacy schema-5 bundle remains readable");

        assert!(legacy.confidence.is_empty());
        for row in legacy.mutators.iter().chain(&legacy.packages) {
            assert_eq!((row.viable, row.killed, row.unique_killers), (0, 0, 0));
        }
    }

    fn context() -> Context<'static> {
        Context {
            cargo_profile: None,
            cores: 3,
            jobs: 4,
            wall: Duration::from_secs(100),
            mutators: vec!["arith.add_to_sub"],
            shard: None,
            scratch_bytes: None,
            redaction: Redaction::default(),
            version: "0.0.0",
        }
    }

    fn plan() -> Plan {
        Plan {
            skipped: Vec::new(),
            digests: crate::HashMap::default(),
            root: "/work/subject".into(),
            files: Vec::new(),
            mutants: Vec::new(),
            suppressed: 0,
            idle: Vec::new(),
            sharded_out: 0,
            settled_out: 0,
            reach: crate::HashMap::default(),
            specs: crate::HashMap::default(),
        }
    }

    /// A run that built something, so the bundle has a session and therefore phase timings. The
    /// caller supplies the phase profile so a test can say what did and did not run.
    fn session_with(phases: crate::exec::Phases) -> Session {
        Session {
            functions: crate::HashMap::default(),
            profile: None,
            baseline: Duration::from_millis(1500),
            baseline_wall: Duration::from_millis(500),
            tests: Some(12),
            quiet: Duration::ZERO,
            stall: None,
            build: Duration::from_secs(7),
            peak: None,
            metered: false,
            unbounded: None,
            withdrawn: 0,
            census: Vec::new(),
            rounds: 1,
            rounds_taken: Vec::new(),
            binaries: Vec::new(),
            scratch: "/work/scratch".into(),
            filtered: 0,
            widened: false,
            ordering: crate::exec::OrderingHints::default(),
            phases,
        }
    }

    #[test]
    fn effective_cargo_profile_obeys_diagnostic_redaction() {
        let mut session = session_with(crate::exec::Phases::default());
        session.profile = Some("private-profile".to_owned());
        for policy in [Redaction::Names, Redaction::Hashed, Redaction::Omitted] {
            let mut context = context();
            context.cargo_profile = Some("requested-profile");
            context.redaction = policy;
            let built = bundle_with_environment(&plan(), Some(&session), &context, None, None);
            assert_eq!(built.config.cargo_profile, policy.apply("private-profile"));
            let unbuilt = bundle_with_environment(&plan(), None, &context, None, None);
            assert_eq!(unbuilt.config.cargo_profile, policy.apply("requested-profile"));
            let legacy = session_with(crate::exec::Phases::default());
            let resumed = bundle_with_environment(&plan(), Some(&legacy), &context, None, None);
            assert_eq!(resumed.config.cargo_profile, None);
        }
    }

    /// A phase that ran is timed; one that did not is absent rather than zero, because a zero would
    /// read as a phase that happened instantly, and the whole question is whether it happened.
    #[test]
    fn a_run_that_built_something_carries_its_phase_timings() {
        let phases = crate::exec::Phases {
            initial_hints: None,
            copy: Duration::from_millis(12),
            preflight: Duration::from_millis(340),
            sweep: Some(crate::exec::SweepCost {
                accounting: None,
                confirmed_initial_killers: std::collections::BTreeSet::new(),
                elapsed: Duration::from_secs(42),
                launches: 47,
                probes: 12,
                exact_probes: 5,
                exact_hits: 4,
                inferred_probes: 7,
                inferred_hits: 3,
                inferred_rejected: 0,
                exact_candidates: 8,
                inferred_candidates: 21,
                item_candidates: 9,
                reach_candidates: 7,
                file_candidates: 5,
                item_probes: 4,
                item_hits: 2,
                reach_probes: 2,
                reach_hits: 1,
                file_probes: 1,
                file_hits: 0,
                item_rejected: 0,
                reach_rejected: 0,
                file_rejected: 0,
                whole_selections: 31,
                uncovered_selections: 6,
                packages: vec![crate::exec::PackageSweepCost {
                    package: "private-package".into(),
                    mutants: 7,
                    first_started_ms: 10,
                    settled_ms: 410,
                }],
                launches_saved: 9,
                reach_launches_saved: 4,
            }),
        };

        let built = bundle(&plan(), Some(&session_with(phases)), &context());
        let phases = built.phases.expect("a built run has phase timings");

        assert_eq!(phases.copy.elapsed_ms, 12);
        assert_eq!(phases.preflight.elapsed_ms, 340);
        assert_eq!(phases.baseline.elapsed_ms, 500);

        let sweep = phases.sweep.expect("the sweep ran");

        assert_eq!(sweep.elapsed_ms, 42_000);
        assert_eq!(sweep.launches, 47);
        assert_eq!(sweep.probes, 12);
        assert_eq!((sweep.whole_selections, sweep.uncovered_selections), (31, 6));
        assert_eq!((sweep.item_candidates, sweep.item_probes, sweep.item_hits), (9, 4, 2));
        assert_eq!((sweep.reach_candidates, sweep.reach_probes, sweep.reach_hits), (7, 2, 1));
        let package = &sweep.packages[0];
        assert_eq!(
            (
                package.mutants(),
                package.first_started_ms(),
                package.settled_ms(),
                package.wall_span_ms()
            ),
            (7, 10, 410, 400)
        );
        assert_ne!(package.name(), Some("private-package"));
    }

    /// Nothing was built, so no phase ran, so there is nothing to profile.
    #[test]
    fn a_run_that_built_nothing_has_no_phases_at_all() {
        assert!(bundle(&plan(), None, &context()).phases.is_none());
    }

    #[test]
    fn failed_baseline_diagnostics_preserve_already_unviable_outcomes_without_a_session() {
        let mut plan = plan();
        for outcome in [Outcome::CompileError, Outcome::Pending] {
            let mut mutant = fixtures::mutant();
            mutant.outcome = outcome;
            plan.mutants.push(mutant);
        }
        let diagnostics = bundle(&plan, None, &context());
        let document: serde_json::Value = serde_json::from_str(&crate::diag::to_json(&diagnostics)).unwrap();
        assert_eq!(document["population"]["mutants"], 2);
        assert_eq!(
            document["outcomes"],
            serde_json::json!({
                "killed": 0,
                "survived": 0,
                "timeout": 0,
                "outOfMemory": 0,
                "flaky": 0,
                "unviable": 1,
                "ignored": 0,
                "uncovered": 0,
                "notBuilt": 0,
                "pending": 1
            })
        );
    }

    /// The one relationship the bundle guarantees by construction: the baseline restated in the
    /// phase profile is the very figure the build reports, because both read `session.baseline_wall`.
    /// The copy and preflight are subsets of the build and the sweep of the testing
    /// window, but those are guaranteed by where the clocks sit in a real run, not by this code, so
    /// they are not asserted here.
    #[test]
    fn the_baseline_phase_restates_the_build_baseline_exactly() {
        let built = bundle(&plan(), Some(&session_with(crate::exec::Phases::default())), &context());

        let baseline_phase = built.phases.expect("phases").baseline.elapsed_ms;
        let build_baseline = built.build.expect("build").baseline_ms;

        assert_eq!(baseline_phase, build_baseline);
    }

    #[test]
    fn build_rounds_report_package_withdrawals_under_the_identifier_policy() {
        let mut session = session_with(crate::exec::Phases::default());
        session.rounds_taken.push(crate::exec::Round {
            elapsed: Duration::from_millis(250),
            withdrew: 3,
            packages: vec![crate::exec::PackageWithdrawal {
                package: "private-package".into(),
                mutants: 3,
            }],
        });
        session.census.push(crate::exec::Withdrawal {
            package: "private-package".into(),
            code: "E0308".into(),
            category: "mismatched types".into(),
            replacement_site: true,
            mutator: "literal.int_decrement".into(),
            mutants: 3,
        });

        let mut build = bundle(&plan(), Some(&session), &context()).build.expect("build");
        let round = build.rounds.remove(0);

        assert_eq!((round.elapsed_ms, round.withdrew), (250, 3));
        assert_eq!(round.packages[0].mutants(), 3);
        assert_ne!(round.packages[0].name(), Some("private-package"));
        let withdrawal = &build.withdrawals[0];
        assert_ne!(withdrawal.package.as_deref(), Some("private-package"));
        assert_eq!(withdrawal.code, "E0308");
        assert_ne!(withdrawal.category, "mismatched types");
        assert_eq!(withdrawal.replacement_site, Some(true));
        assert_eq!(withdrawal.mutator, "literal.int_decrement");
        assert_eq!(withdrawal.mutants, 3);
    }

    #[test]
    fn build_withdrawals_retain_the_complete_census() {
        let mut session = session_with(crate::exec::Phases::default());
        session.census = (0..TOP + 2)
            .map(|index| crate::exec::Withdrawal {
                package: format!("package-{index}"),
                code: format!("E{index:04}"),
                category: format!("category-{index}"),
                replacement_site: index % 2 == 0,
                mutator: format!("mutator-{index}"),
                mutants: TOP + 2 - index,
            })
            .collect();

        let build = bundle(&plan(), Some(&session), &context()).build.expect("build");

        assert_eq!(build.withdrawals.len(), TOP + 2);
        assert_eq!(build.withdrawal_groups_omitted, 0);
        assert_eq!(build.withdrawal_mutants_omitted, 0);
    }

    #[test]
    fn build_rounds_preserve_the_unknown_package_sentinel() {
        let mut session = session_with(crate::exec::Phases::default());
        session.rounds_taken.push(crate::exec::Round {
            elapsed: Duration::from_millis(1),
            withdrew: 1,
            packages: vec![crate::exec::PackageWithdrawal {
                package: String::new().into(),
                mutants: 1,
            }],
        });
        session.census.push(crate::exec::Withdrawal {
            package: String::new(),
            code: "E0308".into(),
            category: "mismatched types".into(),
            replacement_site: true,
            mutator: "literal.int_decrement".into(),
            mutants: 1,
        });

        for redaction in [Redaction::Hashed, Redaction::Names, Redaction::Omitted] {
            let context = Context { redaction, ..context() };
            let build = bundle(&plan(), Some(&session), &context).build.expect("build");

            assert_eq!(build.rounds[0].packages[0].name(), None, "{redaction:?}");
            assert_eq!(build.withdrawals[0].package, None, "{redaction:?}");
        }
    }

    #[test]
    fn redacted_build_withdrawals_do_not_retain_source_authored_messages() {
        const PRIVATE: &str = "ProjectCodename cannot satisfy InternalProtocol";
        let mut session = session_with(crate::exec::Phases::default());
        session.census.push(crate::exec::Withdrawal {
            package: "subject".into(),
            code: String::new(),
            category: PRIVATE.into(),
            replacement_site: true,
            mutator: "literal.int_decrement".into(),
            mutants: 1,
        });

        for redaction in [Redaction::Hashed, Redaction::Omitted] {
            let context = Context { redaction, ..context() };
            let build = bundle(&plan(), Some(&session), &context).build.expect("build");

            assert!(!build.withdrawals[0].category.contains(PRIVATE), "{redaction:?}");
        }

        let context = Context {
            redaction: Redaction::Names,
            ..context()
        };
        let build = bundle(&plan(), Some(&session), &context).build.expect("build");
        assert_eq!(build.withdrawals[0].category, PRIVATE);
    }

    /// The document is read by a stranger, so the shape has to be exactly what old consumers expect:
    /// camelCase names, and a phase that did not run omitted rather than serialized as null.
    #[test]
    fn the_serialized_phases_use_camel_case_and_omit_the_phases_that_did_not_run() {
        let phases = crate::exec::Phases {
            initial_hints: None,
            copy: Duration::from_millis(1),
            preflight: Duration::from_millis(2),
            sweep: Some(crate::exec::SweepCost {
                elapsed: Duration::from_millis(3),
                launches: 4,
                probes: 5,
                exact_probes: 2,
                exact_hits: 1,
                inferred_probes: 3,
                inferred_hits: 2,
                launches_saved: 1,
                reach_launches_saved: 1,
                ..crate::exec::SweepCost::default()
            }),
        };

        let json = to_json(&bundle(&plan(), Some(&session_with(phases)), &context()));

        assert!(json.contains("\"phases\""), "{json}");
        assert!(json.contains("\"elapsedMs\""), "{json}");
        assert!(json.contains("\"launches\""), "{json}");
        assert!(json.contains("\"probes\""), "{json}");
        assert!(json.contains("\"reachLaunchesSaved\": 1"), "{json}");

        let without_sweep = to_json(&bundle(&plan(), Some(&session_with(crate::exec::Phases::default())), &context()));

        assert!(!without_sweep.contains("\"sweep\""), "{without_sweep}");
    }

    #[test]
    fn telemetry_reports_separate_population_attempts_and_concurrent_costs_without_frozen_identities() {
        use crate::exec::{AttemptCost, InitialHints, Phases, SweepAccounting, SweepCost};

        let killer = crate::discover::Killer {
            package: "private-initial-package".into(),
            target: "private-initial-target".into(),
            test: "private-initial-killer".into(),
        };
        let accounting = SweepAccounting {
            complete: true,
            initial_population: Some(43_164),
            initial_exact_hints: Some(34_603),
            initial_killer_confirmed: Some(245),
            exact: AttemptCost {
                launches: 50,
                execution_ms: 2_000,
                inconclusive: 3,
                ..AttemptCost::default()
            },
            inferred: AttemptCost {
                launches: 20,
                execution_ms: 1_000,
                misses: 7,
                ..AttemptCost::default()
            },
            fallback: AttemptCost {
                launches: 10,
                execution_ms: 3_000,
                ..AttemptCost::default()
            },
            confirmation: AttemptCost {
                launches: 5,
                execution_ms: 500,
                ..AttemptCost::default()
            },
            duplicate_launches_avoided: 12,
            live_refresh_failures: 2,
        };
        let sweep = SweepCost {
            elapsed: Duration::from_millis(1_500),
            accounting: Some(accounting.clone()),
            confirmed_initial_killers: std::iter::once("private-initial-confirmed-mutant".into()).collect(),
            ..SweepCost::default()
        };
        let session = session_with(Phases {
            initial_hints: Some(InitialHints {
                population: 43_164,
                killers: std::iter::once(("private-initial-mutant".into(), killer)).collect(),
            }),
            sweep: Some(sweep.clone()),
            ..Phases::default()
        });
        for redaction in [Redaction::Names, Redaction::Hashed, Redaction::Omitted] {
            let mut context = context();
            context.redaction = redaction;
            let document = to_json(&bundle(&plan(), Some(&session), &context));
            let json: serde_json::Value = serde_json::from_str(&document).unwrap();
            let reported = &json["phases"]["sweep"];
            assert_eq!(reported["elapsedMs"], 1_500);
            assert_eq!(reported["accounting"], serde_json::to_value(&accounting).unwrap());
            assert_eq!(reported["accounting"]["initialExactHints"], 34_603);
            assert_eq!(reported["accounting"]["exact"]["launchAttempts"], 50);
            assert_eq!(reported["accounting"]["confirmation"]["executionMs"], 500);
            assert!(
                !document.contains("private-initial-"),
                "frozen identities belong only in local prepared state"
            );
        }
        let live = sweep.live_json().unwrap();
        assert!(
            !live.contains("private-initial-"),
            "live reports contain no frozen hint or confirmation identities"
        );
        let live: serde_json::Value = serde_json::from_str(&live).unwrap();
        assert_eq!(live["schemaVersion"], 1);
        assert_eq!(live["sweepWallMs"], 1_500);
        assert_eq!(live["accounting"]["fallback"]["executionMs"], 3_000);
        assert_eq!(live["accounting"], serde_json::to_value(accounting).unwrap());
    }

    #[test]
    fn inferred_test_counters_preserve_diagnostic_field_names() {
        let mut legacy = serde_json::to_value(SweepPhase::default()).unwrap();
        for (field, count) in [
            ("generalizedProbes", 7),
            ("generalizedHits", 3),
            ("generalizedRejected", 5),
            ("generalizedCandidates", 11),
        ] {
            legacy[field] = serde_json::json!(count);
        }
        let restored: SweepPhase = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(restored.inferred_probes, 7);
        assert_eq!(restored.inferred_hits, 3);
        assert_eq!(restored.inferred_rejected, 5);
        assert_eq!(restored.inferred_candidates, 11);
        assert_eq!(serde_json::to_value(restored).unwrap(), legacy);
    }

    /// The whole point of the file. Anything a reader has to take on trust before attaching it to a
    /// public issue is a reason not to attach it.
    #[test]
    fn the_bundle_carries_no_absolute_path_and_no_source_text() {
        let json = to_json(&bundle(&plan(), None, &context()));

        assert!(!json.contains("/work/subject"), "{json}");
        assert!(!json.contains("projectRoot"), "{json}");
    }

    #[test]
    fn hashing_is_the_default_and_hides_the_name() {
        assert_eq!(Redaction::default(), Redaction::Hashed);

        let hashed = Redaction::Hashed.apply("secret-product").expect("hashed");

        assert_ne!(hashed, "secret-product");
        assert_eq!(hashed.len(), HASH_WIDTH);
    }

    /// A hash nobody can group by is no better than omitting the name.
    #[test]
    fn hashing_the_same_name_twice_gives_the_same_label() {
        assert_eq!(Redaction::Hashed.apply("subject"), Redaction::Hashed.apply("subject"));
        assert_ne!(Redaction::Hashed.apply("subject"), Redaction::Hashed.apply("other"));
    }

    #[test]
    fn omitting_leaves_no_label_at_all() {
        assert_eq!(Redaction::Omitted.apply("secret-product"), None);
        assert_eq!(Redaction::Names.apply("secret-product").as_deref(), Some("secret-product"));
    }

    #[test]
    fn the_bundle_says_which_schema_it_is() {
        assert_eq!(bundle(&plan(), None, &context()).schema_version, "7");
    }

    #[test]
    fn serialized_bundle_names_the_tool_and_preserves_exact_mutant_cpu_milliseconds() {
        let mut plan = plan();
        let mut measured = mutant("subject", "arith.add_to_sub");
        measured.elapsed_ms = 41;
        plan.mutants = vec![measured];

        let json = to_json(&bundle(&plan, None, &context()));
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid bundle");

        assert_eq!(value["tool"]["name"], "cargo-gamma");
        assert_eq!(value["redaction"], "hashed");
        assert_eq!(value["run"]["cpuMs"], 41);
    }

    /// The first question to ask of a slow run, so the split has to be right rather than plausible.
    #[test]
    fn the_fixed_and_testing_split_adds_up_to_the_wall_time() {
        let run = bundle(&plan(), None, &context()).run;

        assert_eq!(run.wall_ms, 100_000);
        assert_eq!(run.fixed_ms + run.testing_ms, run.wall_ms);
    }

    #[test]
    fn fractional_milliseconds_keep_the_displayed_duration_split_consistent() {
        let mut session = session_with(crate::exec::Phases::default());
        session.build = Duration::from_micros(4_400);
        session.baseline_wall = Duration::from_micros(2_500);
        let context = Context {
            wall: Duration::from_micros(10_100),
            ..context()
        };

        let run = bundle(&plan(), Some(&session), &context).run;

        assert_eq!((run.wall_ms, run.fixed_ms, run.testing_ms), (10, 6, 4));
        assert_eq!(run.fixed_ms + run.testing_ms, run.wall_ms);
    }

    #[test]
    fn redacted_toolchains_hide_environment_derived_program_paths() {
        let private = "/opt/acme/private-wrapper";
        let toolchain = Some(format!(
            "rustc=/toolchains/rustc\ncargo=/toolchains/cargo\nrustc_wrapper=\nrustc_workspace_wrapper={private}\nrustc 1.90.0\ncargo 1.90.0"
        ));

        assert_eq!(
            redact_toolchain(toolchain.clone(), Redaction::Names),
            toolchain,
            "unredacted rendering must preserve every tool prefix and version line exactly"
        );

        for redaction in [Redaction::Hashed, Redaction::Omitted] {
            let redacted = redact_toolchain(toolchain.clone(), redaction).expect("toolchain");

            assert!(!redacted.contains(private), "{redaction:?}: {redacted}");
            assert!(redacted.contains("rustc 1.90.0"), "{redaction:?}: {redacted}");
        }
    }

    #[test]
    // This test owns a process environment marker and relaunches the test binary so the serialized
    // child process observes the real environment-redaction boundary.
    #[cfg(not(miri))]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn serialized_redacted_bundles_hide_workspace_wrapper_environment_paths() {
        const CHILD: &str = "CARGO_GAMMA_DIAG_REDACTION_CHILD";
        const PRIVATE: &str = "/opt/acme/private-wrapper";

        if std::env::var_os(CHILD).is_some() {
            for redaction in [Redaction::Hashed, Redaction::Omitted] {
                let context = Context { redaction, ..context() };
                let json = to_json(&bundle(&plan(), None, &context));

                assert!(!json.contains(PRIVATE), "{redaction:?}: {json}");
            }

            return;
        }

        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "diag::bundle::tests::serialized_redacted_bundles_hide_workspace_wrapper_environment_paths",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("RUSTC_WORKSPACE_WRAPPER", PRIVATE)
            .output()
            .expect("diagnostic child process");

        assert!(
            output.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn concurrent_baselines_use_wall_time_and_keep_cores_distinct_from_jobs() {
        let mut session = session_with(crate::exec::Phases::default());
        session.build = Duration::from_secs(7);
        session.baseline = Duration::from_secs(5);
        session.baseline_wall = Duration::from_secs(2);

        let context = Context {
            cores: 3,
            jobs: 7,
            wall: Duration::from_secs(20),
            ..context()
        };
        let bundle = bundle(&plan(), Some(&session), &context);

        assert_eq!(
            (bundle.run.wall_ms, bundle.run.fixed_ms, bundle.run.testing_ms),
            (20_000, 9_000, 11_000)
        );
        assert_eq!(bundle.build.expect("build").baseline_ms, 2_000);
        assert_eq!(bundle.phases.expect("phases").baseline.elapsed_ms, 2_000);
        assert_eq!(bundle.host.cores, 3);
        assert_eq!(bundle.config.jobs, 7);
    }

    #[test]
    fn effective_jobs_is_cpu_over_the_testing_window() {
        assert!((effective(Duration::from_secs(30), Duration::from_secs(10)) - 3.0).abs() < f64::EPSILON);
        assert!(effective(Duration::from_secs(1), Duration::ZERO).abs() < f64::EPSILON);
    }

    #[test]
    fn percentiles_come_from_the_ascending_list() {
        let spent = [1_u64, 2, 3, 4, 5, 6, 7, 8, 9, 10];

        assert_eq!(percentile(&spent, 0.50), 6);
        assert_eq!(percentile(&spent, 0.90), 9);
        assert_eq!(percentile(&spent, 0.0), 1);
        assert_eq!(percentile(&[], 0.5), 0);
    }

    #[test]
    fn a_run_that_measured_nothing_has_no_duration_distribution() {
        assert!(durations_of(&[]).is_none());
    }

    #[test]
    fn duration_distribution_filters_zeroes_sorts_and_preserves_every_endpoint() {
        let mut plan = plan();
        plan.mutants = [0_u64, 40, 10, 30, 20]
            .into_iter()
            .map(|elapsed_ms| {
                let mut mutant = mutant("subject", "arith.add_to_sub");
                mutant.elapsed_ms = elapsed_ms;
                mutant
            })
            .collect();

        let durations = durations_of(&plan.mutants).expect("positive measurements");
        assert_eq!(
            (
                durations.evaluated,
                durations.min_ms,
                durations.p50_ms,
                durations.p90_ms,
                durations.p99_ms,
                durations.max_ms,
            ),
            (4, 10, 30, 40, 40, 40)
        );
    }

    #[test]
    fn ordering_hint_diagnostics_exist_when_either_input_dimension_is_nonzero() {
        for ordering in [
            crate::exec::OrderingHints {
                offered: 1,
                confirmed: 0,
                rounds: 0,
            },
            crate::exec::OrderingHints {
                offered: 0,
                confirmed: 0,
                rounds: 1,
            },
        ] {
            let session = Session {
                ordering,
                ..session_with(crate::exec::Phases::default())
            };
            let hints = bundle(&plan(), Some(&session), &context())
                .build
                .expect("build")
                .ordering_hints
                .expect("one nonzero dimension is meaningful");
            assert_eq!(hints.offered, ordering.offered);
            assert_eq!(hints.rounds, ordering.rounds);
        }

        assert!(
            bundle(&plan(), Some(&session_with(crate::exec::Phases::default())), &context())
                .build
                .expect("build")
                .ordering_hints
                .is_none()
        );
    }

    #[test]
    fn breakdown_keeps_exactly_the_twenty_most_expensive_groups() {
        let limit = u64::try_from(TOP).expect("the twenty-row bound fits in u64");
        let mutants: Vec<_> = (0_u64..limit + 2)
            .map(|index| {
                let mut mutant = mutant(&format!("package-{index}"), "arith.add_to_sub");
                mutant.elapsed_ms = index + 1;
                mutant
            })
            .collect();

        let rows = breakdowns(&mutants, Redaction::Names).packages;
        assert_eq!(rows.len(), TOP);
        assert_eq!(rows.first().and_then(|row| row.name.as_deref()), Some("package-21"));
        assert_eq!(rows.last().and_then(|row| row.name.as_deref()), Some("package-2"));
    }

    /// A mutator name is ours, and it is the most useful axis in the document; hashing it would
    /// leave the bundle unable to answer the question it is most often opened for.
    #[test]
    fn mutator_names_survive_redaction_while_package_names_do_not() {
        let mut plan = plan();

        plan.mutants = vec![mutant("subject", "arith.add_to_sub")];

        let built = bundle(&plan, None, &context());

        assert_eq!(built.mutators[0].name.as_deref(), Some("arith.add_to_sub"));
        assert_ne!(built.packages[0].name.as_deref(), Some("subject"));
        assert!(built.packages[0].name.is_some(), "the row still has to be groupable");
    }

    #[test]
    fn the_breakdown_ranks_the_most_expensive_group_first() {
        let mut plan = plan();
        let mut cheap = mutant("cheap", "arith.add_to_sub");
        let mut dear = mutant("dear", "relational.lt_to_le");

        cheap.elapsed_ms = 10;
        dear.elapsed_ms = 900;
        plan.mutants = vec![cheap, dear];

        let built = bundle(&plan, None, &context());

        assert_eq!(built.mutators[0].name.as_deref(), Some("relational.lt_to_le"));
        assert_eq!(built.mutators[0].cpu_ms, 900);
    }

    #[test]
    fn confidence_breakdown_reconciles_outcomes_and_counts_exclusive_killers() {
        let mut plan = plan();
        let mut proven_unique = mutant("subject", "arith.add_to_sub");
        proven_unique.confidence = cargo_gamma_engine::ops::collect::Confidence::Proven;
        proven_unique.outcome = Outcome::Killed;
        proven_unique.killed_by = Some("same_name".to_owned());
        proven_unique.killer = Some(crate::model::KillerIdentity {
            package: "subject".to_owned(),
            target: "lib:shared".to_owned(),
            test: "same_name".to_owned(),
        });

        let mut proven_shared = mutant("subject", "arith.add_to_sub");
        proven_shared.confidence = cargo_gamma_engine::ops::collect::Confidence::Proven;
        proven_shared.outcome = Outcome::Killed;
        proven_shared.killed_by = Some("shared".to_owned());

        let mut optimistic_shared = mutant("subject", "literal.int_decrement");
        optimistic_shared.confidence = cargo_gamma_engine::ops::collect::Confidence::Optimistic;
        optimistic_shared.outcome = Outcome::Killed;
        optimistic_shared.killed_by = Some("shared".to_owned());

        let mut optimistic_unique = mutant("subject", "literal.int_decrement");
        optimistic_unique.confidence = cargo_gamma_engine::ops::collect::Confidence::Optimistic;
        optimistic_unique.outcome = Outcome::Killed;
        optimistic_unique.killed_by = Some("same_name".to_owned());
        optimistic_unique.killer = Some(crate::model::KillerIdentity {
            package: "subject".to_owned(),
            target: "bin:shared".to_owned(),
            test: "same_name".to_owned(),
        });

        let mut explicit_unique = mutant("subject", "fn_value.stated");
        explicit_unique.confidence = cargo_gamma_engine::ops::collect::Confidence::Explicit;
        explicit_unique.outcome = Outcome::Killed;
        explicit_unique.killed_by = Some("explicit".to_owned());

        let mut optimistic_unviable = mutant("subject", "literal.int_decrement");
        optimistic_unviable.confidence = cargo_gamma_engine::ops::collect::Confidence::Optimistic;
        optimistic_unviable.outcome = Outcome::CompileError;
        plan.mutants = vec![
            proven_unique,
            proven_shared,
            optimistic_shared,
            optimistic_unique,
            optimistic_unviable,
            explicit_unique,
        ];

        let built = bundle(&plan, None, &context());
        let proven = built
            .confidence
            .iter()
            .find(|row| row.name.as_deref() == Some("proven"))
            .expect("proven confidence row");
        let optimistic = built
            .confidence
            .iter()
            .find(|row| row.name.as_deref() == Some("optimistic"))
            .expect("optimistic confidence row");
        let explicit = built
            .confidence
            .iter()
            .find(|row| row.name.as_deref() == Some("explicit"))
            .expect("explicit confidence row");

        assert_eq!((proven.mutants, proven.viable, proven.killed, proven.unviable), (2, 2, 2, 0));
        assert_eq!(proven.unique_killers, 1);
        assert_eq!(
            (optimistic.mutants, optimistic.viable, optimistic.killed, optimistic.unviable),
            (3, 2, 2, 1)
        );
        assert_eq!(optimistic.unique_killers, 1);
        assert_eq!((explicit.mutants, explicit.viable, explicit.killed), (1, 1, 1));
        assert_eq!(explicit.unique_killers, 1);
    }

    #[test]
    fn flaky_mutants_are_viable_but_remain_outside_scoring() {
        let mut flaky = mutant("subject", "arith.add_to_sub");
        flaky.outcome = Outcome::Flaky;
        assert!(!flaky.outcome.is_valid());

        let mut accumulator = BreakdownAccumulator::default();
        accumulator.add(&flaky, "group");
        let rows = accumulator.finish(Redaction::Names);

        assert_eq!(rows[0].viable, 1);
        assert_eq!(rows[0].killed, 0);
        assert_eq!(rows[0].survivors, 0);
        assert_eq!(rows[0].unviable, 0);
    }

    #[test]
    fn mixed_legacy_and_full_killers_are_not_claimed_as_exclusive() {
        let mut full = mutant("subject", "arith.add_to_sub");
        full.outcome = Outcome::Killed;
        full.killed_by = Some("tests::caught".to_owned());
        full.killer = Some(crate::model::KillerIdentity {
            package: "subject".to_owned(),
            target: "lib:subject".to_owned(),
            test: "tests::caught".to_owned(),
        });
        let mut legacy = mutant("subject", "literal.int_decrement");
        legacy.outcome = Outcome::Killed;
        legacy.killed_by = Some("tests::caught".to_owned());

        let mut accumulator = BreakdownAccumulator::default();
        accumulator.add(&full, "full");
        accumulator.add(&legacy, "legacy");
        let rows = accumulator.finish(Redaction::Names);

        assert!(rows.iter().all(|row| row.unique_killers == 0), "{rows:?}");
    }

    fn mutant(package: &str, mutator: &str) -> Mutant {
        Mutant {
            id: "id".to_owned().into(),
            package: package.to_owned().into(),
            mutator: mutator.to_owned().into(),
            ..fixtures::mutant()
        }
    }
}
