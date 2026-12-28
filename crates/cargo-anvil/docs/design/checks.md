# Check Catalog

The catalog defines the checks exposed by `anvil-<check>` recipes and their
groups. Local and CI runs use the same recipes.
See [local.md](./local.md) for setup, toolchain selection, and configuration.
Supported repositories require **Rust and Cargo 1.95+**; repository and tool
requirements may be higher. Prerequisite validation does not currently enforce
that floor universally.

## 1. Groups and tiers

| Group | Checks |
|-------|--------|
| `pr-fast` | unique-target-names, fmt, clippy, cargo-sort, license-headers, ensure-no-cyclic-deps, ensure-no-default-features, deny-test-features, doc-build, readme-check, spellcheck, pr-title, deny (without advisories), unused-deps, udeps, external-types |
| `pr-test` | llvm-cov, doc-test, examples |
| `pr-msrv` | msrv-test |
| `pr-fuzzing` | bolero |
| `pr-mutants` | mutants-diff |
| `pr-miri` | miri (best-effort heuristic when changed `.rs` files appear to contain `unsafe`) |
| `pr-release` | release-dependencies (observation only) |
| `scheduled-test` | check-all-targets, llvm-cov, doc-test, examples, Bolero scheduled campaign |
| `scheduled-advisories` | deny, aprz, clippy |
| `scheduled-runtime-analysis` | miri, miri-tree-borrows, miri-strict-provenance, miri-race-coverage, careful, loom |
| `scheduled-exhaustive` | mutants-full, cargo-hack, bench |

`anvil-pr` runs all PR groups; `anvil` is its alias. `anvil-pr-slow` runs the
test, MSRV, fuzzing, mutation, and conditional Miri groups. `anvil-scheduled`
runs the scheduled groups, and `anvil-full` runs both tiers. Local groups run
sequentially; CI runs independent groups in parallel. Checks within a required
group run sequentially and a failure stops the group.

### Default CI platforms

GitHub uses Linux and Windows on x86_64 and ARM64. ADO uses Linux and Windows
x86_64. Exceptions:

- Fuzzing runs only on Linux.
- GitHub PR mutation campaigns run on Windows x86_64; the other three matrix
  legs report successful no-op contexts.
- Scheduled exhaustive checks run on Linux and Windows x86_64.
- Windows ARM runs tests without coverage measurement or upload.

Locally, recipes run on the host OS. See [github.md](./github.md) and
[ado.md](./ado.md) for runner configuration.

## 2. Checks by group

### `pr-fast`

