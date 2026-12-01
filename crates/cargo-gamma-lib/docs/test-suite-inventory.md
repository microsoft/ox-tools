# Cargo Gamma test-suite inventory

Scope: the eight `cargo-gamma*` workspace packages at revision
`114f899c6842806415dab96e6c492dfcb1b78b05`. This is a source inventory across
features and platforms, not a count of tests executed by any one CI job.

## What actually runs

Cargo metadata identifies **42 integration test targets**, in addition to
crate unit-test binaries and rustdoc examples. The runner is normally Rust's
libtest (or nextest running its tests). There is **not one Gamma test
harness**: several drivers sit underneath those runners. There is also a
second level: Gamma itself runs the *subject project's* test binaries, directly
or through nextest. Running a Gamma test under nextest and testing Gamma's
nextest backend are different operations.

| Package | Integration targets | What they exercise |
|---|---:|---|
| `cargo-gamma` | 2 | `binary` runs the Cargo-built executable; `manual` feeds documented commands to the real parser. `src/real_host.rs` also tests the process environment. |
| `cargo-gamma-lib` | 24 | Command dispatch, discovery, reports, instrumented source, campaigns, native build/storage/recovery/scheduling/sync, checkout agreement and Loom. Most targets require `internals`; some require `system-tests` or `loom`. Many private execution tests also live under `src/exec`, not `tests/`. |
| `cargo-gamma-engine` | 4 | Parsing, mutation discovery, source identity, text and comment corpus, and a live-workspace nesting-policy check. Much of the operator matrix is colocated with the implementation. |
| `cargo-gamma-attrs` | 2 | A consuming crate calls annotated items and inspects libtest markers; compiler-hosted cases check acceptance and that a rejected use identifies the right macro and reason. |
| `cargo-gamma-attrs-impl` | 1 | In-process macro parsing/expansion and agreement checks. |
| `cargo-gamma-rt` | 3 | Active/inactive guards, startup order and concurrency models; private tests also observe process-exit recording. |
| `cargo-gamma-process` | 3 | Captured pipes, process trees, faults and platform memory limits. Native tests have a Cargo-built child helper. |
| `cargo-gamma-unsafe` | 3 | OS process groups, signals, Windows job objects and Loom. Some tests deliberately terminate a child. |

### Drivers and data

| Driver | Inputs and observation |
|---|---|
| In-process unit, property and model tests | Supply Rust values, source strings, byte streams and recorded events. Bolero generates inputs for parsers and execution policy; Loom explores thread schedules. Miri is an interpreter for selected tests, not another fixture harness. |
| CLI as a library | `testing::run` takes arguments and a `Host`; `Sink`, broken/flaky writers and `Recorder` capture output, errors and events. This avoids starting the CLI. It does **not** make downstream Cargo calls, file access or campaigns fake. |
| Scripted execution | `with_compiler`, `with_binary_runner`, scripted supervision and supplied clocks drive decisions in-process. By contrast, `shell_workspace` supplies a real `/bin/sh -c` and `helper_workspace` supplies a real executable with `--gamma-step` directives. Both can exercise spawn, drain, wait and kill. A test named “scripted” is not necessarily in-process. |
| Compiler-backed fixtures | `tests/mutation_correctness.rs` includes checked-in modules in the integration binary: Cargo compiles them before testing and the tests exercise them without children. `tests/instrumented_compiles.rs` instead passes generated Rust to a real compiler. These prove different things: a compiled example is not evidence that arbitrary generated output compiles. |
| Real CLI, toolchain and campaign | `binary.rs` gets the actual executable from `CARGO_BIN_EXE_cargo-gamma`. `offline_builds`, proc-macro diagnostics and `session.rs` use disposable Cargo consumers. Campaigns can build an instrumented crate, run a baseline, launch mutants and inspect persisted verdicts. `native_*` cases also exercise locks, links, recovery and process containment. See the [system-test design](design/system-tests.md) for prerequisites and budgets. |
| Documentation, format and checkout contracts | Rustdoc compiles examples; `manual.rs` actually parses commands. Output tests compare generated reports to reviewed JSON/SARIF or an external schema. Checkout tests can instead compare source or documentation text; that is not equivalent to executing the promised behavior. |

