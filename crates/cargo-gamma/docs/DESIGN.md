# cargo-gamma architecture

## Contents

- [Architectural decisions](#architectural-decisions)
  - [Allocator](#allocator)
- [Campaign pipeline](#campaign-pipeline)
  - [Population and source semantics](#population-and-source-semantics)
  - [Source policy](#source-policy)
- [Compiler convergence and proof boundaries](#compiler-convergence-and-proof-boundaries)
  - [Conditional compiler optimizations](#conditional-compiler-optimizations)
- [Test oracle and runtime observations](#test-oracle-and-runtime-observations)
  - [Baseline](#baseline)
  - [Selection and reach](#selection-and-reach)
- [Verdicts, scoring, and exit behavior](#verdicts-scoring-and-exit-behavior)
- [Identity, reuse, and invalidation](#identity-reuse-and-invalidation)
- [Workspace, persistence, and reports](#workspace-persistence-and-reports)
  - [Resume and merge compatibility](#resume-and-merge-compatibility)
- [Performance improvement areas](#performance-improvement-areas)
- [Execution safety and limitations](#execution-safety-and-limitations)

cargo-gamma measures whether selected Rust tests detect small source changes.
A mutant is a program with one such change.
A campaign tests a selected set of mutants.
Gamma activates one mutation in each fresh test process.
The process runs prepared binaries that contain mutation guards, which select
between original and changed code.
Reports distinguish observed test gaps from mutations that Gamma cannot validly judge.

This document defines the campaign contract and its correctness boundaries.
Option syntax belongs in [`CMDLINE.md`](CMDLINE.md), configuration in
[CONFIG.md](CONFIG.md), operators in [MUTATORS.md](MUTATORS.md), and execution
ordering in [SCHEDULING.md](SCHEDULING.md). The
[implementation guide](IMPLEMENTATION.md) records mechanics. The
[migration guide](MIGRATION.md) records compatibility changes.

## Architectural decisions

The central representation is a mutant schema: source with guarded alternatives.
A process-local selector activates one mutant.
Every other guard executes the original source. With no selector, the same
instrumented binaries execute the unmutated baseline.

Compilation is therefore shared rather than repeated for every mutant. This
does not promise one successful compiler invocation: type errors and interactions
can require multiple checks, isolation proofs, rewrites, and final build attempts.
The optimization removes compilation from the ordinary per-mutant testing loop,
not from campaign preparation.

Nested guards avoid exponential expansion.
They can still grow `superlinearly`, faster than the source grows, because
enclosing alternatives repeat original expressions.

The population is the selected set of mutations.
The test oracle is the set of tests admitted to judge them.
The scratch workspace is a private source copy.
Guard reach records whether execution reaches a mutation site.

Five boundaries separate responsibilities:

- The coordinator resolves policy, chooses the population and test oracle,
  manages reusable knowledge, schedules work, and produces verdicts and reports.
- The source engine discovers sites, interprets source policy, assigns stable
  identities, and rewrites source. It does not decide test outcomes.
- The scratch workspace and Cargo preserve the selected build context while
  keeping instrumentation out of the checkout.
- The process supervisor owns launches, observations, resource enforcement,
  cancellation, and process-tree cleanup. It does not define mutation scoring.
- The guard runtime selects the active mutation and observes guard reach.
  It is dependency-free so injection does not introduce another dependency graph
  or build script into the project under test.

All instrumented packages use the same bundled runtime.
Gamma redirects existing dependencies on that runtime while retaining their
feature configuration.
It refuses an unrelated dependency that occupies the required crate name.
Gamma keeps the injected runtime for each package that compiles a file with
an emitted mutation guard. These packages are the file's compiler owners.
The reporting package is the one that Gamma credits with the mutation.
Gamma also keeps its link if the file lacks ownership records or that
package lacks compiler evidence. Complete evidence of data-only use, such as
`include_str!`, does not require a link.

Before instrumentation, Gamma adds links for packages that compile selected
files. After each compiler withdrawal, Gamma removes only the injections that
no remaining guard needs. The [compiler exclusion policy](../../cargo-gamma-lib/docs/DESIGN.md#compiler-exclusion-policy)
describes how Gamma resolves modules and shared files.

The implementation crates for the executable form one versioned unit, not a reusable
library API.
Internal Gamma dependencies require exact versions.
An executable therefore cannot silently combine implementation releases. The user-facing
`cargo-gamma-attrs` dependency remains compatible within its release line.

### Allocator

The coordinator uses `rallocator` on Linux and Windows.
It uses the system allocator on other hosts.
This choice does not modify the memory allocator in test binaries.
Platform integration details are in the
[implementation guide](IMPLEMENTATION.md#executable-boundary).

## Campaign pipeline

A normal measured campaign proceeds through these dependent stages:

1. Resolve and discover. Read configuration and Cargo metadata, determine
   active build conditions, discover source and mutations, apply population
   selection and policy, and validate reusable compiler evidence.
2. Prepare the workspace. Synchronize a private source copy, preserve Cargo
   path/configuration semantics, inject the runtime, and validate pristine source
   under the selected compilation scope.
3. Converge the schema. Instrument the admitted population, withdraw proven
   compiler failures or identified interactions, and check again until the
   complete schema is accepted. Generate the test binaries.
4. Establish the oracle. Retain relevant admitted test binaries, reconstruct
   their execution environment, discover shared-resource declarations, and run
   the unmutated baseline.
5. Plan and test. Load candidate killing tests, schedule unresolved mutants, and
   obtain fresh outcomes. Ordinary active-mutant launches also observe reach.
   There is no separate reach-sampling campaign.
6. Publish. Persist outcomes and learning, render reports from the measured
   source generation, and evaluate requested gates and source expectations.

Target linkage records which source files feed each test binary.
Capturing it forms part of preparation.
It does not replace baseline or runtime reach evidence.
An empty selection still publishes empty reports instead of leaving earlier
reports in place.

Workspace preparation preserves shared version-control context.
Git uses a `gitdir:` pointer.
Gamma exposes other supported metadata directories, including `.jj` and `.hg`,
through links at the prepared workspace root.
Artifact capture retains those link identities without traversing their targets.
It permits their external metadata locations.
Other directory links require a separately captured source or build-script output
tree.

### Population and source semantics

Package, file, mutator, name, diff, and shard selection define which mutations
the campaign is answering for. Selection must be explicit in reports so that a
partial population cannot masquerade as a complete one.

Explicit `run --mutant` selections reject suppressed IDs separately from IDs
absent under the current source and filters, before execution. Both groups are
reported in sorted order when a request contains both. Suppressed mutants remain
visible in listings but cannot be requested; only absent IDs receive re-listing
advice.

Discovery follows the configured target, features, profile, and compiler flags.
Without an explicit profile, Gamma uses invocation-local `gamma-default` configuration.
It inherits `dev` with `opt-level = 2`, debug assertions, and overflow checks.
Other inherited profile settings remain unchanged.
Gamma does not edit manifests or replace an existing profile with that name.
`--profile test` selects ordinary test builds.
Cargo, nextest, discovery, cache identity, diagnostics, and resume share the effective profile.
Optimization increases compilation cost and can change verdicts.
Scores from different profiles are not directly comparable.
Gamma excludes definitely inactive source and retains source with unknown conditions.
File and diff filters restrict mutations, not the package declarations needed
to reason about those mutations. Unanalyzable files are reported, not silently
represented as files with no candidates.

Gamma rejects cached declaration evidence after its source changes.
This also applies when Gamma assesses scratch source before instrumentation.
Reusing discovery
evidence and inventories preserves population and ordinal order. Non-incremental
graph resolution retains its offline requirement. Cache lifetime, lookup, and
metadata reuse are described in the
[implementation guide](IMPLEMENTATION.md#source-evidence).

The engine uses parsed structure and byte spans but edits the original text.
Gamma scans Rust lexer tokens, the language's individual syntax elements, in source
order.
It records byte ranges for line and block comments.
Using each complete literal token prevents a suffix such as `r` from appearing
to start a raw string.
Scanning finishes at the end of the token stream.

Inactive guards must preserve observable evaluation order, moves, borrows,
temporary lifetimes, and destruction order. Only one mutant can be active in a
process. In particular, nested replacements need not activate together, but
rustc still checks their combined guarded representation.

Proofs from source can omit invalid or equivalent candidates.
A separate resource-safety policy omits mutations proven to introduce stalled
loops or unbounded retained growth.
Omitted candidates have no verdict or score contribution.
They are neither kills nor source suppressions.
Proofs require bounded, resolved evidence rather than familiar names or historical
timeouts.

Unknown effects or exhausted proof budgets retain the candidate.
Some speculative candidate classes remain disabled unless explicitly selected.
The mutator catalog defines that selection policy.

The [`parameter.default_shadow`](MUTATORS.md) mutator inserts a binding at the
start of a function body, hiding a parameter with that type's default value.
Gamma omits this candidate when source evidence proves an unused primitive scalar
binding and the standard `Default` implementation. Names
beginning with an underscore alone do not prove disuse.
Macros, transforming attributes, shadowed defaults, and non-primitive types retain
conservative candidate generation.
This includes attributes on enclosing impl blocks.

Owned string replacements use the return type's constructor, not a trait method
on a string literal.
They therefore work in `no_std` modules without `ToOwned` in scope.
Boolean negation never substitutes a value for a borrowed
boolean. Explicitly typed closures retain the braces required around their
bodies.

Borrowed constant aggregates remain uninstrumented internally when guards prevent
static promotion.
These include resolved enum constructors, imported, renamed, or reexported variants,
and `Self::Variant` inside enum implementations.
Static promotion gives eligible constant values static storage.
Local bindings, function items, and generic parameters that
shadow a constructor name remain runtime calls.

An inner variant import shadows an outer binding, but a binding declared in
the import's own block still takes precedence.
Type parameters do not shadow bare constructor names in the value namespace.
An inner import can shadow a type parameter in a qualified constructor path.
That lookup uses the matching type parameter's declaration scope, including
when the constructor appears inside a nested function.

Absolute self-crate aliases with local declaration evidence resolve enums in
other source files. Direct and imported absolute external-crate paths remain
outside the source inventory, including import chains and explicit external-crate
aliases. Source-written absolute imports retain their origin before lexical
inheritance protects relative local imports.

`Self` retains its enclosing implementation's owner when a method parameter
shadows that owner's name.
Constructor lookup resolves that owner in the implementation's declaration
scope, not through method-local imports with the same name.

Calls through `Self` in an implementation for a type parameter remain runtime
calls, even when a concrete enum has the same name as that parameter.
Traits introduce a distinct abstract `Self`, including traits declared inside
implementation methods. Their type parameters shadow constructor names with or without a `Default` bound.
Those parameters do not escape the trait's scope.

Sibling `#![...]` attributes do not accumulate expression nesting in either syntax
precheck, including whitespace or comments between `#` and `!`. Actual nesting
within each attribute remains bounded.

Statement deletion uses concrete names such as `stmt.delete_call` and
`stmt.delete_assign` for selection and suppression.

`--in-diff` selects changed mutation sites, not tests affected by a change.
A test-only edit can select nothing even if it removes protection for unchanged
production code. A passing diff campaign makes no claim about those other sites.

If an exact, existing workspace-relative Rust file matches `exclude-files` or
`--exclude-file`, Gamma accepts the exclusion even outside Cargo targets.
This includes scripts inside package directories and `.rs` links to regular files.
Gamma skips Cargo's output directory but still matches scripts in other directories named `target`.
An exclusion cannot excuse a missing file, an unsafe path, or a guessed prefix.
Exclusions can match scripts even when the current diff does not mention them.

Gamma also recognizes exact, existing workspace-relative Rust files outside every package
directory.
Such a file contributes no mutation sites only when Gamma can prove that no
selected package owns it. A file can belong to a package through `mod`,
`#[path]`, or `include!`.
A diff with such a file still counts as understood if its only other paths
are unmatched non-Rust files.

An exact mutation candidate takes precedence, but an exact external file
checked for module ownership is never redirected to another file by fuzzy
matching.
For a Git rename or copy, the `rename to` or `copy to` header gives the destination
without a diff prefix.
A guessed prefix can help find a mutation candidate.
It cannot justify skipping an unresolved Rust file.
The standalone skip does not apply to unsafe or absolute paths, missing files,
or files under a package directory.

Gamma checks module ownership only when a changed file otherwise qualifies for
the standalone skip. It resolves ordinary module declarations by path.
A conditional `#[path]` can select a different file or change the lookup directory
for an entire inline module.
The path of a `mod name;` inside a
function body or other statement block can also depend on its enclosing
modules. Rather than untangle those paths, Gamma currently reports an error
instead of skipping the changed file if scanned source contains either declaration
kind.

This applies even when the changed file is unrelated. Incomplete
declaration analysis also prevents the skip. These diagnostics escape control
characters in displayed source paths.

Standalone ownership checks are stricter than ordinary test-only source detection.
Test-only source detection follows trusted literal `include!` paths within the
parsed inventory. For standalone files, Gamma still refuses the skip for any
`include!` or potentially active module absent from the source inventory.
Either construct can bring additional Rust source into the crate. For this
ownership check, Gamma does not resolve `include!` arguments, expand macros, or
follow modules outside the inventory.

Attribute macros and custom derive macros can add source inclusions that Gamma
cannot expand. Gamma retains possible production source when these expansions
remain unresolved. It preserves configuration gates when it records this
uncertainty, including gates on local statements and their initializers.
A macro that expands only in tests can still replace `include!` in test modules.
Gamma does not exclude an inclusion argument unless it can identify the built-in
macro.

### Source policy

Source suppressions and configured exclusions express reviewed policy.
They are distinct from test-derived evidence.
Suppressed mutants remain visible as `ignored`.
Attributes and equivalent comment directives support statements and expressions
where stable Rust cannot accept custom attributes. Malformed directives and
unmatched configured selectors are errors rather than silent policy changes.

This repository's implementation directives exclude proven functional equivalents
and unreachable source paths. They also exclude optimization-only mutations:
the mutation oracle checks functional behavior, not benchmark performance.
These exclusions retain the useful fast paths and carry narrowly scoped mutator
selectors with local invariant-based reasons. They are reviewed source policy,
not test-derived kills. A platform-specific proof must preserve eligibility on
platforms where the same code can affect behavior.

Source expectations are assertions, not suppressions: governed mutants still
run and count normally. `expect_killed` requires `killed`. `expect_survived`
accepts score-bearing undetected outcomes, including resource outcomes and
`uncovered`. Excluded or pending outcomes prove neither assertion. Per-site
timeout multipliers change execution budgets, not scoring.

## Compiler convergence and proof boundaries

Pristine validation fixes the package roots, target selection, features, and
compiler options. Ordinary campaigns use global test-target checks followed by
code generation. Library-only campaigns retain Cargo's library-test selection.
Mutated packages without executable tests still require compiler validation.
Doctests, examples, and benchmarks are not independent campaign test oracles.

Convergence repeatedly performs three operations:

1. Emit the currently admitted schema and ask Cargo to compile the selected scope.
2. Attribute structured diagnostics to generated replacement text where the
   evidence is sufficient. Otherwise, isolate the failure with bounded proof builds.
3. Withdraw confirmed causes, regenerate changed files, and check the whole
   remaining schema again.

A diagnostic near a guard is not necessarily blame. Ownership, lifetime,
inference cascades, and deletions can fail away from the responsible edit.
These cases require isolation rather than broad positional attribution.
Relative and in-workspace diagnostic paths require an exact component match.
Suffix fallback is reserved for absolute paths outside the workspace and also
matches path components, never a coincidental string suffix.

Both direct
diagnostic attribution and proof-build validation use this same path policy.
An unsuccessful isolation build without a relevant compiler error is an
infrastructure failure.
It is not evidence against the active mutation subset.
An individually established compiler failure becomes `unviable`, with a bounded
reason.
If a group fails only in combination, Gamma removes one deterministically selected
member as `notbuilt`.
The interaction does not prove that the individual mutation cannot compile.

Isolation changes the active mutation subset, not Cargo's validated roots or
feature-unification graph. Mutations elsewhere in the failing connected
components are restored for the proof.
Disconnected successful components can remain instrumented.
Clean partitions do not prove their members individually
viable or rule out interactions across partitions. A globally successful schema
is still required before tests run.

Proof work and rollback rounds are bounded separately. Diagnostic-local and
dependency-scoped searches can reduce cost.
Unresolved causes do not justify excluding an entire dependency population as unviable.
Exhaustion without safe progress stops the campaign.
A stuck build is an incomplete answer, not a successful campaign with inferred
exclusions.

The final code-generating build can expose failures absent from checking and
uses the same convergence discipline. Instrumentation can itself prevent a
combination of individually valid edits from compiling.
Compiler convergence does not prove that every rejected schema member is an
invalid standalone mutation.

Checking, pristine validation, and native compilation use Cargo's normal
parallelism and respect its job configuration. Use `--cargo-arg=--jobs=1` to
reduce compiler concurrency when memory is limited.
Gamma's `--jobs` controls mutant test execution, not compiler parallelism.

Guarded functions and closures use `inline(never)` instead of `inline(always)`,
including conditional hints inside `cfg_attr`. Forced inlining can copy large
mutation branches into many callers and exhaust compiler memory even with one
Cargo job. This rewrite affects only the instrumented copy and leaves user
profiles and compiler flags unchanged.

### Conditional compiler optimizations

Mutation builds preserve Cargo's selected user rustflags and wrapper nesting,
including configured wrappers and explicit empty environment overrides.
The final `--cap-lints=allow` reaches the compiler through the wrapper chain.
It does not depend on which rustflags configuration source Cargo selects.

Gamma forwards bare selected wrappers unchanged through the lint-capping wrapper.
It never guesses executable identity from their spelling.
Gamma clears the private original-wrapper marker before forwarding.
A bare name that resolves to Gamma therefore cannot recursively select itself again.
The marker's presence still disables
compiler replay for user-wrapper invocations.

Proof memoization is scoped to the exact active/background schema and compiler
context. Cross-round reuse additionally requires a frozen source and mutation
generation, identical roots and targets, compiler/toolchain, configuration,
environment, dependency artifacts, and attribution scope. Missing identity
evidence disables reuse. Incomplete results and timeouts cannot become
definitive cached proofs.

Complete cross-round identities currently require a sealed successful check of
a dependency-free source graph, optionally including the exact tool-owned
runtime. Build scripts, proc macros, arbitrary dependencies, unsupported source
expansion, or incomplete capture disable this optimization.

A selective compiler wrapper can replay supported successful metadata/dep-info
units only while their complete commands, source/search-directory inventories,
dependencies, toolchain, environment, and outputs remain valid. Unsupported or
changed units invoke the real compiler.
Code-generation and linking units do too.
Cargo retains scheduling and global confirmation. Fewer compiler starts
do not guarantee lower elapsed time because validating evidence also costs work.

## Test oracle and runtime observations

By default, only tests belonging to a mutant's own package can judge it.
`--test-package` selects other oracle packages. `--test-workspace` admits the
workspace. Reverse dependents do not improve another package's score unless
policy admits them. Library-only and target/test filters further constrain the
oracle. Impossible selections are errors.

Package dependency reachability is conservative. Exact compiler-captured source
linkage can narrow it, but missing, opaque, or ambiguous capture retains the
broader package-level selection. A failed exact-target build falls back to the
admitted target kinds, not a broader package or feature scope.

### Baseline

The baseline runs the retained instrumented binaries with no mutant active.
It establishes that the selected tests pass and measures duration, longest
harness silence, and available process-tree memory peaks. It does not prove
which mutation guards individual tests reach.

Every retained baseline binary finishes once, within its budgets.
Gamma does not retry a failing binary until it passes.
A failure does not cancel the other retained binaries.
It stops mutation testing and publishes bounded local failure records and
diagnostics.

Direct libtest and nextest runs use the prepared Cargo package, build-script,
toolchain, working-directory, and loader environment. Nextest reuses the built
binaries rather than invoking Cargo for each mutant. Its runner-specific
environment remains nextest's responsibility.

`run --unstable-libtest-fail-fast` optionally adds nightly libtest's native
`-Z unstable-options --fail-fast` to direct mutant attempts only. Selected
binaries must have compiler-proven libtest provenance and pass a time-bounded,
process-contained capability listing before any mutant is scored, even without
a baseline. Listing memory is capped only when `--baseline-memory-limit` is set.
The caller must build them with a supporting nightly toolchain;
Gamma itself may be stable-built. Custom or unproven harnesses are rejected.
Compiler `--test` alone is not proof: custom-framework enablement in crate
attributes and `no_main` entry-point overrides are rejected, including
conditional enablement and raw identifiers. User compiler wrappers, response files,
injected crate attributes, unreadable source, and captures without source proof cannot
authorize the capability probe.
Raw compiler captures are reset per build sequence. For Cargo-fresh test artifacts,
Gamma can recover separately retained harness and linkage proof only after matching
the canonical executable path, BLAKE3 executable bytes, target source, and proof schema.
Rebuilt artifacts invalidate the previous record even if their bytes are unchanged;
the completed build atomically records current proof. Unknown or mismatched proof
still refuses fail-fast before scoring. Malformed or incompatible optional records
are discarded without aborting ordinary campaigns; filesystem errors still propagate.
Refusal retains and reports workspace and artifact paths for diagnosis, with separate
guidance for custom harnesses and missing compiler proof. If removing a compiler-proof
blocker leaves cached binaries fresh, the user clears the cache before rebuilding.
Unevaluated conditional attributes remain unknown, not proven custom harnesses,
so resource marker discovery continues when fail-fast is disabled.
Existing user-supplied `-Z unstable-options` (including `-Zunstable-options`)
and `--fail-fast` are reused rather than injected twice.
Gamma does not inject these flags into baselines or unmutated controls;
user-forwarded harness flags still apply to those runs. Nextest is unchanged, and process exit remains
authoritative regardless of failure-shaped stdout from tests or subprocesses.
Process-tree cleanup and memory enforcement are unchanged on all platforms.

`--no-baseline` deliberately weakens attribution: an already-red test can be
credited as a kill.
There is no baseline-derived timeout, stall threshold,
or memory ceiling. Explicit memory enforcement then requires an explicit limit.

### Selection and reach

An exact killer hint names a previously observed killing test for one mutant.
Gamma tries exact hints first.
Unresolved mutants then run bounded, ranked named probes, inferred full binaries,
and remaining reachable full binaries.
A probe is a selected test attempt.
Passing a named probe never establishes survival.
Gamma reuses whole-binary results within that mutant.

Every required full-binary execution must pass before Gamma reports survival.
Scheduling details live in
[SCHEDULING.md](SCHEDULING.md).

The passing unmutated baseline also records function entries for each test binary.
Normal selection omits a binary for mutations confined to an unvisited function.
All mutations in that function share the observation, including mutations in
different branches. An unvisited expression inside an entered function does not
establish function absence.

Function membership comes from the final compiled schema. Entry markers precede
body-replacement guards. Nested functions have separate groups. Constant
functions and declarations with unknown transforming attributes retain ordinary
testing. Missing, incomplete, overflowing, or multi-process coverage streams
also retain testing. No baseline means no function-based exclusion.

This selection assumes repeatable test paths. It applies even when resource
protections are enabled. Skipped binaries do not receive a per-mutant resource
measurement; every binary that executes retains its normal limits and retries.
Function coverage and membership stay within one campaign, including resume.
They are not reusable verdicts for another campaign.

Multiple instrumented processes invalidate a shared coverage observation.
This includes nextest launches with separate test processes.
Unix forks also invalidate coverage, even if a child exits without flushing.
These cases retain ordinary testing.

An accepted test failure settles immediately.
Ordinary kills have no unmutated confirmation run.
A passing baseline cannot rule out intermittent failures later,
so those failures can count as kills. Nextest enumeration failures are different:
an unmutated control must establish attribution. A failed or inconclusive control
produces `flaky`, not a kill.

Libtest-shaped lines printed by child code cannot themselves establish a kill.
Gamma waits for the harness's exit status. A passing harness remains a pass even
when captured user output resembles a named-test failure.

Reach observations accompany active-mutant launches. A process-owned sealed stream distinguishes reached, not reached, and unknown.
Sealing supplies a trusted end marker for the observations.
Missing, malformed, truncated, or descendant-appended streams cannot establish absence.
Observation failure does not turn a valid test outcome into a reach conclusion.
Failure to acquire the runtime selector instead prevents a trustworthy verdict.

A passing whole-binary non-reach observation can avoid a later launch only for
another replacement at the exact same stable source site, under deterministic
reach policy. Negative reach cannot replace execution when an attempt has a timeout, stall
budget, or memory metering.
Non-reach alone cannot prove that an unexecuted attempt meets its resource policy.

If no reachable binary remains, the mutant is `uncovered`. This includes an
empty admitted reachable test set, not just learned non-reach. If a required
whole binary actually runs and passes, its unknown or negative reach observation
does not itself turn that mutant into `uncovered`. Unknown reach runs more tests.
It never means that no test reached the site.

`--whole-test-binaries` disables case selection, function-based exclusion, and
deterministic reach narrowing.
It is the conservative mode for reach affected by threads, time, or randomness,
but cannot manufacture runtime tests for code the oracle does not exercise.

## Verdicts, scoring, and exit behavior

Verdicts describe evidence, not merely whether a subprocess returned nonzero.

| Verdict | Evidence | Score treatment |
| --- | --- | --- |
| `killed` | An accepted mutant-caused test failure, including confirmed nextest enumeration failure | Detected |
| `survived` | Required whole-binary executions passed | Undetected |
| `uncovered` | No reachable runtime test remains to execute for the site | Undetected |
| `timeout` | A confirmed time or stall budget violation | Undetected |
| `outofmem` | A confirmed memory ceiling violation | Undetected |
| `unviable` | Individual compiler failure or an applicable historical compiler exclusion | Excluded |
| `ignored` | Explicit source or configuration policy | Excluded |
| `notbuilt` | Source/build unavailable or a schema-interaction exclusion without individual blame | Excluded |
| `flaky` | An unmutated nextest control failed or was inconclusive, or a retained historical flaky result | Excluded |
| `pending` | No trustworthy judgment, including never-run or locally refused work | Excluded |

The score is `killed / (killed + survived + uncovered + timeout + outofmem)`.
Resource exhaustion changes behavior but is not assertion-based detection.
Unviable, never-built, unknown, and never-run work must not become survivors or
kills merely to complete the table.

Populations containing only `unviable` and explicit `ignored` verdicts satisfy
`--min-score` and `--max-flaky` vacuously. When a population has no score-bearing
outcomes, `notbuilt` leaves a requested score or flaky gate
ungraded and fails it. `pending` fails completeness whenever either gate is
requested, even when other mutants scored. `flaky` also fails `--min-score` when
nothing was scored and remains subject to the `--max-flaky` budget.

An empty final selection succeeds even with gates, including `--in-diff`.
An empty merge after completeness checks exits 0 with the normal summary in
the same way. Imported never-built work appears as `Ignored` with a `not built:`
reason. A merge with no score-bearing outcomes also fails both gates on that
representation, schema-valid `RuntimeError`, and unrecognized in-memory statuses;
report files containing unknown statuses remain invalid usage. A `run` with no
score-bearing verdict still fails when it carries an unverified
`#[gamma::expect_killed]` or `#[gamma::expect_survived]` directive.
`--max-flaky` independently limits inconclusive flaky outcomes; it is not
general intermittent-test detection.

| Exit | Meaning |
| ---: | --- |
| `0` | Command and requested gates/expectations passed |
| `1` | Invalid usage, configuration, or selection |
| `2` | Completed command failed a gate or expectation, including an incomplete population for a requested gate |
| `3` | The command cannot complete the requested answer |
| `70` | Internal panic reached the executable boundary |

Without a requested gate, reportable survivors or pending outcomes do not
implicitly introduce grading policy. Operational failures remain failures.

## Identity, reuse, and invalidation

Stable mutant identities use workspace-relative source, enclosing item, mutator,
normalized site/replacement content, and occurrence disambiguation.
They are independent of run-local ordinals and line numbers. Comments and
insignificant whitespace do not change identity. Meaningful token or literal
changes can. Occurrence and `replacement_index` distinguish repeated forms.

The digest is rendered as twelve hex characters.
A digest is a compact hash of the identity inputs.
Identity schemes are versioned
namespaces, not interchangeable hashes.

Reusable knowledge has deliberately different trust levels:

- Killer and inferred hints affect order only. Candidate tests execute again.
  Missing, stale, or unsupported automatic hints fall back to colder scheduling.
- Ordinary compiler evidence requires matching source and complete compilation
  context, including the compiler-evidence policy epoch. Undeclared build-script
  inputs can make that context unknowable and disable reuse.
- Historical compiler exclusions form a separate explicit policy inventory,
  `compiler-exclusions.json`, applied by exact ID before guards and ordinals.
  They persist across toolchain/features changes and `--incremental no`.
- Test verdicts are not adopted by a new campaign. Every score-bearing
  outcome is re-established, even when source and environment are unchanged.
  Resume continues the same campaign and is the deliberate exception.

The compiler inventory is seeded from prior completed/incomplete evidence only
when absent.
Checked-in hints never create compiler exclusions.
Existing entries are authoritative but require fresh assessment after relevant
attribution or encoding changes. Repaired
owned-string replacements receive a fresh compiler proof even when their exact
IDs were excluded before the repair. Borrowed-string replacements retain their
existing evidence.

Gamma saves individually proved failures during preparation.
It does not import interaction-only removals as compiler failures.
To retry another entry manually, remove that entry and disable ordinary incremental
reuse.
Deleting the whole inventory permits historical evidence to be imported again.

Deleting hint/proof caches affects cost only.
Deleting this inventory can change the selected population.
Cached state is therefore not all score-neutral.
Reviewed source suppressions remain separate durable project policy.

Runs can read an ordered list of hints files.
Later inputs replace matching exact and generalized hints from earlier inputs.
Local campaign records retain precedence.
Input paths never select the publication destination.
`hints`, `hints --cleanup`, and `run --update-hints` use `hints-output` from the selected configuration
or `gamma-hints.yaml` if unset. The command-line output path takes precedence.
All relative hints paths start at the workspace root.
Configured outputs must use relative paths without `..`.
Gamma rejects configured or default outputs that resolve outside the workspace.
Only an explicit `--hints-output` or `hints --output` can select an external destination.
Runs with an explicit input list omit the suggestion to publish to the default file.
Publishers in the same physical directory share a nonblocking lock, even before
the output exists. Gamma reserves `.cargo-gamma-hints/` for this lock.
After it verifies ownership, Gamma creates a `.gitignore` in that directory to exclude its contents.
It never replaces an existing `.gitignore`.
Moving or renaming the workspace does not prevent the next publication.

Explicit hints cleanup uses current source rather than a campaign population.
It ignores the campaign cache and combines error replacements from the selected
directory, workspace root, and all workspace members.
It removes entries for deleted files and obsolete identities in unconditional source.
It retains uncertain identities in conditionally compiled or unparseable source.
Nonstandard type annotations, trait bounds, and shadowed standard names also
retain their files' hints. Package declarations
affect return and assignment mutations that a file-local scan cannot reproduce.
Cleanup collects both stated and fallback return mutations and publishes structural
test-set compaction even when logical record counts do not change.
Previews report compaction even when no logical records change.
Previews lock the workspace but leave the hints file unchanged.
Cleanup and its preview report the number of distinct files whose hints Gamma retained
because it could not determine which hints were stale. They omit this notice when the count is zero.
Cleanup reports a missing file without creating it and refuses incompatible files.
It uses the same atomic publication checks as promotion.

Completed ledgers retain observed source and outcomes even when conservative
reuse eligibility is unavailable. Explicit postprocessing validates workspace
identity and affected current sites.
Suppression commands preview edits by default.
Applying edits makes sure that their effect is correct as one transaction.
Hint promotion preserves unrelated
knowledge unless replacement is explicitly requested, and refuses unreadable
future formats rather than silently destroying them.

## Workspace, persistence, and reports

Normal runs instrument only the synchronized workspace. The default layout
separates external source/runtime scratch from campaign state and compiler
artifacts beneath Cargo's resolved target directory. `--cache-dir` selects an
owned all-in-one layout.
`--artifact-dir` relocates published outputs separately.

One process-held workspace lock serializes measured and source-changing commands.
Ownership markers and a second redirected-cache lock prevent accidental adoption
or concurrent mutation of another workspace's state.
The fallback default cache is held to the same linked-path and foreign-writer
checks as an explicit redirected cache. Test-only cache-home overrides are
available only in test/internal-feature builds.

Synchronization preserves unchanged bytes and timestamps, updates changed inputs,
removes deleted inputs, and keeps generated output separate. Relative external
path dependencies stay anchored to their original locations. These are build
correctness constraints, not just copy optimizations.
Case-only renames retain the source spelling.
Directory-link removal uses the platform's supported operation.
Failed inventory reads invalidate synchronization based on changes rather than
silently retaining stale entries.

Reports use retained source bytes from the measured generation, not later
checkout contents, while preserving original project-relative identities.
Console, JSON, HTML, SARIF, diagnostics, and gates share one outcome model.
Default publication is under `target/cargo-gamma`. Baseline failures have
separate bounded records. Reusable ledgers and journals are not published reports.
`clean` removes owned scratch/campaign state, not published reports or source policy.

The mutation-testing-elements JSON mapping preserves scoring: timeouts and
memory exhaustion export as `Survived` with distinguishing reasons.
`notbuilt`
and `flaky` export as `Ignored`. `--only-survivors` selects genuine survivors
from the prior report, intersects current discovery, and obtains fresh verdicts.
It does not accidentally select resource outcomes sharing the interchange status.

### Resume and merge compatibility

Testing resume uses the frozen prepared campaign without discovery, copying,
building, or baseline. It retains durable verdicts and retries unfinished work.
Selection, ordinals, oracle, resources, budgets, environment, and scheduling policy
remain fixed. Reporting controls and score/flaky gates can change.

Resume validates snapshot/journal integrity, tool/platform/schema compatibility,
campaign identity, and captured source provenance. Pending execution additionally
requires unchanged prepared inputs/artifacts, inherited environment, and host
capabilities. Symlink targets and executable identity are part of validation.
If all verdicts were recorded before publication was interrupted, recovery can
publish without those execution prerequisites. Completed, incompatible, corrupt,
or pre-testing state is an error, never permission to start a fresh run silently.

Shard reports merge by stable identity and source freshness. Incompatible
weighted partitions are reported even when their physical shard counts match.
Weights define contiguous virtual-slot ranges over the existing jump hash.
Absent weights preserve existing assignments. Explicit all-one weights give the same partition.
Weight errors report the expected and supplied counts or the zero-based index of the invalid weight.
Proportional changes to other weights can change assignments. Resume retains the recorded weights.
Diagnostics keep `config.shard` as `[index, count]`. When the run specifies weights,
`config.shardWeights` records them in shard-index order.
Incompatible identity namespaces are not counted together. Missing/inconsistent shards or
excluded incompatible inputs fail requested score/flaky gates. A shard or
name-filtered population cannot prove that absent historical mutants were removed.
Withdrawal requires authoritative complete-population evidence. Source
presentations and latest sightings are tracked separately so filtering cannot
silently erase retained results.

When shard counts or effective weights differ, the summary says that rotation
coverage is unavailable. It gives no percentage or list of missing indices.
For these partitions or unfiltered source-incompatible verdicts, console and HTML
output remain available. If the user requests reusable JSON, merge refuses the
request before writing any output so the next merge cannot lose evidence of the mismatch.

## Performance improvement areas

These areas guide future performance work across the engine and coordinator.
They describe opportunities, not a promise that every optimization exists.
Improvements must preserve useful mutations and the evidence required for each
verdict.

1. Avoid invalid mutants. Improve source and type reasoning to reject
   replacements that cannot compile. This reduces repeated compiler checks,
   failure isolation, and rebuilds during preparation. Distinguish invalid
   replacements from valid mutations that need better guard construction.
2. Avoid proven resource hazards. Improve mutation analysis to omit changes
   that introduce infinite loops or unbounded retained memory growth. This
   avoids expensive timeouts, memory failures, and corresponding suppressions
   in user code. A slow mutant or a previous timeout alone does not establish
   this proof. Tests can detect resource faults, so resource exclusions remain
   a separate policy rather than an equivalence claim.
3. Avoid equivalent mutants. Improve analysis of replacements that preserve
   observable behavior. Omitting these candidates saves test execution and
   removes the need for users to explain their equivalence through suppressions.
   Proofs must account for side effects, custom operations, and destruction.
   Unknown behavior retains the candidate.
4. Find killing tests earlier. Improve test inference through local results,
   source relationships, feature information, and measured execution costs.
   Better selection can find a failing test without searching whole test
   binaries or the remaining suite. Passing inferred tests still requires the
   existing fallback before Gamma reports survival.
5. Avoid tests proven irrelevant. Better ordering alone cannot reduce the
   complete fallback cost for survivors. Improve sound reach analysis and
   explicit test-scope contracts so Gamma can omit unrelated tests. Shared
   features or missing observations alone do not prove irrelevance. Any
   exclusion must also respect the resource policy for the attempt.

## Execution safety and limitations

Each mutant executes in fresh processes that share immutable binaries.
Each launch owns its process tree, including child processes, not just the leader.
Cleanup must finish before Gamma releases resource reservations.
Named resources use configured capacities and the same admission policy during
baseline, probes, fallback, and controls.
Jobs and declared resources bound concurrency, not a combined memory reservation.
Users must size the job count for the host.

Timeouts and stalls use baseline observations and receive larger-budget confirmation.
The last test that the harness announced is a landmark rather than a diagnosis.
Parallel libtest harnesses announce completion, not the still-running test.
Memory ceilings use baseline peaks plus policy and receive resource-specific retries.
Enforcement uses the kernel on supported Linux cgroups and Windows jobs.
On macOS, sampling provides only a soft bound.

An unsupported inherited default can fall back with an explicit diagnostic.
An unavailable guarantee that the user explicitly requests fails.
Without a sealed process-tree boundary, process groups provide only best-effort cleanup.
Escaping descendants can outlive that cleanup.

Gamma is not a sandbox for hostile projects.
Build scripts and tests execute user code.
Metadata, compiler-version, and `cfg` discovery helpers are trusted, unbounded setup
commands.
They run outside campaign containment and build timeout policy.
A whole-command deadline or guaranteed cleanup of those helpers requires external
supervision.

Redirected caches must be trusted executable storage.
Windows does not provide the Unix ownership checks used for cache ancestors.

Repository-controlled terminal text is control-character encoded. Published
reasons use observed outcomes, not raw child output that can contain secrets.
Local failure artifacts can retain bounded output and execution context.

Contained command capture drains both streams concurrently with explicit byte
limits. Gamma rejects oversized stdout instead of parsing it as complete metadata.
Gamma retains a bounded tail of stderr diagnostics.
Gamma encodes error chains, including embedded line breaks, as terminal data.
It styles its own error label separately.

An advisory systemd scope launch requires the child's startup acknowledgment.
Refusal before acknowledgment leaves the original process's explicit or inherited
memory policy in force.
The child acknowledges once, before command execution. A connection or write
failure stops the child before campaign work so that parent fallback cannot
execute the campaign a second time.

Cargo and test descendants retain the relaunch recursion guard but not the
parent-only startup address, so nested Gamma commands do not acknowledge again.

The HTML viewer is embedded, with no external viewer code able to read report
source. Its Content-Security-Policy admits only hashed embedded executable scripts,
inline viewer styles, and data images.
It disables network connections, frames, external loads, forms, and object plugins.
Reports themselves contain project source and require appropriate handling.

The remaining limits are intentional:

- Guards enlarge source/binaries, perturb layout and optimization, and can expose
  compiler or stack limits. Instrumented binaries are not application benchmarks.
- Survivors require complete relevant execution. Hints cannot remove that cost.
- Runtime reach assumes determinism when used negatively. Whole-binary mode
  disables that optimization, not variation in execution itself.
- Doctests are outside the model. Rust compiles them as separate programs.
  Running them requires per-mutant compilation.
- Compile-time behavior and opaque macro expansion are not equivalent
  to runtime guard execution. Static source analysis is deliberately incomplete.
- Containment, memory readings, and environment capture depend on the host.
  Linux uses its immutable startup environment image. Other Unix hosts require
  earlier native initializers not to mutate the environment concurrently.

The governing rule is to preserve uncertainty.
When evidence is incomplete, build or run more work.
Report unjudged work honestly.
Never manufacture a better mutation score from missing observations.
