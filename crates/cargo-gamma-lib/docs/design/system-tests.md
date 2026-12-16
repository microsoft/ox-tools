# Gamma real-toolchain system tests

## Purpose and boundary

These tests observe interfaces that scripted process results cannot prove:
whether an embedded Rust project actually compiles, whether Cargo builds it
without a registry cache, whether real public proc-macro expansion lists the
expected harness markers, and whether the real scheduler honors that marker
protocol. Negative attribute tests instead inspect parser and expansion
diagnostic payloads, attribute identities, and retained input items in
`cargo-gamma-attrs-impl`, not rustc-rendered spans or stderr.

They are a provisioned system-test boundary, not ordinary algorithm tests.
Command construction, configuration resolution, flag precedence, and
scheduler policy remain covered by in-process tests with controlled inputs.
Replacing compiler acceptance with a successful scripted runner would remove
the assertion these system tests own.

The boundary comprises:

- `cargo-gamma-lib/tests/offline_builds.rs`: library/binary acceptance, a
  local package graph, and configured plus inherited compiler flags.
- The existing real-toolchain cases in `cargo-gamma-lib/tests/cli.rs` and
  `tests/session.rs`: command/campaign acceptance. The dependency-free,
  pre-expanded resource fixture checks function/module scope serialization
  across integration targets and an offline no-run build with its own empty
  Cargo home and private target.
- `cargo-gamma-attrs/tests/consumer.rs`: real expansion in an external
  consumer and function/module marker listing. The checkout agreement case
  connects that marker protocol to discovery.
- Existing Cargo metadata/build adapter acceptance cases in the
  coordinator's configuration, discovery, and execution test modules.
  This designation covers only cases whose subject is the real tool
  boundary; their in-process graph, parsing, and policy cases remain
  ordinary tests.
- The nonempty mutator-family compilation matrix in `tests/instrumented_compiles.rs`
  requires `system-tests`; it compiles the generated schemas with native rustc.
- Native module-path resolution and external-input discovery checks in
  `discover::survey` require `system-tests` and platform link support. Their
  native filename cases use private system-temporary storage rather than a
  checkout mount, which can translate unrepresentable Unix filenames.
- The native provenance-store case in `exec::test_binary::provenance` requires
  `system-tests`. It exercises atomic record publication, canonical regular-file
  identity, byte hashing and removal in private temporary output, without
  subprocesses or privileged filesystem features. Scripted tests independently
  cover unavailable identities, filesystem errors and proof admission policy.
- The native cache-generation acceptance case in `tests/discovery/source_generations.rs`
  requires `system-tests` because it invokes Cargo metadata. Its supplied-source
  generation checks remain ordinary tests.
- The ancestor-target lint-cap acceptance case in `cargo-gamma/tests/binary.rs`
  requires that crate's `system-tests` feature, which forwards to the library's
  feature of the same name.
- The stale-hint nextest campaign in that target also requires `system-tests`;
  it executes the current binary, promoted hints and live-test report assertions.

The generator's ordinary regressions remain in `tests/project.rs`. Their
subject is materialization itself: the temporary directory is the output
of `write_fixture` or `write_project`, and assertions inspect the written
bytes, configuration, or rejected paths. It is not unrelated input setup.

## Provisioning and execution

The system jobs require a native Cargo/rustc pair for the repository's
selected toolchain and its standard library. The parent test artifacts and
normal product dependencies must already be built or available in the
parent Cargo cache. Cargo builds the real macro dependency for the public
consumer. The separate pre-expanded scheduler fixture neither expands a
public macro nor bootstraps or copies a proc-macro library.

No service, developer credential, browser, or network access is a consumer
prerequisite. An empty registry cache is a guarantee for the dependency-free
scheduler fixture, not for building the public consumer or whole product
from an empty cache.
Unavailable compiler infrastructure fails the system check; it is not
accepted as a diagnostic rejection or silently replaced by a mock.

