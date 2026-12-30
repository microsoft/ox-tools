# Configuration reference

## Contents

* [Where the file lives](#where-the-file-lives)
* [Hints files](#hints-files)
* [How settings combine](#how-settings-combine)
* [Unknown keys are an error](#unknown-keys-are-an-error)
* [Selecting what to mutate](#selecting-what-to-mutate)
* [Cargo features](#cargo-features)
* [Building](#building)
* [Running tests](#running-tests)
* [Excluding individual test cases](#excluding-individual-test-cases)
* [Baseline](#baseline)
* [Memory](#memory)
* [Run control](#run-control)
* [Report population authority](#report-population-authority)
* [`[shard]`](#shard)
* [`artifact-dir`](#artifact-dir)

This reference describes every key that `cargo-gamma` reads from a configuration file.
The file is optional. Keep shared choices in version control so developers and
CI use the same mutators, exclusions, and score requirements.

Copy [`gamma.toml`](gamma.toml) for a documented file with defaults.
See [`CMDLINE.md`](CMDLINE.md) for the corresponding command-line flags.

## Where the file lives

Gamma reads `gamma.toml` from the directory under analysis.
A workspace run uses the workspace root. `--dir` selects another directory.
The conventional file can be absent without error.

`--config <PATH>` reads a specific file instead. That file must exist.
`--no-config` ignores configuration files, so scripts do not depend on committed
project choices.

Gamma ignores `.cargo/mutants.toml` without a diagnostic.
Its keys overlap only partly with Gamma's keys, and similar names can have
different meanings. Configure Gamma separately in `gamma.toml`.

## Hints files

`gamma-hints.yaml` can sit beside the configuration file.
It contains generated scheduling knowledge, not user-editable configuration.
`cargo gamma hints` promotes knowledge from campaign records into this file.
Promotion merges exact killing tests, inferred item/file candidates, reaching-test
sets, and compiler-unviability ordering.
Gamma preserves knowledge outside the selected package, file, diff, feature, or
mutator scope.

Use `--replace` only to rebuild the hints artifact from the selected population.
Candidate tests run again before they affect a verdict.
A fresh checkout can therefore use earlier scheduling knowledge without inheriting
a score.

Set `hints-files` to read several files in order:

```toml
hints-files = ["ci-hints.yaml", "local-hints.yaml"]
hints-output = "local-hints.yaml"
```

Later files replace matching exact and generalized hints from earlier files.
Exact hints match by workspace-relative file and mutant ID.
Unsupported generalized data does not cancel an exact override.
Relative paths start at the workspace root.
Repeated `--hints-file PATH` flags replace the configured input list.
Without an input list, Gamma reads `gamma-hints.yaml`.
Missing or unsupported inputs do not stop a run.
Local campaign records still take precedence over these inputs.

The output destination is separate from the input list.
`run --update-hints`, `hints`, and `hints --cleanup` use `hints-output` from the selected configuration.
To override it, pass `--hints-output PATH` to `run` or `--output PATH` to `hints`.
Without either setting, Gamma uses `gamma-hints.yaml` at the workspace root.
For `hints` and `hints --cleanup`, Gamma reads `gamma.toml` in the directory selected by `--dir`, or the current directory.
In `gamma.toml`, use a relative `hints-output` path without `..`.
The configured and default destinations must stay inside the workspace, even through symbolic links.
To share an output outside the workspace, pass `--hints-output` or `hints --output` on the command line.
`run --resume-testing --update-hints` uses the current output destination without reloading hints inputs.
Reading a hints file never selects it for writing.

Explicit and automatic publication use one lock per physical output directory.
This covers different spellings of a new filename on case-insensitive file systems.
If another workspace publishes any file in that directory, the second publisher stops without waiting.
Gamma reserves `.cargo-gamma-hints/` beside the physical output for the lock and its owner marker.
Gamma creates a `.gitignore` there with `*` so Git ignores the lock files but not the hints file.
If that `.gitignore` already exists, Gamma leaves it unchanged. Keep `*` in it to ignore all lock files.
The marker stays valid when you move or rename the output directory.
Cache-home settings and `--cache-dir` do not change this location.

`cargo gamma hints --cleanup` removes stale entries without requiring a campaign record.
It ignores `--cache-dir`. It cannot read incompatible files or run with `--replace`.
If the file is missing, cleanup reports the path and creates no hints file.
Add `--dry-run` to preview removals and test-set compaction.
Previews leave the hints file unchanged but need a writable workspace cache for the lock.
Cleanup examines current source files, not the last filtered run.
It scans all mutators with the configured error replacements.
Cleanup combines the error replacements in `gamma.toml` from the workspace root, each member, and the directory selected by `--dir`.
This keeps replacements that other members still use in a shared hints file.
Source paths and relative output paths still resolve from the workspace root.
It removes obsolete identities and entries for deleted files.
If Gamma cannot determine which hints are stale, it keeps all hints for the affected files.
Cleanup and its preview report how many distinct files this affects.
If a file replaces a directory, cleanup treats the sources below it as deleted.
Cleanup refuses to read a source that resolves outside the workspace or is not a regular file.
It preserves entries in unparseable files and files with conditional compilation
other than `#[cfg(test)]`, because their identities can depend on another build configuration.
Cleanup also removes obsolete generalized entries and unused reaching-test sets.
It retains files with nonstandard type annotations, inferred constructor types, trait bounds, or imports
and declarations that can shadow standard names. Package-wide
declarations can change their eligible mutants, so a file-local scan cannot prove
those hints stale. Primitive and explicitly qualified standard-library types
remain cleanable when the file has no such uncertainty.
Constructor uncertainty includes nonstandard qualified value paths and calls.
Local unit-struct declarations also retain entries because another file can
implement `Default` for a bare constructor.
Cleanup retains entries when a bare value names an imported constructor, even under a different name.
Cleanup also retains `self` imports because they can bind a standard-looking prefix.
Cleanup also collects fallback return mutations with stated-value hints disabled.
It retains identities for identical edits from different mutators, so narrower
campaign selections do not lose live hints.
Unused test-set compaction is published even when no logical hint record changes.
Unsupported artifacts remain untouched.

Format version 4 groups mutants by workspace-relative source file.
Each group stores repeated killing-test identities once, and mutant entries refer
to them by index.
The `context` contains only the full `repo_sha` at generation time and the UTC
`generated_on` date.
These fields describe the artifact's origin, not the origin of every retained entry.
They do not control hint eligibility. Promotion with no changes preserves the date
and bytes.

The generalized section has its own schema version, currently 3.
It separates initial observations from transfer hits and misses.
A transfer tests a candidate against another mutant.
The section shares repeated test and binary identities and records target kinds.
Gamma migrates versions 1 and 2 when reading them.
Other generalized schema versions are unsupported.

Migration retains version 1 seed counts with a minimum of one.
It resets hit, miss, measured-time, and sample counters.
Migration preserves version 2 observations.

Runs read the default artifact automatically unless an input list replaces it.
Gamma ignores malformed artifacts, unsupported versions, and artifacts from other
producers.
For an unsupported generalized section, Gamma reads the supported envelope and
exact hints but does not decode that section.
Automatic scheduling can still use the exact hints.
Ordinary promotion leaves the artifact untouched because it cannot preserve the
unsupported section when rewriting it. See
[checking in the hints file](../README.md#checking-in-the-hints-file).

Explicit promotion is stricter than automatic reading.
Ordinary promotion refuses malformed, foreign, or unsupported existing generations.
`--replace` permits discarding unsupported knowledge but retains publication safeguards.
Gamma compares the exact YAML bytes it read and leaves concurrent updates untouched.
It writes atomically and makes sure that the published artifact matches.
It never implicitly overwrites an unreadable or over-limit file, even with `--replace`.

## How settings combine

Gamma reads three sources in this order. Later sources take precedence:

1. The built-in default.
2. The configuration file.
3. The command line.

The key type determines how command-line values take precedence:

| Key type | Behavior | Example |
| --- | --- | --- |
| Scalar: number, string, boolean | The flag replaces the file's value. | `jobs = 4` with `--jobs 8` runs 8 jobs. |
| List: `files`, `cargo-args`, `packages`, … | The flag adds to the file's value. | `exclude-files = ["a/**"]` plus `--exclude-file 'b/**'` excludes both. |
| `mutators` | The flag replaces the file's list. | A selector list is one selection decision. |
| `hints-files`, `[shard].weights` | Flags replace the complete configured list. | Input order and shard capacities form one decision. |

Command-line flags cannot subtract entries from an additive configured list.
To ignore the file, use `--no-config`.
Gamma provides no per-key override for additive lists.

## Unknown keys are an error

Every table uses `deny_unknown_fields`, so a misspelled key stops the run.
This prevents a typo from silently leaving a default value active.
Gamma also enforces numeric ranges when reading the file.
Configuration keys and command-line flags use the same bounds and report invalid
values the same way.

## Selecting what to mutate

```toml
# Which mutators to apply. A selector is a mutator name, a family, an `@preset`, or `all`;
# `!` subtracts, and selectors apply left to right.
mutators = [
    "@default",
    "!literal",
]

# Globs limiting which files are mutated. Empty means every file in the selected packages.
files = ["src/**/*.rs"]

# Globs excluding files, applied after `files`.
exclude-files = ["src/generated/**", "**/build.rs"]

# Packages to mutate. Empty follows Cargo: the owning package below a package root, or the
# workspace's default members at the workspace root.
packages = ["my-core", "my-api"]

# Additional error values for the `fn_value.err_with` mutator.
errors = ["MyError::Timeout"]

# Debug output is diagnostic text without a stable formatting contract.
exclude-trait-impls = ["Debug", "Display"]
```

To exclude standalone Rust scripts from `--in-diff`, add a pattern such as
`"crates/*/scripts/*.rs"` to `exclude-files`. The diff must identify an existing
workspace-relative file without relying on a guessed prefix.

`mutators` is a list in TOML and a comma-separated string on the command line.
Gamma joins list entries with commas and uses the same parser for both forms.
The list lets each entry carry a comment that explains its purpose.
See [MUTATORS.md](MUTATORS.md) for the catalog.
`@pedantic` contains valid but commonly low-yield mutations that are not enabled by default. Select
it alone for a focused run, or add it to the normal selection with
`mutators = ["@default", "@pedantic"]`.

A non-default selector can include locations that ordinary runs skip for unclear
types and frequent compilation failures.
This currently applies to
uncertain `literal.int_decrement`, `expr.increment`, and `expr.decrement` locations. Naming the
mutator, its family, another preset that contains it, or `all` includes those locations. The same
rule applies to `iter.remove_filter` when the source does not establish that the receiver is an
iterator. See
[MUTATORS.md](MUTATORS.md#choosing-what-to-run) for the exact behavior.

Each `exclude-trait-impls` entry is an unqualified Rust identifier compared with the final written
segment of an implementation's trait path.
Qualification does not matter: `impl Debug`, `impl fmt::Debug`, and `impl core::fmt::Debug` all
have the final identifier `Debug`. An alias keeps its written identifier, so `impl Diagnostic` is
matched by the `Diagnostic` entry.

Gamma matches written names, not resolved Rust declarations.
It cannot distinguish imported traits with the same final name or resolve an
alias to its declaration through rustc.
Every configured name must match an implementation in the discovered source.
An unmatched entry is a usage error.
These rules express project-wide policy.

For one equivalent mutant, use a `#[gamma::skip(...)]` directive beside the source.
Reviewers can then read its reason with the code.

## Cargo features

```toml
features = ["postgres", "tracing"]
all-features = false
no-default-features = false
```

Discovery forwards these values to Cargo and resolves workspace features before
evaluating `cfg` conditions.
Inactive optional dependencies contribute neither their declared features nor defaults.
Weak `dependency?/feature` forwarding requires an active dependency.
If Gamma cannot establish dependency activation, the feature condition remains
unknown.
This includes target-dependent edges and contributions from unselected members.

Unknown conditions retain both positive and negated branches, including nested
`cfg` expressions. Gamma does not treat uncertainty as definite activation.

## Building

```toml
# Optional override. Omit this entry to use Gamma's optimized default.
profile = "test"

# Extra arguments for every cargo invocation. These reach cargo, not the test binaries.
cargo-args = ["--offline", "--locked"]

# Seconds one compiler invocation may take before the run is abandoned. Default: unlimited.
build-timeout = 1800.0

# The multiple of the first compiler round's duration a later round is allowed.
build-timeout-multiplier = 3.0
```

`cargo-args` does not support Cargo's `--config` option.
Put those values in a Cargo configuration file that Gamma can inspect.
Discovery and cache records then describe the build that Cargo runs.
When `test-lib = true`, do not add target selectors to `cargo-args`.
Gamma rejects `--tests`, `--test`, `--bins`, and `--all-targets` because they
change the library-only test selection.

A mutant schema combines guarded replacements in one source tree.
Gamma compiles the instrumented packages and withdraws compiler-rejected mutants.
It repeats until the schema passes, then generates test binaries.
A compiler invocation that never finishes blocks the whole campaign.
Compiler work therefore has its own timeout.

`build-timeout-multiplier` covers later compilation rounds.
They use the same prepared tree with fewer admitted mutants.
A round that takes far longer than the first indicates a problem rather than
a consistently slow machine.

Discovery helpers are trusted setup commands without campaign execution limits.
They include ordinary and offline `cargo metadata`, `rustc --print cfg`, and
compiler host/version probes.
They receive no `build-timeout`, campaign process-tree ownership, memory limits,
or cooperative cancellation.

A blocked helper can delay discovery indefinitely.
Stopping Gamma does not guarantee termination of that helper or its descendants.
If you require a whole-command deadline or descendant cleanup, supervise these
tools externally.
`build-timeout` bounds compiler/schema-build invocations, not discovery or the whole command.

Without an explicit profile, Gamma supplies `gamma-default` through invocation-local
Cargo configuration. It inherits `dev` and sets `opt-level = 2`,
`debug-assertions = true`, and `overflow-checks = true`.
All other profile settings retain their inherited values.
Gamma does not edit your manifest.
If Cargo already defines `gamma-default`, select a profile explicitly.
This also applies to matching `CARGO_PROFILE_GAMMA_DEFAULT_*` environment variables.
Gamma never replaces an existing profile silently.

The optimized default can reduce total time when CPU-heavy tests dominate a run.
The slower build happens once, while the faster suite runs for each mutant.
This helps less with narrow, build-heavy runs or I/O-bound suites.
Use `cargo gamma run --profile test` or `profile = "test"` for ordinary test builds.
Explicit profiles and passthrough Cargo profile selections retain their configuration.

Changing profiles invalidates compiler-unviability reuse and can change verdicts
through different code generation.
Scores from different profiles are not directly comparable.
Choose the profile before a long campaign.
Keep it fixed across runs and shards that you plan to merge.

## Running tests

```toml
# How many mutants to test at once. Default: one more than the available parallelism (cores + 1).
jobs = 8

# The multiple of each test binary's baseline duration a mutant is allowed.
test-timeout-multiplier = 1.5

# A lower bound on the test binary timeout, however fast the baseline was.
minimum-test-timeout = 20.0

# Extra arguments for every test binary. These reach the harness, not cargo.
cargo-test-args = ["--test-threads=1"]

# Which packages' tests may decide a verdict. Empty means each mutant's own package.
test-packages = ["my-integration-tests"]

# Let every workspace package's tests judge mutants they can reach.
# Default: false.
test-workspace = false

# Compile and run only library unit-test harnesses when deciding verdicts.
# Default: false.
test-lib = false

# Explicitly suppress case-level selection and run each reachable test binary whole.
whole-test-binaries = false

# Test target name globs that may or may not decide a verdict.
include-tests = ["unit_*"]
exclude-tests = ["*_slow", "e2e_*"]

# Run tests with nextest for per-test process isolation. Default: false.
nextest = false

# Capacities for shared resources declared beside tests. A declared resource omitted here has a
# conservative capacity of one.
[resources]
cargo-subprocess = 2
powershell = 1
```

A test declares only the stable resource identity:

```rust
#[gamma::resource("cargo-subprocess")]
#[test]
fn resolves_metadata() {
    // ...
}
```

A test-function annotation applies to that case.
An inline-module annotation applies to every execution of the containing test
target.
An integration target can use an empty inline module to declare a binary-wide
resource.
Command-line `--resource-concurrency NAME=N` values override this table.

Before admission, Gamma reserves all resources for the selected tests together.
Tests cannot deadlock by acquiring multiple resources in different orders.
Gamma ignores capacities for resources outside the selected packages.
Workspace-wide configuration can therefore apply to package-scoped campaigns.
Each resource name can appear only once on the command line.
Gamma rejects duplicate capacities instead of resolving them by argument order.

A derived timeout budget adapts to the host and each test binary.
`minimum-test-timeout` gives fast binaries room for scheduling delays.
Without that floor, host load can exceed a budget derived from a millisecond
baseline even without a mutant fault.

`cargo-test-args` corresponds to trailing `-- …` arguments on the command line.
TOML cannot express that command-line separator.
Gamma concatenates both sets of arguments instead of replacing either set.

If tests require a separate process for each case, set `nextest = true` or pass
`--nextest`.
Examples include tests that change environment variables, install process-wide
handlers, or share a global singleton.
Those tests can fail under a threaded harness, and a failing baseline stops the
run.
Nextest uses binaries that Gamma already built.
It starts another process, not another Cargo build, for mutant execution.

Gamma tries exact hints and inferred tests first.
Mutants that remain unresolved fall back to complete reachable test binaries.
Ordinary mutant launches record whether execution reaches the active guard.
Complete, sealed, passing whole-binary observations can establish non-reach for
another replacement at the same stable source site.
Sealing supplies a trusted end marker.
This reuse requires deterministic reachability and the applicable
[resource-policy conditions](DESIGN.md#selection-and-reach).

Missing or incomplete observations never prove absence.

The passing baseline also records which supported functions each binary enters.
Normal selection can omit that binary for all mutants in an unvisited function.
This assumes repeatable test paths and applies with resource protections enabled.
Skipped binaries have no per-mutant resource measurement.
Missing coverage retains execution.

`whole-test-binaries = true` (or `--whole-test-binaries`) explicitly forbids case-level selection
and deterministic reach narrowing, including function-based exclusions.
Target and package filters remain intact.

### Excluding individual test cases

`exclude-tests` excludes entire test targets (usually test binaries), not individual cases within
them. To exclude cases by harness name, pass a `--skip` filter:

```toml
cargo-test-args = ["--skip", "compiler_contracts"]
```

The equivalent command-line spelling is:

```bash
cargo gamma run -- --skip compiler_contracts
```

These filters apply to every test binary and use substring matching by default.
Add `--exact` to match fully qualified test names instead. `#[gamma::skip]`
suppresses mutations in code. It does not exclude test cases from execution.
It also does not change ordinary `cargo test` execution, unlike Rust's built-in `#[ignore]`.

## Baseline

```toml
# Skip the baseline run entirely.
no-baseline = false
```

Skipping the baseline reduces time but weakens failure attribution.
Without it, Gamma cannot distinguish a mutant-caused failure from an already-failing
suite.
It also lacks measurements for derived timeouts and memory ceilings.
If `no-baseline = true` and `memory = "enforce"`, set `memory-limit` explicitly.

After baseline, ordinary failing mutant executions are accepted as kills without an additional
unmutated run. A passing baseline cannot rule out intermittent failures later: such failures can
count as kills. `--no-confirm` and `no-confirm` are unsupported.
Omit them from commands and configuration.

## Memory

```toml
# "off", "measure", or "enforce".
memory = "enforce"

# A ceiling derived from each test binary's baseline peak.
memory-multiplier = 2.0
memory-headroom = "128MiB"

# Or an explicit ceiling, instead of a derived one.
memory-limit = "2GiB"
baseline-memory-limit = "4GiB"
```

| Value | Measures | Enforces |
| --- | --- | --- |
| `off` | no | no |
| `measure` | yes | no |
| `enforce` | yes | yes |

The command-line size flags select their documented modes even when the file names another one:
`--memory-limit` implies `enforce`, and `--baseline-memory-limit` implies `measure`. An explicit
command-line `--memory` remains more specific than either implication.

The default is `enforce`.
A mutation can turn bounded allocation into unbounded allocation.
Memory enforcement protects the host before a timeout eventually stops the process.

If the host cannot provide memory accounting, default `enforce` falls back to
`off` with a diagnostic.
An explicit request for unavailable enforcement fails instead.
Gamma does not silently remove requested protection.

Use `measure` to learn the suite's memory needs before choosing a ceiling.
It adds one accounting boundary per invocation and reports measured peaks.

## Run control

```toml
# Caching and incremental mode: "no" or "build". Default: "build".
incremental = "build"

# Fail the run if the assertion-killed mutation score is below this percentage.
min-score = 70.0

# Fail independently if more than this many flaky nextest enumeration-control outcomes remain.
max-flaky = 0
```

| Mode | Reuses context-gated build evidence | Reuses killer hints | Reuses test verdicts |
| --- | --- | --- | --- |
| `no` | no | no | no |
| `build` | yes, under matching compilation inputs and context | yes, after checking the hinted test | no |

`incremental` defaults to `build`.
Build reuse requires matching cryptographic input digests and compilation context.
Gamma can try a previous killing test first, but establishes every score-bearing
outcome again.
Unchanged inputs do not prove that a test result is deterministic.

`incremental = "no"` or `--incremental no` disables that reuse, not all historical policy.
The authoritative `compiler-exclusions.json` inventory in the effective campaign cache applies
independently, by stable mutant ID, including with incremental mode `no`.
It does not require matching input or context digests.

To reconsider an excluded identity, remove its entry from that inventory. Removing the entire
inventory can import earlier compiler failures again from retained campaign records,
so it is not itself a cold-run guarantee.
Checked-in compiler hints only affect build ordering.
They do not initialize exclusions or withdraw fresh candidates.

Set `min-score` below the current score, then raise it as tests improve.
A gate above the current score fails immediately.

Only mutants rejected by a failing test assertion enter the score's numerator. Survivors,
uncovered mutants, timeouts, and out-of-memory mutants remain in its denominator, so
`min-score = 100.0` fails closed on any of those outcomes.
If any selected mutant remains pending, either gate fails as incomplete rather than evaluating a
score or flaky count over only the completed subset.

`max-flaky` is independent of the score because flaky outcomes are inconclusive and excluded from
its denominator. Ordinary test failures are no longer rerun without the mutant, so this gate does
not detect intermittent assertion failures after baseline. Only nextest enumeration control runs
can produce new flaky verdicts. Historical flaky verdicts remain readable and can be gated on merge.

## Report population authority

JSON and embedded HTML reports use the `mutation-testing-elements` schema, with Gamma metadata
in its free-format `config` object. `config.populationComplete` is an explicit boolean:

* `true` means each successfully analyzed file entry lists its complete population under the
  selected mutation configuration. A newer complete report can retire older IDs absent from that
  file, including its last ID when the new entry has an empty `mutants` array.
* `false` means observations only. Exact-ID runs, survivor-only runs, mutator-selected or diff-filtered
  listings/runs, shards, and merged reports cannot withdraw IDs merely because they omit them.
  Any explicit mutator selector, including `all` or `@all`, conservatively makes a report partial.
  This includes selectors supplied by configuration. Whole-file and package selection alone do not
  remove authority for the successfully analyzed files that remain included.
* Reports written before this field existed remain readable, but absence defaults to `false`.
  Their positive verdicts remain usable.
  Their omissions are not population evidence.

Shard and merged metadata always preclude withdrawal even if `populationComplete` is `true`.
Files that failed analysis or were never analyzed supply no empty-population claim.
When nonzero, `config.notBuilt` counts retained distinct not-built outcomes.
Duplicate reports or staged merges do not add input counters together.

## `[shard]`

```toml
[shard]
count = 8
index = 0
```

Sharding splits the population across parallel CI jobs.
Combine the resulting reports with `cargo gamma merge`.
An index and either a count or a weights list are required.
A count without an index does not describe a shard.

Usually these come from the command line, since the index differs per job while the file is shared.
Setting `count` here and passing `--shard-index` per job is a reasonable split.

For machines with different capacities, set positive integer weights:

```toml
[shard]
weights = [3, 1]
```

Pass `--shard-index` separately on each machine.
The first machine receives about three quarters of the mutants.
The second receives about one quarter.
`--shard-weights 3,1` replaces the configured weights.
If neither `--shard-count` nor `[shard].count` sets the count, Gamma uses the list length.
An explicit count must match that length.
The sum must fit in an unsigned 32-bit integer.
Without weights, assignments remain unchanged.

Weights define contiguous ranges of virtual slots.
Gamma applies its existing jump hash to the total slot count.
Reports record the exact weights, even when all weights are one.
Only the all-one list matches the count-only split for merge.
Proportional changes such as `[3, 1]` to `[6, 2]` can change assignments.
Changing weights can move mutants between physical shards, even when the total stays fixed.
If you change the count or effective weights, use separate reporting windows for `merge --json-report`.
Gamma rejects mixed counts even without weights.

## `artifact-dir`

```toml
artifact-dir = "target/cargo-gamma"
```

Moves all five user-facing artifacts as one set. The directory is created when necessary. Omitting
the key writes `gamma-report.json`, `gamma-report.html`, `gamma-report.sarif`,
`gamma-perf-advice.md`, and `gamma-diagnostics.json` under the original workspace's
`target/cargo-gamma`.
