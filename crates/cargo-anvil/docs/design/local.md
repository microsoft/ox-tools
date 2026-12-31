# Local Recipe Surface

Anvil generates `just` recipes used both locally and in CI. Start with
`just anvil-pr` for PR checks, or select a group or individual check.
See [checks.md](./checks.md) for the catalog and
[updates.md](./updates.md) for generated-file ownership.

## Requirements

The supported floor for repositories using the recipes is **Rust and Cargo
1.95 or newer**. The selected compiler must also satisfy the repository and
installed tools' own requirements. Building cargo-anvil from this source tree
requires the workspace's declared Rust version, currently 1.97.

The recipe validators currently check toolchain availability and workspace MSRV
compatibility, not a universal Rust/Cargo 1.95 minimum. Passing prerequisite
validation with an older compiler does not make that configuration supported.

Local execution also requires rustup and **just 1.53.0+**. PowerShell 7+
(`pwsh`) is needed for container commands and as the recipe interpreter on
Windows.
Non-container recipes use portable Just logic and Cargo tools. Impact analysis
uses cargo-delta. Setup installs catalog tools and Rust components; install the
prerequisites needed by the selected recipes before invoking them.

When adopting Anvil 0.34.0, check `just --version` in the same environment
that runs the recipes. If it reports 1.51.x or 1.52.x, upgrade Just before
running the regenerated recipes. For a Cargo installation, use
`cargo install --locked --version ">=1.53.0" just`.

## 1. File layout

| Path | Purpose |
|------|---------|
| `Justfile` | Imports `.anvil/anvil.just` through a managed region; other content belongs to the repository. |
| `.anvil/anvil.just` | Recipe entry point and `anvil` alias for `anvil-pr`. |
| `.anvil/checks.just` | Individual checks, impact analysis, and developer commands. |
| `.anvil/groups.just` | Check groups and PR/scheduled/full tiers. |
| `.anvil/helpers.just` | Private recipes and shared definitions. |
| `.anvil/setup.just` | Cargo tool minimums, nightly pins, setup recipes, and prerequisite validation. |
| `.anvil/container.just` | Container commands and helpers; optional when a derived catalog removes container support. |
| `.anvil/container/` | Container image definition. |

Generated recipe files are tool-owned. The top-level `Justfile` and container
`Dockerfile` have managed regions, leaving room for repository-specific content.
See [containers.md](./containers.md) for container configuration.

## 2. Recipe layers

```console
just --list
just anvil-clippy
just anvil-pr-fast
just anvil-pr-slow
just anvil-pr
just anvil-scheduled
just anvil-full
```

Individual checks compose into groups, then tiers. `anvil-pr-slow` runs the
test, MSRV, fuzzing, mutation, and conditional Miri groups sequentially.
CI can run those groups in parallel. Scheduled groups and the scheduled/full
tiers always cover the full workspace; expensive PR checks use impact scoping.
Lightweight formatting, manifest sorting, and license-header checks always run
over their full workspace/input domain, including for an empty impact set.

`just --list` shows checks, groups, tiers, development commands, setup, and
container commands. Scoped setup and validation recipes are hidden from the
listing but callable:

```console
just anvil-clippy-setup
just anvil-pr-fast-setup binstall
just anvil-pr-validate-prereqs
just --show anvil-clippy-setup
```

Required groups and tiers validate their prerequisites up front. Validation
is read-only and reports how to install missing tools; it does not run setup
automatically. Release observation prerequisites are not part of that gate.

Tiers execute natively. To use the generated Linux container explicitly:

```console
just anvil-container just anvil-pr
```

## 3. Tool versions, toolchains, and installation

### Setup and version policy

```console
just anvil-setup
just anvil-setup binstall
just anvil-setup --no-upgrade
just anvil-setup binstall --no-upgrade
just anvil-validate-prereqs
```

Setup can target a check, group, tier, or the whole catalog. The default
`install` backend builds tools from source; `binstall` tries prebuilt binaries
and falls back to source builds. Setup bootstraps cargo-binstall if needed.
GitHub setup uses `binstall`; ADO uses source installation.

