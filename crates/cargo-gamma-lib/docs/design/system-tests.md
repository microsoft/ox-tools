# Gamma real-toolchain system tests

## Purpose and boundary

These tests observe interfaces that scripted process results cannot prove:
whether an embedded Rust project actually compiles, whether Cargo builds it
without a registry cache, whether public proc-macros produce compiler-hosted
diagnostics and harness markers, and whether those markers reach the real
campaign scheduler.

They are a provisioned system-test boundary, not ordinary algorithm tests.
Command construction, configuration resolution, flag precedence, and
scheduler policy remain covered by in-process tests with controlled inputs.
Replacing compiler acceptance with a successful scripted runner would remove
the assertion these system tests own.

The boundary comprises:

- `cargo-gamma-lib/tests/offline_builds.rs`: library/binary acceptance, a
  local package graph, and configured plus inherited compiler flags.
- The existing real-toolchain cases in `cargo-gamma-lib/tests/cli.rs` and
  `tests/session.rs`: command/campaign acceptance, including the public
  function/module resource-marker-to-scheduler path.
- `cargo-gamma-attrs/tests/diagnostics.rs`: a valid consumer and the exact
  macro identity/reason fragments for rejected consumers.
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
- The native cache-generation acceptance case in `tests/discovery/source_generations.rs`
  requires `system-tests` because it invokes Cargo metadata. Its supplied-source
  generation checks remain ordinary tests.
- `exec::workspace::tests::git_metadata_private_mirror_preserves_version_inputs_and_source_state`
  requires `system-tests` and native Git/Cargo. It uses an owned checkout and linked
  worktree, staged and unstaged version inputs, tags, and split-index state. The
  real build must observe those inputs, including source-local abbreviation and
  newline/attribute settings, including a configured `.git`-relative attributes
  file; successful scratch `git add` and ref updates must
  leave the source index and refs unchanged. Default, external explicit and
  in-repository explicit caches retain usable metadata after settled teardown and repeat the write
  isolation check after synchronizing with refreshed source inputs.
  The same fixture round-trips repeated and empty Git settings, mixed-case
  subsections, quotes, backslashes and control characters through native Git,
  exercising the batched configuration writer rather than only its text.
- A supplied reference-backend case rejects reftable before metadata publication.
  An ignored global `refStorage` entry must not reject a files-backed checkout;
  the conditional-global native fixture proves its version-aware builds remain valid.
  An owned native checkout initialized with `git init --ref-format=reftable`
  must return actionable refusal
  while its source index, refs and logical HEAD remain unchanged.
  This native fixture requires reftable initialization support, not `git refs migrate`;
  ordinary files-backed preparation continues to support Ubuntu 24.04's Git 2.43.
- A focused native preparation regression also builds with empty and missing
  configured attributes files, preserving Git's attribute observations and
  source metadata after successful scratch writes.
- A child with an owned global Git configuration exercises a source-specific
  conditional include. Preparation preserves its abbreviated version and CRLF
  dirtiness observations, and a real build and scratch writes succeed without
  changing source metadata or the parent process's configuration. The condition
  uses Git's resolved directory so Windows short-path aliases select it correctly.
  Its relative Cargo home contains a forced source-index override that must be
  refused before building; removing it restores successful version-aware builds
  and private scratch writes even though the caller and child directories differ.
- A child with empty `CARGO_HOME` uses an owned platform home outside the source
  and scratch ancestors. Its default Cargo configuration must refuse source-index
  routing; removing that entry restores version-aware builds and private writes.
- Supplied configuration discovery checks the native-home fallback and resolves
  the physical working directory before walking ancestors.
  Cleared captured home variables select the injected OS home, not a distinct
  parent home; its forced Git-routing entry must be found. A native child with
  empty home variables supplies an independent oracle for the OS lookup while
  another owned child gives its parent a different custom home.
  The feature also enables the native-home adapter's account/profile smoke
  test; its ordinary error and buffer-policy tests use supplied responses,
  including absence, without assuming that any particular uid exists.
- An owned non-Git source refuses a cache inside an unrelated checkout without
  changing that checkout's index or refs; an external cache still builds.
- An owned compiler fixture executes a proc macro that stages a scratch file.
  Cargo-restored index/config routing is removed at the compiler/replay boundary,
  leaving the source index unchanged while the private index records the write.
- Resume permits legitimate private index/ref writes, but rejects a missing
  retained repository or new routing in the captured Cargo home. Removing the
  routing restores version-aware builds and private writes. The same owned
  fixture checks nextest's effective launch home before it can start and accepts
  an existing private repository reached through a Windows case alias.