The stale-hint campaign reuses a usable nextest runner on `PATH`. If absent,
it restores nextest 0.9.150 with locked Cargo installation into separate
fixture-owned tool and build storage, then prepends that runner only to its
campaign subprocess environment. This keeps the regression mandatory in cold
MSRV jobs without changing installed tools or global `PATH`. Tool restoration
may need registry/download access; failure fails the test and reports installer
output, never skips it. The generated consumer remains dependency-free/offline.
Fixture Git commands and campaign subprocesses clear inherited repository-local
Git variables. Fixture initialization disables templates and selects a private
empty hooks path, and commits disable signing, so caller hooks, indexes and
developer signing credentials are not part of the test. Unit and integration
fixtures share this setup through the unsupported `testing` helpers.

The build-acceptance target requires the non-default `system-tests`
feature, which enables the unsupported `internals` test facade:

```powershell
cargo test --offline --locked -p cargo-gamma-lib --features system-tests --test offline_builds
```

The public consumer and scheduler fixture are separate targets. Pure
materialization/flag and summary/helper selector checks can also be selected
independently:

```powershell
cargo test --locked -p cargo-gamma-attrs --test consumer resource_marker_is_exposed_to_harness_listing
cargo test --locked -p cargo-gamma-lib --features internals --test agreement proc_macro_emits_the_markers_consumed_by_resource_discovery
cargo test --locked -p cargo-gamma-lib --features internals --test session resource_
cargo test --offline --locked -p cargo-gamma-lib --features internals --test project
cargo test --locked -p cargo-gamma-lib --no-default-features --lib ci::summary::writer_tests
cargo test --locked -p cargo-gamma-lib --no-default-features --lib testing::resolver_tests
```

Use the native feature to include summary contention, cleanup and the
second-handle check, and to exercise both helper executables on a same-host
build:

```powershell
cargo test --locked -p cargo-gamma-lib --features system-tests --lib ci::summary::tests
cargo test --locked -p cargo-gamma-lib --features system-tests --lib testing::tests::build_bound_helper_matches_the_runtime_fallback_as_a_direct_executable -- --exact --nocapture
cargo test --locked -p cargo-gamma-lib --features system-tests --lib testing::tests::older_build_bound_helper_runs_during_a_new_publication -- --exact --nocapture
```

The existing Anvil native tests/coverage and runtime-analysis jobs provision
the compiler and run all features. Ordinary builds also compile the helper
body as part of the package build script. When host and target match, the
script exclusively reserves a fresh generation directory under `OUT_DIR`,
copies its executable under the unchanged `gamma-helper-7` basename (plus the
platform executable suffix), and publishes a path hint only after the copy
succeeds. A reservation or copy failure warns without failing the build and
publishes no hint. A later build neither reuses failed generations nor
rewrites or removes previous copies, including the former flat helper path:
older test runners can still launch their advertised helper during a new copy.
Each successful eligible build-script run retains one executable until Cargo's
output directory is cleaned, not one executable per test invocation.
Cross-target builds neither attempt publication nor emit a hint.
Only testing code uses the hint: an explicit override must be an absolute
UTF-8 path to a file or it fails without fallback. With no override, helper
consumers use a usable hint or fall back to runtime compilation. The native
parity and paused-copy tests instead skip only when the hint is absent and
fail when the configured path does not name a file. Normal library runtime
does not resolve or launch the helper.

## Opt-in nightly libtest acceptance

The ignored
`exec::verdict::tests::nightly_libtest_fail_fast_avoids_the_tail_without_convicting_subprocess_output`
case additionally requires `system-tests`, rustup, and installed `stable` and
`nightly` toolchains. Nightly must support libtest
`-Z unstable-options --fail-fast`; no toolchain is installed by the test.
Run it explicitly after provisioning:

```powershell
cargo test --offline --locked -p cargo-gamma-lib --features system-tests --lib nightly_libtest_fail_fast_avoids_the_tail_without_convicting_subprocess_output -- --ignored --exact exec::verdict::tests::nightly_libtest_fail_fast_avoids_the_tail_without_convicting_subprocess_output
```

Its purpose is real harness acceptance, which scripted status and output cannot
prove: nightly stops after a genuine failure, a passing parent is not convicted
by its failing child's inherited output, unmutated baselines retain complete
diagnostics, and stable libtest is rejected before mutation scoring.
Ordinary command/arming policy coverage uses synthetic workspaces and scripted
listing results, without invoking compilers or test binaries.

This case owns a temporary workspace, generated source, stable/nightly test
binaries, cache and diagnostic markers. Only its child commands receive test
arguments; it does not change global environment or working directory.
Compilation and process failures fail the test explicitly. Gamma's contained
listing and execution paths supervise the test processes and descendants.
The finite scenario uses two compilations and a fixed number of listings and
executions, targeting seconds after provisioning, with the job timeout as the
outer safety bound. Marker presence, exit verdicts and diagnostic contents
determine correctness, never elapsed host time.

## Immutable inputs and owned outputs

Canonical sample inputs are checked-in Rust source literals, manifests,
configuration, and embedded runtime assets. The materializer copies source
bytes unchanged; source-location assertions keep their exact line/column
inputs. Specialized cases retain explicit local package/feature graphs.

Each system case owns its generated workspace, Cargo home where tested,
target directory, and campaign outputs as applicable. A writable
workspace is necessary to observe Cargo builds and source mutation. Tests
never use the developer's repository as the subject workspace or modify
checked-in inputs. RAII retains the directories through all synchronous
child work and removes them afterward.

Consumers have no registry or repository path dependencies; local graphs
and the explicit local directory-source metadata fixture remain controlled
exceptions. Valid Cargo configurations retain `net.offline = true` after
updates. Deliberately malformed raw inputs are not repaired.

Compiler flags use Cargo's source precedence. Child-only environments retain
the effective analysis flags, select only the applicable target setting,
and append fixture or `--extern` arguments with intact boundaries. Tests
do not mutate process-global environment or working directory.

## Interpreter boundary

The new `offline_builds` cases carry individual reasoned Miri ignores for
their compiler subprocesses. `project` has no crate-wide exclusion: its
in-process flag/configuration/path invariants run under the interpreter.
The existing campaign and public-macro targets keep their established
native-only boundaries; this split does not convert those targets to
interpreter tests.

Filesystem-output checks are separate from compiler checks. A pinned Windows
Miri run confirmed that host temporary-directory setup is unsupported with
isolation enabled. Those output checks have individual explanatory ignores
and retain native coverage. Pure path validation, offline configuration
transforms, and scripted flag selection run under Miri without disabling
isolation.

Miri is not a substitute for loading a real proc-macro in rustc or observing
a Cargo build. Its in-process coverage and the native system acceptance
coverage are complementary.

## Runtime budget and failure semantics

After compilation/provisioning, the build probes target tens of seconds per
case; a small mutation/resource campaign targets at most two minutes. These
are operational budgets, not wall-clock correctness assertions or promises
about an arbitrary developer machine. CI job limits provide an outer safety
bound, and campaign subprocesses retain the tool's configured supervision.

Projects are intentionally tiny, graphs and worker counts are fixed, and
resource campaigns use one relational mutation with capacity one. Resource
readiness deadlines are safety bounds; exclusive ownership and the overlap
marker are the observations. Deterministic scheduler invariants continue to
have separate in-process coverage rather than treating one observed schedule
as exhaustive proof.

Spawn/build/artifact failures remain explicit. Negative macro cases
assert the expected expansion payloads and preserved items rather than
treating compiler failure as successful validation. Re-executed checks
require an exercised child test; a successful zero-test selection is a
harness failure. Cold build and resource
exit/overlap assertions are not weakened by retries, skips, relaxed thresholds,
or success-shaped fallback behavior.