Cargo tools use inclusive catalog minimum versions (`>=X.Y.Z`). `anvil-setup`
is the primary mechanism for users to install and upgrade catalog tools, so
initial and repeat runs behave consistently: by default, setup runs
`cargo install` or `cargo binstall` with `--locked --version ">=X.Y.Z"` even
when an installed version already satisfies that minimum, upgrading local tools
to the latest matching crates.io release (Cargo and cargo-binstall skip
reinstalling when the latest release is already installed). Pass `--no-upgrade`
to skip installation whenever an installed version already satisfies the
minimum; generated CI workflows use that mode to preserve warm caches because
any cached version at or above the minimum is acceptable in CI, and it also
avoids registry lookups on offline runs. When a tool is missing or below the
minimum, both modes install the latest release matching `>=X.Y.Z`, so fresh or
outdated environments can adopt newer tools without waiting for a `cargo-anvil`
release. This policy assumes catalog Cargo tools generally remain
backward-compatible, except where a tool is coupled to a pinned nightly's
unstable schema (see [Nightly pinning](#nightly-pinning)). `cargo install` does
not filter candidates by `rust-version`, so a source install using an older
workspace toolchain can fail if a newer tool release raises its MSRV.

Minimum versions are recorded in `.anvil/setup.just`. Unlike SHA-pinned actions
and bootstrap binaries and date-pinned nightlies, `>=` resolution installs the
latest matching crates.io release on every default setup run (and on cold or
outdated `--no-upgrade` runs); `--locked` locks that resolved release's
`Cargo.lock`. Bootstrap utilities such as cargo-binstall are not covered by that
catalog policy. Setup recognizes cargo-binstall either from Cargo's install inventory or from an explicitly supplied prebuilt
executable path. The generated container uses the latter for its pinned binary,
and setup invokes that exact path rather than relying on Cargo subcommand
discovery through `PATH`.

When `binstall` fails, including under Cargo `[source.crates-io] replace-with`
redirection, setup falls back to `cargo install` so Cargo's native source
replacement is honored.

Generated recipes use no unstable Just features. Variadic container commands
retain their whitespace-delimited string contract, and repositories do not need
to enable unstable mode for the generated import.
Container images compile Cargo tools with current stable Rust, while repository
components and checks continue to use the selected workspace toolchain. The
MSRV group still installs and tests the declared minimum separately.

### System prerequisites

Spellcheck setup installs or upgrades cargo-spellotron to the latest release at
or above the catalog minimum; `--no-upgrade` preserves an already-satisfied
installation. A source build needs a C compiler, the same one ordinary Rust
linking uses.

Repository-specific native libraries and services must be provisioned by the
repository's own setup; local and self-hosted environments remain responsible
for their system packages.

### The stable Rust toolchain

Checks without a dedicated nightly or MSRV select their compiler in this order:

1. Caller-provided `RUSTUP_TOOLCHAIN`.
2. A root `rust-toolchain` or `rust-toolchain.toml`, interpreted by rustup.
3. Root `[workspace.package].rust-version`, or root `[package].rust-version`.

No selection means Cargo uses its default toolchain. Toolchain files retain
rustup's native behavior, including lookup from each command's working
directory; nested toolchain files can therefore affect commands.

With the root-MSRV fallback, every workspace member must declare or inherit a
`rust-version` no higher than the root value. Correct inconsistent declarations
or select the compiler explicitly. Cargo tools are independent applications
and install with the Cargo available to the setup caller; workspace toolchain
selection applies when checks compile or analyze workspace code.

`anvil-msrv-test` separately tests the root MSRV even when a toolchain file
selects a newer compiler. Without a root MSRV, setup, validation, and execution
are successful no-ops. Environments substituting an internally built compiler
must expose it through rustup under the declared public version.

### Nightly pinning

Nightly checks use catalog pins from `.anvil/setup.just`. The general nightly
supports formatting, coverage, unused-dependency checks, Miri, careful, and
Bolero. External-types has a separate nightly matched to its rustdoc JSON schema.
A newer installed external-types tool can pass version validation yet fail
execution if its schema is incompatible with that nightly pin.

## 4. Impact scoping via the `anvil-impact` recipe

`just anvil-impact` computes package impact against the merge base of `HEAD`
and the selected base ref. Scoped checks invoke it automatically and wait for
the package lists and unsafe-code flag before reading them, so no preexisting
impact files are needed in local compute mode. CI publishes the results for
group jobs to consume.
[Check buckets](./checks.md#5-impact-scoping-check--include-mapping)
determine which package set each check uses.

### Scope controls

| `ANVIL_IMPACT` | Behavior |
|----------------|----------|
| Unset | Compute or reuse impact for the current checkout. |
| `off` | Run full-workspace checks without impact analysis. |
| `consume` | Read a previously produced impact cache; missing required files fail. |

Other nonempty values fail before checks run. Scheduled groups and the
scheduled/full tiers set `off` automatically.

Local runs with tracked edits, staged edits, deletions, renames, or non-ignored
untracked files snapshot the current filesystem and compute fresh package
selections through cargo-delta's managed impact mode. An empty impact set skips
scoped package work successfully; unscoped checks still run, including the
unused-deps workspace dependency inheritance check.

GitHub Actions and Azure Pipelines impact jobs require clean checkouts and fail
if tracked or non-ignored untracked content is present. `consume` mode continues
to trust only the downloaded clean cache.

### Base ref and failures

The shared base resolver uses `BASE_REF`, then `SYSTEM_PULLREQUEST_TARGETBRANCH`
(ADO), then `GITHUB_BASE_REF`, then `origin/main`.
CI target branch names resolve to remote-tracking refs under `origin`.
The ref and enough history to resolve its merge base must exist locally;
recipes do not fetch. Cargo-delta 0.5.1 or newer selects every current workspace
package in all three impact tiers when baseline Cargo metadata fails, logs a
warning, and retries the failed baseline snapshot on subsequent invocations
rather than caching it. A merge base without a root workspace manifest also
selects all current packages. Current-workspace metadata failures, Git errors,
and baseline worktree cleanup failures still stop the check.

The current checkout's selected Rust toolchain is also used for metadata in
delta's temporary baseline worktree, so an older baseline toolchain file does
not trigger a separate toolchain installation. Baseline checkouts skip Git LFS
smudging. Cargo-delta owns worktree creation, snapshot generation, cache
freshness, and cleanup; Anvil does not maintain another snapshot cache.

Malformed impact data, unknown package names, and failed metadata or discovery
commands are errors, not empty selections.

### Package files and snapshot cache

CI computation writes package files under `target/anvil/impact/` for artifact
publication. Local computation writes the same files directly under
`target/anvil/impact-invocations/<invocation-id>/`, isolated from other Just
invocations and the CI artifact path:

| File | Meaning |
|------|---------|
| `modified.packages` | Modified workspace package specifications. |
| `affected.packages` | Modified packages plus their workspace dependents. |
| `required.packages` | Affected packages plus their workspace dependencies. |
| `unsafe-rs-touched` | `true` or `false`: best-effort heuristic indicating whether changed `.rs` files appear to contain `unsafe` (`git diff --find-renames=100% -U99999` against the merge base, stripping diff headers and `//...` line comments; pure `.rs`-to-`.rs` file renames without content edits intentionally do not trigger the flag because renaming a file is not a logic change; scheduled runtime analysis remains the full backstop). |

Each package file is directly consumable by cargo-each. An empty file is an
explicit successful no-op for scoped checks. Dependent recipes start only after
all impact outputs succeed. The local invocation path is known while Just
evaluates recipe arguments; no selector files, publication copies, or runtime
wrappers are needed. The invocation id defaults to the Just process id and is
inherited by nested invocations. Local impact files remain until `target/` is
cleaned; they are not an impact-result cache and are recomputed on each
invocation.

Cargo-each 0.9.0 or newer resolves these portable name/version inputs against
workspace members. Cargo-facing commands use `{cargo-specs}` in once mode and
`{cargo-spec}` per package or target, preserving the exact Cargo metadata IDs
so a workspace member remains unambiguous when a dependency has the same name
and version. Untouched full-workspace selections use `--workspace`;
filtered selections use explicit member IDs, and empty selections run nothing.
Coverage-gate uses `{packages}` because its own selector interface accepts
workspace names and name/version specifications, not Cargo metadata IDs.

Cargo-delta caches baseline and current snapshots under the Cargo target
directory's `cargo-delta/`. Its embedded keys include checkout content,
configuration, workspace identity, and tool version. Repeated tier calculations
reuse matching snapshots, including for unchanged dirty trees. Compute mode
requires cargo-delta even on a snapshot cache hit; `off` and `consume` do not.
Delete that snapshot directory to force snapshot regeneration.

In consume mode, `ANVIL_IMPACT_INPUT_DIR` selects another read-only cache
directory, using an absolute path or a path relative to the recipe's working
directory. All three package files and `unsafe-rs-touched` are required. The
override is ignored outside consume mode. Container execution rejects a
consume-mode directory override because it names a host path.

## Release-candidate discovery

`just anvil-release-candidates` emits one JSON document to standard output.
It does not create a report file. Diagnostics go to standard error; a failed
discovery exits nonzero without emitting a report. Callers may inspect, capture,
pipe, or save the JSON.

Discovery compares effective Cargo versions for every current workspace member
with a Git baseline. It includes saved, uncommitted manifest edits and honors
workspace inheritance. It does not use impact scope. No group schedules it as a
separate check; advisory archive validation runs it as a prerequisite.

Discovery shares impact's override order: `BASE_REF`, the ADO PR target, then
the GitHub PR target. With no override, both default to `origin/main`; only
discovery falls back to `origin/master` if `origin/main` is absent. The baseline
must exist locally and is resolved once to an exact commit, not a merge base.
A publishing caller can set `BASE_REF=HEAD^`; no PR context is required.
Discovery reads the baseline in a temporary detached worktree with the selected
toolchain. Like impact,
discovery uses `RUNNER_TEMP`, then `AGENT_TEMPDIRECTORY`, then the OS temp
directory. It removes the worktree before emitting the report. A missing
baseline workspace manifest means an empty inventory; invalid existing manifests
fail.

Packages with `publish = false` are excluded. Unrestricted publication and
nonempty named-registry lists qualify. Matching uses the exact Cargo package
name: a move is not a new package, but a renamed package is. Newly added
publishable packages qualify, as do existing publishable packages with a
stable version increase or a version change involving a prerelease. Removed
packages, unchanged versions, and build-metadata-only changes do not qualify.
A decrease between stable versions fails with the package and versions.
Enabling publication alone does not qualify an existing package.

The report is a JSON array of candidates, or `[]` when nothing qualifies.
Each candidate contains `name`, workspace-relative `manifest_path`,
`old_version`, `new_version`, and `classification`.

A package absent from the baseline is `new` and has a null `old_version`.
For an existing package, `classification` describes the version transition,
not proven API compatibility. Any qualifying change involving a prerelease
is `breaking`, regardless of precedence. For example, `1.2.3-beta` to
`1.2.3-alpha` qualifies. Stable transitions are `breaking` for a major change,
a minor change under `0.x`, or a patch change under `0.0.x`; other stable
increases are `compatible`.

Discovery does not validate package contents, API changes, dependency
availability, or registry publication state. It does not sort candidates,
define consumer subsets, propagate candidates through dependencies, or
determine publishing order.

## Release dependency validation

`just anvil-release-dependencies` uses a shared discovery prerequisite. Ark
writes the full JSON array to `target/anvil/release-candidates-<just-pid>.json`
once per Just invocation. Each dependent check reads that file; concurrent
invocations use distinct paths. An empty array succeeds without packaging.

Install Ark with `just anvil-pr-release-setup`. Both release recipes are
plain Just commands that run Ark with Anvil's selected toolchain from the
workspace root. Archive validation always passes `--registry crates-io`;
it does not infer a publish destination or filter out named-registry packages.
Ark packages the candidates together and runs the tests shipped in each
archive with all features, no default features, and default features.

Neither standalone recipe publishes anything. Both return a nonzero exit
status on failure.

## Release observations

`anvil-pr` includes `anvil-pr-release` in observation mode. The group invokes
`anvil-release-dependencies` without propagating its failure. If discovery
fails, archive validation does not start. Run the standalone recipe for a
strict exit status; Ark and Just report failures in the command output.

Full-catalog setup (`just anvil-setup`) installs Ark for the release check.
The normal PR setup and prerequisite gate do not require Ark. Configured CI
runs release observations on each PR runner platform, independently of impact
analysis, and keeps the outcomes in the job logs rather than posting a PR
comment.

## 5. Miri execution customization

Miri setup installs its pinned nightly components and prepares the sysroot.
Initial preparation can require registry access. A setup failure fails the
calling check/group/tier setup as well.

Miri runs all-features library and binary unit tests and integration tests.
The selected package scope compiles together once, preserving workspace feature
unification, and Cargo's JSON artifact stream is handed to cargo-each.
Executables run from their owning package roots concurrently, with one worker
per logical processor by default, limited by the executable count. Set
`ANVIL_MIRI_JOBS` to a positive integer to limit memory use. Each executable's
output is labelled and replayed in deterministic artifact order; failures are
aggregated after all executables finish. Successful runs remove the PID-scoped
artifact handoff; failed runs retain it under `target/` for diagnosis.

Each profile exports `MIRIFLAGS` and `RUSTFLAGS` in the recipe environment,
preserving caller-provided flags. `MIRIFLAGS` selects the interpreter mode;
`RUSTFLAGS` enables the matching profile-specific cfg for compiled tests.
The standard profile adds no flags. Compilation, artifact execution, and
examples inherit these values through Cargo and cargo-each, scoped to the
recipe invocation so profiles do not leak flags into one another.

Package-wide exclusions apply to all Miri profiles:

```toml
[package.metadata.anvil.miri]
exclude = true
```

An excluded package can still compile as another package's dependency.
Individual tests can use `#[cfg_attr(miri, ignore = "<reason>")]` or the
[profile-specific cfgs](./checks.md#scheduled-runtime-analysis).

## 6. Daily driver

```console
just anvil
just anvil-build
just anvil-build --package my-crate
just anvil-doc-build --open
just anvil-examples --package my-crate --example basic
just anvil-fmt --fix
just anvil-unused-deps --fix
just anvil-miri --package my-crate --test test_name
just anvil-miri --package my-crate --example basic
just anvil-readme --fix
```

`anvil` aliases `anvil-pr`. `anvil-build` builds all workspace targets with all
features and the lockfile; it is a development command, not a check-group member.
`anvil-readme` checks by default and regenerates with `--fix`.

### Unused dependencies

`anvil-unused-deps` is check-only by default, including in groups and CI.
Explicit `--fix` removes uninherited workspace catalog entries, never package
dependency declarations. Compiler-backed package analysis uses the required
impact set; workspace dependency inheritance is checked even when that set is
empty. Disabling impact analyzes every workspace package.

### Examples

`anvil-examples` builds and executes affected examples, or all examples in
scheduled/full runs. `--package` overrides impact selection; `--example`
requires `--package` and selects one example.

Examples execute sequentially with all features, `ANVIL_EXAMPLE=1`, no
application arguments, and live stdout/stderr. The per-example timeout defaults
to 30 seconds; `--timeout <seconds>` accepts 1–3600. Failures and timeouts fail
the check after the remaining selected examples run.

Exclude examples needing interaction, credentials, or unprovisioned services:

```toml
[package.metadata.anvil.examples]
no-run = ["interactive-demo", "needs-production-credentials"]
```

Excluded examples still compile. Explicit `--package` and `--example` selection
runs an excluded example.

### Targeted Miri

For `anvil-miri`, `--package` overrides impact scope, `--test` filters libtest
names, and `--example` selects one example instead of the test suite.
`--example` requires `--package`. Direct `anvil-miri` invocations always run
Miri; only the `anvil-pr-miri` group gates execution on `unsafe-rs-touched`.

## 7. No-tooling fallback

Basic checks remain available without Anvil's additional tooling:

```console
cargo test --workspace --tests --all-features --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo fmt --check
```

These are partial checks, not substitutes for the Anvil PR tier.

## 8. Customization at the recipe level

Add repository recipes to `Justfile` outside the managed import region, or import
your own `.just` files there. Use distinct names, such as `my-clippy`, and compose
custom groups around them.

Editing an owned recipe file prevents automatic replacement: the next update
writes a `.anvil-proposed` sibling for reconciliation. Empty owned files and
managed import regions have different update behavior; see
[updates.md](./updates.md).

## 9. Mutation testing with cargo-gamma

`anvil-mutants-diff` and `anvil-mutants-full` use minimum-versioned cargo-gamma
with a 100% assertion-killed score requirement and zero unresolved flaky
outcomes. Timeouts and out-of-memory outcomes do not count as assertion kills.

The PR recipe selects mutation sites from changed lines against the resolved
base, including uncommitted changes. The full recipe covers the workspace.
A campaign that selects no mutants succeeds, including an empty full campaign.
An empty impact set skips the PR campaign without invoking Gamma. Wholly
ungradeable nonempty populations fail their gates. Infrastructure and baseline
failures still fail.

Gamma reads native `gamma.toml` configuration. Mutators, Cargo features, build
profile, tests, concurrency, and memory policy follow Gamma's settings and
defaults. Anvil supplies workspace selection, diff scope, and strict gates.
On GitHub Actions it also fixes the report directory to `target/cargo-gamma`;
local and ADO runs honor Gamma's configured directory.

The recipes pass `--update-hints`, so an invoked campaign promotes learned hints
into `gamma-hints.yaml` even if the campaign fails. Campaign failures take
precedence over promotion failures; a promotion failure fails an otherwise
successful run. Skipped campaigns do not update hints.

See [GitHub reports](./github.md#gamma-reports-and-code-scanning) for artifact
and SARIF publication.