- Supplied resume inspections propagate the original I/O error at every Git
  discovery, physical-path and alternates boundary without launching later
  operations. The owned resume fixture also supplies an unavailable included
  Cargo configuration; both resume and nextest return its underlying read
  failure instead of panicking or launching tests.
- Native preparation cases preserve optional configured exclusions and accept
  Git's effective false promisor flags, including overridden earlier values.
  A test-child write case restores source routing through captured environment
  data and proves that the shared launch boundary still isolates scratch writes.
- An owned fixture requires native `cargo-nextest`, captures build-script Git
  overrides in binaries-only metadata, then uses the production replay path. Its tests retain an unrelated
  runtime input and successfully write the private index and refs without changing
  source metadata. Supplied metadata cases cover cleanup and malformed inputs;
  malformed listings return preparation errors before publishing metadata or a runner.
- A forced Cargo `[env].GIT_INDEX_FILE` is refused before a build. Removing that
  override lets an owned build script read the selected version and successfully
  stage scratch bytes and update a scratch ref without changing source metadata.
  The conditional-global fixture covers empty and populated Git templates.
  Source info files work without template-created directories, while template-only
  attributes and exclusions cannot change version inputs or prevent scratch writes.
  Native non-Git link publication and Git helper diagnostics require `system-tests`.
- The in-process Git metadata policy tests inject selected-worktree discovery,
  Git command results, filesystem checks, and private-file publication failures;
  they invoke no native Git or Cargo subprocess. A command-environment test also
  verifies that ambient Git storage-routing variables, `GIT_CONFIG` and `GIT_CONFIG_*`
  overrides, including case-insensitive Windows aliases, cannot redirect the
  private workspace metadata. Cargo include-parser cases supply both file bytes
  and path identities in memory, including aliases forming an include cycle.
  They retain later overrides after repeated or unrecognized include entries
  and propagate non-absence read and identity failures. The owned preparation
  fixture also requires included-file errors to return without panicking;
  private-file copying reports a blocked destination parent without changing it.
  An injected Cargo-home case distinguishes `HOME` from Windows `USERPROFILE`
  and retains nonempty explicit `CARGO_HOME` precedence, using the platform home
  for empty or unset values. A supplied relative-home case
  requires scanning the configuration selected from the Cargo child's directory.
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
parent Cargo cache. Public macro checks bootstrap the actual product macro
offline and locked, select its library from Cargo's JSON artifact stream,
and copy it into the owned consumer project.

No service, developer credential, browser, or network access is a consumer
prerequisite. An empty registry cache is a guarantee for the generated
consumer, not for bootstrapping the whole product from an empty cache.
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

The new build-acceptance target requires the non-default `system-tests`
feature, which enables the unsupported `internals` test facade:

```powershell
cargo test --offline --locked -p cargo-gamma-lib --features system-tests --test offline_builds
```

Pure materialization/flag checks can be selected independently:

```powershell
cargo test --offline --locked -p cargo-gamma-lib --features internals --test project
```

The existing Anvil native tests/coverage and runtime-analysis jobs provision
the compiler and run all features. They therefore retain the real acceptance
cases after this target split. No ordinary production/default feature gains
test helpers or a compiler dependency.

This repository's `.anvil/setup.just` also installs and validates its existing
pinned `cargo-nextest` for MSRV tests, which enable `system-tests`. This is a
prerequisite for both differential and full mutation baselines as well, so those
setup and validation recipes include it rather than relying on another job's
tool cache. These are repository-specific owned-file customizations, not a shared catalog change;
future Anvil setup proposals must retain that fixture prerequisite.

## Immutable inputs and owned outputs

Canonical sample inputs are checked-in Rust source literals, manifests,
configuration, and embedded runtime assets. The materializer copies source
bytes unchanged; source-location assertions keep their exact line/column
inputs. Specialized cases retain explicit local package/feature graphs.

Each system case owns its generated workspace, Cargo home where tested,
target directory, copied macro library, and campaign outputs. A writable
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

Spawn/build/artifact/copy failures remain explicit. Negative macro cases
require their expected public diagnostic fragments, and a positive consumer
prevents an unrelated compiler failure from being counted as correct
validation. Re-executed checks require exactly one passing child test; a
successful zero-test selection is a harness failure. Cold build and resource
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
- The summary append-error case: a second native handle must reacquire the
  operating-system lock after writer failure. Exact writer-error and
  unlock-error precedence are covered separately without storage.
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
