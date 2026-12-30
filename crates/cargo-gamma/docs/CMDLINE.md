# Command-line reference

## Contents

* [Invoking the tool](#invoking-the-tool)
* [The subcommands](#the-subcommands)
* [Exact-first adaptive scheduling](#exact-first-adaptive-scheduling)
* [Resuming interrupted testing](#resuming-interrupted-testing)
* [The option categories](#the-option-categories)
* [Where settings come from](#where-settings-come-from)
* [Passing arguments through](#passing-arguments-through)
* [Compiler exclusions](#compiler-exclusions)
* [Understanding uncovered mutants](#understanding-uncovered-mutants)
* [Test environment](#test-environment)
* [Exit status](#exit-status)
* [Diff scope and limitations](#diff-scope-and-limitations)
* [Baseline and kill attribution](#baseline-and-kill-attribution)
* [Editing source safely](#editing-source-safely)
* [Merging historical results](#merging-historical-results)
* [Full option reference](#full-option-reference)
  * [Accepted by every subcommand](#accepted-by-every-subcommand)
  * [`gamma run`](#gamma-run)
  * [`gamma list`](#gamma-list)
    * [`gamma list mutants`](#gamma-list-mutants)
    * [`gamma list files`](#gamma-list-files)
    * [`gamma list mutators`](#gamma-list-mutators)
    * [`gamma list presets`](#gamma-list-presets)
  * [`gamma explain`](#gamma-explain)
  * [`gamma suppress`](#gamma-suppress)
  * [`gamma unsuppress`](#gamma-unsuppress)
  * [`gamma merge`](#gamma-merge)
  * [`gamma hints`](#gamma-hints)
  * [`gamma clean`](#gamma-clean)
  * [`gamma completions`](#gamma-completions)

This reference describes every subcommand and option that `cargo-gamma` accepts.

## Invoking the tool

`cargo-gamma` is a cargo subcommand, so it is spelled with a space:

```bash
cargo gamma run
```

With no subcommand, `run` is implied, so these are the same:

```bash
cargo gamma
cargo gamma run
```

This shorthand applies only when the first argument is not a subcommand.
`cargo gamma --workspace` runs mutation testing over the whole workspace.
`cargo gamma list` invokes the `list` subcommand instead.

## The subcommands

<!-- begin generated: commands -->

| Command | What it does |
| --- | --- |
| [`gamma run`](#gamma-run) | Run mutation testing |
| [`gamma list`](#gamma-list) | List what would be done, without doing it |
| [`gamma explain`](#gamma-explain) | Explain a mutator, a mutant, or a suppression |
| [`gamma suppress`](#gamma-suppress) | Write suppressions into the source for mutants that cannot usefully be tested |
| [`gamma unsuppress`](#gamma-unsuppress) | Remove skip directives that no longer suppress anything |
| [`gamma merge`](#gamma-merge) | Combine per-shard reports into one answer |
| [`gamma hints`](#gamma-hints) | Promote what a run learned about speed into a file the workspace can check in |
| [`gamma clean`](#gamma-clean) | Delete cargo-gamma's cached data for a workspace |
| [`gamma completions`](#gamma-completions) | Print a shell completion script |

<!-- end generated -->

`gamma list` defaults to `mutants`. Its explicit modes are:

| Mode | Purpose |
| --- | --- |
| `mutants` | List the current selected mutant population. |
| `files` | List source files in the selected population. |
| `mutators` | List registered mutators and their selection state. |
| `presets` | List named mutator presets. |

`--re` selects mutants for `run` and `list`.
`list files` shows files that contain a selected mutant.
`unsuppress` rejects `--re`.
A name filter cannot establish that a skip directive affects no mutants across
its full source file.

An unsharded report generated with `--re` contains only matching mutants. `merge` retains older
verdicts for other mutants in the same file.
To establish the complete current population, use an unfiltered run or
`list mutants --json-report`.
That complete population lets merge withdraw retired mutants.

`run --mutant <ID>` selects an exact current mutant; repeat the option for more IDs.
Suppressed mutants cannot be requested, even though `list mutants --json` includes
them with `"outcome": "Ignored"`. Invalid selections report suppressed IDs
separately from IDs absent under the current source and filters. Re-listing
advice applies only to absent IDs, not to suppressed ones.

## Exact-first adaptive scheduling

Every campaign uses exact-first adaptive scheduling:

```bash
cargo gamma run --diag
```

An exact hint names a previously observed killing test for one mutant.
Gamma tries exact hints across the population first.
Each worker then takes
one unresolved mutant through the remaining stages before claiming another:

1. Run exact hinted killing tests.
2. Run at most six eligible distinct inferred cases individually in ranked order,
   under either libtest or nextest, without grouping cases by binary.
3. Run all inferred full binaries, best-first.
4. Run remaining reachable full binaries, reusing full-binary results from phase 3.

Whole-binary inference and fallback share one ordering. Binaries with killing
evidence for the same function run first, followed by evidence from the same
source file. Remaining binaries from the mutant's package precede other packages.
Within each tier, Gamma divides kills by one plus observed whole-binary passes,
then by execution time. Larger values run first. It uses function timings, then
file timings, then the baseline. Shorter time and stable reachable order break ties.
Counts include exact hints and kills observed during the campaign, without
crediting the same mutant twice. Each whole-binary stage takes a fresh snapshot.
Execution order does not change final non-killing outcome precedence.

Full-binary discoveries immediately supply hints for queued mutants.
Assignment preserves package fairness and prioritizes fresh, effective killing
tests from the same function.
It spreads discovery across independent functions according to expected benefit
for related mutants per estimated cost.
Repeated misses against other mutants reduce a function's priority boost without
retiring its candidates.
Same-function mutants remain eligible when there is no independent work.

Every kill settles immediately, without waiting for earlier binaries.
Each mutant runs one selection at a time. Parallelism is across mutants, up to
the configured job count in every phase. Gamma imposes no additional CPU-count cap
or aggregate memory reservation.

Reduce `--jobs` if concurrent runs exhaust system
memory. Per-process memory limits and declared named-resource capacities remain
enforced. Nextest retains
process-per-test isolation and executes one test process at a time per mutant.
Resource retries, nextest enumeration controls, and configured nextest retries
are separate from phase-2 candidate limits.
Passing selected cases never establishes survival.

Baseline harness-thread settings, memory ceilings, named-resource limits, resource retries, and
nextest enumeration controls remain in force. Diagnostic accounting records execution-tier
costs. Snapshots from earlier scheduler policies require a new campaign rather
than resuming under a different verdict policy.

## Resuming interrupted testing

After CTRL+C during the mutant-testing phase, continue that same campaign with:

```bash
cargo gamma run --resume-testing
```

Gamma reuses the prepared workspace and test binaries unchanged.
It does not repeat discovery, copying, instrumentation, builds, or baseline measurement.
It retains completed verdicts and retries unfinished mutants.
Selection and test configuration remain fixed.
Live source changes, execution values in `gamma.toml`, new hints, and suppression
edits do not alter the resumed campaign.

Reporting options remain adjustable.
Gamma reads `min-score` and `max-flaky` from current configuration unless the
command line overrides them.
Resume does not assess unrelated execution values, but rejects unknown top-level
configuration keys.
Use `--dir` and, if necessary, `--cache-dir` to identify the existing campaign.

Prepared snapshot schema version 3 rejects older snapshots with different
reachability or kill-confirmation policies.
Their recorded no-coverage verdicts cannot be safely reused.
Start a fresh campaign instead.

Resume rejects campaigns that did not reach testing or already published their
completed ledger, the durable campaign record.
It also rejects incompatible or corrupt state.
If tests remain pending, prepared artifacts and the inherited environment must
remain unchanged.
The host must still support the campaign's execution requirements.

If testing finished but ledger publication was interrupted, resume publishes
the recorded result without rerunning mutants.
That recovery needs neither prepared files nor matching host execution capabilities
or inherited environment.
Gamma still assesses the saved snapshot, verdict checksums, campaign identity,
and captured source generation.
Reports use captured source, not the live checkout.
Resume never silently starts a new campaign.

Only campaigns started by a version supporting resume contain the required state.
Older diagnostic progress logs cannot be resumed.

Before a new campaign, Gamma makes sure that it can update the previous completed
ledger.
It refuses unsupported record formats before discovery or execution.
Move the named `last-gamma-run.json` to a separate archive path.
Then retry.
This preserves the earlier evidence.

If an older ledger blocked publication after testing, archive that ledger.
Then use `--resume-testing` to publish the new results without rerunning tests.
Do not remove the testing snapshot or journal.

`cargo gamma hints`, `cargo gamma suppress`, and `cargo gamma unsuppress` can
also be used after interruption. Hints and suppressions use the current partial
campaign's recorded evidence rather than an older completed campaign. Pending
mutants supply no verdict. `suppress` and `unsuppress` preview edits unless
`--apply` is passed, and their source-validation safeguards still apply.
`hints --replace` is the exception: whole-artifact replacement requires a valid
completed campaign ledger and never uses the interrupted checkpoint.

Sweep measurements are also available without changing the live display.
Completed diagnostics contain optional `phases.sweep.accounting`, and the private
campaign base contains `gamma-sweep-live.json` with current accounting and
`sweepWallMs`. Measurements distinguish initial exact-hint coverage, observed
confirmation of original killers, runner attempts and time by execution tier,
confirmation work, and duplicate attempts avoided.

Runner attempts are not a physical process count.
Summed concurrent execution time is not wall-clock time.
Resume retains cumulative measurements without counting replayed snapshots twice.
Unknown legacy coverage remains unknown.

## The option categories

The same option categories appear in `--help` and the reference below:

| Category | What it governs |
| --- | --- |
| Selecting what to mutate | Files, packages, lines, and mutators in the population. Gamma applies these before building. |
| Cargo features | Features used for both discovery and compilation. |
| Configuration | Configuration file selection, including whether Gamma reads a file. |
| Building | Profiles, Cargo arguments, compiler timeouts, and allowed withdrawal rounds. |
| Running tests | Mutant parallelism, test timeouts, admitted test targets, and runner selection. |
| Memory | Each test binary's memory ceiling and its derivation. |
| Scratch tree | Location and contents of the instrumented workspace copy. |
| Run control | Score gates, safe reuse of earlier knowledge, and early stopping. |
| Reporting | Output locations and console detail. |
| Global options | Color, accepted by every subcommand. Progress display options belong to run control. |

Two categories apply only to particular subcommands.
Suppressing applies to `suppress` and `unsuppress`.
Merging applies to `merge`.

## Where settings come from

A value can come from three sources. Later sources take precedence:

1. The built-in default.
2. The configuration file, `gamma.toml` by default. See [CONFIG.md](CONFIG.md) for every
   key, and [`gamma.toml`](gamma.toml) for a documented file to copy.
3. The command line.

Command-line values take precedence according to each key's merge rules.
`--no-config` ignores the file entirely.
Scripts can therefore run independently of committed project configuration.

Not every option has a configuration key, and not every key has an option.
[CONFIG.md](CONFIG.md) identifies keys with no flag.
Options such as `--dry-run` have no configuration key because they describe one
invocation rather than persistent policy.

## Native libtest fail-fast

`run --unstable-libtest-fail-fast` enables nightly libtest's native
`-Z unstable-options --fail-fast` only for direct mutant attempts. Build the
test binaries with a nightly toolchain that supports these options (for example,
invoke `cargo +nightly gamma run --unstable-libtest-fail-fast`); Gamma itself may
be stable-built. Selected binaries are checked before any mutant is scored,
even with `--no-baseline`. Custom and compiler-unproven harnesses are rejected.
Custom harnesses can be excluded with `--exclude-test`, or library harnesses
selected with `--test-lib`. Compiler wrappers (including `sccache`), response-file
arguments, unsupported crate-root attributes, or missing compiler captures can
leave ordinary tests unproven; rebuild without these blockers before retrying.
If Cargo keeps cached binaries fresh after removing a blocker, run `cargo gamma clean`
first. With `--cache-dir`, remove the retained build-artifact directory reported by
the refusal instead. The refusal reports both retained workspace and build-artifact paths.
Gamma does not inject these flags into baselines or unmutated controls; flags
forwarded through `--` or `--cargo-test-arg` still apply to those runs.
Nextest behavior is unchanged, and passing subprocess
tests cannot become kills merely by printing failure-shaped output. Process-tree
cleanup and configured memory enforcement still apply, including on macOS.
The option is off by default and is retained by `--resume-testing`.

## Passing arguments through

Three options forward arguments to something else, and they are not interchangeable:

| Option | Reaches | Use it for |
| --- | --- | --- |
| `--cargo-arg`, `-C` | Every Cargo invocation | Build arguments such as `--offline`, `--locked`, and `--target`. For Cargo `--config`, use a configuration file that Gamma can inspect instead. |
| `--cargo-test-arg` | Every test binary | Harness arguments, also expressible in configuration. |
| `--` (trailing) | Every test binary | The same harness arguments, entered at the shell. |

Gamma concatenates `--cargo-test-arg` values and trailing `--` arguments.
They mean the same thing to the harness, which runs the tests.
A configuration file cannot express a positional `--`.
The separator must also come last because everything after it goes to test binaries:

```bash
cargo gamma run --cargo-arg --offline -- --test-threads=1
```

## Compiler exclusions

Before generating mutation guards, campaigns filter exact mutant IDs in
`compiler-exclusions.json` under the campaign cache. These mutants count as
unviable without being applied or recompiled. The inventory accumulates
individually established compiler failures across campaigns, including interrupted
preparation, and is initialized from earlier completed/incomplete campaign records.
Checked-in compiler hints in `gamma-hints.yaml` only affect build ordering.
They do not initialize exclusions or withdraw fresh candidates.
Removals caused only by interactions between mutations do not enter the inventory.

This is an explicit exclusion policy, not an incremental-cache optimization:
`--incremental no`, feature changes, and toolchain changes do not disable it.
To retry a repaired mutant, remove its entry and use `--incremental no` to avoid
ordinary cached compiler outcomes. An existing inventory is authoritative.
Removing the entire file permits old evidence to be imported again.
`--dry-run` applies the policy without modifying the inventory.
Raw candidate listings do not apply this policy.

The Excluding display shows confirmed counts as they are discovered, including
historical exclusions, without check or proof counters. Compilation keeps the
initial pristine validation's package roots and target scope throughout. Isolation
does not repeatedly compile pristine source or widen the feature graph.

## Understanding uncovered mutants

`uncovered` means that no reachable runtime test remains for the site.
This includes an empty admitted reachable test set.
Gamma can also establish non-reach from sealed, passing whole-binary observations
of another replacement at the same stable site.
A sealed observation has a complete, trusted end marker.
Using non-reach requires deterministic execution and the applicable resource-policy
conditions.
See [Selection and reach](DESIGN.md#selection-and-reach) for those conditions.

An external coverage report can still mark that source line as covered.
`--whole-test-binaries` disables learned deterministic reach narrowing.
It does not create tests for a site with no admitted reachable test.

For example, code annotated `#[coverage(off)]` is removed from a coverage tool's denominator but
remains production code that gamma mutates. A project can therefore report 100% line coverage while
gamma correctly reports an uncovered mutant in that function. Coverage combined across other
platforms, features or test targets can create the same difference, as can cfg-disabled or
compile-time proc-macro code. Line coverage can also mark a line while a particular expression or
branch on it never ran.

Choose a response that matches the code's intended role.
Add a runtime test or align features, platform, and test targets with the coverage
job.
For intentional exclusions, use a reviewed
[suppression](../README.md#suppressing-mutations).
Gamma does not automatically exclude
`#[coverage(off)]`, because deliberately uncounted code can still contain behavior worth testing.

## Test environment

Gamma builds test targets through Cargo, then reuses those binaries directly or
through nextest.
Direct launches reproduce Cargo's runtime environment.
This includes package and manifest metadata, build-script variables, `OUT_DIR`,
and integration-test `CARGO_BIN_EXE_*` paths.
It also includes the selected Cargo/rustup toolchain, package working directory,
and executable and dynamic-library search paths.
With `--nextest`, Gamma supplies the Cargo context.
Nextest adds runner-specific `NEXTEST_*` variables.

Select nextest's execution settings independently of Cargo's build profile:

```sh
NEXTEST_PROFILE=mutants cargo gamma run --nextest
```

Gamma passes the caller's `NEXTEST_PROFILE` as nextest's `--profile` for both
baseline and mutant tests. If unset, nextest uses its default profile.
Other inherited `NEXTEST_*` markers are cleared so nextest establishes fresh
runner context. Gamma's `--profile` still selects only the Cargo build profile.

## Exit status

The exit status distinguishes invalid usage, failed gates, and inability to
complete the requested work:

| Status | Meaning |
| ---: | --- |
| `0` | The command completed and every requested gate or expectation passed. Help and version also return success. |
| `1` | The command line, configuration, or effective selection was invalid. |
| `2` | The command completed, but a score gate or source expectation failed, or a requested gate had no complete population to grade. |
| `3` | The command did not proceed or did not produce the requested complete result. |
| `70` | An internal cargo-gamma panic reached the top-level boundary. |

A run that selects no mutants succeeds, even with `--min-score` or `--max-flaky`
configured, whether it is a full run or uses `--in-diff`. This applies to the final selection
after combining all filters, such as `--exclude-file`, `--re` and sharding.
A nonempty population containing only `unviable` and explicitly `ignored`
mutants satisfies both gates vacuously, including with `--in-diff`.
When the population has no score-bearing outcomes, `notbuilt` leaves
`--min-score` or `--max-flaky` ungraded and fails the applicable gate.
`pending` fails gate completeness even when other mutants scored. A flaky
population also fails `--min-score` when nothing was scored. An in-budget flaky
verdict does not hide `notbuilt` from `--max-flaky`.
A run with no score-bearing verdict also fails when it carries an unverified
`#[gamma::expect_killed]` or `#[gamma::expect_survived]` directive, even if
every selected mutant is `unviable` or `ignored`.

A compatible merge with no retained mutants exits 0 with the normal summary after completeness checks pass,
and a merge containing only `CompileError` or plain `Ignored` verdicts
satisfies both gates vacuously. `Pending` fails
completeness checks even when another mutant scored. When no outcome contributes
to a score, imported `RuntimeError`, `Ignored` with a `not built:` reason, and
unrecognized in-memory statuses leave a gate ungraded; a flaky verdict also
leaves `--min-score` ungraded. An in-budget flaky verdict cannot hide imported
`RuntimeError` or a `not built:` reason from `--max-flaky`.
Report files that contain unknown statuses are rejected as invalid input before
gate evaluation.

A partially completed population fails a configured `--min-score` or `--max-flaky`
gate.
Without a strict gate, that population remains reportable.
A build stuck during convergence still returns status `3`.
It did not build enough of the selected population to answer.

A run with no selected mutants still writes reports and a diagnostics bundle.
These describe an empty population and replace earlier reports.

A failing baseline also returns status `3`.
Gamma lets completing baseline binaries report all their test failures.
It writes each failure under
`target/cargo-gamma/baseline-failures/<package>/<target>/` (or the equivalent beneath
`--artifact-dir`).
It prints platform-native `Wrote` paths for the canonical diagnostics and each
failure's `failure.json` and `diags.json`.
One aggregate error then directs the reader to those files.

A new build clears the directory first, so retained records belong to the current
run.
The instrumented build completes before baseline execution.
Diagnostics therefore retain the full mutant population and its known unviable
and pending outcomes even when the baseline fails.

## Diff scope and limitations

`--in-diff` selects mutation sites that overlap added or changed production-code lines. It does
not perform test-impact analysis: changing or deleting tests does not select mutants in the
unchanged production code those tests exercised. A PR that deletes every test without changing
production code can therefore select no mutants and succeed, even with score and flaky gates enabled.
Deletions alone provide no new lines to mutate.

A passing diff-scoped run establishes nothing about test protection outside its selected mutation
sites. Use it for faster feedback, not as a substitute for full mutation testing. To detect lost
protection in unchanged code, run without `--in-diff`.
CI can do this whenever tests or test configuration change, in addition to periodic
full runs.

## Baseline and kill attribution

Baseline runs the selected healthy tests before the sweep. Ordinary failures with a mutant active
then count as kills without an additional unmutated run, including failures from hinted tests.
A passing baseline does not rule out intermittent assertion failures later, which can count as
kills.

Only unmutated nextest enumeration controls produce new flaky verdicts.
A failing control or a timeout, stall, or memory violation leaves the mutant
unjudged and score-neutral.
`--max-flaky` gates those verdicts, not ordinary intermittent assertion failures.
Merge also retains and gates flaky verdicts in historical reports.

Timeout, stall and memory
suspicions retain their retries.
`--no-confirm` and `no-confirm` are unsupported.
Omit them from commands and configuration.

## Editing source safely

`cargo gamma suppress --apply` and `cargo gamma unsuppress --apply` require Git
to confirm that affected files are clean, except when Git recognizes that the
directory is not a work tree. `--allow-dirty` explicitly bypasses this check,
including when Git is unavailable or its status check fails.

## Merging historical results

Gamma refuses JSON publication when the selected source cannot represent a
historical verdict.
Include a current unfiltered listing, such as
`cargo gamma list mutants --json-report reports/current.json`, as a merge input.
Console or HTML-only output can still report those historical verdicts.

## Full option reference

`--help` and `--version` are accepted everywhere and are omitted below. Options marked with a
default take that value when neither the command line nor the configuration file sets one.

<!-- begin generated: options -->

### Accepted by every subcommand

**Global options**

| Option | Value | What it does |
| --- | --- | --- |
| `--color` | `<WHEN>` | When to use color in output. Defaults to `auto`. |

### `gamma run`

Run mutation testing

```text
cargo gamma run [OPTIONS] [-- <TEST_ARGS>...]
```

**Cache**

| Option | Value | What it does |
| --- | --- | --- |
| `--hints-file` | `<PATH>` | Read hints files in order; later files override earlier files. Repeat for multiple inputs. |
| `--hints-output` | `<PATH>` | Destination for --update-hints, relative to the workspace root. |
| `--cache-dir` | `<PATH>` | Put cargo-gamma's reusable workspace and Cargo artifacts in this directory. |
| `--copy-ignored` |  | Copy files version control ignores into the cached workspace as well. |

**Run control**

| Option | Value | What it does |
| --- | --- | --- |
| `--resume-testing` |  | Continue the interrupted campaign's testing phase using its existing prepared tree. |
| `--update-hints` |  | Promote the campaign's learned hints after it reaches a reportable outcome. |
| `--progress` | `<WHEN>` | When to show the progress display. Defaults to `auto`. |
| `--dashboard` |  | Show a live testing dashboard instead of the progress bar. |
| `--min-score` | `<PERCENT>` | Fail the run if the assertion-killed mutation score is below this percentage. |
| `--max-flaky` | `<COUNT>` | Fail if more than this many mutants have an unresolved flaky outcome. |
| `--incremental` | `<INCREMENTAL>` | How an incremental run reuses the last run: `no` starts cold; `build` reuses compiler unviability and checked execution hints. |
| `--leak-dirs` |  | Keep an incomplete scratch workspace after errors so it can be inspected. |
| `--no-baseline` |  | Skip the baseline run. |
| `--dry-run` |  | Find and report mutants without building or running anything. |
| `--no-stall-detection` |  | Wait out the whole budget for every mutant instead of cutting off one that has stopped making progress. |

**Selecting what to mutate**

| Option | Value | What it does |
| --- | --- | --- |
| `--shard-weights` | `<WEIGHTS>` | Relative capacity of each shard, as positive comma-separated integers. |
| `-d`, `--dir` | `<PATH>` | Path to the workspace or package to analyze. Defaults to `.`. |
| `--mutators` | `<SELECTORS>` | Mutators to apply, as a comma-separated selector list. |
| `--file` | `<GLOB>` | Only mutate files matching these glob patterns. |
| `--exclude-file` | `<GLOB>` | Skip files matching these glob patterns. |
| `--re` | `<REGEX>` | Only select mutants whose listed name matches this regular expression. Repeat to match any. |
| `--shard-count` | `<COUNT>` | Number of shards to divide the mutants into. |
| `--shard-index` | `<INDEX>` | Which shard to run, from 0. |
| `-D`, `--in-diff` | `<PATH>` | Only mutate lines added or changed by this unified diff, or `-` for standard input. |
| `-p`, `--package` | `<NAME>` | Only mutate these packages. Defaults to Cargo's package selection for the current directory. |
| `--workspace` |  | Mutate every package in the workspace. |
| `--error` | `<EXPR>` | Additional values for `fn_value.err_with`, which replaces a function body with `Err(...)`. |
| `--only-survivors` |  | Run only mutants that genuinely survived in the previous cargo-gamma report. |
| `--mutant` | `<ID>` | Run exactly this current mutant ID; repeat to select more than one. |

**Cargo features**

| Option | Value | What it does |
| --- | --- | --- |
| `--features` | `<FEATURES>` | Cargo features to activate, comma-separated or repeated. |
| `--all-features` |  | Activate every feature of every selected package. |
| `--no-default-features` |  | Do not activate the `default` feature. |

**Configuration**

| Option | Value | What it does |
| --- | --- | --- |
| `--config` | `<PATH>` | Read configuration from this file instead of `gamma.toml`. |
| `--no-config` |  | Ignore the configuration file entirely. |

**Running tests**

| Option | Value | What it does |
| --- | --- | --- |
| `--show-build` |  | Show Cargo's raw build output. |
| `-j`, `--jobs` | `<N>` | How many mutants to test at once. Defaults to one more than the available parallelism. |
| `--resource-concurrency` | `<NAME=N>` | Override the maximum concurrency of a test resource declared with `#[gamma::resource]`. |
| `--test-timeout-multiplier` | `<FACTOR>` | Multiple of each test binary's baseline duration that a mutant is allowed. |
| `--minimum-test-timeout` | `<SECONDS>` | Lower bound on a test binary's timeout, however fast the baseline was. |
| `--maximum-test-timeout` | `<SECONDS>` | Upper bound on a test binary's timeout, however slow the baseline was. |
| `--max-confirmations` | `<N>` | Upper bound on confirmation launches per mutant. |
| `--stop-on-timeout` |  | Stop probing a mutant on its first confirmed timeout or stall. |
| `--recheck-timeouts` | `<SECONDS>` | Recheck every `Timeout` mutant after the main sweep once per binary at this budget in seconds. |
| `--cargo-test-arg` | `<ARG>` | Pass an argument through to every test binary. |
| `--test-package` | `<NAME>` | Run the tests of these packages when deciding a verdict. |
| `--test-lib` |  | Use only library unit-test harnesses as the verdict oracle. |
| `--include-test` | `<GLOB>` | Only let these test targets decide a verdict. |
| `--exclude-test` | `<GLOB>` | Do not let these test targets decide a verdict. |
| `--nextest` |  | Run test binaries through `cargo nextest` for per-test process isolation. |
| `--test-workspace` |  | Let every workspace package's tests decide a verdict. |
| `--whole-test-binaries` |  | Run every selected test in each reachable test binary. |
| `--unstable-libtest-fail-fast` |  | Stop direct-libtest mutant runs at the first test failure using nightly libtest. |

**Memory**

| Option | Value | What it does |
| --- | --- | --- |
| `--memory` | `<MODE>` | How much memory control to place around each test binary. `enforce` by default. |
| `--memory-multiplier` | `<FACTOR>` | Multiple of a test binary's baseline peak memory a mutant of it may reach. |
| `--memory-headroom` | `<SIZE>` | Absolute headroom added to a test binary's baseline peak memory. |
| `--memory-limit` | `<SIZE>` | An explicit memory ceiling for every test binary, instead of one derived from the baseline. |
| `--baseline-memory-limit` | `<SIZE>` | A memory ceiling for the baseline runs themselves. |
| `--no-relaunch` |  | Do not re-run inside a systemd scope to obtain the cgroup memory control needs. |

**Building**

| Option | Value | What it does |
| --- | --- | --- |
| `--profile` | `<NAME>` | Which Cargo profile to build with. Default: gamma-default (opt-level 2, development checks). |
| `-C`, `--cargo-arg` | `<ARG>` | Pass an argument through to every cargo invocation. |
| `--build-timeout` | `<SECONDS>` | Seconds a compiler invocation may take before the run is abandoned. |
| `--build-timeout-multiplier` | `<FACTOR>` | Multiple of the first compiler round's duration that a later round is allowed. |
| `--rollback-rounds` | `<ROUNDS>` | How many compiler rounds may withdraw mutants that do not compile. Defaults to `256`. |

**Arguments**

| Option | Value | What it does |
| --- | --- | --- |
| `<TEST_ARGS>` | `<TEST_ARGS>` | Arguments passed to every test binary, after `--`. |

**Reporting**

| Option | Value | What it does |
| --- | --- | --- |
| `--artifact-dir` | `<PATH>` | Write all user-facing artifacts to this directory. |
| `--show-killed` |  | List the mutants the suite killed, not just the ones that survived. |
| `--show-unviable` |  | List every mutant that could not be compiled, not just how many there were. |
| `--sarif-level` | `<LEVEL>` | How loudly a survivor is reported to a SARIF consumer. Defaults to `note`. |
| `--annotations` | `<WHEN>` | Annotate the diff and write a job summary when running inside a CI system. Defaults to `auto`. |
| `--diag-names` | `<POLICY>` | What to do with package and binary names in the diagnostics bundle. Defaults to `hashed`. |

### `gamma list`

List what would be done, without doing it

```text
cargo gamma list <COMMAND>
```

### `gamma list mutants`

List the mutants that would be generated

```text
cargo gamma list mutants [OPTIONS]
```

**Selecting what to mutate**

| Option | Value | What it does |
| --- | --- | --- |
| `--shard-weights` | `<WEIGHTS>` | Relative capacity of each shard, as positive comma-separated integers. |
| `-d`, `--dir` | `<PATH>` | Path to the workspace or package to analyze. Defaults to `.`. |
| `--mutators` | `<SELECTORS>` | Mutators to apply, as a comma-separated selector list. |
| `--file` | `<GLOB>` | Only mutate files matching these glob patterns. |
| `--exclude-file` | `<GLOB>` | Skip files matching these glob patterns. |
| `--re` | `<REGEX>` | Only select mutants whose listed name matches this regular expression. Repeat to match any. |
| `--shard-count` | `<COUNT>` | Number of shards to divide the mutants into. |
| `--shard-index` | `<INDEX>` | Which shard to run, from 0. |
| `-D`, `--in-diff` | `<PATH>` | Only mutate lines added or changed by this unified diff, or `-` for standard input. |
| `-p`, `--package` | `<NAME>` | Only mutate these packages. Defaults to Cargo's package selection for the current directory. |
| `--workspace` |  | Mutate every package in the workspace. |
| `--error` | `<EXPR>` | Additional values for `fn_value.err_with`, which replaces a function body with `Err(...)`. |

**Cargo features**

| Option | Value | What it does |
| --- | --- | --- |
| `--features` | `<FEATURES>` | Cargo features to activate, comma-separated or repeated. |
| `--all-features` |  | Activate every feature of every selected package. |
| `--no-default-features` |  | Do not activate the `default` feature. |

**Configuration**

| Option | Value | What it does |
| --- | --- | --- |
| `--config` | `<PATH>` | Read configuration from this file instead of `gamma.toml`. |
| `--no-config` |  | Ignore the configuration file entirely. |

**Reporting**

| Option | Value | What it does |
| --- | --- | --- |
| `--json` |  | Emit machine-readable JSON instead of text. |
| `--json-report` | `<PATH>` | Write the population as a report document, for `merge` to withdraw retired mutants against. |

### `gamma list files`

List the source files that would be analyzed

```text
cargo gamma list files [OPTIONS]
```

**Selecting what to mutate**

| Option | Value | What it does |
| --- | --- | --- |
| `--shard-weights` | `<WEIGHTS>` | Relative capacity of each shard, as positive comma-separated integers. |
| `-d`, `--dir` | `<PATH>` | Path to the workspace or package to analyze. Defaults to `.`. |
| `--mutators` | `<SELECTORS>` | Mutators to apply, as a comma-separated selector list. |
| `--file` | `<GLOB>` | Only mutate files matching these glob patterns. |
| `--exclude-file` | `<GLOB>` | Skip files matching these glob patterns. |
| `--re` | `<REGEX>` | Only select mutants whose listed name matches this regular expression. Repeat to match any. |
| `--shard-count` | `<COUNT>` | Number of shards to divide the mutants into. |
| `--shard-index` | `<INDEX>` | Which shard to run, from 0. |
| `-D`, `--in-diff` | `<PATH>` | Only mutate lines added or changed by this unified diff, or `-` for standard input. |
| `-p`, `--package` | `<NAME>` | Only mutate these packages. Defaults to Cargo's package selection for the current directory. |
| `--workspace` |  | Mutate every package in the workspace. |
| `--error` | `<EXPR>` | Additional values for `fn_value.err_with`, which replaces a function body with `Err(...)`. |

**Cargo features**

| Option | Value | What it does |
| --- | --- | --- |
| `--features` | `<FEATURES>` | Cargo features to activate, comma-separated or repeated. |
| `--all-features` |  | Activate every feature of every selected package. |
| `--no-default-features` |  | Do not activate the `default` feature. |

**Configuration**

| Option | Value | What it does |
| --- | --- | --- |
| `--config` | `<PATH>` | Read configuration from this file instead of `gamma.toml`. |
| `--no-config` |  | Ignore the configuration file entirely. |

**Reporting**

| Option | Value | What it does |
| --- | --- | --- |
| `--json` |  | Emit machine-readable JSON instead of text. |

### `gamma list mutators`

List the mutator registry

```text
cargo gamma list mutators [OPTIONS]
```

**Selecting mutators**

| Option | Value | What it does |
| --- | --- | --- |
| `-d`, `--dir` | `<PATH>` | Path used to find `gamma.toml`. Defaults to `.`. |
| `--mutators` | `<SELECTORS>` | Mutators to mark as enabled, as a comma-separated selector list. |

**Configuration**

| Option | Value | What it does |
| --- | --- | --- |
| `--config` | `<PATH>` | Read configuration from this file instead of `gamma.toml`. |
| `--no-config` |  | Ignore the configuration file entirely. |

**Reporting**

| Option | Value | What it does |
| --- | --- | --- |
| `--json` |  | Emit machine-readable JSON instead of text. |

### `gamma list presets`

List the named mutator presets

```text
cargo gamma list presets [OPTIONS]
```

**Selecting mutators**

| Option | Value | What it does |
| --- | --- | --- |
| `-d`, `--dir` | `<PATH>` | Path used to find `gamma.toml`. Defaults to `.`. |
| `--mutators` | `<SELECTORS>` | Mutators to mark as enabled, as a comma-separated selector list. |

**Configuration**

| Option | Value | What it does |
| --- | --- | --- |
| `--config` | `<PATH>` | Read configuration from this file instead of `gamma.toml`. |
| `--no-config` |  | Ignore the configuration file entirely. |

**Reporting**

| Option | Value | What it does |
| --- | --- | --- |
| `--json` |  | Emit machine-readable JSON instead of text. |

### `gamma explain`

Explain a mutator, a mutant, or a suppression

```text
cargo gamma explain [OPTIONS] <SUBJECT>
```

**Arguments**

| Option | Value | What it does |
| --- | --- | --- |
| `<SUBJECT>` | `<SUBJECT>` | A mutator name, family, preset, or mutant id. |

**Selecting current mutants**

| Option | Value | What it does |
| --- | --- | --- |
| `-d`, `--dir` | `<PATH>` | Path to the workspace used to resolve a current mutant ID. Defaults to `.`. |
| `-p`, `--package` | `<NAME>` | Restrict current discovery to these packages. |
| `--workspace` |  | Resolve current mutants across every workspace package. |

**Reporting**

| Option | Value | What it does |
| --- | --- | --- |
| `--report` | `<PATH>` | Read historical verdict context from this cargo-gamma JSON report. |

**Cargo features**

| Option | Value | What it does |
| --- | --- | --- |
| `--features` | `<FEATURES>` | Cargo features to activate, comma-separated or repeated. |
| `--all-features` |  | Activate every feature of every selected package. |
| `--no-default-features` |  | Do not activate the `default` feature. |

**Configuration**

| Option | Value | What it does |
| --- | --- | --- |
| `--config` | `<PATH>` | Read configuration from this file instead of `gamma.toml`. |
| `--no-config` |  | Ignore the configuration file entirely. |

### `gamma suppress`

Write suppressions into the source for mutants that cannot usefully be tested

```text
cargo gamma suppress [OPTIONS]
```

**Suppressing**

| Option | Value | What it does |
| --- | --- | --- |
| `-d`, `--dir` | `<PATH>` | Path to the workspace or package whose latest campaign should be used. Defaults to `.`. |
| `--apply` |  | Write and verify the generated directives instead of printing the proposed diff. |
| `--eligible` | `<LIST>` | Which verdicts may be suppressed. Defaults to `timeout,outofmem`. |
| `--allow-dirty` |  | Edit source files that have uncommitted changes. |

**Cache**

| Option | Value | What it does |
| --- | --- | --- |
| `--cache-dir` | `<PATH>` | Read completed or interrupted testing evidence from this cache directory. |

### `gamma unsuppress`

Remove skip directives that no longer suppress anything

```text
cargo gamma unsuppress [OPTIONS]
```

**Selecting what to mutate**

| Option | Value | What it does |
| --- | --- | --- |
| `--shard-weights` | `<WEIGHTS>` | Relative capacity of each shard, as positive comma-separated integers. |
| `-d`, `--dir` | `<PATH>` | Path to the workspace or package to analyze. Defaults to `.`. |
| `--mutators` | `<SELECTORS>` | Mutators to apply, as a comma-separated selector list. |
| `--file` | `<GLOB>` | Only mutate files matching these glob patterns. |
| `--exclude-file` | `<GLOB>` | Skip files matching these glob patterns. |
| `--re` | `<REGEX>` | Only select mutants whose listed name matches this regular expression. Repeat to match any. |
| `--shard-count` | `<COUNT>` | Number of shards to divide the mutants into. |
| `--shard-index` | `<INDEX>` | Which shard to run, from 0. |
| `-D`, `--in-diff` | `<PATH>` | Only mutate lines added or changed by this unified diff, or `-` for standard input. |
| `-p`, `--package` | `<NAME>` | Only mutate these packages. Defaults to Cargo's package selection for the current directory. |
| `--workspace` |  | Mutate every package in the workspace. |
| `--error` | `<EXPR>` | Additional values for `fn_value.err_with`, which replaces a function body with `Err(...)`. |

**Cargo features**

| Option | Value | What it does |
| --- | --- | --- |
| `--features` | `<FEATURES>` | Cargo features to activate, comma-separated or repeated. |
| `--all-features` |  | Activate every feature of every selected package. |
| `--no-default-features` |  | Do not activate the `default` feature. |

**Configuration**

| Option | Value | What it does |
| --- | --- | --- |
| `--config` | `<PATH>` | Read configuration from this file instead of `gamma.toml`. |
| `--no-config` |  | Ignore the configuration file entirely. |

**Suppressing**

| Option | Value | What it does |
| --- | --- | --- |
| `--apply` |  | Remove the directives instead of printing what would be removed. |
| `--allow-dirty` |  | Remove directives from source files that have uncommitted changes. |

### `gamma merge`

Combine per-shard reports into one answer

```text
cargo gamma merge [OPTIONS] <REPORTS>...
```

**Arguments**

| Option | Value | What it does |
| --- | --- | --- |
| `<INPUTS>` | `<REPORTS>` | The reports to merge. A directory is read for its `*.json` files. |

**Reporting**

| Option | Value | What it does |
| --- | --- | --- |
| `--json-report` | `<PATH>` | Write the merged `mutation-testing-elements` document here. |
| `--html-report` | `<PATH>` | Write a self-contained merged HTML report here. |

**Merging**

| Option | Value | What it does |
| --- | --- | --- |
| `--window` | `<DAYS>` | Days after which a verdict is reported as stale. Zero disables the freshness window. Defaults to `30`. |

**Run control**

| Option | Value | What it does |
| --- | --- | --- |
| `--min-score` | `<PERCENT>` | Fail if the merged assertion-killed score is below this percentage. |
| `--max-flaky` | `<COUNT>` | Fail if more than this many merged mutants have an unresolved flaky outcome. |

### `gamma hints`

Promote what a run learned about speed into a file the workspace can check in

```text
cargo gamma hints [OPTIONS]
```

**Run control**

| Option | Value | What it does |
| --- | --- | --- |
| `--cleanup` |  | Remove stale hints using current source, without requiring a campaign record. |
| `--output` | `<PATH>` | Write or clean this hints file, relative to the workspace root. |
| `--dry-run` |  | Report what would be promoted without writing anything. |
| `--replace` |  | Replace the complete hints artifact instead of merging the recorded campaign into it. |

**Options**

| Option | Value | What it does |
| --- | --- | --- |
| `-d`, `--dir` | `<PATH>` | Path to the workspace or package whose latest campaign knowledge should be promoted. Defaults to `.`. |

**Cache**

| Option | Value | What it does |
| --- | --- | --- |
| `--cache-dir` | `<PATH>` | Read the run record from this cache directory instead of cargo-gamma's default. |

### `gamma clean`

Delete cargo-gamma's cached data for a workspace

```text
cargo gamma clean [OPTIONS]
```

**Options**

| Option | Value | What it does |
| --- | --- | --- |
| `-d`, `--dir` | `<PATH>` | Path to the workspace or package whose cache should be deleted. Defaults to `.`. |

### `gamma completions`

Print a shell completion script

```text
cargo gamma completions <SHELL>
```

**Arguments**

| Option | Value | What it does |
| --- | --- | --- |
| `<SHELL>` | `<SHELL>` | The shell to generate a completion script for. |

<!-- end generated -->
