# cargo-gamma-lib — Design

> Status: **Implemented**.
> Crate name: `cargo-gamma-lib`.

This is the crate's top-level design document.

The provisioned real-toolchain acceptance boundary is specified in
[System tests](design/system-tests.md).

## Purpose

This crate coordinates cargo-gamma campaigns: configuration, discovery,
scratch workspaces, instrumented builds, test selection, process supervision,
verdicts, incremental reuse, reporting, and command dispatch.

Configuration comes from `gamma.toml` or an explicit `--config` path.
Gamma does not probe for `.cargo/mutants.toml` or emit a hint about it.
Advice for unoptimized campaigns explains how to select the optimized default.
Users must omit explicit CLI profiles and remove configured `profile` values and
profile flags in `cargo-args` before comparing a representative shard.

## Boundaries

- `run --mutant` validates explicit IDs against the current source and filters
  before preparing or executing mutations. Suppressed IDs remain visible in
  listings but cannot be requested. A rejected selection reports suppressed and
  absent IDs in separate, sorted groups, including both for mixed requests.
  Only absent IDs receive advice to list current IDs again.
- `run --unstable-libtest-fail-fast` opts direct mutant attempts into native
  libtest `-Z unstable-options --fail-fast`. Every selected binary must have
  compiler-proven libtest provenance and accept a bounded, contained listing
  with those options before any mutant is scored, including with `--no-baseline`.
  The caller builds test binaries with a supporting nightly toolchain; Gamma
  itself may be stable-built. Custom or unproven harnesses are rejected.
  A successful `--test` invocation alone is insufficient: the captured crate
  source must parse without custom-test-framework, custom-inner-attribute
  enablement, or a `no_main` entry-point override, including raw identifiers.
  User compiler wrappers, response-file arguments, injected crate attributes,
  and captures without that proof remain unproven. Conditional custom-framework
  attributes are conservatively unproven rather than executing an unknown runner
  during the capability probe. Unknown provenance still permits ordinary resource
  marker discovery; only a proven custom harness is excluded from that discovery.
  Gamma does not inject these options into baselines or unmutated controls;
  user-forwarded harness flags still apply to those runs. Nextest is
  unchanged. Existing user-supplied unstable-options and fail-fast flags are
  reused rather than injected twice. The setting is retained in prepared testing
  state for resume.
  Raw compiler captures are reset each build sequence. Separately retained harness
  and source-linkage proof may cover a Cargo-fresh artifact only when its canonical
  executable path, BLAKE3 executable-byte digest, target source, and proof schema match.
  Rebuilt artifacts invalidate older proof, including those emitted before a failed
  build; a completed build atomically publishes its current proof. Missing or
  mismatched, malformed, or incompatible proof never authorizes fail-fast; invalid
  optional records are discarded, while filesystem errors remain explicit failures.
  Provenance refusal retains and reports the built workspace and artifact paths for
  diagnosis, distinguishes custom harnesses from unknown provenance, and explains
  how to clear still-fresh cached binaries after removing compiler-proof blockers.
  Verdicts still depend on process exit, never failure-shaped output, and native
  process-tree cleanup and memory enforcement remain in force on every platform.
- Rust parsing and instrumentation are delegated to `cargo-gamma-engine`.
- Process-tree mechanics are delegated to `cargo-gamma-process` and
  `cargo-gamma-unsafe`.
- Build-stage metadata captures and nextest inventory commands run through the
  contained process-output lifecycle used by builds and tests. Their stdout and
  stderr are drained concurrently, and descendants are swept before inherited
  pipe handles are allowed to keep capture open.
- Ordinary and offline discovery metadata, and compiler cfg, host, and version
  probes, are trusted setup helpers rather than campaign-owned subtrees. They
  have no campaign build deadline or guaranteed descendant sweep. A hung helper
  can block setup indefinitely; cancellation does not guarantee that its
  descendants terminate. `--build-timeout` bounds compiler stages, not all
  discovery or the whole command.
- After the final build, Cargo metadata and the successful JSON build stream
  are combined into one immutable test environment. Direct binary listing,
  baselines, and mutant attempts receive Cargo's package, manifest,
  build-script, binary-executable, loader-path, Cargo-home, and selected
  rustup-toolchain variables. Nextest receives that Cargo context and adds its
  own `NEXTEST_*` runtime contract. The caller's `NEXTEST_PROFILE` is carried as
  nextest's `--profile` for baseline and mutant launches before inherited
  nextest markers are cleared; unset selection retains nextest's default.
  For example, `NEXTEST_PROFILE=mutants cargo gamma run --nextest` selects
  execution settings independently of Gamma's Cargo build `--profile`.
  This reconstruction happens once rather than invoking Cargo in the
  per-mutant execution loop. Loader search paths
  include the selected profile and its `deps` directory for both ordinary
  `deps` executables and Cargo's nested `build/<package>/<hash>/out` executables.
  Profile inference stops at the effective Cargo target directory, including
  absolute or workspace-relative `--target-dir` arguments in either spelling.
  Gamma resolves symbolic links before removing `.` and `..` path components from
  target and executable directories. Cargo's original executable spelling remains unchanged.
  Ancestor directory names cannot add unrelated loader paths.
  Nested package directories named `build` or `deps` do not replace the outer
  Cargo output boundary.
  Gamma uses the selected profile as a boundary when it identifies nested `build`
  directories. Without an explicit profile, this boundary is `debug`.
  Target names are not structural directory markers.
  The selected target layout distinguishes a target directory from an identically
  named profile, including targets from JSON specifications.
  A profile named `deps` is not a dependency-directory marker. Only the executable's
  immediate `deps` directory supplies that marker.
- Build and verdict supervision surface a failure to terminate a timed-out or
  otherwise abandoned subtree instead of continuing as though cleanup
  succeeded. Verdict cleanup failure abandons the remaining mutation campaign
  because surviving descendants can interfere with later mutants.
- The injected guard protocol is provided by dependency-free
  `cargo-gamma-rt`. Its package-local source bundle is exposed only through an
  internal feature used by the coordinator, so published `cargo-gamma-lib`
  packages never depend on repository-relative source paths. The coordinator
  imports this dependency as `gamma-runtime`, separate from the injected
  `gamma_rt` guard dependency. An older Gamma can test this checkout without
  replacing the coordinator's source bundle or protocol with its older runtime.
- Ordinary mutant launches record active-guard reach observations through
  `GAMMA_REACH`. Exact-hint and inferred-test probes remain checked guesses;
  missing reach observations mean whole-binary work, never uncovered code.
  Only sealed, passing whole-binary observations may exclude another replacement
  at the same stable source site while deterministic reach narrowing is enabled.
  Exclusion additionally requires no calibrated timeout budget, stall budget,
  or memory metering. Timeout eligibility uses the
  unscaled budget's presence, not its duration: per-mutant multipliers cannot
  remove an existing budget or create an absent one. This policy check never
  rescales durations, including for extreme finite multipliers; actual execution
  retains its ordinary timeout calculation.
- A reachable exact killer hint is probed before inferred tests, regardless of
  its binary's canonical position. Ordinary assertion failures settle as kills immediately.
  Resource retries, nextest enumeration controls, and containment requirements apply to every phase.
- A complete passing baseline records the runtime functions each binary enters.
  Normal selection can omit that binary for every mutant confined to an
  unvisited function. Membership comes from the final compiled schema and stays
  with its baseline observations during same-campaign resume. Missing or invalid
  coverage retains execution. This exclusion assumes repeatable test paths and
  applies with resource protections enabled. Limits still protect every executed
  attempt. `--whole-test-binaries` disables function-based exclusions.
  Multiple instrumented processes, including nextest test processes, invalidate
  shared function coverage. Unix forks also invalidate coverage before the fork.
  These cases retain ordinary testing.
- A direct-harness filter that excludes a hinted test makes that probe
  inconclusive before any process starts. Inferred and canonical selection
  remain eligible; refusing an empty selection is not a containment failure.
- Nextest exit 4 for an exact or inferred named probe is likewise inconclusive:
  a deleted, renamed, or filtered-out test hint establishes neither a pass nor
  a kill. The ordinary sweep continues and publishes its report using current
  tests. Every whole-binary nextest launch retains `--no-tests pass`, including
  empty intersections with default filters. Settlement still rejects an explicit
  whole-binary exit 4 defensively; genuine runner failures continue to abort.
- Runtime derived selections are called inferred tests. Persisted knowledge
  retains its `generalized` schema and existing checkpoint and diagnostic
  `generalized*` field names for compatibility.
- The `internals` feature exists only for this crate's integration tests and
  is not a supported downstream API.
- The private rustc-wrapper entry point preserves the wrapped compiler's
  representable process exit code, and the executable returns that `ExitCode`
  directly to Cargo. Launch failures and processes without a representable
  exit code become failure; successful captures remain success. Compiler
  capture forwards usable configured Cargo wrapper chains, including
  `build.rustc-wrapper` and `build.rustc-workspace-wrapper`. Malformed or
  unresolvable wrapper configuration makes capture stand down rather than select
  a different executable. Bare executable names remain under Cargo's lookup
  rather than being identified as Gamma by a matching filename stem.
- The agreement tests use `cargo-gamma-attrs-impl` through a versionless path
  dev-dependency. Cargo omits that test-only edge from published packages, so
  it adds no downstream dependency or release-order constraint.
- The crate forbids unsafe code.

Replaceable facade, cache, supervision, and test mechanics are recorded in the
[implementation guide](IMPLEMENTATION.md).

