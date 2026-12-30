# Scheduling

## Contents

* [Shared test resources](#shared-test-resources)
* [Target-linkage discovery](#1-target-linkage-discovery)
  * [Coarse package admission](#11-coarse-package-admission)
  * [Compiler-captured exact source linkage](#12-compiler-captured-exact-source-linkage)
* [Baselining](#2-baselining)
* [Loading hints](#3-loading-hints)
* [Scheduling mutant work](#4-scheduling-mutant-work)
* [Testing one mutant](#5-testing-one-mutant)
* [Learning during the sweep](#6-learning-during-the-sweep)
* [Persistence and reporting](#7-persistence-and-reporting)

This document describes how cargo-gamma chooses test work.
It starts with target linkage, the source files linked into test binaries.
Gamma discovers this linkage before running the unmutated baseline.
This document describes the current implementation, not a proposed replacement.

```mermaid
flowchart TD
    build[1. Build and target-linkage discovery]
    baseline[2. Baseline measurements]
    hints[3. Loaded execution hints]
    queue[4. Assignment-time scheduler]
    tests[5. Mutant verdicts]
    learning[6. Updated in-memory knowledge]
    persistence[7. Run record and diagnostics]

    build --> baseline
    baseline --> queue
    hints --> queue
    queue --> tests --> learning --> persistence
```

## Shared test resources

Tests can declare a named shared resource with `#[gamma::resource("name")]`.
A function annotation applies to that exact test.
It requires a test attribute such as `#[test]` or `#[tokio::test]`.
An inline-module annotation applies to every execution of its containing test
target.
The source declares resource identity, not machine policy.

The `[resources]` table in `gamma.toml` sets capacities.
Repeatable `--resource-concurrency NAME=N` arguments override those values.
Omitted capacities default to one.
Capacities for resources outside the selected packages remain inactive.
They do not invalidate a package-scoped campaign.

Before launching a baseline, mutant, or confirmation process, Gamma reserves all
resources for that selection together.
It releases them when the complete process tree ends.
Reservations apply to the
actual test selection rather than the union of a mutant's possible future work.
The process-level reservation remains authoritative. Unrelated tests remain
parallel.

## 1. Target-linkage discovery

This phase removes test binaries proven unrelated to every pending mutant.
It avoids building, baselining, or running those binaries.
The phase forms part of build preparation and has no separate progress label.

### 1.1. Coarse package admission

Package admission establishes which test binaries can judge each mutant.
It follows configured policy and Cargo's package graph.
The test oracle is the admitted set of tests.

- The configured test scope first admits packages:
  - Package-local testing admits the mutant's own package.
  - `--test-package` admits named oracle packages.
  - `--test-workspace` admits the workspace.
- Cargo dependency analysis then removes admitted package/binary relationships
  that cannot reach the mutated package.
- Unknown package relationships fail open and remain admitted.

This is crate/package-level reachability. It says that a binary can link the
mutated crate, not that it links a particular source file or executes a
particular mutation site.

The output maps each mutant's package to the test
binaries permitted to judge it.

### 1.2. Compiler-captured exact source linkage

Exact source linkage narrows package-level candidates to binaries that link each
pending mutated source file.
It uses compiler records rather than package relationships alone.
Unknown linkage retains the package-level selection.

Phase 1.2 cannot replace phase 1.1:

- Package admission is policy. A reverse-dependent package can link the source
  but is not allowed to judge it unless `--test-package` or `--test-workspace`
  admits that package.
- Exact linkage is optional evidence and can be unavailable or ambiguous.
  Phase 1.1 remains the conservative fallback.
- Exact linkage only narrows the admitted set. It never introduces a binary
  excluded by package policy.

Conceptually, final candidates are the package-policy candidates intersected
with proven source-linked binaries when exact evidence is available. Without
that evidence, the package-policy candidates remain unchanged.

During the successful Cargo preparation build, cargo-gamma installs itself as a
`RUSTC_WRAPPER`. The wrapper:

- Forwards every invocation to the configured original wrapper or `rustc`.
- Returns the compiler's representable exit code to Cargo unchanged.
  Failure to launch the compiler or obtain an exit code returns failure.
- Records only successful compiler invocations.
- Records the crate name and type, `--test` state, primary Rust source,
  output directory, extra filename, and every path-bearing `--extern`.
- Marks an invocation opaque when an external dependency cannot be associated
  with a concrete artifact path.

If Cargo configuration declares either `build.rustc-wrapper` or
`build.rustc-workspace-wrapper`, cargo-gamma conservatively stands down from
compiler interposition. A relative configured wrapper is resolved from the
configuration that declared it, and moving that path into the scratch
workspace can invoke a different program. Package-level reachability remains
the safe fallback when exact compiler capture is unavailable.

Cargo's JSON `compiler-artifact` messages independently identify each package,
target kind, target source, executable, and emitted artifact. Cargo-gamma
associates a test artifact with a compiler capture only when:

- The target source matches.
- The capture is a test compilation.
- Output directory, crate name, and extra filename identify the artifact.
- Every artifact Cargo reports for that compilation yields the same answer.

Starting at that test compilation, cargo-gamma walks the captured `--extern`
graph:

- Registry and Git artifacts terminate traversal because their source is
  outside the workspace.
- Workspace artifacts resolve to exactly one captured compiler invocation.
  Gamma traverses them recursively.
- Each invocation's dep-info file contributes workspace-relative Rust source
  dependencies.
- The dep-info must include the invocation's primary source.

The result is a set of workspace source files proven to feed each test binary.
Cargo-gamma uses this information to:

- Derive exact `--test <name>` Cargo selectors for integration-test targets.
- Retain package-level `--tests` selection for library, binary, and example
  unit-test harnesses, which `cargo build` cannot name exactly.
- Discard built test binaries whose proven linked-source set contains no
  pending mutated file.

This analysis is an optimization, never exclusion by assumption. Missing or
corrupt captures, ambiguous artifact matches, opaque workspace dependencies,
missing dep-info, inconsistent Cargo artifacts, or unsupported target kinds
abandon exact narrowing. The run retains the coarser package-level result. If
the exact-selector build fails, cargo-gamma retries the build with all test
targets before that failure can affect a mutant.

The outputs are:

- Each test binary annotated with proven linked workspace source files or `unknown`.
- Exact Cargo target selectors when every relevant association is known.
- The retained test-binary set, after removing only binaries proven unrelated
  to every pending mutant.

## 2. Baselining

The baseline runs every retained test binary without an active mutant.
It establishes that the selected tests pass.
It also measures the execution characteristics used to assess later mutant runs.

For each test binary, the baseline records:

- Package, target, executable, and the linked-source result established above.
- Whole-binary duration.
- Number of tests, when the harness reports it.
- Timeout, stall, and memory calibration.
- Candidate mutated source files.
  Exact capture supplies proven linked files.
  Unknown linkage retains conservative package-level candidates.

Neither source-file result proves that a test executes a particular mutation site.
Ordinary active-mutant launches observe site execution separately.

## 3. Loading hints

Hints preserve test ordering learned by earlier campaigns.
Gamma uses them to try likely killing tests and useful binaries earlier.
Hints do not replace fresh test results.

With incremental behavior enabled, cargo-gamma merges hints in this order:

- The configured [hints files](CONFIG.md#hints-files) in list order, or `gamma-hints.yaml` for an empty list.
- `last-gamma-run.json`, the completed local run record.
- The incomplete local run record, if present.

Later inputs replace matching hints. Workspace files match exact hints by source file and mutant ID.
Generalized hints merge separately, so unsupported generalized data does not cancel an exact override.

A mutant ID is the content-derived identifier of one specific generated
replacement. It is derived from the workspace-relative source file, enclosing
item, mutator, normalized original site text, occurrence, and replacement
index. It is independent of the run-local ordinal and source line number, so
unrelated edits elsewhere in a file do not invalidate it.

Hints can contain:

- An exact previously killing `{ package, kind-qualified target, test }` for a mutant ID.
- Ranked exact tests for a stable `(source file, enclosing item)`.
- Ranked test binaries for a source file.
- Test sets known to reach a stable source site.
- Historical compiler-unviable mutant IDs.

Test and reach hints are guesses, not verdicts.
Gamma runs a hinted test or binary again before it affects the result.
Missing, stale, corrupt, or unsupported hints use scheduling without those hints.

Compiler history in retained campaign records has a separate policy role.
When `compiler-exclusions.json` does not exist, historical compiler-unviable
IDs from completed or incomplete run records initialize that inventory. Its applicable exact IDs
are excluded from execution and scoring, not merely reordered.
This is explicit exclusion policy, not a cache requiring matching compiler context.
Repairs to schema generation or attribution require fresh assessment of affected
evidence.
Gamma does not seed an existing inventory again, so user removals remain effective.

Compiler-unviable IDs in checked-in hints only affect build ordering. They
do not initialize exclusions or withdraw fresh candidates.

The version-4 YAML artifact groups exact mutant hints by workspace-relative source
file. Each file group contains a deterministic table of distinct killer
identities, and its mutant entries refer to those identities by index. The
source path and repeated package, target, and test strings therefore occur
once per shared group instead of once per mutant. Generalized item, file, and
reach hints retain their independently versioned representation and interned
reach-test sets.

Its `context` contains the repository HEAD SHA and UTC generation date only.
Those fields describe the artifact generation's origin.
They do not control hint eligibility or attribute retained knowledge to that commit.
Malformed artifacts, foreign producers, and unsupported versions are
ignored rather than partially trusted.

Loading produces these mappings:

- Mutant ID to exact candidate killing test.
- `(source file, item)` to ranked candidate tests.
- Source file to ranked candidate binaries.
- Stable source site to previously observed reaching tests.
- Historical compiler-unviable IDs for build ordering.

## 4. Scheduling mutant work

Scheduling overlaps independent work and shares useful results before related
work starts.
It also avoids leaving expensive work until only one worker remains active.
Workers request assignments when they are ready.

Cargo-gamma estimates each pending mutant's serial test cost:

- Exact killer hint: a short filtered probe plus a small fallback allowance
  weighted by misses.
- Whole-binary fallback: half the whole-binary baseline as the initial cost
  assumption for a killed mutant.

Saved selection hints seed inferred candidates' scheduling probability and probe
cost from the hint artifact's hit, miss, measured-time, and sample counters.
Inferred-test probes have a bounded candidate set.
A miss or inconclusive probe falls back to the admitted selection.
Gamma does not enumerate every possible test subset.

Gamma partitions the cost order into package queues and interleaves them.
This order provides repeatable package fairness and longest-work-first secondary
priority.
Workers request assignments rather than advancing a fixed cursor.

Each package keeps an ordered queue of its currently eligible candidates, and
the global frontier contains only the best candidate from each package.
The frontier is the set of candidates available for selection.
Selection reads its first entry instead of scanning all mutants again.
Claims and completions update ordering keys only for candidates in the affected
source file.
Package-turn fairness updates only that package's global entry. Claimed work is
removed permanently within each pass, and a separate remaining count identifies
an exhausted pass.

After the global exact-hint pass, completed mutants leave the
frontier and sibling benefits and full-binary discovery costs are recomputed
for the unresolved population.

The scheduler preserves package-turn fairness first. Within a package, a
function with a fresh named killer takes priority while that candidate's
seed-plus-transfer-hit count is at least its transfer-miss count. Freshness
requires a named kill in this campaign, not merely a persisted hint. Repeated
misses remove this exploitation boost without retiring the candidate.

The next priority is discovery distance:

1. An item in a file with no active mutant.
2. An inactive item in an active file, preferring the least-contended file.
3. Another mutant in an already-active item.

Within the same distance tier the scheduler prefers
greater learning leverage per estimated evaluation cost, retains longest-work-first
value, and finally uses the stable pre-sweep order. Learning leverage is the
number of pending siblings that can reuse the completed mutant's observations.

Same-item mutants can execute concurrently.
Gamma does not leave workers idle to wait for results from queued siblings.
Every phase uses the configured job
count, even when it exceeds available CPU parallelism. There is no aggregate
memory reservation or scheduler-imposed memory envelope. Users reduce the job
count when concurrent execution exhausts system memory. Per-process memory
limits and named-resource capacities remain enforced.

The output is fixed scheduling-cost metadata and a synchronized
assignment-time scheduler tracking remaining work and active file and item
reservations.

## 5. Testing one mutant

Gamma tests one mutant until it obtains a trustworthy verdict.
It tries likely killing tests before whole binaries.
Passing selected cases does not establish survival.

Whole-binary inference and fallback use the same ordering:

1. Binaries with killing evidence for the same item, usually a function.
2. Binaries with killing evidence elsewhere in the same source file.
3. Remaining binaries from the mutant's own package, then other selected packages.

Within each tier, Gamma divides killing evidence by one plus observed whole-binary
passes, then by whole-binary duration. Larger values rank first.
Gamma uses item-local timings, then file-local timings, then the baseline.
Individual test timings do not stand in for whole-binary timings.
Shorter duration and stable reachable order break ties.
When an inferred pass updates both pass counters, Gamma counts it once for this ranking.

Counts are seeded from known exact-killer hints, including historical mutants,
and updated by observed kills from any execution stage. Rechecking a known
mutant does not count it twice. A different killer moves that mutant's credit
to the new binary. Unnamed kills also count. Passing, flaky, and
resource-failing probes do not add kills.

Each mutant snapshots the latest evidence when entering either whole-binary stage.
Concurrent discoveries affect later snapshots.
Baseline-sorted reachable order remains the reference for final non-killing
outcome precedence, independently of execution order.

The campaign drains exact hints across the population first. Each worker then
takes an unresolved mutant through the remaining stages to a final verdict:

1. Exact checked-in or local killing-test hints.
2. Ranked same-item exact tests, followed by persisted exact-site reach candidates.
   Both libtest and nextest retain the first six eligible distinct cases and
   execute them individually in priority order, without grouping by binary.
3. Every distinct inferred full binary, best-first, including binaries identified
   by named cases, item/file reach observations, and file-local kills.
4. Remaining reachable full binaries in the same cost-aware order, reusing all full-binary
   results from phase 3.

Only the exact-hint pass is a global barrier. Each later stage reads the current
learning state. A named killer discovered by full-binary execution is published
before the worker claims another mutant, so queued siblings can immediately
benefit from named inference.

A kill settles immediately, regardless of its binary's position.
Loss of containment aborts the campaign immediately. Without a kill, the first
non-passing full-binary result in stable reachable order determines the outcome.
Only passing named probes suppress duplicate cases. Inconclusive named probes
remain eligible. Passing selected cases never proves survival.

Each mutant runs
one selection at a time, including under nextest. Parallelism is across mutants.
Unreachable, filtered, duplicate, and already-passing cases do not consume the
six-case allowance. Full-binary inference retains all candidates regardless of
the named-case cap.

Inferred-test evidence distinguishes the exact kill or reach observation that
seeded a candidate from transfer evidence gathered against other mutants. A
candidate's transfer history ranks it without an economic admission filter,
two-miss retirement, or a campaign-wide cold-start circuit breaker.

A candidate failure is a transfer hit and a clean pass is a transfer miss.
Passing named attempts also teach Gamma the minimum observed duration for that
case and test binary. This needs no extra baseline runs.
Among same-item candidates with equal negative evidence and killing records,
that minimum supplies the execution cost. Without a passing sample, Gamma uses
the existing mean duration. Site-reach candidates retain their upstream order.

Later exact and inferred named attempts use this minimum with the effective
timeout multiplier. The configured timeout floor still applies, and the budget
never exceeds the ordinary whole-binary timeout.
Before a passing sample exists, Gamma keeps the ordinary timeout.
If a binary has no timeout, named attempts also have no timeout.
Failed, timed-out, and otherwise inconclusive attempts never lower the minimum.
The timing is shared across files within the sweep and starts cold after resume.
An expired named attempt still advances to the required whole-binary execution.
Whole-binary budgets and resource confirmation keep their existing rules.

Timeouts, stalls, memory exhaustion, flakes, enumeration failures, metering
loss, and unjudged launches are inconclusive and do not alter that candidate's
hit or miss counters.
Canonical execution means the required whole-binary fallback.
Its passing outcomes reduce the priority of existing binary candidates under
the whole-binary ranking above. Conclusive fallback outcomes also update existing
file candidates' transfer counters and whole-binary timings.
This evidence never creates a candidate, excludes required work, or determines a verdict.

The output is one mutant outcome, elapsed time, an optional killing test, and
optional diagnostic note.

## 6. Learning during the sweep

Completed mutant work improves ordering for related mutants.
This applies before those mutants commit to their test work.
Workers share observations before releasing their assignments.

Workers prefer independent files and items, but do not withhold same-item
siblings while waiting for learning. All exact hinted kills are published before
the inferred named-test phase starts.

A completed mutant publishes:

- Its exact killing test for later mutants in the same item.
- Its killing or reaching binary for later mutants in the same file.
- Lower-weight negative ranking evidence when a known candidate binary passes
  cleanly during canonical execution.
- Safe negative reach evidence for another replacement at the exact same
  stable source site.

The unmutated baseline records entry into supported functions with live mutants.
Each function group uses its smallest live ordinal in the final compiled schema.
Normal selection omits a binary for every mutant in an unvisited group.
Missing or invalid coverage retains execution. This assumes repeatable paths
and applies with resource protections enabled. Skipped binaries have no
per-mutant resource measurement; executed binaries retain their limits.
The map stays within the campaign and survives same-campaign resume.

Ordinary active-mutant launches also report reach through `GAMMA_REACH`.
Only a complete, sealed, passing
whole-binary observation can establish that its binary did not reach the
active site. That absence transfers only to another replacement at the same
stable site while deterministic reach narrowing is enabled. Filtered,
failed, incomplete, and nondeterministic observations never establish absence.
`--whole-test-binaries` suppresses case-level probes, function-based exclusions,
and deterministic reach narrowing.

The worker publishes all learning before releasing its file/item reservation.
This includes exact tests, reaching binaries, file binaries, soft canonical
negatives, and safe negative reach.
Related follow-on assignments therefore observe completed learning.

The output contains updated exact killing tests and ranked item/file candidates
in memory.
Candidates retain separate seed and transfer evidence.
It also contains safe exact-site reach exclusions for work that is not yet started.

## 7. Persistence and reporting

Persistence saves scheduling knowledge for later campaigns without carrying
forward a score.
Reporting shows whether hints and reach evidence reduced execution cost.
The run record and diagnostics retain the measured work.

After the sweep:

- Exact mutant killers and generalized item/file/reach knowledge are stored in
  the local run record.
- `cargo gamma hints` incrementally promotes applicable knowledge into the
  [configured output](CONFIG.md#hints-files) (`gamma-hints.yaml` by default) and preserves entries outside its selection.
  `--replace` rebuilds it from the selected population.
- Build-round diagnostics attribute each round's withdrawals to packages. The
  elapsed time remains the measured workspace-wide Cargo invocation and is not
  divided into fictitious package durations.
- Selection diagnostics count whole-binary and uncovered decisions.
- Hint funnels report candidates, attempts, and hits for exact mutant hints and
  inferred item, reach, and file tiers.
- `gamma-selection.jsonl` receives each mutant's completed attempts as one worker-side batch.
  It records and immediately flushes every retained attempt.
  Each entry contains mutant ordinal, candidate tier and rank, binary and optional
  test identity, result, elapsed time, and canonical fallback estimate.
  Results distinguish hit, miss, and inconclusive attempts.
  Serialization reuses one buffer and issues one write per complete record.

  The journal retains at most 64 MiB per campaign, then appends a truncation record.
  Diagnostic growth cannot stop mutant execution.
  The complete retained records can be replayed but do not establish verdicts.
- Package sweep records report first start, final completion, and wall span
  relative to sweep start. These spans can overlap under concurrency and are
  distinct from the package CPU totals.
- Diagnostics retain total launches and launches saved, including the subset
  saved by learned reach evidence.
  The dashboard estimates hint savings against the canonical fallback cost.
  It subtracts every attempted selection in a successful mutant's chain, not
  only the final successful launch.

Promotion writes version 4 YAML atomically.
File groups, mutant entries, killer tables, generalized identities, and shared
reach sets use canonical ordering.
Equivalent knowledge therefore produces identical bytes regardless of discovery
or completion order. A no-op preserves `generated_on` and produces no
file change. A changed generation records the current HEAD SHA and UTC date.

Incremental promotion refuses a malformed, foreign, or unsupported existing
artifact rather than treating it as empty. `--replace` is the explicit
permission to discard such a generation. This includes unsupported
independently versioned generalized data, which today's serializer cannot
round-trip without losing future fields. Publication compares against the exact
YAML bytes used by the merge, so a concurrent update
is left intact and reported as a conflict.

The generalized section uses schema version 3, separating seed observations
from transfer hits and misses and storing kind-qualified target identities. Versions 1 and 2 are
migrated on read. Other generalized schemas are unsupported.

Persisted knowledge changes ordering and selection only. It never carries a
verdict into a new campaign without executing the relevant test again.

The outputs are `last-gamma-run.json`, promoted `gamma-hints.yaml` when requested,
final reports, and diagnostics containing hint and sweep effectiveness
metrics.
