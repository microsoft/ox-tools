# cargo-gamma architecture

cargo-gamma measures whether selected Rust tests detect small source changes.
Its unit of evidence is one mutation, activated in a fresh test process against
a prepared set of instrumented binaries. A campaign reports both the test gaps
it observed and the mutations it could not validly judge.

This document defines the campaign contract and its correctness boundaries.
Option syntax belongs in [CMDLINE.md](CMDLINE.md), configuration in
[CONFIG.md](CONFIG.md), operators in [MUTATORS.md](MUTATORS.md), and execution
ordering in [SCHEDULING.md](SCHEDULING.md). The
[implementation guide](IMPLEMENTATION.md) records mechanics; the
[migration guide](MIGRATION.md) records compatibility changes.

## Architectural decisions

The central representation is a **mutant schema**: source containing guarded
alternatives for many mutations. A process-local selector activates one mutant;
every other guard executes the original source. With no selector, the same
instrumented binaries execute the unmutated baseline.

Compilation is therefore shared rather than repeated for every mutant. This
does not promise one successful compiler invocation: type errors and interactions
can require multiple checks, isolation proofs, rewrites, and final build attempts.
The optimization removes compilation from the ordinary per-mutant testing loop,
not from campaign preparation.

Nested guards avoid exponential expansion but can still grow superlinearly
because enclosing alternatives repeat original expressions.

Five boundaries keep the evidence interpretable:

- **Coordinator:** resolves policy, chooses the population and test oracle,
  manages reusable knowledge, schedules work, and produces verdicts and reports.
- **Source engine:** discovers sites, interprets source policy, assigns stable
  identities, and rewrites source. It does not decide test outcomes.
- **Scratch workspace and Cargo:** preserve the selected build context while
  keeping instrumentation out of the checkout.
- **Process supervisor:** owns launches, observations, resource enforcement,
  cancellation, and process-tree cleanup. It does not define mutation scoring.
- **Guard runtime:** selects the active mutation and observes guard reach.
  It is dependency-free so injection does not introduce another dependency graph
  or build script into the project under test.

All instrumented packages use the same vendored runtime. Existing dependencies
on that runtime are redirected while retaining feature settings; an unrelated
dependency occupying its required crate name is refused.

The executable's implementation crates form one versioned unit, not a reusable
library API. Internal gamma dependencies use exact version requirements so one
executable cannot silently combine implementation releases. The user-facing
`cargo-gamma-attrs` dependency remains compatible within its release line.

### Allocator