Mutation selection and declaration evidence have separate scopes. `--file`,
`--exclude-file` (including configuration exclusions), and `--in-diff` restrict
which sources produce mutants, not which package declarations can inform them.
The survey reads excluded sources for module declarations and `Default`
evidence before emitting candidates, preserving implementations in other files
without losing negative evidence for unrelated local types. Evidence remains
package-local. An unanalyzable source disables negative evidence only for its
own package and is reported even when excluded from mutation.
Skipped declaration parses are retried on later discovery passes rather than
cached without a source digest. Successful declaration evidence retains its
digest validation, so reuse cannot hide a change to previously captured source.
Source labels additionally bind declarations to unique active crate roots and
module paths before collection. Cross-file aliases and re-export chains use
that identity, so selecting only a consumer file still retains evidence about
its declarations. Literal `#[path]` modules use physical file identities,
including parent-relative components and symlink resolution, rather than raw
joined path spellings. A path-resolution failure is reported rather than
silently discarding the crate's declaration evidence. Conditional,
missing, duplicate, or ambiguous module evidence stays unknown rather than
borrowing another same-named type's `Default` implementation or its absence.
The test-module exclusion graph uses the same physical identity for roots,
nodes, edges, and walked-file membership. Aliased references combine their
edges; a genuinely live alternative reference prevents test-only reachability
from excluding that source or its live descendants.
Literal `include!` paths resolve relative to the containing source file, including
inside inline modules. They inherit configuration and test gates from enclosing
items, expressions, match arms, statements, and individual impl or trait members.
These members include associated constants and types. A live inclusion
with a computed, missing, custom, or shadowed path prevents exclusion because it
may supply an alternative production reference. Unknown qualified macros and
macros with imported names also retain unresolved inclusion evidence.
A live inclusion outside the parsed declaration inventory also prevents
exclusion because its contents can include another production source.
File-backed modules inside included sources depend on the inclusion's module directory.
The graph does not yet carry those directories, so file-backed module declarations
inside included sources retain unresolved targets. The included file itself retains
its known ownership, but it cannot prove ownership of guessed module descendants.
Missing module targets also remain unresolved rather than disappearing from the graph.
Local macro definitions and unqualified invocations retain inclusion uncertainty
when their nested tokens name `include`, `include_str`, `include_bytes`, `mod`, or `use`.
Nested imported macro calls and qualified paths retain the same uncertainty.
This includes qualified calls whose final path segment is a macro parameter.
Imported identifiers passed as macro arguments retain uncertainty without a direct
macro call because another macro can invoke them.
Macro-generated module declarations can supply production references too.
Ordinary local macros do not invalidate known test-module exclusions.
Imported and path-qualified macros remain unresolved because their expansions
are unavailable. A live unresolved inclusion prevents exclusion across the
population rather than risking a missed production reference.
Only a trusted built-in inclusion supplies a
resolved edge. A custom or shadowed invocation never excludes its literal argument.
Inclusion-name uncertainty follows module ancestry, including test-only module
declarations. Known test modules remain excluded, but an inherited custom macro
does not prove that its literal argument belongs to those modules.
Nested macro definitions that can generate a replacement `include!` carry the
same uncertainty into child modules, including definitions with parameterized names.
An opaque test-only expansion cannot prove that a child's `include!` is built-in.
Opaque expansion checks respect module and block boundaries, so unrelated scopes
retain trusted built-in inclusions.
An ordinary `include` macro definition shadows calls only in its owning scope and
descendants, not in unrelated sibling scopes.
Modules and external-crate aliases that shadow standard names follow the same
scope boundaries.
Explicit macro exports retain crate-wide uncertainty.
Nested glob imports retain uncertainty only in their owning scope and descendants.
Named imports follow the same scope boundaries. Imported aliases remain available
to descendants and are removed when the visitor leaves their owning scope.
Resolved inclusions carry their owning scope's import uncertainty into the
included file and its descendants. This evidence does not affect unrelated
inclusions in the declaring file.
Macro imports from modules and external crates carry the same uncertainty,
including imports enabled through conditional attributes.
Imports and inclusion-name shadowing cross resolved inclusion edges in both
directions, transitively. After physical identity normalization, the
graph carries this uncertainty through inclusion edges and down module and
inclusion ancestry. Unclassified macro calls become unresolved only in those
affected scopes. Ordinary macro calls elsewhere remain harmless to exclusion.
Standalone Rust paths in a diff use the same resolved source graph for
ownership checks. Passive imports and ordinary macro calls do not prevent
an ownership proof. Genuinely unresolved inclusions still prevent that proof.
An excluded module with no resolved target does not prevent the proof.
A live unresolved module still prevents it.
Unresolved test-only inclusions
do not invalidate otherwise proven exclusions. Inclusion edges do not supply
nominal module identities.

Dependency feature propagation requires activation of optional edges before
their declared features or defaults can become definite evidence. Weak
forwarding does not activate an optional dependency. Conditional or otherwise
uncertain feature contributions remain unknown during cfg evaluation, including
under `not` and nested `all`/`any`; an overapproximation is not treated as exact
absence or presence.

Resource-effect evidence is separate from package-local nominal type evidence.
It may read required workspace dependencies without adding them to mutation or
instrumentation selections. Those evidence-only reads participate in source
generation validation, using digests of the exact bytes read. Discovery and
package-scoped scans follow linked workspace library roots to a fixed point,
without a depth cutoff; repeated roots and cycles are visited only once.
Failure to resolve offline resource-dependency metadata stops discovery with the
original Cargo error and recovery guidance, rather than supplying an empty graph.
Ordinary discovery uses that single full offline metadata result for workspace
identity, targets, feature selection, and resource dependencies. Cache-enabled
discovery retains its separate workspace-target and external-input provenance
passes.
Dependency helpers must provide unconditional/configuration-invariant evidence; propagated feature
sets are not treated as exact compilation-unit cfg. Exact dependency identities
gate supported external API contracts, and unresolved effects remain unknown.

The default storage layout keeps the synchronized source, vendored runtime, and
stable workspace lock under the platform cache home. Cargo artifacts, reach-observation
data, and reusable campaign records live under
`<resolved-target>/cargo-gamma/cache/<workspace-identity>`. An explicit
`--cache-dir` keeps all of those entries together at the selected path. A
`campaign-location` file under the external per-workspace cache points
state-consuming commands at the latest successfully published campaign base.
The record is published first; footer advice is enabled only after that locator
resolves back to the published record. State-consuming commands accept a
workspace member as `--dir`: they resolve its current owning workspace through
Cargo metadata, then accept only a persisted locator or cache owner for that
workspace identity. If current workspace identity cannot be resolved, they fail
rather than adopting potentially stale state.

Every measured campaign, including `--incremental no`, publishes completed
campaign state and therefore holds the process-held workspace lock for its
lifetime. Measured campaigns for one workspace are serialized. Dry runs publish
no state and do not take that lock.

## Public contract

The primary public contract is the `cargo gamma` command surface and its
configuration, reports, diagnostics, and exit codes. The Rust API is an
implementation detail used by the thin executable crate. Its rustdoc is hidden,
and its hand-written README warns downstream users not to depend on it.

`suppress` permits source edits outside a Git repository, including Git's
filesystem-boundary no-repository result. Other Git failures, including dubious
ownership, remain errors unless the caller explicitly passes `--allow-dirty`.

`--re` compiles one or more Rust regular expressions into a single alternative match. Discovery
matches them against the same full name printed by `list mutants`, including the workspace-relative
file and location, qualified item path, mutation summary, and any suppression marker. A malformed pattern is a usage error.
The filter runs after source and diff discovery but before exact-ID selection, sharding, and ordinal
assignment. `list files` under this filter shows only files with selected mutants. `unsuppress`
rejects `--re`, since a partial mutant population cannot establish that a directive is idle.
Reports produced with `--re` record `config.nameFiltered` so merge can combine their verdicts
without treating mutants outside the regex as withdrawn. When a filtered report has newer source
text, merge retains an available unfiltered source presentation so unmatched historical verdicts
remain renderable and counted; a current unfiltered listing supplies current presentations.
If a filtered source introduces a mutant absent from that selected presentation, merge reports an
error and produces no staged document until a complete listing for the current source is included.
Otherwise staging would discard that mutant's verdict permanently.
For unfiltered inputs, an informational merge may display the compatible subset,
but JSON publication is refused if it would omit source-incompatible verdicts
needed by later gates. This refusal precedes any output-file writes.
Staged merges retain this per-file source property in merge provenance, so a second merge cannot
mistake a filtered source for a complete presentation, and retain whether each verdict came from a
name-filtered source. They also retain each mutant's latest source sighting separately from its
verdict and the rendered file source. A complete population
can withdraw that mutant only when it is at least as recent as the sighting. Merged outputs carry
sightings, but not the withdrawal authority of the complete populations they absorbed: merged
inputs never act as complete populations. Staged and direct merges make the same withdrawal
decision only when the complete populations remain among the final merge inputs. Otherwise, a
later filtered input can be refused or kept rather than withdrawn.
The merged report timestamp includes the latest sighting even if it contributed only a pending
listing, preserving its generation when a later merge chooses report metadata.
The completed campaign record also treats a name-filtered run as partial: for unchanged files it
retains valid earlier outcomes and killer hints outside the selected mutant IDs. The latest
campaign population remains the filtered set for hint promotion.
Older reports without the field retain
their existing interpretation.

### Compiler exclusion policy

When neither the command line nor `gamma.toml` selects a profile, Gamma supplies
`gamma-default` through invocation-local Cargo configuration.
It inherits `dev` and sets `opt-level = 2`, `debug-assertions = true`, and
`overflow-checks = true`. Other profile settings retain their inherited values.
Gamma does not edit the user's manifest. A matching profile in the manifest,
Cargo configuration, or profile environment variables requires an explicit profile choice.
The collision error explains both CLI and configuration remedies.
`list mutants` and `list files` select a profile through `gamma.toml` or an explicit
`--config` file because they do not accept `--profile`.
Explicit profiles, including passthrough Cargo profile arguments, retain their configuration.
`--profile test` selects ordinary Cargo test builds.