## Native execution and persistence acceptance

The execution unit modules also retain narrow native-adapter acceptance
checks. Their boundary is distinct from the storage-free command, census,
hint-selection and verdict-state-machine regressions:

- `exec::census::final_survivor_tests` checks real listing output, invalid
  UTF-8 rejection, unsuccessful termination and containment refusal. The
  real-process cases require `system-tests`; decoding/status policy has a
  separate supplied-byte matrix.
- `exec::verdict::final_survivor_tests` checks real pipe authority, tails,
  reader completion and wakeups. The pipe round trip requires
  `system-tests` and uses a finite thirty-second collection grace, never an
  unbounded receive. Startup completion and deadline verdict/evidence decisions
  instead consume scripted lifecycle and expiration observations.
- `exec::copy` and `exec::sync` check native collision preservation and
  timestamp updates on owned output files, using fixed representable
  timestamps rather than the host date.
- The new `exec::copy` global-ignore parent/child and external-directory-link
  acceptance cases require `system-tests`. They need Git and native symlink
  support (Windows Developer Mode or symlink privileges). The Git case uses
  a child-only owned home/configuration and a fixed two-command Git probe;
  neither case changes the developer's repository or global configuration.
- `exec::workspace`'s native capture-boundary case and child require
  `system-tests`, native process containment, and the current test executable.
  Five bounded launches check exact stdout/stderr retention limits, including
  two roughly 64 MiB stdout captures. Allow several seconds and memory for
  these buffers; smaller supplied-byte cases cover ordinary retention policy.
- `exec::killers::tests::completed_records_round_trip_without_incomplete_fallback`
  verifies completed publication, exclusion from incomplete generations and
  exact/generalized knowledge after loading. A separate supplied-record
  case checks staging and hint policy without publication or storage.
- `exec::testing_state` retains a separate directory-read rejection check;
  bounded JSON size/overflow policy consumes in-memory readers.
- Its native jj/Mercurial metadata-link acceptance requires `system-tests`;
  the supplied directory-link policy remains an ordinary test.
- `exec::baseline` checks empty-inventory measurement with native workers
  under `system-tests`. Ticket progression and exhaustion are covered by a
  bounded in-memory claim test, without child-process correctness watchdogs.

Build-budget supervision instead uses a scripted subtree, clock and wait
callbacks. Those cases verify deadline and cleanup decisions in process rather
than launching a native descendant to prove termination.

These native checks require writable owned project-local directories; process cases
also require the already-built helper/current test executable and native
process containment support. They need no external service, registry fetch,
credentials or shared mutable fixture. Temporary trees, cache generations
and subprocess outputs belong to the individual test and remain alive until
the synchronous operation and its cleanup finish.

Each scenario has a fixed small input/launch count and targets less than one
second after provisioning. This is an operational budget, not a correctness
deadline: the native listing/pipe round trips wait for completion rather
than interpreting ten- or thirty-second expiration as decoding or completion
evidence. CI job limits provide the outer safety bound, including mutation
runs; no in-test correctness watchdog remains active under mutation testing.
Production launches retain their configured supervision budgets. Native
acceptance is not a substitute for controlled policy coverage, nor are test
helper bodies counted as production coverage.

The direct stable-libtest acceptance validates its exact child selection
before executing the constructed command. A mutation that removes the filter
must fail before it can re-execute the entire test suite, including the
acceptance itself. A separate construction-only regression uses a synthetic
workspace and executable with no user arguments to check that the selected
child and `--exact` survive command construction without launching anything.
Selection-widening mutations can therefore be reproduced through argument
inspection, without executing the widened suite.

The once-only systemd relaunch policy is exercised with a supplied callback,
not the native relaunch adapter. A mutation that ignores the already-in-scope
marker must fail against that callback without starting another copy of the
test executable in a sibling systemd scope. Unmarked cases separately verify
one attempt and unchanged success, exit-code and refusal results.

