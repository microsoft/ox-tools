# cargo-gamma implementation guide

## Contents

- [Executable boundary](#executable-boundary)
- [Scratch layout](#scratch-layout)
- [Source evidence](#source-evidence)
- [Compiler convergence](#compiler-convergence)
- [Runtime protocol](#runtime-protocol)
- [Test fixtures](#test-fixtures)

This guide records executable and end-to-end mechanics behind
[`DESIGN.md`](DESIGN.md).

## Executable boundary

The binary implements the real terminal host and calls
`cargo_gamma_lib::run`. Installed-binary tests launch that executable in both
direct and Cargo subcommand argument shapes, then compare its complete version
output with the package version.

The command layer handles the `gamma` argument that Cargo inserts.
It inserts `run` only when the invocation starts with options rather than a subcommand.
Clap parses syntax and generates help. Gamma then resolves configuration.
This order lets Gamma assess split values together, such as a configured shard
count and a command-line shard index.

The executable returns `0` for help or success and `1` for invalid usage.
Failed score or source-expectation gates return `2`. Inability to proceed
returns `3`, and an uncaught internal panic returns `70`.

The executable uses `rallocator` on Linux and Windows.
Other hosts, including macOS, use the system allocator without another platform
dependency. This choice affects only the coordinator, which manages campaigns.
It does not affect test binaries. Cargo-gamma maintains no allocator benchmarks,
so this choice makes no claim about relative performance.

## Scratch layout

The coordinator synchronizes sources and vendors the dependency-free guard
runtime under an external per-workspace scratch base. By default, Cargo
artifacts and campaign state live under
`<resolved-target>/cargo-gamma/cache/<workspace-identity>`. An explicit cache
directory keeps the all-in-one layout. Published reports remain under the
artifact directory rather than reusable cache state.

The external cache also carries `campaign-location`.
This pointer identifies the campaign base for the latest completed run.
Gamma publishes it atomically, so readers see a complete old or new value.
Completion first serializes and writes the merged record, then retains that
value in memory and publishes the pointer.
Gamma enables postprocessing notes only when the lookup used by `hints` and
`suppress` resolves the record.

Both locations use the same fixed cache name, derived from the physical
workspace identity with BLAKE3.
The process holds a stable lock under the platform cache home.
Deleting the Cargo target therefore cannot create a second independent lock.
Ownership markers prevent two workspaces from sharing mutable state accidentally.
Gamma assesses an explicit cache directory before use.
The directory must be empty when Gamma first claims it.

Completed runs always publish JSON, self-contained HTML, SARIF, Markdown
performance advice, and a versioned diagnostics bundle. Before a build,
cargo-gamma clears stale `baseline-failures/` records. Each named baseline test
failure receives a readable
`baseline-failures/<package>/<target>/tests/<test>/` directory containing
`failure.json` and `diags.json`.

Unnamed binary failures use directories named for their failure categories.
Gamma adjusts names for filesystem restrictions and length limits, then detects
name collisions. It adds a short identity digest only when needed.
Artifact publication is separate from the cache, and `--artifact-dir` moves
the complete user-facing set.

Merged gate evidence is derived after the merger withdraws obsolete identities
and retains verdicts with compatible presentations. Status-reason helpers
distinguish schema-compatible `Ignored` records that mean plain suppression,
never-built work, or flaky evidence, because those categories have different
gate consequences despite sharing a report status. Aggregate input counts are
not the grading population: gates consume the retained population, whose
verdict table and externally visible rules are defined in
[`DESIGN.md`](DESIGN.md#verdicts-scoring-and-exit-behavior) and
[`CMDLINE.md`](CMDLINE.md#exit-status).

## Source evidence

One survey retains declaration evidence for its lifetime.
Source path and package identify each entry, and the selected package
configuration stays fixed.
Package scans merge this evidence instead of repeatedly parsing shared dependency
declarations. Mutation scans still read selected source to produce edits.
Cached evidence carries its original digest, which identifies the source contents.
Gamma rejects that evidence if the source changes.

Before instrumentation, Gamma also compares every declaration digest against
the scratch source. It reuses source-directory inventories and physical path
identities within each scan without changing population or ordinal order.
The complete metadata graph supplies both resource dependencies and incremental
cache provenance.
Incremental discovery does not load it a second time.
Non-incremental graph resolution retains its offline requirement.

Nested method inference carries the receiver type, declaration scope, and imports
together. These facts remain fixed for one query.
Method visitors reuse the receiver type for substitution and predicate analysis.
They do this before entering argument closures or changing name bindings.
There is no file-wide inference cache that can become stale when a name is rebound.

Resource cursor proofs use a separate typed model with known effects.
They do not reopen the legacy scalar interpreter across unknown control flow.
Declarations that execute before every use identify standard vectors, scalar
fields, and immutable string slices.
A new binding that hides an earlier name invalidates the earlier evidence.
Gamma certifies shift closures at their declaration before captured names can
be hidden.

A back edge is control flow that starts another loop iteration.
The frame back edge permits only a minimum operation on a vector independent
of the branch selectors.
The operation must be idempotent: repeating it leaves the result unchanged.
The paired-scan back edge remains idempotent even when its frontier read and
write select the same cell.
Both proofs require source evidence that the mutation causes repeated state.
Unknown effects, guards, alternate progress, or exhausted analysis retain candidates.

Nonempty record-grouping evidence resolves private local layouts and helper
declarations in the bound source graph. The supported grammar accounts for
derived record effects, standard dependency-backed path values, tuple ordering
keys, deduplication and nested membership searches. Replaying a successful
iteration preserves checked indices without assuming a maximum artifact size.
Unknown implementations, escaping aliases, conditional declarations, or incomplete
cross-file effects prevent a proof.

Population retry evidence resolves local record layouts, ordinal keys, cache-hit
prefixes, scalar budget guards and constant entry construction. Its bounded
interpreter carries exact populations, cache snapshots and counters through
chunks, complements, collection updates and fallible calls. The complete state
history recognizes both unchanged states and cycles across multiple partitions.
Unknown or exhausted execution prevents a proof.
This path has its own entry analysis with known effects.
It does not relax the legacy interpreter's restrictions on unknown contexts.

The abstract syntax tree (AST) represents parsed source structure.
Ownership continuations record expressions that execute after the current expression.
They share reference-counted slices borrowed from the file AST.
Exit prefixes refer to evaluated sub-expressions instead of copying their trees.
Restoration analysis for multiple moved places shares the same suffix.

The source outlives the evidence.
The existing 32-expression continuation limit and fallback for unknown flow remain
unchanged.

## Compiler convergence

Compiler convergence repeats compilation until the admitted schema compiles.
The converger retains a bounded cache of definitive proofs without assigned blame
across failed rounds.
Each isolation pass fixes one source and mutation generation.
Reusable subsets also record the complete compilation identity, roots, Cargo
verb, attribution scope, and active/background ordinals.
Missing source, unavailable mutations, changed identity, already-attributed causes,
or incomplete outcomes prevent reuse across rounds.
Existing per-context caches and progress assertions remain independent of this
optional cache.

Selective proofs use the ordinary Cargo command and containment runner, with
wrapper-level reuse enabled only for supported metadata/dep-info units. Successful
captures bind actual compiler commands and complete diagnostics to assessed source,
directory, dependency, toolchain, and output snapshots.
Missing or changed evidence invokes rustc normally.
Source-only graphs with fully known inputs can also establish a complete identity
for proof reuse across rounds.
Unsupported dependencies, build scripts, proc macros, and unbounded expansion
prevent that identity.

Gamma currently assesses snapshots for each eligible unit.
This work can cost more than the compiler work it avoids.

The library filters historical compiler exclusions during discovery, before
assigning ordinals or writing guards. The cumulative `compiler-exclusions.json`
inventory is independent of incremental reuse and is atomically extended as new
individual failures are proved. Interaction-only removals are never added.

Pristine validation fixes the package roots, targets, features, and compiler
options once.
Every exclusion and proof check repeats `cargo check --tests --keep-going`.
The final `cargo build --tests --keep-going` retains that scope.
Library-only campaigns preserve their `cargo test --no-run --lib --no-fail-fast`
invocation instead.

For unattributed failures, isolation uses the diagnostics to select exact active
subsets within the failed dependency-connected components.
Other mutations in those components are restored.
Disconnected successful components remain instrumented.

Gamma does not rewrite identical source selections and bytes. Local
limits are 4,096 candidates per search and 32 proofs per context. Diagnostic-local
searches precede deterministically partitioned oversized tiers. Passing partitions
do not disprove cross-partition interactions. After the complete diagnostic-local
tier group yields proven progress, the next ordinary convergence check replaces
broader clean-tier proof builds. Gamma still considers all local partitions.

Contexts without local diagnostic evidence retain the broader search.
Each Cargo invocation admits 64 contexts and therefore at most 2,048 proofs.
Every admitted context retains its complete local proof allowance.
Larger dependency groups run first. Exhausted contexts preserve unjudged candidates.

Confirmed causes permit another convergence round.
If analysis exhausts its limits without progress, Gamma stops with an actionable
error instead of abandoning a package or dependency population.
The initial validation is the pristine control: isolation launches no additional
controls, historical probes, target reductions, or scope-widening retries.
Confirmed singleton counts are published during isolation, before subsequent proofs.

Isolation and interaction minimization live in
`cargo-gamma-lib/src/exec/build/isolation.rs`. Splice deltas and the incremental
guard index remain in `build/splices.rs`. Ordinary reporters do not request
Cargo evidence decoding. Diagnostic reporters opt in through `Events`.

Proof-cost ordering lazily indexes immutable mutant metadata and reverse package
reach once per isolation pass. The index borrows the plan and is discarded with
that pass. Each score still uses the current active and background populations.
Only metadata lookup is reused, not final scores or compiler verdicts.

Invocation-count fixtures rejected acceptance based only on the target frontier,
the affected targets at the dependency boundary.
Retaining global confirmation always adds work.
Omitting it is unsound for interactions across targets or downstream packages
that share Cargo features.

## Runtime protocol

The injected runtime has no allocator or production dependencies during construction.
It uses fixed static buffers and native access to the startup environment.
If startup acquisition fails, it emits a fixed marker and reserved exit status.
The coordinator therefore cannot mistake an unselected mutant for a baseline run.

The same guard protocol records sealed active-mutant reach observations through
`GAMMA_REACH`, without separate sampling launches. Incomplete observations never
establish absence. During the sweep, workers claim
mutants from an assignment-time scheduler that tracks active files and items.
The four execution phases share the configured mutant concurrency. Same-item
siblings remain eligible while related work is active. Completed mutants publish
exact-test, file, and safe same-site negative reach learning before releasing
their assignments.

Checked-in hints use version-4 YAML grouped by source file.
Each file shares repeated killing-test identities.
Generalized schema-v3 identities are shared globally.
Promotion reads workspace-relative identities directly from the persisted campaign
record without rediscovering the population.
Incremental promotion inserts or updates that campaign's knowledge and preserves
other scopes.

`--replace` rebuilds from the campaign population.
Both modes publish against the exact generation read and make sure that the
replacement matches.
Gamma scans YAML generations for forbidden references before strict parsing begins.
Incremental generalized merging and change accounting use keyed `Fx` tables.
Gamma restores canonical ordering before publication.

## Test fixtures

Cross-process tests use owned temporary directories and explicit environment
markers. Concurrency tests observe channels, process completion, or ownership
state where those transitions are controllable. Watchdogs remain only as
last-resort harness protection outside mutation campaigns.

Tests requiring a host capability are ignored with an explicit reason when the
suite is run generally and fail when invoked specifically without that
capability. Registry and cgroup mechanics use isolated registries and recording
killers.
Tests that exercise the production signal handler run in child processes.
They cannot leak process-global interrupt state or target a fabricated process
group from the main test process.