Discovery, Cargo, nextest, and cache identity use the same effective profile and configuration.
Workspace snapshots retain the supplied configuration, not just its profile name.
Resume uses those frozen values. Older snapshots retain their original profile behavior.
Diagnostics retain the effective profile under the selected identifier redaction policy.
Runs without a session retain the profile resolved from their arguments.
Resumed sessions keep their frozen profile rather than using current defaults.
Legacy sessions with no recorded profile keep that value absent.
Optimization increases compilation cost and can change verdicts.
Scores from different profiles are not directly comparable.

A campaign validates its pristine scratch workspace once and freezes the package,
target, feature, profile, and compiler context for all subsequent exclusion work.
Gamma installs runtime dependency links for mutable packages before this validation.
After validation, Gamma uses available Cargo dependency files to identify which
packages compile each physical source file. Gamma adds links to other packages
that compile selected files, even if those packages have no mutations of their own.
Missing, unreadable or empty dependency information cannot prove that a package
does not compile a file.

For each emitted guard, Gamma keeps a link for every known compiler owner,
a package that compiles the guarded file. Gamma also keeps the reporting
package's link if the file lacks an ownership entry or that package lacks
dependency information. The reporting package is the one that Gamma credits
with the mutation. An empty entry records proven data-only use, not missing
evidence. Each schema, isolation proof and compiler withdrawal removes only
Gamma's injections that no remaining guard needs. Gamma restores the prepared
manifest, including dependencies that the project declared. Before a manifest
update, Gamma makes sure that the path still resolves inside the scratch tree.
Gamma writes each update or restoration to a new file beside the manifest.
It then replaces the manifest without following a symbolic link at the destination.

Source declarations distinguish compiled modules and `include!` inputs from
literal `include_str!` and `include_bytes!` data inputs. Data-only peers do not
retain runtime links, while a file that is both compiled and embedded still does.
Data macros in item attributes, including macro definitions, follow that same rule.
Unresolved or shadowed inclusion evidence retains the compiler's ownership.
Conditional module paths and block-local file modules also retain that ownership.
Modules inside included files retain ownership because their paths depend on the
include context. This applies even when the file is also an ordinary module.
Crate-root modules resolve beside the root file, regardless of its filename.
Modules with a literal `#[path]` resolve children beside the named file.
Ordinary `mod.rs` files resolve children beside the file. Other ordinary module
files resolve their children under their own stems. Raw identifiers omit the
`r#` prefix in inferred paths, but literal paths keep their spelling.
This includes ordinary files named `lib.rs` or `main.rs`. Only Cargo's target
source establishes crate-root context for ownership analysis.
Proven-inactive module declarations do not establish compilation ownership.
Ownership analysis removes them before path checks and namespace inventories,
including inactive modules inside inline modules and function blocks.
Module resolution preserves logical paths through symlinks. Physical identities
serve only ownership comparisons. Different logical paths to the same source
retain ownership conservatively because their child modules can differ.
Data macros inside proven-active conditional attributes count as embedded inputs.
Unknown attribute conditions do not establish data-only ownership.
The existing configuration evaluator proves constant conditions while preserving
unknown features, target predicates, and test contexts.
Calls through block-local aliases of data macro names retain ownership before
macro rewriting. Qualified built-in calls and unrelated scopes remain distinct.
Passive import inventories alone do not prevent data-only filtering. Existing
scope resolution preserves unresolved source edges across modules and includes.
Source analysis applies the existing nesting precheck before recursive parsing.
Files past that limit retain compiler ownership instead of entering the parser.

Checks and isolation proofs use that same metadata-check invocation; the final
build adds code generation without narrowing the target or package selection.
Before baseline execution, resource discovery, and runner setup, emitted test
binaries are restricted to the test oracle. The default package-local oracle
retains only binaries from packages with ordinal-positive pending mutants, so
survivor filtering and compiler withdrawals do not baseline unrelated packages.
Explicit package and workspace test-oracle selections are preserved; source
linkage and test-target filters still apply.
Explicit test-target filters do not emit a console notice about excluded targets.
The excluded-target count remains available in diagnostics.
Isolation reuses the initial pristine validation instead of launching new
pristine controls. Compilation failures are published as they are established,
not deferred until a package-selected convergence finishes.

Generated whole-function replacements require positive source-visible evidence
for every `Default` construction, including nested payloads. Unknown trait
implementations do not produce speculative default replacements. Discovery
omissions are not compiler exclusions. There is no separate Default-only
compiler pass: all selected candidates go directly to full-schema convergence
within `Excluding unviable mutants`, which still handles residual compiler
failures.

`compiler-exclusions.json` in the campaign cache is a cumulative inventory of
exact mutant IDs previously established as individually unviable. On first use,
it imports compiler failures from completed and incomplete campaign records.
Checked-in `gamma-hints.yaml` compiler hints only influence build ordering;
they do not initialize the inventory or withdraw fresh candidates.
Mutation discovery retains matching mutants as compile-error
results, without assigning executable ordinals or emitting their mutation
branches. These historical exclusions count as unviable immediately and remain
part of the population reported by the `Mutated` summary, so subtracting the
`Excluded` total yields the viable population when every remaining mutant builds.
Only executable mutants determine whether compilation and testing are needed.
The policy
is independent of incremental verdict reuse and deliberately ignores changes to
compiler context: an inventory entry remains excluded until explicitly removed.
The existing inventory is authoritative, so removing an entry is not undone by
reimporting older records. Raw mutant listings still describe source candidates.
Attribution and schema repairs are an explicit exception to historical proof
reuse, not a compiler-context cache reset. Version-1 inventories carry evidence
revision 6 and separate pending attribution/schema revalidation sets. Legacy
positional deletions, legacy isolation-only verdicts, and matching repaired
schema cohorts require a new proof before exclusion. Unaffected exact evidence,
the original recorded reasons, and authoritative removals remain intact.
This includes imported `try.propagate_to_unwrap` entries whose generic historical
reason lacks the original compiler diagnostic: those cannot establish whether
the added `ControlFlow` support repairs the failure.
The borrowed-aggregate guard repair also checks expression mutants again when
they have isolation-only or imported evidence, or lifetime diagnostics E0515/E0716.
Those records lack the source context needed to rule out a promotion failure;
unrelated direct compiler diagnostics retain their exclusions.
Reconfirmation clears the pending marker and survives serialization; repaired
mutants that compile remain eligible on later runs. Future evidence revisions
fail closed rather than being silently interpreted.

New individual compiler failures are atomically added before another convergence
round starts, so interruption does not lose them. Mutation-interaction exclusions,
unresolved candidates, and unrelated build failures never enter the inventory.
An unreadable or unsupported inventory is an actionable error, not an empty
inventory. No speculative historical-failure build is needed.

Source updates preserve byte-identical files and their timestamps. Isolation
retains the instrumented source of unaffected, successfully compiled dependency
components; connected components may legitimately need edits while establishing
individual failure or interaction evidence. Successful compilation does not
unconditionally freeze a dependency that a later failure implicates.

Compiler snapshots distinguish capture-limit refusals from underlying I/O failures.
Reported streaming read failures retain their original I/O cause rather than a generic limit error.

### Exact-first adaptive sweep

Every campaign first drains exact hinted killing tests across the population.
Each worker then takes an unresolved mutant through the remaining stages to a
final verdict before claiming another mutant:

1. Run exact hinted killing tests. Every kill settles immediately,
   regardless of its binary's position in reachable order.
2. Admit inferred named cases from same-item killing-test learning and
   historical site-reach candidates, preserving their upstream order.
   Same-item candidates retain their transfer ranking: bucketed negative
   evidence, descending transfer hits, minimum passing execution time learned
   during this sweep, then stable discovery order. Without a passing sample,
   the existing mean observed execution time supplies the cost.
   Unknown execution costs sort after known costs when the
   preceding evidence ties. Promoted site-reach candidates follow the local
   candidates in their supplied order. Global named-test kill popularity does
   not overwrite this ordering. New and restored named killers continue to
   feed local learning and persisted exact hints.
   For both direct libtest and nextest, retain
   the first six eligible distinct cases and run them individually in priority
   order, stopping on a kill. Libtest does not group cases by binary.
3. Run every distinct inferred full binary, best-first and sequentially per
   mutant. Inference includes binaries identified by the named cases, item/file
   reach observations, and file-local kills. There is no binary-candidate cap.
4. Run the remaining reachable full binaries. Package dependency reachability
   is refined by compiler-proven source linkage where available; proven
   unlinked binaries are excluded, while incomplete linkage remains conservative
   rather than becoming evidence of no coverage.

Exact and inferred named probes learn timing without extra baseline launches.
The sweep shares the minimum duration of passing named attempts across files,
keyed by package, kind-qualified test target, and case name.
Failed or inconclusive attempts never lower that minimum.
Later named probes use the learned duration with the binary's effective timeout
multiplier and the configured timeout floor, capped at the whole-binary budget.
Until a passing sample exists, the ordinary whole-binary budget applies.
If a binary has no timeout, named attempts also have no timeout.
Whole-binary execution and resource confirmation retain their existing policy.
A named timeout remains inconclusive and cannot establish a mutant outcome.
Minimum timings are local to the current sweep and start cold after resume.
Persisted transfer counters and mean timing hints retain their existing format.

Resource-bearing direct libtest launches place their single-thread override
before the user's arguments, so an argument terminator cannot turn the override
into positional filters. Conflicting user thread counts are removed without
changing literal filters after the terminator.