The suite shares **source data** in several useful ways: neutral record
builders in `src/fixtures.rs`, local literals beside the assertion, the
engine's comment corpus, checked-in multi-file projects under `tests/fixtures`,
embedded runtime sources, and golden outputs. `tests/support/project.rs`
materializes file lists into an owned directory; system cases can give Cargo
its own home, target, configuration and offline dependency graph. This is
appropriate when the files are the output under test or Cargo must consume a
real project. It is unnecessary input setup for flag precedence or scoring.
Checkout-policy tests are a separate category: they read the repository itself.

**Executable data is less consistent.** The process crate's build script
exposes an exact Cargo-built helper path (`CARGO_GAMMA_PROCESS_HELPER`).
The library's `testing::helper_binary_path` instead writes embedded source,
runs `rustc` on first use and publishes a version-named executable in a
shared work directory. Its staging and rename are distinct from the bug's
private executable copy. `instrumented_compiles::guard_crate` builds a stub
under a PID-named directory; `tests/support/macros.rs::macro_artifact` runs
`cargo check` to locate an already-required proc macro. A `OnceLock` amortizes
work within one process, not across nextest's test processes.

## Process census

**Two parent tests copy their own test executable, name it `cargo-gamma` and
execute the copy.** They are `exec::measure::tests::gamma_executable_measurement_starts_the_shared_capture_generation`
and `exec::workspace::tests::the_real_gamma_executable_derives_captures_and_interposes_each_outer_wrapper_shape`.
The second runs four outer-wrapper configurations against one copy. Neither
copy is the shipped CLI.

**68 named parent tests traced to launching their own harness** (including
the two copies). The count follows `current_exe()` and the `argv[0]`
equivalents through local helper callers, counting each parent once. It
includes platform/feature-specific parents and `--list`; it excludes child
entry points counted merely for being selected, helper grandchildren, and
uses of the executable path only to locate a directory. It is a source count,
not the number of process launches.

| Package | Parents identified | Purpose |
|---|---:|---|
| `cargo-gamma-lib` | 33 | 30 under `src`, 3 under `tests`. `exec/workspace` accounts for 14 (environment, Cargo selection/flags, cache paths, umask, wrappers and output bounds); `exec/verdict` 5 (pipes, inherited settings and real libtest behavior); `exec/build/invoke` 3. One each in `ci/summary`, `diag/bundle`, `discover/survey`, `elements/publication`, `exec/copy`, `exec/measure`, `exec/test_listing` and `paths`. Integration parents: one offline flags case and two resource/macro cases in `session`. |
| `cargo-gamma-rt` | 14 | Constructor-time environment, early guard failures, guard selection, observations written or sealed at exit. |
| `cargo-gamma-unsafe` | 11 | Six interrupt tests, four `src/job` tests and one integration parent; isolate fatal signals, process-wide Windows settings, job termination and handle accounting. |
| `cargo-gamma-process` | 7 | Interrupt/quit and one-way registry state, concurrent pipe draining and a macOS allocator child. |
| CLI, engine, public macros | 1 each | `real_host` environment, backtrace initialization, and `consumer` listing of compiler-generated resource markers. |
| `cargo-gamma-attrs-impl` | 0 identified | No self-launch found. |

**Starting any process is a larger category.** Even before following campaigns,
there are at least **82** process-using parents: the 68 above, five distinct
real-CLI parents in `binary.rs` and nine distinct Cargo/compiler parents in
`attrs/tests/diagnostics.rs`. As an indication of the indirect surface, 44
named tests in `session.rs` call `session`, `session_on` or `session_on_with`
directly. Not every invocation reaches a build: rejecting an invalid command
can stop before that point. In `exec/sweep.rs`, 11 test bodies call `harness`,
three call `harness_n` and 22 call `helper_harness`; constructing a workspace
is not itself executing it. Do not add these figures or count `Command::new`
matches as subprocess tests. Some commands are only inspected, some effects
are injected, and one real campaign can launch many children.

## The reported failure

