# cargo-gamma-lib — Implementation guide

This guide records coordinator mechanics behind the user-visible contracts in
[`DESIGN.md`](DESIGN.md).

## Internal facade

Production modules remain private. The `internals` feature mirrors them only
for this crate's integration tests, and the self dev-dependency is the only
workspace consumer that enables it. Helpers used solely within production
modules keep crate or module visibility.

## Cache representation

The default cache name is a truncated BLAKE3 digest of the resolved physical
workspace root. Canonicalizing the existing root makes case and link aliases
converge before lock selection; the ownership marker remains the collision
defense. Explicit cache paths retain their caller-selected identity.

Completed campaign state is serialized once and the exact merged in-memory
record is returned to finalization; it is not immediately read back. After the
record is durable, the external cache's `campaign-location` pointer is
published and resolved through the same path used by postprocessing commands.
Exact and generalized learning from a successful sweep is staged into that
same record, so outcomes and scheduling knowledge publish atomically. Only an
incomplete incremental sweep writes a separate
`incomplete-gamma-learning.json` best-effort cache, preserving what it learned
without altering the completed outcome ledger consumed by postprocessing
commands; `--incremental no` never reads or writes that learning. A completed
campaign clears the incomplete cache before publishing its atomic record.
State-consuming commands first ask Cargo for the selected directory's owning
workspace and target directory. They accept only campaign state that belongs to
that workspace. An explicit `--cache-dir` bypasses persisted-locator lookup, but
Gamma still resolves the workspace and validates the selected cache's ownership
against it. Without `--cache-dir`, a qualifying persisted locator selects the
cache location. When no locator qualifies, Gamma uses a workspace-specific
cache directory under Cargo's resolved target directory.
Completed-record construction
also verifies that the pre-execution input snapshot contains the normalized
source generations discovery used, so an edit between snapshot capture and
scanning cannot acquire completed evidence. The same pre-execution survey
indexes test declarations; completed killed outcomes persist the unambiguous
workspace-relative file that declared their killer instead of trying to recover
that identity after execution. Mutant results and completed records also retain
the killer's package, kind-qualified target, and test name so diagnostic
exclusivity does not collapse equal test names from different binaries. Legacy records that carry
only the test name remain readable, and resumed discovery preserves that name in diagnostics
without inventing a package or target identity.

State-only commands validate an explicit cache against Cargo's resolved
workspace root and reject foreign or unowned caches rather than adopting their
records. Hint promotion holds the stable workspace lock from campaign-record
locator re-resolution through record load, conditional YAML publication, and
verification, so a completing campaign cannot be overtaken by a stale
promotion. Promotion filters
generalized knowledge through the completed record's persisted file, item, and
site identities before merging or replacing the checked-in artifact.

Suppression claims the stable workspace lock before loading the selected
campaign record and retains it through conditional source publication,
verification, and any rollback. Campaign completion and suppression therefore
cannot observe different ledger generations within one source-edit
transaction. Intent tracking unions the mutator selectors of separately tagged
directives at the same file and line. Verification diagnostics translate
internal mutant identities back to source location, mutation description, and
prior verdict before a rejected transaction is rolled back. Source paths in
explicitly consumed records must be relative, normal workspace paths; roots and
parent traversal are rejected before edit planning.

Package-by-package discovery indexes plan file paths once before complete
population instrumentation. Each dependency-ordered scan moves retained source
text, including any leading UTF-8 byte-order mark removed for parsing, directly
into its indexed slot. This keeps source retention linear in the number of
files rather than rescanning the full workspace file list for every package.
Source generation validation uses normalized text and is limited to the
freshly scanned plan before it is absorbed. After every selected package has
been scanned, the complete population is instrumented and handed to global
schema convergence.

Schema convergence first checks normal libraries, binaries, and test targets
for every package with pending mutations. Cargo metadata identifies which
selected packages have library targets. If none do, the check uses `--bins --tests`
without `--lib`. A mixed selection keeps `--lib --bins --tests`: Cargo accepts
the selectors because at least one selected package has a library, and checks
all available targets under one feature graph. No manifests or sources are
added for this choice.
Compiler diagnostics are decoded with package and target context; unattributed
failures use bounded, target-specific proof checks over the failing package's
dependency cone. `build/isolation.rs` owns diagnostic contexts, tier construction,
invocation-wide context/proof budgets, exact active
schemas, package-root and target selection, memoized proof verdicts, and interaction minimization. A context is charged to the
invocation budget only after tier construction finds a nonempty tier within the candidate bound.
`build.rs` snapshots all
verdict-bearing state before either narrow-to-wide fallback and restores it before retrying.
`build/splices.rs` dirties symmetric-difference files and maintains the live guard index
incrementally. Proof rounds pass their usually small active ordinal set directly to the splicer
and omit the full guard snapshot needed by normal convergence rounds. Diagnostic contexts are
deduplicated by identity and ranked from package-indexed eligible mutants; only admitted
contexts materialize their dependency sets. Cargo convergence evidence is decoded only when an
`Events` consumer opts in.
Each Cargo invocation admits at most 64 diagnostic contexts and 32 proofs per
context, for a derived ceiling of 2,048 proofs. Contexts with larger dependency
cones run first so diagnostic order cannot strand most of the population.
Compiled-source dep-info from these checks is retained alongside the final
test-binary build so a mutated package without a test harness is reported
uncovered rather than `notbuilt`.