Whole-binary inference and fallback share one ordering policy.
Same-item killing evidence ranks before file-local killing evidence.
Without local killing evidence, own-package binaries rank before other packages.
Within each tier, Gamma divides killing evidence by one plus observed whole-binary
passes, then by measured whole-binary duration. Larger values rank first.
Item-local whole-binary timings take precedence over file-local timings.
Without either measurement, Gamma uses the binary's baseline duration.
Named-test duration never substitutes for whole-binary duration.
Inferred passes also contribute canonical-pass evidence, so Gamma uses the larger
pass counter rather than counting those observations twice.
Shorter duration and stable reachable order break remaining ties.

Historical exact-killer hints seed global distinct-mutant kill counts.
Observed kills from all stages update them before the next ordering snapshot.
A known mutant is credited only once, moving its credit if a different binary kills it.
Unnamed kills count globally, while passing or inconclusive runs do not add kills.
Local ranking reuses the existing item and file learning.
Ordinary fallback results also update existing file candidates' outcomes and timings.
This changes execution order, not the baseline-sorted reachable order used to
choose the final non-killing outcome.

Only stage 1 is a campaign-wide barrier. Stages 2 through 4 execute end-to-end
for each assigned mutant. Selections fan out across mutants, never across binaries
for the same mutant. Stage transitions are internal and do not emit additional Testing messages.
Nextest also runs at most one test process at a time for each mutant while
retaining process-per-test isolation. Every phase uses the configured mutant job
count without a CPU-count cap or aggregate memory reservation. The user controls
overall memory pressure by reducing the job count when necessary. Named-resource
reservations apply to the actual selection, not to a mutant's entire future work.
Independent mutants need not wait for a same-item learning scout.

The phase-2 six-case limit counts mutant-active probes, not resource retries,
enumeration controls or nextest-configured retries. Only passing named probes suppress
duplicate cases in later inference; inconclusive named probes remain eligible.
Duplicate cases and binaries are removed without changing their ranked order.
Unreachable, filtered, duplicate, and already-passing cases do not consume the
six-case allowance. This cap does not remove candidates from full-binary inference.

Per-process memory enforcement and named-resource admission still apply to every
run, including named-test probes, resource retries and enumeration controls. Baseline and sweep use
the same harness-thread configuration.

Full-binary outcomes from phase 3 are reused in phase 4, including inconclusive
outcomes; selected-case passes do not replace a full-binary run. An observed
failure in any binary takes precedence over earlier timeout, memory, or flaky
observations. Without a kill, the first non-passing full-binary result in stable
reachable order determines the reported resource/flakiness/inconclusive outcome.
Only mutants whose required full-binary runs all pass are survivors. An empty
reachable set, including one established by sealed whole-binary evidence at the
site, is no coverage. Loss of containment aborts immediately.

Baseline validates the unmutated tests before the sweep. Ordinary assertion failures then settle
kills directly, including exact hinted probes and failures reached during resource retries.
There is no per-kill unmutated control run or confirmation toggle. A passing baseline does not
rule out intermittent later failures, which can count as kills.

Resource suspicions still receive their resource-specific retries. Nextest enumeration failures
retain an unmutated control to distinguish runner failure from mutation-induced enumeration
failure. A test failure in that control produces a score-neutral flaky outcome; an incomplete
control also occupies the score-neutral flaky bucket but names its resource failure rather than
claiming the test failed twice. This enumeration-control path is
the only remaining producer of new flaky verdicts, not a general flaky-test detector. Historical flaky
verdicts remain readable and mergeable. Neither flaky nor incomplete controls establish a kill or a survivor.

Settled kills publish learning before their assignment is released. Named
inference can use every exact-pass kill and full-binary discoveries from earlier
assignments. Candidates are read from live learning at each stage, not frozen
for the population.

Assignment preserves package-turn fairness, then favors functions with fresh
named killers whose seed-plus-transfer-hit count is at least their transfer-miss
count. Repeated misses can remove this priority boost without retiring any
candidate. Historical candidates alone do not establish freshness. Among the
remaining work, independent files and functions are preferred while discoveries
are in flight, followed by sibling learning benefit per estimated cost,
longest-work-first priority, and deterministic ties. Remaining sibling counts
and full-binary discovery costs are recomputed after exact hints finish.
There is no same-function scout gate or additional worker cap.

Intermediate probe state is not durable: resume
repeats unfinished probes, preserving completed verdicts and cumulative execution
accounting. A frozen scheduler version rejects snapshots from earlier policies
with an instruction to start a new campaign rather than mixing verdict policies.

### Progress and dashboard

The ordinary live display uses one active phase line at a time. Workspace
discovery completes `Analyzing the workspace` as `Analyzed the workspace`.
Compiler convergence starts both displays at
`Excluding unviable mutants (0 found)` and retains the monotonic confirmed
compiler-unviability count through ordinary checks and isolation proofs.
Proof subset sizes and interaction-only exclusions never increase this count.
Both displays show only confirmed counts, without check or proof counters.
Historical exclusions appear immediately; each newly proved singleton is published
before isolation continues. There is no speculative scope widening or deferred compiler tally.
Cargo's invocation-local unit counter remains hidden; `--show-build` exposes Cargo's
raw narration for troubleshooting. Planning and testing use the ordinary
cargo-style progress line. `--dashboard` replaces those lines, when progress
display is eligible, with a multiline view of mutant verdicts, explicit and
inferred hint effectiveness, and test-process cost. Both modes share the same
lifecycle and finish before the durable summary and artifact notices are
written.

The testing progress display reports completed and total mutants plus observed
verdict counts. It does not predict completion time: scheduling, contention,
timeouts, and learned test selection make a live ETA misleading.

Current reports advertise mutant-ID scheme 8, which includes normalized
stated-value expressions and composed return replacements. Pruning unproven
default alternatives cannot transfer cached verdicts to different values at
compacted replacement indices. Earlier-scheme reports cannot be merged
with scheme-8 reports, even when they represent different shards.
Reports that omit `config.mutantIdVersion`, including reports without run metadata,
use historical identity scheme 5, not the scheme of the reader. They can merge
with other scheme-5 reports but cannot contribute IDs to a scheme-8 population.
Survivor-only selection likewise rejects unstamped historical reports, and
`explain` identifies their historical scheme.
An explicit different version is excluded from a merge because its identifiers
cannot safely share a population with the current scheme. A merge may still
produce reports and diagnostics for the compatible population, but
`--min-score` fails when any requested input was excluded this way rather than
grading an incomplete population.
Reports explicitly serialize `config.populationComplete`. Only an explicitly
complete, non-sharded, non-merged population can withdraw older identities absent
from a represented file. Exact-ID, diff-filtered, and mutator-selected reports have no such
authority; legacy reports without the field are conservatively incomplete.
Any explicit mutator selector, including `all`/`@all` and configuration-supplied
selectors, disables authority. Whole-file/package selection alone preserves
authority for successfully analyzed included files.
Successfully analyzed files, backed by retained analyzed source and its digest,
remain represented even when they contain no mutants, so a complete empty
population can retire the last obsolete identity.
Unanalyzed files do not acquire this authority. Merged `notBuilt` counts reflect
the retained, deduplicated outcomes after supersession, not the sum of input
report observations.

Discovery and fresh run and listing reports use the same validated shard selection.
Direct survey callers can pass no shard to disable sharding. Otherwise, the
survey validates the supplied count and index together with the selection weights
before discovery. It computes the selected range of virtual slots once.
Reports retain the exact weights. Diagnostics keep `config.shard` as `[index, count]`
and include `config.shardWeights` only when the run specifies weights, including on resume.
Report writers and readers reject invalid weight counts, zero weights, and totals
above `u32::MAX`. Both JSON writers retain the typed weight error as the source
of the serialization error. The merge reader rejects malformed weights in Gamma metadata
instead of treating the report as unsharded.

Merge treats omitted weights and explicit all-one weights as equivalent.
Merge warnings and incomplete-gate errors identify incompatible shard counts
or weights. For those inputs the summary reports unavailable rotation coverage
instead of a percentage and missing indices. Console and HTML output remain
available, but a request for reusable JSON fails before any output is written.

Runtime startup failures are infrastructure failures, not mutant kills. This
includes both failure to acquire the startup environment and a guard reached
before the runtime constructor installed its selection; either fixed marker
disqualifies the process as mutation-score evidence.

Baseline and mutant test launches set `RUST_MIN_STACK` to at least 32 MiB.
This restores headroom consumed by instrumented stack frames. A larger inherited
value is preserved. The launch environment is derived once per workspace and
applied to each child without changing the coordinator's own environment.

Source-declared test resources are recovered from ignored harness markers
before baseline execution. A function annotation maps a resource to one
qualified test name; an inline module annotation maps it to every launch of
that test target. The attribute macro emits the ignored harness markers that
the coordinator enumerates to recover those declarations.
Campaign configuration supplies capacities, defaulting each declared resource
to one. Every launch path uses one shared admission coordinator, including
baseline, mutant probes, whole-binary fallbacks, and confirmations.
Custom harnesses have no libtest marker registry and therefore contribute no
source-declared resources. Resource-bearing nextest launches additionally limit
the runner to one concurrent test process.

Failed marker or selected-test enumeration reports the launch or containment error,
exit status (including hexadecimal Windows status), timeout, or incomplete output
instead of treating these failures as an empty listing. Both output pipes are drained
concurrently with a 4 MiB capture limit per stream and a 30-second enumeration budget;
termination permits a further bounded 100 ms for readers to publish captured output.
Failure excerpts use the same labeled stderr/stdout formatter as Cargo failures,
limited to 30 lines and 16 KiB per displayed stream. The error supplies a shell-quoted
retry command including the working directory without exposing configured environment
values. Both the instrumented workspace and build artifacts are retained automatically
on enumeration failure, even without `--leak-dirs`. Retry with the same configured test
environment before another campaign replaces that state.