The coordinator uses `rallocator` on Linux and Windows and the system allocator
on other hosts. This choice does not modify the allocators in the binaries under
test. Platform integration details are in the
[implementation guide](IMPLEMENTATION.md#executable-boundary).

## Campaign pipeline

A normal measured campaign proceeds through these dependent stages:

1. **Resolve and discover.** Read configuration and Cargo metadata, determine
   active build conditions, discover source and mutations, apply population
   selection and policy, and validate reusable compiler evidence.
2. **Prepare the workspace.** Synchronize a private source copy, preserve Cargo
   path/configuration semantics, inject the runtime, and validate pristine source
   under the selected compilation scope.
3. **Converge the schema.** Instrument the admitted population, withdraw proven
   compiler failures or identified interactions, and check again until the
   complete schema is accepted. Generate the test binaries.
4. **Establish the oracle.** Retain relevant admitted test binaries, reconstruct
   their execution environment, discover shared-resource declarations, and run
   the unmutated baseline.
5. **Plan and test.** Load candidate killers, schedule unresolved mutants, and
   obtain fresh outcomes. Ordinary active-mutant launches also observe reach;
   there is no separate reach-sampling campaign.
6. **Publish.** Persist outcomes and learning, render reports from the measured
   source generation, and evaluate requested gates and source expectations.

Target-linkage capture is part of preparation, not a substitute for baseline or
runtime reach evidence. An empty selection still publishes empty reports rather
than leaving an earlier campaign's reports in place.

Workspace preparation preserves shared version-control context: Git uses a
`gitdir:` pointer, while other supported metadata directories (including `.jj`
and `.hg`) are exposed through links at the prepared workspace root. Artifact
capture retains those links' identities without traversing their targets and
permits their external metadata locations. Other directory links still require
an independently captured source or build-script output tree.

### Population and source semantics

Package, file, mutator, name, diff, and shard selection define which mutations
the campaign is answering for. Selection must be explicit in reports so that a
partial population cannot masquerade as a complete one.

Discovery follows the configured target, features, profile, and compiler flags.
Definitely inactive source is excluded; unknown conditions remain eligible.
File and diff filters restrict mutations, not the package declarations needed
to reason about those mutations. Unanalyzable files are reported, not silently
represented as files with no candidates.

Cached declaration evidence is rejected after its source changes, including
during scratch-source validation before instrumentation. Reusing discovery
evidence and inventories preserves population and ordinal order. Non-incremental
graph resolution retains its offline requirement. Cache lifetime, lookup, and
metadata reuse are described in the
[implementation guide](IMPLEMENTATION.md#source-evidence).

The engine uses parsed structure and byte spans but edits the original text.
Gamma scans Rust lexer tokens in source order and records the byte ranges of line
and block comments. Using the full literal token keeps a suffix such as `r` from
being mistaken for the start of a raw string. Scanning finishes at the end of the
token stream.

Inactive guards must preserve observable evaluation order, moves, borrows,
temporary lifetimes, and destruction order. Only one mutant may be active in a
process. In particular, nested replacements need not activate together, but
rustc still checks their combined guarded representation.

Source-visible proofs may omit invalid or equivalent candidates. A separate
resource-safety policy omits mutations proven to introduce stalled loops or
unbounded retained growth. These omitted candidates have no verdict or score
contribution; they are not kills or source suppressions. Such proofs require
bounded, resolved evidence, not familiar names or historical timeout results.
Unknown effects or exhausted proof budgets retain the candidate. Some noisy
optimistic candidate classes are deliberately default-off unless selected
explicitly; the mutator catalog defines that selection policy.

The [`parameter.default_shadow`](MUTATORS.md) mutator inserts a binding at the
start of a function body, hiding a parameter with that type's default value.
Gamma omits this candidate when source evidence proves an unused primitive scalar
binding and the standard `Default` implementation. Names
beginning with an underscore alone do not prove disuse. Macros, transforming
attributes (including enclosing impl attributes), shadowed defaults, and
non-primitive types retain conservative
candidate generation.

Owned string replacements use the return type's constructor rather than a
trait method on a string literal, so they also work in `no_std` modules without
`ToOwned` in scope. Boolean negation never substitutes a value for a borrowed
boolean. Explicitly typed closures retain the braces required around their
bodies. Borrowed constant aggregates, including resolved enum constructors,
their imported, renamed, or reexported variants, and `Self::Variant` inside enum
implementations, remain uninstrumented internally when guards would prevent
static promotion. Local bindings, function items, and generic parameters that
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
implementation methods. Their type parameters shadow constructor names with or
without a `Default` bound and do not escape the trait's scope.
Sibling `#![...]` attributes do not accumulate expression nesting in either syntax
precheck, including whitespace or comments between `#` and `!`. Actual nesting
within each attribute remains bounded.

Statement deletion uses concrete names such as `stmt.delete_call` and
`stmt.delete_assign` for selection and suppression.

`--in-diff` selects changed mutation sites, not tests affected by a change.
A test-only edit can select nothing even if it removes protection for unchanged
production code. A passing diff campaign makes no claim about those other sites.
An exact, existing, workspace-relative Rust file outside every workspace package
directory is understood but contributes no mutation sites when no package
in the selected declaration inventory declares it with `mod` or `#[path]`.
A diff with such a file still counts as understood if its only other paths
are unmatched non-Rust files.
An exact mutation candidate takes precedence, but an exact external file
checked for module ownership is never redirected to another file by fuzzy
matching. For a Git rename or copy, the `rename to` or `copy to` header gives
the destination without a diff prefix. A guessed prefix can help find a
mutation candidate but cannot justify skipping an unresolved Rust file.
The standalone skip does not apply to unsafe or absolute paths, missing files,
or files under a package directory.

Gamma checks module ownership only when a changed file otherwise qualifies for
the standalone skip. It resolves ordinary module declarations by path, but a
conditional `#[path]` can select a different file or change the lookup
directory for an entire inline module. The path of a `mod name;` inside a
function body or other statement block can also depend on its enclosing
modules. Rather than untangle those paths, Gamma currently reports an error
instead of skipping the changed file if it finds either kind of declaration
in the scanned sources, even if the changed file is unrelated. Incomplete
declaration analysis also prevents the skip. These diagnostics escape control
characters in displayed source paths.

Gamma also refuses the skip when it sees `include!` or an unscanned module
target that could be active in the selected build. An included file or an
unscanned module could bring additional Rust source into the crate. Gamma
does not resolve `include!` arguments, expand macros, or follow modules outside
the inventory.

### Source policy

Source suppressions and configured exclusions are reviewed policy, distinct from
test-derived evidence. Suppressed mutants remain visible as `ignored`.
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
run and count normally. `expect_killed` requires `killed`; `expect_survived`
accepts score-bearing undetected outcomes, including resource outcomes and
`uncovered`. Excluded or pending outcomes prove neither assertion. Per-site
timeout multipliers change execution budgets, not scoring.

## Compiler convergence and proof boundaries

Pristine validation fixes the package roots, target selection, features, and
compiler options. Ordinary campaigns use global test-target checks followed by
code generation; library-only campaigns retain Cargo's library-test selection.
Mutated packages without runnable tests still require compiler validation.
Doctests, examples, and benchmarks are not independent campaign test oracles.

Convergence repeatedly performs three operations:

1. Emit the currently admitted schema and ask Cargo to compile the selected scope.
2. Attribute structured diagnostics to generated replacement text where that is
   sufficient evidence; otherwise isolate the failure with bounded proof builds.
3. Withdraw confirmed causes, regenerate changed files, and check the whole
   remaining schema again.

A diagnostic near a guard is not necessarily blame. Ownership, lifetime,
inference cascades, and deletions can fail away from the responsible edit.
These cases require isolation rather than broad positional attribution.
Relative and in-workspace diagnostic paths require an exact component match.
Suffix fallback is reserved for absolute paths outside the workspace and also
matches path components, never a coincidental string suffix. Both direct
diagnostic attribution and proof-build validation use this same path policy.
An unsuccessful isolation build without a relevant compiler error is an infrastructure failure,
not evidence against its active mutation subset.
An individually established compiler failure becomes `unviable`, with a bounded
reason. If a group fails only in combination, one deterministic member is
removed as `notbuilt`; the interaction does not prove individual unviability.

Isolation changes the active mutation subset, not Cargo's validated roots or
feature-unification graph. Mutations elsewhere in the failing connected
components are restored for the proof; disconnected successful components may
remain instrumented. Clean partitions do not prove their members individually
viable or rule out interactions across partitions. A globally successful schema
is still required before tests run.

Proof work and rollback rounds are bounded separately. Diagnostic-local and
dependency-scoped searches may reduce cost, but unresolved causes do not justify
excluding an entire dependency population as unviable. Exhaustion without safe
progress stops the campaign; a stuck build is an incomplete answer, not a
successful campaign containing thousands of inferred exclusions.

The final code-generating build can expose failures absent from checking and
uses the same convergence discipline. Instrumentation can itself prevent a
combination of individually valid edits from compiling; compiler convergence is
not proof that every rejected schema member is an invalid standalone mutation.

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
including configured wrappers and explicit empty environment overrides. The
final `--cap-lints=allow` reaches the compiler through the wrapper chain rather
than depending on which rustflags configuration source Cargo selects.
Bare selected wrappers are forwarded unchanged through the lint-capping wrapper;
their spelling is never used to guess executable identity. The private original-
wrapper marker is cleared before forwarding, so a bare name that resolves to
Gamma itself cannot recursively reselect itself. Its presence still disables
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

A selective compiler wrapper may replay supported successful metadata/dep-info
units only while their complete commands, source/search-directory inventories,
dependencies, toolchain, environment, and outputs remain valid. Unsupported or
changed units invoke the real compiler; code-generation and linking units do
too. Cargo retains scheduling and global confirmation. Fewer compiler starts
do not guarantee lower elapsed time because validating evidence also costs work.

## Test oracle and runtime observations

By default, only tests belonging to a mutant's own package may judge it.
`--test-package` selects other oracle packages; `--test-workspace` admits the
workspace. Reverse dependents do not improve another package's score unless
policy admits them. Library-only and target/test filters further constrain the
oracle; impossible selections are errors.

Package dependency reachability is conservative. Exact compiler-captured source
linkage may narrow it, but missing, opaque, or ambiguous capture retains the
broader package-level selection. A failed exact-target build falls back to the
admitted target kinds, not a broader package or feature scope.

### Baseline

The baseline runs the retained instrumented binaries with no mutant active.
It establishes that the selected tests pass and measures duration, longest
harness silence, and available process-tree memory peaks. It does **not** prove
which mutation guards individual tests reach.

Every retained baseline binary settles once, within its budgets. A failing
binary is not retried into acceptance, and a failure does not cancel the other
retained binaries. Failure stops mutation testing and publishes bounded local
failure records and diagnostics.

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
credited as a kill, and there is no baseline-derived timeout, stall threshold,
or memory ceiling. Explicit memory enforcement then requires an explicit limit.

### Selection and reach

Exact killer hints are attempted first. Unresolved mutants proceed through
bounded ranked named probes, inferred full binaries, and remaining reachable
full binaries. Passing a named probe never establishes survival. Whole-binary
results are reused within that mutant, and every required full-binary check
must pass before survival is reported. Scheduling details live in
[SCHEDULING.md](SCHEDULING.md).

An accepted test failure settles immediately; ordinary kills have no unmutated
confirmation run. A green baseline cannot rule out intermittent failures later,
so those failures can count as kills. Nextest enumeration failures are different:
an unmutated control must establish attribution. A failed or inconclusive control
produces `flaky`, not a kill.

The CLI-only `--settle-on-timeout` option settles a mutant at its first
confirmed stall or timeout, skipping its remaining named and whole-binary
selections. Confirmation retries remain unchanged, and a recovered pass
continues normally. Other mutants still run. The result remains `timeout`,
without a killer; default runs still seek a later test failure. Memory
outcomes and scoring do not change. Testing-only resume retains the saved choice.

Libtest-shaped lines printed by child code cannot themselves establish a kill.
Gamma waits for the harness's exit status; a passing harness remains a pass even
when captured user output resembles a named-test failure.

Reach observations accompany active-mutant launches. A process-owned sealed
stream distinguishes reached, not reached, and unknown. Missing, malformed,
truncated, or descendant-appended streams cannot establish absence. Observation
failure does not convert an otherwise valid test outcome into a reach conclusion;
runtime selector acquisition failure instead prevents a trustworthy verdict.

A passing whole-binary non-reach observation may avoid a later launch only for
another replacement at the exact same stable source site, under deterministic
reach policy. Negative reach cannot substitute for execution when the current
attempt has a timeout, stall budget, or memory metering: non-reach alone cannot
prove that an unexecuted attempt meets its resource policy.

If no reachable binary remains, the mutant is `uncovered`. This includes an
empty admitted reachable test set, not just learned non-reach. If a required
whole binary actually runs and passes, its unknown or negative reach observation
does not itself turn that mutant into `uncovered`. Unknown reach runs more tests;
it never means no test reached the site.

`--whole-test-binaries` disables case selection and deterministic reach narrowing.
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
ungraded and fail it. `pending` fails completeness whenever either gate is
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
| `3` | The requested answer could not be completed |
| `70` | Internal panic reached the executable boundary |

Without a requested gate, reportable survivors or pending outcomes do not
implicitly introduce grading policy. Operational failures remain failures.

## Identity, reuse, and invalidation

Stable mutant identities derive from workspace-relative source, enclosing item,
mutator, normalized site/replacement content, and occurrence disambiguation.
They are independent of run-local ordinals and line numbers. Comments and
insignificant whitespace do not change identity; meaningful token or literal
changes can. Occurrence and `replacement_index` distinguish repeated forms;
the digest is rendered as twelve hex characters. Identity schemes are versioned
namespaces, not interchangeable hashes.

Reusable knowledge has deliberately different trust levels:

- **Killer and inferred hints** affect order only. Candidate tests execute again.
  Missing, stale, or unsupported automatic hints fall back to colder scheduling.
- **Ordinary compiler evidence** requires matching source and complete compilation
  context, including the compiler-evidence policy epoch. Undeclared build-script
  inputs can make that context unknowable and disable reuse.
- **Historical compiler exclusions** are a separate explicit policy inventory,
  `compiler-exclusions.json`, applied by exact ID before guards and ordinals.
  They persist across toolchain/features changes and `--incremental no`.
- **Test verdicts** are not adopted by a new campaign. Every score-bearing
  outcome is re-established, even when source and environment are unchanged.
  Resume continues the same campaign and is the deliberate exception.

The compiler inventory is seeded from prior completed/incomplete evidence only
when absent. Checked-in hints never create compiler exclusions. Existing entries are authoritative, subject
to evidence-policy revalidation after attribution or encoding changes. Repaired
owned-string replacements receive a fresh compiler proof even when their exact
IDs were excluded before the repair. Borrowed-string replacements retain their
existing evidence.
Individually proved failures are saved during preparation; interaction-only
removals are not imported as compiler failures. Manually retrying another entry
requires removing that entry and disabling ordinary incremental reuse; deleting
the whole inventory permits historical evidence to be imported again.

Deleting hint/proof caches may change cost only, but deleting this inventory can
change the selected population. A blanket claim that all cached state is
score-neutral would therefore be incorrect. Reviewed source suppressions remain
separate durable project policy.

Completed ledgers retain observed source and outcomes even when conservative
reuse eligibility is unavailable. Explicit postprocessing validates workspace
identity and affected current sites. Suppression edits are previewed by default;
apply verifies their effect transactionally. Hint promotion preserves unrelated
knowledge unless replacement is explicitly requested, and refuses unreadable
future formats rather than silently destroying them.

## Workspace, persistence, and reports

Normal runs instrument only the synchronized workspace. The default layout
separates external source/runtime scratch from campaign state and compiler
artifacts beneath Cargo's resolved target directory. `--cache-dir` selects an
owned all-in-one layout; `--artifact-dir` relocates published outputs separately.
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
Case-only renames retain the source spelling, directory-link removal uses the
platform's supported operation, and failed inventory reads invalidate delta
sync rather than silently preserving stale entries.

Reports use retained source bytes from the measured generation, not later
checkout contents, while preserving original project-relative identities.
Console, JSON, HTML, SARIF, diagnostics, and gates share one outcome model.
Default publication is under `target/cargo-gamma`; baseline failures have
separate bounded records. Reusable ledgers and journals are not published reports.
`clean` removes owned scratch/campaign state, not published reports or source policy.

The mutation-testing-elements JSON mapping preserves scoring: timeouts and
memory exhaustion export as `Survived` with distinguishing reasons; `notbuilt`
and `flaky` export as `Ignored`. `--only-survivors` selects genuine survivors
from the prior report, intersects current discovery, and obtains fresh verdicts.
It does not accidentally select resource outcomes sharing the interchange status.

### Resume and merge compatibility

Testing resume uses the frozen prepared campaign without discovery, copying,
building, or baseline. It retains durable verdicts and retries unfinished work.
Selection, ordinals, oracle, resources, budgets, environment, and scheduling policy
remain frozen; reporting controls and score/flaky gates may change.

Resume validates snapshot/journal integrity, tool/platform/schema compatibility,
campaign identity, and captured source provenance. Pending execution additionally
requires unchanged prepared inputs/artifacts, inherited environment, and host
capabilities. Symlink targets and executable identity are part of validation.
If all verdicts were recorded before publication was interrupted, recovery may
publish without those execution prerequisites. Completed, incompatible, corrupt,
or pre-testing state is an error, never permission to start a fresh run silently.

Shard reports merge by stable identity and source freshness. Incompatible
identity namespaces are not counted together. Missing/inconsistent shards or
excluded incompatible inputs fail requested score/flaky gates. A shard or
name-filtered population cannot prove that absent historical mutants were removed;
withdrawal requires authoritative complete-population evidence. Source
presentations and latest sightings are tracked separately so filtering cannot
silently erase retained results.
For unfiltered source-incompatible verdicts, informational console/HTML output
remains available, but JSON publication is refused before writes so staged input
cannot erase incomplete-population evidence.

## Execution safety and limitations

Each mutant executes in fresh processes sharing immutable binaries. Launches
own process trees, not just leader PIDs. Cleanup must finish before releasing
resource reservations. Named source resources receive configured capacities and
the same admission policy during baseline, probes, fallback, and controls.
Concurrency is bounded by jobs and declared resources, not an aggregate memory
reservation; users must size jobs for the host.

Timeouts and stalls use baseline observations and receive larger-budget
confirmation. The last test the harness announced is a landmark rather than a diagnosis:
parallel libtest harnesses announce completion, not the still-running test.
Memory ceilings use baseline peaks plus policy and receive
resource-specific retries. Enforcement is kernel-backed on usable Linux cgroups
and Windows jobs; macOS sampling is a soft bound. Unsupported inherited defaults
may degrade explicitly, while an unavailable explicitly requested guarantee fails.
Where no sealed process-tree boundary exists, process groups are best effort
and escaping descendants can outlive cleanup.

This is not a sandbox for hostile projects: build scripts and tests execute
user code. Metadata, compiler-version, and cfg discovery helpers are trusted,
unbounded setup commands outside campaign containment and build timeout policy.
A whole-command deadline or guaranteed cleanup of those helpers needs external
supervision. Redirected caches must be trusted executable storage; Windows does
not provide the Unix ownership checks used for cache ancestors.

Repository-controlled terminal text is control-character encoded. Published
reasons use observed outcomes, not raw child output that may contain secrets.
Local failure artifacts can retain bounded output and execution context.
Contained command capture drains both streams concurrently with explicit byte
limits. Oversized stdout is rejected rather than parsed as complete metadata;
stderr diagnostics retain a bounded tail. Error chains are encoded as terminal
data, including embedded line breaks, with gamma's own error label styled
separately. An advisory systemd scope launch is accepted only after the child
acknowledges startup; refusal before acknowledgment leaves the original
process's explicit-or-inherited memory policy in force.
The child acknowledges once, before command execution. A connection or write
failure stops the child before campaign work so that parent fallback cannot
execute the campaign a second time.
Cargo and test descendants retain the relaunch recursion guard but not the
parent-only startup address, so nested Gamma commands do not acknowledge again.
The HTML viewer is embedded, with no external viewer code able to read report
source. Its Content-Security-Policy admits only the hashed embedded executable
scripts, inline viewer styles and data images; network connections, frames,
external loads, forms and object plugins are disabled. Reports themselves
contain project source and require appropriate handling.

The remaining limits are intentional:

- Guards enlarge source/binaries, perturb layout and optimization, and may expose
  compiler or stack limits. Instrumented binaries are not application benchmarks.
- Survivors require complete relevant execution; hints cannot remove that cost.
- Runtime reach assumes determinism when used negatively. Whole-binary mode
  disables that optimization, not nondeterminism itself.
- Doctests are outside the model: Rust compiles them as separate programs,
  which would reintroduce per-mutant compilation.
- Compile-time behavior and opaque macro expansion are not equivalent
  to runtime guard execution. Static source analysis is deliberately incomplete.
- Containment, memory readings, and environment capture depend on the host.
  Linux uses its immutable startup environment image; other Unix hosts require
  earlier native initializers not to mutate the environment concurrently.

The governing rule is to preserve uncertainty: build or run more work when
evidence is incomplete, report unjudged work honestly, and never manufacture a
better mutation score from missing observations.