### Mutation scope at native boundaries

The exhaustive score remains 100% of the retained population, with no flaky
verdict allowance. It is not a claim of mutation coverage for native acceptance
or every storage adapter. Tests can supply operations that fail during filesystem
metadata reads, link handling, removal, validation or cache publication. Owning cgroup tests use
the production registration and Drop lifecycle, with supplied creation, reaping
and removal operations. These tests exercise failure handling without changing
shared host state. Local, reasoned `gamma::skip` comments remain for concrete
native relaunch/PATH/environment and platform syscall boundaries.

Injected policy stays eligible, including the once-only relaunch guard, command
construction, directory synchronization error handling, executable permissions,
and lexical path normalization. Platform-only policies use compile-time `cfg`
blocks so an inactive platform branch is not offered as mutation coverage.
Native acceptance remains valuable but does not establish that excluded
syscall/storage failures were mutation-tested.

## Native command and storage acceptance

The non-default `system-tests` feature also selects narrow private native
acceptance cases in the command modules. These complement the existing
fake-Host CLI/session driver; they do not expand the default public API.

The additional boundary comprises:

- `commands::explain::tests::native_acceptance` and
  `commands::hints::tests::native_acceptance`: actual configuration,
  retained-report, campaign and hint generations, including provenance,
  guarded publication, conflicts and output failures.
- Feature-selected listing cases: project discovery, skipped-source
  diagnostics, population publication and discovery-list writer failures.
  Registry selection and JSON/text writer policy remain in-process.
- Feature-selected merge cases: native directory collection, report
  budgets, filename encoding and publication/collision handling.
  Freshness and gate matrices instead consume in-memory reports, and
  scripted directory errors inject the directory-kind decision.
- `commands::run::tests::native_resume_acceptance` and feature-selected
  artifact/configuration cases: persisted snapshots, journals, phase
  generations, workspace claims, teardown and published output files.
  Metadata timestamps, statistics, gates and configuration-value policy
  retain controlled in-process inputs.
- The suppression and unsuppression private `native_acceptance` modules:
  source generations, rollback and compensation under real workspace
  locks, publication conflicts and external symlink/junction rejection.
- Feature-selected verdict-log cases: native reopening, metadata errors,
  tail repair/truncation and read-only-handle failures. Retention byte
  accounting instead uses the production helper with an in-memory writer.
- The summary fixtures use native locks and two processes to observe a
  partial write, an independent conflicting lock probe, and exact final
  panel bytes. Forced timeout and unwind exercise termination and reaping.
  A second native handle must reacquire the lock after a writer failure.
  Clone/lock/write/unlock sequencing and error precedence on the shared
  append body are covered separately without storage.
- Direct helper parity executes the build-bound image and a separately
  compiled fallback. The ordinary resolver cases exercise selection
  without compiling or executing a helper; existing real helper consumers
  are not all gated by `system-tests`.
- The bounded report reader's native-handle case: real opening, directory
  rejection and write-only-handle errors. Byte limits and UTF-8 decoding
  have separate byte-slice tests.

These cases require writable owned native storage, file locking and the
platform's publication/synchronization operations. Discovery cases require
the provisioned Cargo/rustc environment. External-link cases require Unix
symlink support or Windows `cmd.exe` junction creation.

Each test owns its workspace, source/report/ledger generations, output
files and any external-link target directories. RAII retains those trees
until native handles and synchronous operations finish, then removes them.
No developer workspace, credentials or shared mutable fixture is used.

Storage/lock/link/journal scenarios target one second after provisioning;
Cargo discovery scenarios target tens of seconds. Matrices have fixed,
small case counts. These are operational budgets, not wall-clock
correctness assertions; CI job limits provide the outer safety bound.

Native generation, collision, rollback, external-byte preservation and
second-handle assertions remain real observations, not successful stubs.
The storage-free writer, clock, report-selection, merge-policy and
retention regressions remain independently selectable without
`system-tests`.