When `--show-build` is enabled, Cargo's leading erase control is consumed
rather than rendered visibly and its color styling remains intact. Without
that flag, Cargo progress and convergence diagnostics remain hidden behind the
stable cargo-gamma phase line.

Compiler-driving test detection is retained in `Survey::compile_fail`, and
`compile_fail_advice` remains available to library callers. The advice names
each affected test target, package, and compiler-test harness on its own line.
It describes possible compiler invocation and long mutation-test runs, rather
than asserting measured behavior, and suggests omitting specific cases using
harness `--skip` filters instead of excluding whole binaries. The CLI does not
emit this advice as a console warning. Detection does not change test eligibility
or automatically exclude any case or binary from the mutation oracle.
Detection requires a `trybuild` or `compiletest_rs` dev-dependency and a matching
Rust identifier in the target's root source. Comments and string literals,
including documentation, do not count as harness usage. This remains a
root-source heuristic rather than proof of compiler invocation.
Detection applies the same nonrecursive nesting limit as source analysis before
tokenization; overly nested roots are omitted from this optional advice.
Multi-line warnings label only their first line and align subsequent lines
under the message.

When a failed Cargo invocation has no structured compiler errors, gamma does
not infer that the compiler was never reached. Pristine validation reports
`'cargo check --tests' failed, mutation testing cannot proceed` (or names
`cargo test --no-run --lib` for library-only validation). A blank line separates
the headline from Cargo's exit information, followed by blank-line-separated
`Cargo Arguments` and `Cargo Stderr` headings with their dumps on the next line.
Relevant stdout follows under `Cargo Stdout` when available.
Cargo and enumeration failure excerpts share the same 30-line, 16 KiB display bounds.
Failure reports retain Cargo's actual exit
status (including an OS exception or signal when available), its argument
vector, and bounded excerpts from stderr and non-artifact stdout, including
compiler notes. Excerpts strip ANSI styling and erase controls before removing
Cargo progress and collapse consecutive blank lines. A silent exit remains
an unknown cause, not a guessed build-script or dependency failure.

Each Cargo output stream is retained up to 256 MiB for artifact and diagnostic
processing, and each logical line is bounded at 1 MiB. The buffers grow with
observed output rather than reserving those ceilings for every invocation.
Test output retains a 4 MiB prefix per stream and, for failure diagnostics, a
64 KiB tail. Individual line reads are bounded even without a newline; oversized
lines keep draining and count as activity, but their fragments cannot supply
authoritative harness verdicts. Runtime startup markers remain detectable across
fragment boundaries. A capped prefix's unfinished final line is diagnostic
text only, not a failure announcement.

Each completed baseline observation records at least one nanosecond. Zero
remains reserved for binaries for which no baseline was measured, including
`--no-baseline` runs, even when the platform clock cannot distinguish the start
and end of a very fast observation.

Each failed baseline observation retains a bounded 64 KiB, 2,000-line tail from
stdout and stderr, along with the process exit code or signal when available.
Direct libtest baselines continue after a failure announcement, within their
existing budgets, so the retained evidence includes every announced failure
and libtest's trailing panic details. The terminal reports each published
canonical diagnostics file and each failure and diagnostics file with a `Wrote`
line using the platform's native path separator, followed by the aggregate count and artifact directory.
Baseline-failure diagnostics use the settled post-build plan, preserving the complete population,
compiler-withdrawn outcomes, pending viable mutants, and their mutator and package breakdowns.
Successful observations retain none of this output. Before a build, the command
removes stale baseline records. On failure it writes one structured record for
each of at most 64 unique failed tests across the whole campaign beneath
`baseline-failures/<package>/<target>/tests/<test>/failure.json`; unnamed
binary-level failures use categorical leaves. Binaries are folded in plan order
and each binary's retained tests are sorted for deterministic selection. Every
record carries the retained identities for its binary in
`observedFailedTests` and the number beyond the cap in
`observedFailedTestsOmitted`. The campaign-wide 64-record cap applies only to
per-test `testFailure` artifacts; a timeout, stall, memory limit, enumeration
failure, or infrastructure failure remains a single categorical record and
retains its own bounded failed-test evidence even after that cap is exhausted.
Components are cross-platform safe and
length-bounded, and colliding readable paths receive a short identity-derived
digest. Each failure directory also receives `diags.json`, and the ordinary
canonical diagnostics bundle is retained at its configured path. Only
environment values cargo-gamma explicitly controls are eligible for diagnostic
records, never the inherited process environment.

Counted baseline summaries state that the observed tests ran across the measured
test binaries; custom harnesses that announce no count instead report that the
suite passed.

Completed runs publish the five ordinary `gamma-report.json`, HTML, SARIF,
performance-advice, and diagnostics artifacts. An early baseline failure
instead publishes nested `failure.json` and `diags.json` artifacts for up to 64
retained failed tests, plus the canonical diagnostics bundle, before the
scratch workspace is removed. The baseline record uses `schemaVersion: 1` and
records the failure kind and reason; package, target, runner, executable, and
working directory; cargo-gamma's explicit environment overrides; retained
failing-test identities, the omitted failing-test count, and the last observed
test; termination, elapsed time, budget, peak, and memory limit; and
control-character-encoded stdout and stderr tails with a truncation flag.

All selected target packages are scanned in dependency order and instrumented
before instrumented compilation begins. Historical compiler exclusions are filtered
before ordinal assignment and are never instrumented. Mutation progress starts at
`Mutating the workspace (0 packages)` and updates only when a new package contributes
to the selected population. The completed line reports
`Mutated N packages, M mutants`. Both counts include ordinal-positive
mutants and selected historical compiler exclusions, but not other ordinal-zero
results. Survivor, name, file, diff, and shard filtering therefore affect the
package count without changing the broader compiler-validation context.
Schema convergence runs
`cargo check --tests --keep-going` with the exact roots, features, and compiler
options already validated by pristine preflight. Proofs repeat that command;
the final code-generating build uses `cargo build --tests --keep-going` with
the same selection. `--test-lib` instead preserves its library-harness-only
`cargo test --no-run --lib --no-fail-fast` command throughout.
This keeps the complete mutation population visible to one convergence and lets
Cargo expose independent failures together without generating or linking test
binaries in every round. Runs whose original Cargo selection is a package subset
retain their narrowed graph throughout.

Structured compiler messages carry package, target, diagnostic, and primary
span context. Direct generated-text blame withdraws a mutant immediately.
Deletion containment supplies proof candidates, never a permanent verdict.
Their bounded confirmation retains the exact failed Cargo invocation and
target/feature selection. A passing deletion subset widens the search to its
item/file to distinguish an invalid child from an interaction; inconclusive
proofs exclude nothing.
Otherwise diagnostics first consider the enclosing item's likely mutations,
then the whole item. Ownership failures prioritize control-flow and state-update
mutations. Item envelopes use the guards'
instrumented coordinates, never original source line numbers. This is ordering
evidence only: missing or misleading locations still fall back to diagnostic-file
mutants, then the failing package, then its transitive dependency cone. Isolation
checks the complete validated target work
and admits at most 4,096 candidates per search and 32 proof checks per target. Diagnostic-local
item searches apply to type and lifetime errors as well as ownership errors, using
item envelopes captured from the original failed schema before any proof rewrites
its guards. Oversized tiers are partitioned deterministically into bounded searches;
passing partitions do not establish
that a cross-partition interaction is absent. Each Cargo convergence
invocation additionally admits at most 64 diagnostic contexts and therefore at most 2,048 proof
checks in total. The total is derived from those two local bounds so every admitted context can use
its complete allowance and one target cannot exhaust the isolation budget needed by a later target;
only contexts with a nonempty tier inside the candidate limit consume a context slot. Contexts with
the largest dependency cones are investigated first so Cargo's diagnostic order cannot spend the
shared ceiling on small targets and strand most of the population. Unresolved
contexts never justify abandoning a package or dependency population. Proven causes are
withdrawn and convergence retries the remaining schema; if no cause can be proved within
the budget, the campaign fails with diagnostic and source-selection advice rather than
publishing unjudged candidates as `notbuilt`. Pristine validation runs once,
before instrumentation; isolation never launches another pristine control. Independent
failing targets and multiple independent failures within one context are isolated
in one global round. Once all diagnostic-local tiers have been searched and
yielded proven progress, broader file/package/dependency tiers are deferred to
the next ordinary convergence check. Clean broader-tier proof builds are not
required to accept a proved local cause. Partitioned tiers and contexts without
diagnostic locality retain their bounded searches. After each proof, its blamed
members or deterministic interaction exclusion are removed from the remaining
search population. Every
retry must strictly shrink that population. Exact-active-subset results
are reused across diagnostic targets that issue identical
Cargo commands within one failed invocation. Local proof allowances remain per target;
cache reuse never crosses source, roots, target-mode, configuration, or invocation
boundaries. If further isolation cannot proceed after making
progress, the remaining neighbors return to the next ordinary convergence
check instead of being abandoned on the strength of an inconclusive extra
probe. A minimal interaction group
excludes one deterministic member as `notbuilt` rather than calling any member
individually unviable. Proofs activate their requested subset within the failed
dependency-connected components, restoring other mutations in those components
to prevent interaction-only failures from becoming individual blame. Disconnected
successful components remain instrumented, preserving their source bytes and mtimes.
Proofs preserve the failed invocation's selected package roots, target selectors, and Cargo feature
graph while narrowing only mutation activity. No isolation path expands
to the whole workspace. Cargo compiler-message rows do not carry artifact profiles. For a failed
invocation that can compile both ordinary targets and test harnesses, ambiguous library,
proc-macro, and binary diagnostics retain the exact failed Cargo verb rather than guessing a mode
or duplicating proof contexts. A context that compiles with the complete dependency cone is
discarded rather than producing unresolved evidence. Direct compiler blame dominates overlapping
unresolved or interaction results from another diagnostic context.