| Check | Contract |
|-------|----------|
| `unique-target-names` | Rejects Cargo-reported filename collisions among uplifted workspace outputs. It always checks every workspace package because a target in a changed package can collide with a target in an unchanged package. |
| `fmt` | Runs pinned-nightly `cargo fmt` per explicitly selected workspace package through cargo-each, including root packages, regardless of impact. Non-member path dependencies are excluded. Local `--fix` applies the same scope. |
| `clippy` | Checks selected packages with all targets and features, locked dependencies, and warnings as errors. |
| `cargo-sort` | Checks dependency ordering and manifest formatting, preserving blank-line-separated dependency groups. |
| `license-headers` | Checks workspace license headers with cargo-heather. |
| `ensure-no-cyclic-deps` | Rejects workspace dependency cycles. |
| `ensure-no-default-features` | Checks the workspace's default-feature policy. |
| `deny-test-features` | Rejects denied feature requests on production dependencies and in the default features of publishable packages. |
| `doc-build` | Builds all-features documentation for selected packages without dependency documentation; rustdoc warnings fail. Local `--open` opens the result. |
| `readme-check` | Checks generated READMEs for publishable crates except `[package.metadata.ox-gen-readme]` opt-outs. Library/proc-macro rustdoc takes precedence over binary rustdoc. |
| `spellcheck` | Checks spelling across the repository root with cargo-spellotron, ignoring per-user configuration. Anvil manages the built-in technical vocabularies in `Cargo.toml` metadata; the repository owns `spellotron.toml` and its word lists. Planning notes report a leftover cargo-spellcheck `spellcheck.toml`, and a `.spelling` word list that no `vocabulary.word-files` setting Spellotron reads names (in `spellotron.toml` or the root `Cargo.toml`'s `[workspace.metadata.spellotron]` and `[package.metadata.spellotron]` tables, at the top level or in an override), as migration work. |
| `pr-title` | Validates `PR_TITLE`; skips when it is unset or empty. CI retrieves the current title and fails if a known PR's title cannot be read. |
| `deny` | Enforces dependency bans, licenses, and sources without consulting advisory databases. |
| `audit` | Explicit-only alternative for checking the lockfile against security advisories; not included in default groups. |
| `unused-deps` | Always checks workspace dependency inheritance; compiler-backed checks for unused/misplaced package dependencies use the required impact tier and include doctest evidence. Check-only by default; local `--fix` removes uninherited workspace catalog entries only. |
| `udeps` | Checks unused dependencies with all features, both for default targets and for all targets. This catches unused dev-dependencies and regular dependencies used only by tests, benches, or examples. |
| `external-types` | Checks exposed dependency types in selected libraries with a schema-matched nightly. Bin-only packages are skipped; tool/nightly incompatibility fails. |

`unused-deps` runs immediately before `udeps` in `pr-fast`, using the catalog's
`cargo-unused-deps` minimum. Uninherited paths to workspace members are
preserved without an allow-list. The recipe passes the required impact tier directly
with `--package-file`, or `--workspace` when impact is disabled, without a
PowerShell wrapper. An empty package file still runs the workspace inheritance
check; malformed or unreadable files fail before checks or fixes. The checker
resolves workspace package selectors without ambiguity when a registry
dependency has the same name and version.
`udeps` remains alongside it so the two complementary evidence models continue
to run in the mandatory PR group.

PR titles accept these forms:

```text
<type>: <description>
<type>(<scope>): <description>
<type>!: <description>
<type>(<scope>)!: <description>
```

Types are case-insensitive: `feat`, `fix`, `chore`, `docs`, `refactor`, `test`,
`build`, `ci`, `perf`, and `revert`. Additional lines of title content are rejected.

#### Test-only features

`just anvil-deny-test-features` runs the checker once for the whole workspace,
even when impact analysis selects no packages. To override its bundled policy,
commit `.anvil/deny-test-features.json`. See the
[`cargo-ensure-no-test-features` documentation](https://docs.rs/cargo-ensure-no-test-features)
for the default deny list, policy format, and exceptions.

### `pr-test`

| Check | Contract |
|-------|----------|
| `llvm-cov` | Runs selected tests through cargo-coverage-gate on the catalog nightly, with all features and with no default features. Measures released library/binary surfaces and enforces the collector's coverage policy. |
| `doc-test` | Runs doctest-capable selected packages with all features and default features, using locked dependencies. An empty capable set skips successfully. |
| `examples` | Builds and runs selected examples with all features. See [example options and exclusions](./local.md#examples). |

Coverage reports are `target/coverage/lcov-all-features.info` and
`target/coverage/lcov-no-default.info`. The local gate and CI uploads use the
same filtered reports. Zero thresholds disable their gates without skipping
tests; an all-zero/no-coverable selection can produce valid empty reports.
Windows ARM uses plain nextest without coverage measurement.

Coverage always measures the invoking compiler's native host, overriding Cargo
cross-target configuration. A non-host coverage target requires a native runner
or a repository-specific check.

Released-surface source validation covers every workspace member, including
packages outside the affected test set. Ambiguous or unsupported layouts fail;
see [cargo-coverage-gate's accepted layouts](../../../cargo-coverage-gate/docs/design/README.md).
Workspaces owning the `cargo-coverage-gate` package and binary use that checkout's
collector, bootstrapped in release mode to avoid retaining a separate debug build
alongside the instrumented test builds. This does not change the coverage test
profiles or thresholds. Other workspaces use the installed tool.

### `pr-msrv`

The declared root MSRV runs affected library/binary unit tests and integration
tests with all features and default features. Benches, examples, and doctests
belong to other checks. A root toolchain file does not suppress MSRV testing.
Without a root MSRV, the check skips. Setup installs the declared compiler when
needed; see [toolchain selection](./local.md#the-stable-rust-toolchain).

### `pr-fuzzing`

Bolero runs discovered libfuzzer targets on Linux with the catalog nightly and
release profile. Non-Linux hosts skip fuzzing, including its setup and
prerequisite validation; harnesses can still run as ordinary tests.
Adopters disabling Bolero's default features must enable `std` for libfuzzer.

```console
just anvil-bolero
just anvil-bolero scheduled
```

The default PR campaign uses 30,000 runs and seed 2027 per target. The scheduled
campaign uses 90 seconds per target and lets libfuzzer generate a seed unless
`BOLERO_RANDOM_SEED` is set. Campaign selection does not change impact scope;
the scheduled group supplies full-workspace scope.

Empty successful discovery skips. Invalid campaign names and failed target,
metadata, or harness discovery fail.

### `pr-mutants`

`mutants-diff` tests changed-line mutation sites against the resolved base,
including working-tree edits. It requires a locally available base ref.
Both mutation recipes require a 100% assertion-killed score and zero unresolved
flaky outcomes, then merge learned hints even after a failed campaign.
See [Gamma configuration and outcomes](./local.md#9-mutation-testing-with-cargo-gamma).

### `pr-miri`

`pr-miri` is a best-effort heuristic that brings the standard `miri` check
forward from scheduled builds into pull-request validation when a change appears
relevant to `unsafe` Rust code. It makes no guarantee of catching every
unsafe-adjacent change; `scheduled-runtime-analysis` remains the full-workspace
backstop. Pull-request runs do not set `cfg(anvil_miri_exhaustive)`, so tests
can select reduced inputs.

During `anvil-impact`, Anvil inspects `git diff --find-renames=100% -U99999` against
the merge base for `*.rs` files, strips diff headers and `//...` line comments,
checks for `\bunsafe\b`, and records `unsafe-rs-touched` (`true` or `false`) in
the impact directory. The scan is intentionally a lightweight text heuristic
rather than a Rust parser: it does not parse string literals or `/* ... */`
block comments, uses a large finite diff context window, and inspects only
tracked diff entries. Pure `.rs`-to-`.rs` file renames without content edits
intentionally do not trigger `unsafe-rs-touched` because renaming a file is not
a logic change.
When `unsafe-rs-touched` is `false`, `anvil-pr-miri` skips Miri locally and CI
skips the `pr-miri` job/stage entirely. Direct
`just anvil-miri` invocations and unscoped runs (`ANVIL_IMPACT=off`) always
execute Miri.

### `scheduled-test`

The group runs `check-all-targets`, the PR test checks, and finally the Bolero
scheduled campaign, all over the full workspace.

`check-all-targets` compiles each package independently with default features,
then with no default features. This catches dependencies accidentally supplied
by feature unification with other workspace members. All targets are checked,
including tests, examples, and benches, but none are executed by this check.

Targets requiring features must declare `required-features` or gate the relevant
code. Cargo skips targets whose requirements are disabled; libraries must build
with defaults disabled. Dependency defaults still apply. All failing packages
within a configuration are reported; a failed configuration stops the check
before the next one.

### `scheduled-advisories`

Cargo-deny runs all checks in this scheduled group, including advisories. In
`pr-fast`, it checks only bans, licenses, and sources. Direct `just anvil-deny`
runs all checks; `just anvil-deny --advisories false` selects the PR subset.
`cargo-audit` is available only through explicit `just anvil-audit` invocation,
not through the default groups or their prerequisite setup. Whole-catalog
`just anvil-setup` and `just anvil-validate-prereqs` still install and validate
its prerequisites; scoped `just anvil-audit-setup` is also callable. Cargo-deny's
scheduled advisory check provides the default RustSec vulnerability coverage
without duplicating scans or making newly published advisories block PRs.

`deny` and `aprz` check external policy, vulnerability, and dependency
risk data; `clippy` checks the selected compiler's lint set. Despite the group
name, failures are enforcing. APRZ uses `GITHUB_TOKEN` or an authenticated `gh`
CLI when available. Without either, it warns and proceeds unauthenticated,
which can exhaust GitHub's rate limit and wait for quota renewal.

### `scheduled-runtime-analysis`

All runtime analysis checks cover the full workspace. Checks run sequentially
within each platform job; executables within a Miri profile run concurrently.
The group enables `cfg(anvil_miri_exhaustive)` for adopter tests to use in its
four Miri profiles. Cargo includes the mode in its fingerprint.

If `CARGO_ENCODED_RUSTFLAGS` is present, including an empty value, Anvil
selects it and retains its existing arguments. Otherwise, Anvil selects
`RUSTFLAGS` and retains its existing arguments. Cargo does not merge this
environment source with `build.rustflags` or `target.*.rustflags`. Adopters
must put any required extra flags in the selected environment variable. Cargo
Careful and Loom keep their normal compiler environments. See
[Cargo's Rust flags precedence](https://doc.rust-lang.org/cargo/reference/config.html#buildrustflags).

Generated `Cargo.toml` lint configuration also lists
`cfg(anvil_miri_exhaustive)` in
`[workspace.lints.rust].unexpected_cfgs.check-cfg`. Rust 1.80 and later
therefore accept the cfg without an `unexpected_cfgs` warning. An adopter that
takes ownership of this lint assignment must keep the entry.

| Check | Contract | Per-test exclusion cfg |
|-------|----------|------------------------|
| `miri` | Runs all-features unit and integration tests under the catalog nightly's interpreter. Supports targeted local runs, concurrency control, and package/test exclusions. | `miri` |
| `miri-tree-borrows` | Tree Borrows aliasing checks. | `miri_tree_borrows` |
| `miri-strict-provenance` | Strict-provenance checks. | `miri_strict_provenance` |
| `miri-race-coverage` | Two seeds per day, rotated by day of month. | `miri_race_coverage` |
| `careful` | Runs all-features tests with debug-instrumented standard libraries. Its target directory identity includes the pinned compiler details and cargo-careful executable, so either change selects a fresh cache without running `cargo clean`. | — |
| `loom` | Runs declared Loom test targets through Nextest in release mode with all features and `cfg(loom)`. Independent tests run concurrently and report individual durations. An empty declared test target fails. | — |

For example:

```rust
#[cfg_attr(miri_tree_borrows, ignore = "exceeds interpreter memory budget")]
```

Adopter tests can keep pull-request Miri inputs representative while restoring
the full input set for every scheduled Miri profile:

```rust
#[cfg(any(not(miri), anvil_miri_exhaustive))]
let inputs = exhaustive_inputs();
#[cfg(all(miri, not(anvil_miri_exhaustive)))]
let inputs = representative_inputs();
```

See [Miri configuration](./local.md#5-miri-execution-customization) for supported
overrides. Loom harnesses must declare `loom` in `required-features`:

```toml
[[test]]
name = "concurrency"
required-features = ["loom"]
```

Loom tests run per package; ordinary tests are excluded. The Loom cfg is added
through Cargo's matching target flags so target-triple rustflags cannot hide it.
Matching target flags suppress Cargo's fallback to `build.rustflags`. Workspaces
using build-level flags must move flags needed by Loom tests into matching
target configuration, such as `target.'cfg(all())'.rustflags`.
An overriding `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` must also enable `cfg(loom)`;
compiling every test out is an error, not a successful check. A package declaring
Loom support without a matching test target fails. No Loom targets means a
successful skip. Anvil supplies no global exploration bound; each model must
bound its own search.

#### Miri workload scope

For Anvil itself, repeated substring scans of embedded pipeline and recipe text are
native/`cargo careful` contracts, not execution of the generated scripts. Expensive
instances have individual Miri ignores; artifact construction, rendering, and focused
recipe checks remain interpreted. Parser byte boundaries, Unicode handling, region
splicing, and in-memory update planning retain Miri coverage in every profile.
These exclusions do not disable native tests, mutation testing, or any unsafe/concurrency
tests in the workspace.

The planner's exhaustive resolver-failure, multi-deletion adoption, neighbor-order,
ownership-migration and cross-host policy scenarios run natively and under
`cargo careful`, rather than repeating complete parse/plan/settle cycles in every
Miri profile. Focused cache/error, lexical, adoption, TOML/JSON splicing and
in-memory planning tests remain interpreted. The TOML planner lifecycle remains
complete; the JSON lifecycle uses CRLF under Miri and all three newline forms
natively. Dedicated lexical and byte-boundary tests still interpret LF, CRLF,
bare CR and Unicode inputs.

Dependabot's large merge-policy and formatting matrices also remain native/
`cargo careful` contracts. Small block and flow patching round trips, including
BOM/Unicode/CRLF preservation, malformed input, alias cycles and completed-lookup
cache cleanup stay in Miri. Catalog-builder tests use a small nonempty catalog
instead of repeatedly cloning and hashing every embedded workflow; native tests
still verify the full built-in catalog. No Miri profile or workspace unsafe/
concurrency test is removed. The scheduled job target is under two hours on each
supported platform, measured across the complete job rather than interpreter-
reported per-test time.

### `scheduled-exhaustive`

- `mutants-full`: whole-workspace Gamma campaign with strict score/flakiness gates.
- `cargo-hack`: feature powerset compilation to depth 2.
- `bench`: all-features benchmark compilation without execution.

## 3. Execution and prerequisites

Each check can run independently. Groups and tiers validate required tools
up front; a missing prerequisite fails with setup guidance. Validation never
installs tools. See [setup](./local.md#3-tool-versions-toolchains-and-installation).

CI reports group-level status, with individual check output in the job log.
Check failures fail their group.

## 4. Scheduled scope

Scheduled groups run full-workspace checks regardless of the current diff.
They provide coverage and runtime results for untouched packages, fresh
external-service checks, time-budgeted fuzzing, and exhaustive checks omitted
from the PR tier. `anvil-full` also disables impact scoping for its PR checks.

## 5. Impact-scoping check → include mapping

Cargo-delta selects packages from the committed diff against the base.
`modified` contains changed packages; `affected` adds workspace dependents;
`required` also includes their workspace dependencies.

| Bucket | Checks | Behavior |
|--------|--------|----------|
| modified | ensure-no-cyclic-deps, ensure-no-default-features | Skip when empty; otherwise check the tool's normal workspace/input domain. |
| affected | clippy, check-all-targets, llvm-cov, doc-test, examples, msrv-test, mutants-diff, all Miri profiles, careful, loom, bolero, external-types, bench | Select affected packages; mutation testing further selects changed lines across the workspace. |
| required | doc-build, unused-deps (package analysis), udeps, cargo-hack | Include affected packages and their workspace dependencies. |
| unscoped | unique-target-names, fmt, cargo-sort, license-headers, readme-check, spellcheck, pr-title, deny, audit, unused-deps (workspace dependency inheritance analysis), aprz, mutants-full | Run regardless of impact. |

Formatting uses cargo-each to keep each rustfmt invocation within Windows
command-line size limits. It requires cargo-each during setup and prerequisite
validation, but does not require cargo-delta or impact analysis. Manifest sorting
and license-header checks also run over their full workspace/input domain without
impact analysis; they retain cargo-each for workspace toolchain selection. README
templates and spelling dictionaries can be repository-level inputs, so their
checks are unscoped.
`unique-target-names` is unscoped for a different reason: package impact
selection cannot omit unchanged packages whose targets may collide with targets
in a changed package.
Empty categories skip package-scoped work successfully. For `unused-deps`, an
empty required package file skips package analysis but still runs the workspace
dependency inheritance check. Invalid reports, unknown package names, and failed
metadata/discovery commands fail rather than silently skipping work.

Coverage currently receives `name@version` package selectors. A registry
dependency sharing both a workspace member's name and version can make that
selection ambiguous. Other Cargo checks use workspace exclusions or
source-qualified per-package selectors.

Dirty local trees snapshot the files on disk and produce the same package
selections as that content committed to a clean tree. `ANVIL_IMPACT=off`
disables scoping; `consume` reads an existing CI artifact. See
[impact controls and failures](./local.md#4-impact-scoping-via-the-anvil-impact-recipe).

## 6. Release validation

`just anvil-release-candidates` compares full-workspace versions and emits a
candidate report. Discovery is separate from code-impact analysis and does
not replace the advisory SemVer check.

`just anvil-release-dependencies` consumes that report and builds and tests
the packaged candidate archives. Both standalone recipes fail on errors.
`anvil-pr-release` observes archive validation without affecting the PR
verdict. Candidate discovery is a prerequisite, not a check.
See [release observations](./local.md#release-observations).