Diagnostic bundles accumulate mutator, confidence, and package breakdowns in one population
walk. Each dimension retains its own killer-exclusivity groups before deterministic ranking,
redaction, and truncation. Exclusive-killer counts use only identities observed from the harness
or proven by a single-test selection; ambiguous grouped-probe guesses remain scheduling hints.

## Hint artifacts

Checked-in hints use grouped YAML schema version 4 and independently versioned
generalized schema version 3. Generations validate forbidden YAML references
before deserializing the strict typed schema. Automatic reuse decodes the strict
envelope, recognizes an unsupported generalized section without decoding its
contents, and keeps otherwise reusable exact hints.
Incremental exact and generalized
replacement uses Fx-keyed tables;
canonical sorting and reach-set interning restore deterministic output before
publication. Identical generalized generations merge without duplicating reach
clusters, and no-op promotion preserves the original generation metadata.
Compact record encoding resolves references by binary search in the sorted
identity pools, using the same comparators for sorting and lookup. Pool order,
reference indices, and serialized bytes remain unchanged.

Completed ledgers persist the latest campaign population separately from their
accumulated outcome files. Narrow campaigns can therefore retain unchanged
outcomes for incremental execution without allowing state-only hint promotion
to treat those carried entries as newly selected evidence.

Unsupported generalized versions remain fail-open for automatic scheduling
and fail-closed for incremental promotion, which cannot safely round-trip
unknown fields. Ordinary promotion leaves the original artifact bytes untouched
rather than pretending the unsupported section can be promoted. Generalized
versions 1 and 2 are supported migration cases: decoding upgrades them to
version 3. Version 1 preserves seed counts with a minimum of one and resets
hit, miss, measured-time, and sample counters; version 2 preserves its
observations.
Every campaign drains exact hints first, then adjudicates each assigned mutant
end-to-end through inferred named tests, inferred full binaries, and remaining
full binaries. Fresh named killers prioritize queued siblings, and independent
functions supply discovery work. `FileLearning::select_candidates` ranks
same-item named cases by bucketed negative evidence, transfer hits, minimum
observed case time, and stable discovery order. Mean execution time is the
fallback when no minimum is known. Staged selection preserves that
order, followed by promoted reach-cluster candidates in their supplied order,
before the six-case cap. There is no global named-popularity re-sort or tally.
Exact killer hints and local learning still retain named attributions from live
and restored judgements. Transfer history still ranks inferred whole binaries, and
the separate `BinaryKills` tally still ranks fallback binaries. Neither binary
ordering changes when named cases are reordered.
There is no campaign-wide attempt gate or economic admission filter.
Each phase uses the configured mutant concurrency, with sequential selections
per mutant and no CPU-count cap or aggregate memory reservation.

## Process supervision

Platform and process errors remain typed through launch, retry, containment,
and output-reader setup. They become verdict or event text only where the
coordinator constructs user-visible output. Reader threads publish through a
channel so subtree cleanup can precede bounded output draining.

## Deterministic concurrency checks

Loom models cover reader-accounting races with the smallest actor sets that
create contention. Test-only command pauses synchronize on channels rather
than elapsed time. Last-resort watchdogs are disabled under cargo-gamma so
mutation campaign supervision, rather than a test deadline, classifies hangs.

## Sweep scheduling

The scheduler keeps pending cold and informed priorities in per-item/package
queues. Each group contributes an idle and active head to its file/package
queues; package queues index only the current file heads. File contention is
applied when publishing those heads, not by rekeying every mutant in the file.
A claim or release updates the affected item groups and file/package heads.
Learning converts the remaining cold priorities once, and completed groups
leave the resource-selection frontier.

Resource-blocked selection searches pending item queues for the best eligible
alternative. Regression tests compare indexed selection with full-scan
selection across claims, out-of-order releases, shared items/packages, learning,
and resource constraints. Work-count assertions guard against repeated
whole-file population updates.

## Testing progress

Sweep planning retains only the expected costs used to prioritize scheduling.
The testing display reports completed and total mutants plus observed verdict
counts; it does not compute or display a completion-time estimate.