The checked-in `tests/fixtures/isolation-graph` workspace demonstrates why roots
alone do not prove target-graph equivalence. Its application receives a dependency
API through a development dependency: checking its test targets succeeds, but
checking only its ordinary library loses that API and produces E0425. Its ordinary
package has no development dependencies and supports the existing ordinary
library-only proof reduction. A Windows cold-directory sample, using identical
package roots and `--all-features`, measured:

| Context | Original rebuilt units / elapsed | Library-only rebuilt units / elapsed | Outcome |
| --- | --- | --- | --- |
| Ordinary library and binary | 3 / 1,162 ms | 2 / 710 ms | Both pass; retained library/dependency features agree |
| Library and test targets | 4 / 1,168 ms | 1 / 724 ms before failure | Narrowing changes dependency features and fails |

These single samples establish unit counts and the feature-graph counterexample,
not a campaign speedup. Ambiguous harness contexts therefore keep their original
target work; they are not narrowed from diagnostic wording or an ordinary
artifact's presence. Tests exercise this routing in process without launching
Cargo. To reproduce the graph manually, copy `tests/fixtures/isolation-graph` and
rename each `Cargo.toml.in` in the copy to `Cargo.toml`. The template names keep
Cargo from omitting the fixture as a nested package when building the crate archive.

There is no narrow-to-wide fallback during exclusion. An unattributed failure is
reported in its validated context rather than retried with a different feature graph.
Only source files whose active mutation sets change are regenerated; byte-identical
results are not written. Connected dependencies may legitimately change and rebuild
their consumers, but unrelated successful crates are not restored and reapplied.

The isolation subsystem lives under `exec/build/isolation.rs`; the coordinator owns stage
transitions, while the subordinate module owns diagnostic contexts, tiers, campaign budgets, proof
memoization, and interaction minimization. Splice invalidation uses the symmetric withdrawal delta,
and its guard index is updated only for dirty files.

Cargo convergence evidence is decoded only for event consumers that explicitly request it.
Diagnostic consumers retain the full opt-in evidence, exposed with standard-library path views;
the normal console retains only monotonic compiler-unviability counts.

Target-frontier acceptance remains deliberately absent. Deterministic command-count fixtures show
that frontiers followed by mandatory global confirmation add invocations to clean, direct,
downstream, and interaction cases. Omitting confirmation is unsound under Cargo feature unification
and cross-target interactions, so no package-at-a-time acceptance is permitted.

Scratch synchronization invalidates its consistency marker before modifying an
existing tree. If delta synchronization fails, a fresh copy requires successful
removal of the old tree; cleanup failure stops preparation rather than overlaying
current sources onto stale destination-only files.

Instrumentation reads the synchronized scratch tree rather than re-reading the
live checkout after discovery. Each copied source is checked against the
generation digest recorded when its mutants were discovered after that source
is scanned and before the complete population is instrumented. The comparison
omits a leading UTF-8 byte-order mark, matching discovery and parsing. A
mismatch stops the campaign and asks the user to rerun after edits settle rather
than attributing build or mutation results to the earlier source generation.
Before completed evidence is published, the
same discovery digests are checked against the pre-execution input snapshot;
this prevents a source edit between snapshot capture and synchronization from
giving a different generation the snapshot's provenance. A pre-execution test
declaration scan also gives completed killed outcomes the workspace-relative
file identity of an unambiguous killer, so later validation does not accept a
same-named test moved elsewhere. Instrumentation
repeats the generation check before splicing; a later mismatch gives affected
mutants the explicit `notbuilt` outcome, and splicing at plausible-but-wrong
offsets is never attempted.

Diff paths are resolved to the workspace-relative Rust files discovered by the
survey. Absolute or rooted paths inside the workspace are normalized to those
candidates; one from another checkout is normalized only when its suffix
uniquely identifies one candidate. Git's C-quoted filename bytes are decoded
before matching. Non-UTF-8 Rust paths are refused, never matched to a valid
filename containing Unicode replacement characters.
An exact, safe workspace-relative path to an existing Rust file can match an
explicit exclusion even outside Cargo targets. Such files also count when
validating exclusion patterns, but never satisfy an inclusion pattern.
Nonmutation target helpers are inventoried
with validation-only walks that prune Cargo's resolved target directory and
conventional `target` and `.git` directories at workspace and package roots;
ordinary mutation-source walks retain their full source inventory.
Paths that traverse outside the workspace
are never accepted as source selections; this includes parent traversal and
Windows drive-relative prefixes. Non-source paths count as understood only
when they name regular workspace files. Diffs, checked-in hints, and
incremental records are read under a 256 MiB bound. An oversized diff is a
usage error, while oversized optimization artifacts are ignored under the same
fail-open contract as corrupt or foreign-version artifacts.

Runs load `hints-files` in order, or the default `gamma-hints.yaml` when unset.
CLI input lists replace configured lists. Relative paths start at the workspace root.
Later inputs replace exact hints by workspace-relative file and mutant ID.
Generalized hints merge independently. Unsupported generalized data does not cancel an exact override.
The completed local record takes precedence over workspace files. The incomplete local record takes precedence over both.
`hints-output` selects the destination for automatic promotion, standalone promotion, and cleanup.
Standalone commands read `gamma.toml` in the selected directory. Without a configured path,
the destination is `gamma-hints.yaml` at the workspace root.
Testing resume applies the current output destination without reloading hints inputs.
`hints --output` and `run --hints-output` override the configured destination.
Inputs never implicitly select an output.
Normal and resumed runs reject absolute paths and `..` in configured outputs.
Gamma resolves configured and default outputs inside the physical workspace before it claims the publication lock.
Only explicit command-line destinations can select a shared file outside that workspace.

`hints --cleanup` takes the workspace lock without resolving or validating campaign state.
It scans current source with all mutators and configured error replacements.
Cleanup combines configured error replacements from the selected directory,
the workspace root, and all workspace members. A hint does not identify which
configuration produced it. Gamma collects identities for each distinct list in
its original order because a replacement's position contributes to its ID.
Source identities and output paths remain workspace-relative.
Cleanup retains empty and non-normal source paths without opening them.
It removes obsolete identities and deleted paths, then compacts generalized test sets.
A former directory replaced by a file makes the sources below it absent.
Cleanup reads only regular files at their resolved paths inside the workspace.
It refuses other objects before opening them. Identities keep the original workspace-relative paths.
Conditionally compiled files other than ordinary test modules and unparseable
files retain their entries. Their absence from one discovery cannot prove staleness.
Cleanup supports `--dry-run`, refuses unsupported generations, and reuses promotion
locking and compare-before-publication safeguards.
Nonstandard type annotations, inferred constructor types, trait bounds, and shadowed standard names preserve
their files' entries. File-local declaration
evidence is incomplete for return and assignment mutations.
This includes nonstandard qualified value paths and calls, and `self` imports
that can bind a standard-looking prefix. Local unit-struct declarations also
retain entries because another file can implement `Default` for a bare constructor.
Cleanup also retains entries when a bare value names an explicit import, including a renamed import.
Standard-rooted paths and calls remain
cleanable when the file has no other uncertainty.
Cleanup unions separately converted stated-value and fallback mutation passes.
These passes retain distinct mutator identities for identical edits, including
identities emitted by narrower campaign selections.
Cleanup previews and publishes test-set compaction even when logical record counts are unchanged.
When cleanup keeps all hints for a file because it cannot prove which hints are stale,
the summary and preview count that source path once, regardless of the number of records.
They omit this notice when no files are uncertain.
If the selected file is missing, cleanup reports its path without creating it.

Explicit and automatic hints publication also hold a lock keyed by the physical
destination directory. The lock lives in `.cargo-gamma-hints/` beside the physical output.
Its owner marker names the parent as `..` so the lock stays valid when the directory moves.
After verifying ownership under the lock, Gamma creates a `.gitignore` containing `*` in that directory.
It never overwrites an existing file or writes through a link at that path.
Campaign cache markers still use absolute workspace paths.
This covers case aliases of a new file and serializes different files in the same directory.
Gamma refuses outputs in that namespace and links that redirect the lock.
Its location does not depend on cache-home settings or `--cache-dir`, so independent
workspaces sharing an output cannot overwrite each other's unfinished publication.
Contention fails without waiting.
Preparation can precede lock acquisition, so Gamma compares the loaded generation
with the current file under the lock before replacement. It holds the lock through
verification and rollback. Publication preserves output symlinks.

Checked-in hints use grouped YAML schema version 4. Ordinary `cargo gamma hints` reads
the persisted campaign record directly: after resolving and validating the
current workspace identity, it performs no source walk, parse, or mutation
discovery, and therefore accepts no mutant selection flags: it promotes the
completed or interrupted testing campaign population exactly as recorded. The completed ledger may
retain unchanged outcomes from earlier narrow campaigns for incremental reuse,
but it separately records the latest
campaign population so promotion cannot remove or republish hints for those
carried outcomes. Incremental promotion upserts exact and generalized knowledge
while preserving unrelated entries and exact hints for `pending`, `notbuilt`,
or `ignored` mutants that the campaign did not judge; explicit `--replace` is
the destructive whole-artifact operation and requires a valid persisted
completed campaign record before changing an existing artifact. It never uses
an interrupted checkpoint to replace the whole artifact. Generalized item, file,
and reach
knowledge is projected onto the completed record's persisted file and site
identities before either merge mode, so replacement cannot republish scheduling
knowledge inherited from scopes outside that campaign. Promotion holds the
workspace lock across a second campaign-locator resolution, campaign-record
selection, artifact publication, and verification, so a
concurrently completing campaign cannot be followed by hints derived from the
record it replaced. Version-12 campaign
records persist workspace-relative paths for exact identities and keep ambiguous
grouped-probe guesses in score-neutral scheduling hints rather than observed
killer identities. Unsupported
campaign-record versions are discarded for automatic reuse and rejected by
state-consuming commands. The hints context
contains only the generating HEAD commit and UTC date because hints are
revalidated scheduling advice, not context-gated evidence. The independently
versioned generalized schema is version 3. It distinguishes seed observations
from cross-mutant transfer hits and misses, interns repeated killing-test and
binary identities, and persists stable reach sites with the engine-owned site
digest rather than normalized source text. Version-1 generalized hints migrate
with normalized seeds and reset observations because their meanings are not
comparable; version-2 observations are preserved. Other generalized schema
versions remain unsupported. Promotion output reports only records added,
updated, removed, and preserved; aggregate hint and mutant counts remain
available from the artifact rather than being repeated in the command status
line.