[Bug 8254289](https://o365exchange.visualstudio.com/O365%20Core/_workitems/edit/8254289)
records a [Linux ARM MSRV failure](https://github.com/microsoft/ox-tools/actions/runs/45603149064/job/139168335170#step:7:22698)
on Rust 1.97.1. The copy succeeded; starting it returned OS error 26,
`ETXTBSY`, before the child could check anything. The report does not identify
who held the executable writable, establish a failure rate or demonstrate a
production failure. This inventory does not reproduce the ARM incident.

The filename is the reason for the copy: `exec/rustc_wrapper.rs::wrapper_path_with`
recognizes the `cargo-gamma` file stem. The measurement child calls real Cargo
metadata with `RUSTC_WRAPPER` cleared, injects a compiler and checks that the
capture location exists before preflight and measurement yields a build.
It is **not** testing whether Linux can execute a newly copied file, or
whether the production wrapper entry point works. The parent only checks
exit status: a stale `--exact` selector can successfully run zero tests. The
child also returns normally when its marker is absent. This is an independent
false-pass risk, not the explanation for `ETXTBSY`. The resource tests'
`support/child_test.rs` explicitly checks for one completed test.

## Conformance and proposed work

The repository has no standalone Gamma test-writing skill. Its applicable
review rubric is [code-review/test-review.md](../../../.github/skills/code-review/test-review.md);
the other repository skill is about Anvil adoption. The active Rust testing
instructions require process- and filesystem-free unit tests, prebuilt shared
executables, runner independence and narrowly scoped Miri ignores. The review
rubric is stricter for ordinary integration tests too: no subprocesses; keep
genuine system acceptance separately designed and provisioned. Moving a test
from `src` to `tests/` without changing its job does not resolve both rules.

| Finding | Recommended change |
|---|---|
| The two renamed unit harnesses couple policy to the filesystem and OS loader. The wrapper test's name implies stronger coverage than it supplies. | Supply the wrapper identity to the capture decision and measurement setup. Assert that preflight sees a **fresh** generation, not merely a configured path; cover absent/self/distinct wrappers with supplied values. For executable wiring, use the actual Cargo-built CLI in the existing binary system suite. |
| `workspace::run_child` avoids changing the parent's environment, but uses another copy of libtest even to choose `$CARGO` or precedence among flag strings. Shell/helper-backed `sweep` and `verdict` matrices can likewise run real processes to test a decision. | Pass an environment lookup and scripted execution results to the production decision. Test command arguments, parsed output and verdicts directly. Keep separate native witnesses for libtest's actual listing, pipe inheritance, pre-main/exit hooks, signals and kernel termination; in those tests a mock would remove the assertion. |
| Fixture setup builds shared prerequisites during tests. A process-local cache changes the cost with the runner. | Prepare shared helper, guard and macro artifacts before starting the runner and pass exact immutable paths. Keep target/toolchain selection explicit. Still compile the *subject* during system tests when compiler acceptance is the contract. Do not share writable subject projects. |
| In `process/src/faults.rs`, the dropped-guard test sleeps; its neighbor already uses `ripe_at`/`fired_at`. In `lib/tests/session.rs` the resource fixture polls for a peer and sleeps to infer overlap. | Advance supplied instants for the fault; use an explicit reached/release protocol and the controlled scheduler for ordering. A last-chance watchdog is not evidence of correct ordering and must not catch mutants. |
| `lib/tests/units.rs` excludes the entire target from Miri, including pure identity and compile-time trait checks. `session.rs` reports a nextest-dependent case as passed after printing a message and returning when nextest is absent. | Keep pure tests available to Miri, ignoring only incompatible cases with reasons. Select native cases in a provisioned tier and fail that tier on a missing prerequisite; do not treat a green ordinary or nested run as proof the case ran. |
| `checkout/doc_regressions.rs::issue_030_the_guard_does_not_allocate` searches for `AtomicU32` and absence of `env::var`; neither proves allocation behavior. `reference.rs::every_option_names_its_own_help_heading` parses Rust declaration text. | Test the allocation contract with an appropriate isolated observation if required; otherwise remove the proxy. Inspect clap's resulting help groups, not struct spelling. Keep golden comparisons of **generated output** and examples actually passed to the parser. |
| `testing::cache_home` implicitly selects a private home with `cfg!(test)`; `workspace::default_campaign_base` can therefore take a different path in a unit build without the caller selecting a mock. | Keep cache isolation, but supply the private location explicitly. Exercise production default resolution with controlled inputs; do not let an ordinary test build silently opt out of it. |

**Phase 1: contain the observed failure only.** Prefer replacing the
measurement parent/child directly if feasible. If CI needs immediate relief,
quarantine only that parent on the affected Linux ARM configuration, link the
bug, and record a named maintainer before landing the quarantine. Lost
coverage: capture-generation initialization before preflight on that lane.
Keep an explicit way to run it for diagnosis. Restore required coverage when
the deterministic ordering test and real-binary witness pass on ARM MSRV.
Do not disable the sibling, the whole package or the MSRV lane without
failure evidence. Retries, sleeps and a successful rerun do not fix this.

**Phase 2: separate policy from system acceptance.** Start with the two
renamed harnesses, then the high-fan-out environment and fake-binary drivers.
Reuse existing injected effects rather than inventing a universal framework.
Give every retained process test a specific OS/compiler assertion, a prepared
artifact, an owned workspace when needed, and an explicit suite selection.
The ordinary policy suite should work under both Cargo test and nextest
without spawning or relying on their isolation. Run the native witnesses on
their supported platforms, including the reported ARM MSRV lane; preserve
the in-process property, Miri and Loom coverage separately.

### Phase 2: how native tests get their executables

Folo's useful distinction is **who owns the executable**. Its
[test recipe](https://github.com/folo-rs/folo/blob/10c09ff46614eefb38ba2b154705276757b8aabc/justfiles/just_testing.just#L152-L161)
prepares `cargo-bench-history-faker` and, on Windows, `dure-test-helper`.
It passes their paths to nextest as `CBH_FAKER` and `DURE_TEST_HELPER`.
The [artifact selector](https://github.com/folo-rs/folo/blob/10c09ff46614eefb38ba2b154705276757b8aabc/scripts/build/CargoExecutable.psm1)
reads the named executable from Cargo's JSON output rather than guessing a
`target/debug` path. This is a property of the prepared run, not of every
Folo invocation: for example, [Dure's locator](https://github.com/folo-rs/folo/blob/10c09ff46614eefb38ba2b154705276757b8aabc/packages/dure-test-helper/src/locate.rs)
builds on demand when the variable is absent. Gamma should adopt the handoff,
**not** the fallback.

| What the Gamma test needs to prove | Which executable to use |
|---|---|
| Capture-generation ordering, wrapper selection, or interpretation of child output | None. Supply the identity, result or bytes in-process. Prebuilding a renamed harness would preserve the wrong design. |
| The shipped `cargo-gamma` accepts Cargo's arguments, acts as a wrapper, or returns the correct process status | Use `CARGO_BIN_EXE_cargo-gamma` from the CLI package's integration target. Cargo already supplies the right binary; no locator or helper package is needed. |
| Pipes, descendant lifetime, or termination under the OS | Start with the process crate's [existing Cargo-built helper](../../cargo-gamma-process/tests/support/README.md). Replace `testing::helper_binary_path`'s first-use `rustc` build for remaining native scenarios. Only if several packages need a separate binary, use a nonpublished test-only package like [Dure's](https://github.com/folo-rs/folo/blob/10c09ff46614eefb38ba2b154705276757b8aabc/packages/dure-test-helper/Cargo.toml), not a new binary shipped with Gamma. A probe of real libtest behavior still needs a real libtest binary, not a helper that prints a plausible transcript. |

For a cross-package helper, the native test entry point should build it once
with the lane's locked toolchain for the machine that will execute it, select
its Cargo artifact, and supply its absolute path **before** starting either
`cargo test` or nextest. Report a missing or invalid prerequisite with the
preparation command; never search `PATH`, silently skip the case, or compile
on first use. Wire this into the native MSRV and coverage invocations that
select those cases, not into pure tests. Apply the same division to the
prebuilt guard library and host proc macro: pass their library artifact paths,
but still compile the *generated subject* when compiler acceptance is the test.

The path must remain usable until the last child exits. A job-private target
directory already meets this need if nothing else rebuilds or cleans it.
Where preparations overlap, Folo's [faker ownership design](https://github.com/folo-rs/folo/blob/10c09ff46614eefb38ba2b154705276757b8aabc/packages/cargo-bench-history-faker/docs/implementation.md#executable-ownership)
shares intermediate build files but gives each preparation its own final
output directory. Adopt that split only for shared build trees; let the runner
clean its output after its consumers finish. A useful acceptance check is to
prepare A, prepare B, then launch A from a different working directory. That
tests both path and lifetime without trying to reproduce `ETXTBSY` by timing.

Finally, keep a retained helper's protocol smaller than libtest. Dure's
[scenario fixture](https://github.com/folo-rs/folo/blob/10c09ff46614eefb38ba2b154705276757b8aabc/packages/dure/tests/fixture/command.rs)
names the operation and owns its arguments; its child can announce readiness
and wait for explicit input. For Gamma's native pipe or descendant tests,
wait for a child-owned ready signal, perform the action, and assert on the
observed output or termination. An unknown mode should fail. This avoids
sleep-based ordering and the successful zero-test `--exact` selection without
turning the helper into another implementation of Gamma's scheduler.