`cargo gamma run --update-hints` performs that same ordinary incremental
promotion after the campaign reaches a reportable outcome. Successful campaigns
therefore fail when promotion fails. Normal nonzero mutation, expectation,
score-gate, incomplete-population, and build-stuck outcomes still attempt
promotion but retain the campaign exit code if promotion fails; an operational
error that prevents a reportable campaign outcome does not attempt promotion.
The option conflicts with `--dry-run`, because a preview writes no campaign
record and therefore has no new hints to promote. When Linux resume testing
delegates to a child process for memory control, that child owns both the
campaign and any requested promotion; the parent returns its status without
promoting again.
The run's selected workspace and effective cache directory are passed to the
existing hints command, preserving its locking, partial-record preference,
merge, concurrency, and atomic-publication behavior.

Campaign records use schema version 12 and contain a complete outcome ledger:
stable mutant ID, outcome, workspace-relative file, mutator, source-site
identity and location, replacement identity, existing suppression state, and
the discovered file digest. A killing test is recorded in that ledger only when
the harness names it or a single-test selection proves it; ambiguous grouped
failures remain scheduling hints. Incremental execution still reuses only compiler
unviability. Before expensive measured-campaign work, publication checks the
compatibility of an existing completed record even when incremental reuse is
disabled. An unsupported readable generation is preserved and produces an early,
actionable refusal rather than becoming a publication surprise after testing.
Compiler-evidence policy participates in the reuse context independently of the
package version. A policy change prevents fresh runs from adopting older compiler
exclusions without making their ledgers unreadable. Policy epoch 7 requires a new
compiler proof after the borrowed-aggregate guard repair, even with an unchanged
explicit profile and package version. Publishing a frozen checkpoint
preserves its original context; exact killer and ordering hints do not become
compiler proof. These context checks govern ordinary cache reuse; they do not
override the independently authoritative historical compiler-exclusion inventory.
`cargo gamma suppress` normally resolves the persisted ledger
after using Cargo metadata to validate the current workspace identity. It
performs no workspace synchronization, builds, baselines, or tests. Explicit
package, file, mutator, diff, shard, feature, configuration, and execution settings are not offered
because they cannot narrow an already persisted campaign ledger. Like `unsuppress`, the command
previews source edits by default and requires `--apply` to write them. The command parses only
affected current source files, relocates a uniquely matching unchanged site, reports missing or
ambiguous sites as stale, and verifies the resulting source policy
transactionally. Persisted campaign locators are accepted only after Cargo resolves the selected
directory's current workspace and the located cache's owner marker names that
workspace. If current workspace identity cannot be resolved, the command fails
rather than adopting potentially stale state. Record source paths containing
roots or parent traversal are rejected before edit planning.
Verification unions separately tagged directives that share a source line and
rejects any edit whose syntactic scope would suppress an ineligible mutant. A
rejected edit reports source locations, mutation descriptions, and prior
verdicts rather than internal mutant IDs, then restores every changed file. The
verification populations include all current candidates in affected sources,
including unrecorded candidates treated as pending. A partial ledger cannot
authorize collateral suppression of those unmeasured candidates. The
workspace lock is held from ledger selection through source publication and
verification, so a finishing campaign cannot replace the evidence part-way
through a suppression. It never rewrites the campaign
record or progress log.

Output publication resolves physical destinations by following each encountered
symlink before applying later parent components. Staging and collision checks
therefore use the same destination the operating system would resolve.
If the final pre-replacement comparison cannot read the destination, publication
removes its staged sibling and reports the comparison failure without replacing
the destination.

### Testing-only resume

`cargo gamma run --resume-testing` continues only a campaign interrupted in its
mutant-testing sweep. It uses the existing copied, instrumented workspace and
compiled binaries without rediscovery, synchronization, instrumentation,
building or baseline measurement. Selection, ordinals,
oracle, test arguments, budgets, resource declarations, launch environment,
and learned reach evidence remain frozen. Live checkout edits, including
promoted hints and suppression edits, do not change the resumed campaign.
Reporting flags and score gates apply to the resumed result. Live `gamma.toml`
is loaded for `min-score`, `max-flaky`, and the `hints-output` publication destination.
Command-line values take precedence. Execution settings remain frozen. Repeated interrupts and resumes
are supported.
The reporting-only configuration schema recognizes the same top-level keys as
a fresh run but ignores the values of known execution settings, even when they
would be invalid for a fresh run. Unknown keys, reporting gates, hints output paths, and TOML syntax
still require valid input.
Resume announces `Planning` and completes with `Planned` for the remaining
mutants before testing starts; it does not print an unlabeled population count.
The testing running total and outcome counters include verdicts retained from
earlier testing segments. Planning still counts only the remaining work.
The resume announcement uses the same restored progress counters as the status
numerator, excluding ignored, compiler-unviable, and not-built outcomes.
The total is retained test outcomes plus the remaining pending mutants, not
the entire discovered population.
The initial testing status is painted immediately before worker setup and
test execution, without waiting for a mutant to finish.

The private campaign cache retains a versioned `testing-session.json` snapshot,
an authoritative `testing-verdicts.jsonl` journal, and `testing-phase.json`.
Prepared snapshot schema version 3 rejects older snapshots with different reachability or
kill-confirmation policies. Those campaigns require a fresh run rather than mixing verdict
policies across testing segments.
A fresh measured run invalidates resumability before changing its workspace;
the testing phase becomes resumable only after the prepared snapshot and empty
journal are durably published. The coordinator appends and syncs each completed
verdict and exact probe, without signal-handler I/O or worker checkpoint writes.
Every completed outcome is retained, including survivors, resource failures,
and flakes. Unfinished work has no verdict and remains pending. An interrupted
final journal append is discarded; corruption in a complete entry is an error.
The phase marker binds the snapshot's digest, and each complete journal entry
has its own integrity checksum.
The human-readable progress and bounded selection journals are auxiliary.
Resume recreates either missing log, preserves complete existing entries, and
discards an interrupted, unterminated selection-log tail before appending.
An existing selection retention marker remains effective. Real filesystem errors
are reported rather than silently ignored. Finishing the sweep remains
resumable until the completed ledger is durable; recovery after the last
verdict launches no mutants. Completed ledger publication ends resumability.
Checkpoint publication failures stop testing, wake resource-admission waiters,
and join the workers; no failed or subsequently drained verdict is publicly
reported as settled. Only the durable prefix is retained by the next resume.
An exhausted sweep may still report pending mutants when no trustworthy judgement
was possible. Its finished-testing marker does not turn those into settled
verdicts: if ledger publication fails or is interrupted, resume retains the
settled outcomes and retries the pending mutants.

On Linux, a frozen metered campaign reacquires systemd cgroup delegation when
the invoking shell lacks it, before claiming the prepared testing workspace.
The state-read lock is released before relaunching. Live memory configuration
does not override frozen metering, and an already-delegated invocation, an explicit
relaunch opt-out, or the relaunch recursion guard prevents another relaunch.

Resume validates the checkpoint's tool version, platform, workspace identity,
snapshot integrity, and every complete verdict-journal entry. If mutants remain
pending, it additionally requires unchanged prepared sources, runtime, test
executables, dynamic libraries, build-script output trees, package executables,
and nextest metadata.
The copied workspace's and package directories' `target` trees are generated
output, not frozen source (package directories have a sibling `Cargo.toml`):
tests may create, change, or remove temporary workspaces there. It is excluded
from the source-tree scan, including when reading older checkpoints that
captured such files. Explicitly captured build-script output trees, package
executables, and test binaries remain checked even when located under that tree.
Other source directories named `target` remain part of the frozen source tree.
Directory symlinks are captured as links without traversing them. Their target
must resolve inside an independently captured real input directory, outside
excluded generated output. The snapshot records the link spelling and resolved
target identity; the ordinary input scan records the target files. This supports
aliases and ancestor cycles without recursive link walks. Links to external or
otherwise uncaptured directories are rejected, as are linked roots whose contents
were not scanned independently. Supported non-Git metadata directory links
directly under the prepared workspace root, such as `.jj` and `.hg`, may point
outside captured input trees; their targets are not traversed. Resume repeats
the same coverage and identity checks in addition to validating the recorded
target files.
Resume checks the recorded files, not whether the tree gained new files:
tests may create temporary inputs anywhere in their working directory.
New files are permitted without rediscovery or rebuilding; recorded prepared
inputs still fail validation if missing or changed.
Missing, incompatible, corrupt, completed, or pre-testing state is rejected
with an actionable error, never replaced with a fresh campaign. Workspace and
redirected-cache locks protect resume just as they protect a fresh run.
The snapshot retains Cargo-derived test environments, including build-script
values, in the private cache; arbitrary inherited process environment is not
copied. Their saved digest must match the current inherited environment before
any pending tests run. A changed or unrecorded inherited environment refuses
resume with instructions to restore it or start a new campaign. The digest is
persisted even when the compiler identity is unavailable and incremental reuse
is disabled. When no mutants remain pending, ledger-publication recovery launches
no tests and requires neither the prepared execution artifacts nor host execution
capabilities or a matching inherited environment. It still validates the frozen
campaign evidence and captured report-source provenance; current checkout bytes
never substitute for the source generation that produced the verdicts.

After interruption, ordinary `hints` merging and `suppress` prefer the active campaign's partial
ledger over any older completed record. Pending entries are not treated as
verdicts; only recorded evidence is actionable. These commands retain their
existing source-generation and transactional-edit safeguards. `unsuppress`
continues to inspect current source policy independently. Final reports are
published only after the sweep completes; a partial checkpoint is not a
completed mutation score. Sweep timing and launch diagnostics on a resumed
run combine the durable active-time prefix with the current testing segment;
package spans exclude downtime. Verdict elapsed times are retained for all
completed mutants.

Sweep diagnostics additionally expose optional `phases.sweep.accounting` in
diagnostic schema 7. Before assignment, the campaign freezes the post-build,
post-baseline Pending/nonzero-ordinal population and its initial exact hints.
`initialPopulation` and `initialExactHints` describe that same population, not
the number of hint-file entries or assigned workers. `initialKillerConfirmed`
counts distinct mutants for which the initially recorded test produces an
accepted failure, regardless of the execution tier or which failure later
wins canonical verdict precedence. The private checkpoint retains the original
hint identities; diagnostic reports expose counts, not that private map.

Separate `exact`, `inferred`, `fallback`, and `confirmation` buckets
contain `launchAttempts`, `executionMs`, `hits`, `misses`, and `inconclusive`.
Attempts count runner invocations, not physical child creations; a refusal
before spawning is inconclusive. Confirmation work is disjoint from the other
buckets, and reusable executions add no attempts. `duplicateLaunchesAvoided`
records deduplication. Summed execution milliseconds include concurrent worker
effort and are not campaign wall-clock time.

The private campaign base also contains `gamma-sweep-live.json`, atomically
refreshed with `schemaVersion: 1`, `sweepWallMs`, and `accounting`. These metrics
affect only generated files and logs, never terminal display or dashboard
layout. Cumulative checksummed accounting-only journal snapshots replace
earlier counters during replay rather than being added twice. Confirmation
checkpoints carry only the newly confirmed identity; other checkpoints do not
copy the growing identity set. Replay unions this evidence with the prepared
snapshot and any legacy full-set entries, preserving deduplication across
resume. Final summaries retain the complete set. Each journal entry is
serialized once, checksummed in the existing format, and durably synced;
identity storage grows with confirmations rather than with confirmations
multiplied by checkpoint count. Existing journals are not rewritten. Legacy
coverage that cannot be reconstructed remains unknown, `complete` marks incomplete
accounting, and historical counters remain intact. Interrupted attempts can
lack finalized durations or results. Live-refresh failures increment
`liveRefreshFailures` and persist their full error chain in journal diagnostics;
journal publication failures propagate instead of silently losing accounting.

Reports use a retained source snapshot in a fresh sidecar under cargo-gamma's
private cache, outside the synchronized campaign workspace. The snapshot is
populated from the original text discovery read, including a leading UTF-8
byte-order mark when present. Generation digests and mutation spans use the
normalized text discovery parsed. The snapshot is validated against those
digests before publication and used even when the original checkout changes or
deletes files. Report identities remain rooted at the original workspace and
use original workspace-relative paths;
cache paths never enter JSON, HTML, SARIF, annotations, or diagnostics. Runs
that never build retain the discovered source in the plan and publish from it.

The completed console footer is a single ordered block: `Summary:`, `Stats  :`
for an executed campaign, an actionable `Note   :` for idle directives
followed by indented entries, conditional suppression and hints-promotion
notes, and `Wrote  :` artifact notices. The hints reminder depends on an
addition, correction, or removal in exact killer or compiler-ordering
knowledge learned by this campaign, not on whether `gamma-hints.yaml` already
exists or on generalized counter churn.

After baseline measurement, `--dashboard` replaces the ordinary single-line
progress bar with a multiline in-place view of outcome counts, selection-tier
hit rates, and test-process launch costs. It begins in `PLANNING` before
reachability, hints, and queue preparation, then transitions to
`TESTING` at the sweep-planned event. It is enabled only when the resolved
progress policy permits terminal output, redraws at most once per second, and
selects small, medium, or large rendering from the current terminal width.
The width is sampled again before every eligible repaint, so resizing the
window changes layout without restarting the campaign. Refreshes erase and
replace the display in one synchronized terminal update rather than exposing
an empty intermediate frame. While workers produce no events, the sweep
coordinator emits a one-second heartbeat that flushes rate-limited state and
refreshes wall-clock-derived metrics. The dashboard records the visible width
of each row it draws. A repaint moves upward by the resulting physical row
count and erases to the end of the screen before writing the replacement; it
does not depend on the terminal's global saved-cursor slot, which other
programs may overwrite or some terminals may not implement. Recomputing the
physical row count at the current terminal width removes obsolete rows after
terminal reflow. Survivor,
timeout, out-of-memory, and flaky verdicts are still written as individual
lines above the display. Clearing, exceptional output, finalization, and
failure abandonment all restore the cursor before ordinary diagnostics or the
final summary are written.

All three layouts use Unicode separators and box drawing. The same resolved
color policy used by ordinary console reporting is carried into the dashboard:
section hierarchy and outcome semantics are colored under `--color=always` (or
automatic terminal color) and emit no style escapes under `--color=never`.

During testing the dashboard reuses the ordinary progress renderer as its
header, preserving its progress bar and verdict totals. The
large layout puts equal-height Mutants and Test Execution panels side by side
and centers Hints beneath them. Panel widths are derived from their longest
rendered row with one space of inner padding, so short panels do not retain a
fixed right margin and long metrics cannot cross the border. Label and value
columns use the same three-space gutter in every panel. Mutants uses one cell per mutant through 100
displayed outcomes and apportions larger populations over a 10-by-10 waffle,
so each cell then represents approximately one percent. Exact legend counts
remain authoritative for classifications too small to receive a cell.

Hints deliberately includes only explicit persisted hints and inferred
generalized hints, each with an attempt count and hit rate. Test Execution
reports test-binary count, current worker occupancy, five-minute mutant
throughput, whole versus filtered process launches, mean and maximum launch
runtime, launches per mutant completed during this sweep, the largest
test-binary baseline memory peak when the platform measured one, and the
baseline-runtime estimate avoided by successful explicit or inferred hints.

### Redirected cache security

On Unix, cargo-gamma creates a previously absent redirected cache with
permissions limited to the invoking user, independently of the process umask.
Workspace preparation uses the same private creation policy for scratch and
campaign directories before claiming the cache.
It does not change permissions on a pre-existing directory: the directory and
its physical ancestry must already be owned by the invoking user or root and
must not permit another user to replace entries. Sticky shared ancestors such
as `/tmp` are accepted, but the cache directory itself must not be writable by
group or other.
On Linux, a user namespace can hide the owner of `/`. Gamma accepts `/` as
an ancestor if `/proc/self/uid_map` shows that the reported owner has no
mapping. The permission rules still apply. No other directory gets this exception.

## Local performance baselines

`just anvil-bench` compiles the benchmarks. Run Divan locally to compare
revisions because shared CI workers vary in processor and file system load.
The following commands reproduce the benchmark profile on Linux:

```sh
export CARGO_PROFILE_BENCH_LTO=false CARGO_PROFILE_BENCH_CODEGEN_UNITS=16
cargo bench --locked -p cargo-gamma-lib --features internals --bench gamma_pipeline -- --sample-count 31 --sample-size 1
cargo bench --locked -p cargo-gamma-engine --bench analysis -- --sample-count 15 --sample-size 1
```

Save the output for the base revision. Repeat on the same host, CPU, toolchain,
and profile for the proposed change. Compare each median and allocation count
with its saved value. If either increases by more than 15%, repeat both runs
in reverse order. Investigate a repeatable increase before merging.
Compare the fastest and slowest samples to spot noisy measurements.

The table shows one local comparison on Linux x86-64 with Rust 1.99.1
and an AMD EPYC 7763. Each cell gives median milliseconds and allocations
per operation. Both runs used the same CPU. Fixture setup is outside the timer.

| Operation | Before | After |
| --- | ---: | ---: |
| Clean 1024 hints across 64 files and two error policies | 98.49 / 335186 | 62.55 / 224517 |
| Resolve compiler ownership for 20 targets | 10.90 / 10658 | 5.245 / 5401 |
| Match script exclusions beside 4000 unrelated files | 4.176 / 8421 | 0.03248 / 22 |
| Instrument two active mutations across a 100-file plan | 1.261 / 4079 | 0.9679 / 4079 |
| Change withdrawals in the same plan | 3.298 / 6548 | 2.700 / 6548 |
| Merge 5120 mutations from 16 weighted shards | 38.81 / 37882 | 33.74 / 37850 |

Cleanup collects fallback function replacements only in files with value
attributes. It looks up each hint by reference. Ownership analysis skips
18 entry-only targets and reads the shared 51-file graph once instead of twice.
Script exclusions with a literal directory prefix skip unrelated trees.
The search skips Cargo's output directory but includes other directories named `target`.
Gamma matches a symbolic link by its `.rs` name if it points to a regular file.
The search does not follow directory links.
Patterns that match by filename alone still need the full search.

Instrumentation and merge serve as controls, not claimed speedups.
Their timing differences illustrate the effect of host load.
The [engine measurements](../../cargo-gamma-engine/docs/DESIGN.md#analysis-cost-benchmarks)
cover collection and guard rendering separately. These measurements exclude
Cargo builds and test execution. They do not predict total campaign time.
