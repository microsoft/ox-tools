<div align="center">
 <img src="./logo.png" alt="Cargo-Anvil Logo" width="96">

# Cargo-Anvil

[![crates.io](https://img.shields.io/crates/v/cargo-anvil.svg)](https://crates.io/crates/cargo-anvil)
[![docs.rs](https://docs.rs/cargo-anvil/badge.svg)](https://docs.rs/cargo-anvil)
[![MSRV](https://img.shields.io/crates/msrv/cargo-anvil)](https://crates.io/crates/cargo-anvil)
[![CI](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml/badge.svg)](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml)
[![Coverage](https://codecov.io/gh/microsoft/ox-tools/graph/badge.svg?token=FCUG0EL5TI)](https://codecov.io/gh/microsoft/ox-tools)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)
<a href="../.."><img src="../../logo.svg" alt="This crate was developed as part of the Oxidizer project" width="20"></a>

</div>

## cargo-anvil

`cargo-anvil` gives a Rust repository a complete, maintained set of build
checks for local development and continuous integration. It standardizes
common engineering work, including formatting, linting, tests, coverage, dependency
policy, minimum-Rust-version testing, undefined-behavior checks, and
mutation testing, without requiring each repository to design and maintain
that infrastructure independently.

Run it once to add the build system to a repository. Run it again whenever
the repository should adopt a newer cargo-anvil release. The generated
files are committed with the source, so builds do not download or execute
cargo-anvil itself.

### What you get

A generated setup includes:

* commands for individual checks, groups of related checks, and complete
  pull-request or scheduled validation tiers;
* pinned Rust nightly toolchains and minimum-versioned Cargo tools;
* impact analysis that limits pull-request work to affected crates while
  retaining full-workspace scheduled validation;
* GitHub Actions workflows, Azure DevOps pipelines, or both;
* shared formatting, lint, dependency, spelling, and impact-analysis
  configuration;
* repository-wide agent instructions for setup, complete PR validation,
  and efficient iteration on individual failures;
* a repository skill for completing adoption in an existing Rust codebase,
  including policy migration and removal of duplicate build infrastructure;
* safe update metadata that distinguishes generated content from
  repository-owned customization.

The default catalog is opinionated. Its purpose is to provide one strong,
coherent baseline rather than a collection of switches that every
repository must assemble differently.

### Install and adopt

Supported adopter toolchains are **Rust and Cargo 1.95 or newer**, including
the repository’s declared MSRV. Building this release of cargo-anvil from
source requires **Rust 1.97 or newer**. Generated recipes require
**Just 1.53.0 or newer**, Git, and rustup. PowerShell 7 (`pwsh`) is
needed for container commands and as the recipe interpreter on Windows.
They target one Cargo workspace or single-crate package, at the repository
root or in a nested directory. Generated files stay at the Git root.
Older adopter toolchains and multi-workspace orchestration are unsupported.
Container bootstrap requires a repository-root `Cargo.toml`; nested
workspaces use the native generated checks.

Install the generator:

```console
cargo install --locked cargo-anvil
```

From the root of a Rust repository, generate the local commands and
autodetect the cloud provider from the `origin` remote:

```console
cargo anvil
```

A backend can also be selected explicitly:

```console
cargo anvil --backend github
cargo anvil --backend ado
cargo anvil --backend github --backend ado
cargo anvil --no-backends
```

Commit the generated files. Teammates and CI runners need the generated
files and their declared tools, but they do not need the cargo-anvil binary.

`cargo anvil --dry-run` reports drift without writing. It exits unsuccessfully
when an update is pending, generated state is inconsistent, or content
cannot be inspected safely. `cargo anvil --force` permits an intentional
switch from another tool built on the cargo-anvil engine.

With the GitHub backend, Anvil also adds its generated workflow and action
files to existing GitHub Actions Dependabot jobs’ `exclude-paths`. It preserves
repository settings and updates for repository-owned workflows; it does not
enable Dependabot or suppress security updates. Catalog source repositories
can retain generated-action update PRs by putting the exact comment
`# anvil: keep-generated-action-updates` in the configuration’s leading
comment block. Existing exclusions are never removed.

The GitHub backend also generates `codecov.yml` as a managed owned file.
Anvil retains per-platform coverage uploads, enables manual Codecov
notification triggering (`codecov.notify.manual_trigger: true`), and adds a
non-blocking `Publish Codecov` job that calls `send-notifications` after all
test legs finish. It disables `codecov/project` (overall coverage) and
`codecov/patch` (changed-line coverage), while Anvil’s coverage gate
continues to determine the verdict. Customizing `codecov.yml` transfers
ownership to the repository under the standard owned-file contract.

### Running checks

The generated command interface uses
[`just`][__link0], a cross-platform command runner.
A repository’s `Justfile` imports the `.anvil/anvil.just` hub, which loads
generated checks, groups, helpers, setup, and container recipe files.

For a nested workspace, Anvil sets Just’s global working directory to that
workspace. Remove any repository-owned `set working-directory` declaration:
Just rejects duplicate settings even when their values match. Recipes that
need the repository root can use `[working-directory: justfile_directory()]`.
A relative `"."` still resolves under the global workspace directory.
Root workspaces do not add a global setting.

Run the complete pull-request tier locally:

```console
just anvil-pr
```

Run only the fast checks when a change cannot affect executable behavior:

```console
just anvil-pr-fast
```

Other useful entry points are:

```console
just anvil-build
just anvil-build --package my-crate
just anvil-doc-build --open
just anvil-examples
just anvil-fmt --fix
just anvil-miri --package my-crate --example basic
just anvil-readme --fix
just anvil-scheduled
just anvil-full
```

Individual checks are also available as `anvil-<check>` recipes. Run
`just --list` to see the generated interface and `just --usage <recipe>` to
see a recipe’s options.

### Pull-request and scheduled validation

The pull-request tier uses impact analysis to identify changed workspace
packages and their dependents, then gives each scoped check the inputs it
needs. Independent groups run in parallel in the generated cloud workflow:

* **fast checks** cover formatting, Clippy, documentation, dependency
  policy, spelling, README drift, API compatibility, and metadata;
* **tests and coverage** run tests, documentation tests, coverage gates,
  example compilation, and execution of selected examples;
* **MSRV tests** execute affected tests with the repository’s declared
  minimum supported Rust version;
* **fuzzing** runs a short Bolero fuzzing pass on Linux;
* **mutation testing** tests mutants in the pull-request diff.

The tier also checks packaged archives for release candidates across the
workspace, independently of impact analysis. A failed release check does
not fail the tier. To run it directly and get a nonzero exit status on
failure, run `just anvil-release-dependencies` with `cargo-ark` installed
(`just anvil-pr-release-setup` installs Ark). The check targets crates.io.

The scheduled tier runs full-workspace backstops and expensive checks that
do not belong on every pull request, including runtime analysis (Miri
profiles, cargo-careful, and Loom), full mutation testing, feature-powerset
checks, and benchmark compilation. GitHub scheduled failures can be
published to a durable issue.

Local and cloud runs call the same generated recipes with the same check
arguments. Cloud workflows add orchestration for matrices, permissions,
artifacts, comments, and status reporting, but do not re-implement the
checks.

### Rust toolchains and tools

Ordinary checks select Rust deterministically, in this order:

1. a caller-provided `RUSTUP_TOOLCHAIN`;
1. a `rust-toolchain` or `rust-toolchain.toml` discovered from the Cargo
   workspace directory through its ancestors;
1. the selected package or workspace `rust-version`.

Repositories with none of these fail instead of silently using a runner’s
ambient compiler. Nightly-only checks use catalog pins. The MSRV group
separately installs and tests the minimum version declared by the
repository.
Cargo catalog tools use inclusive minimum versions: setup installs the
latest available release at or above each minimum, while validation accepts
any installed version at or above it.

Tool installation is explicit:

```console
just anvil-setup         # install every tool and toolchain in the catalog
just anvil-pr-fast-setup # install only prerequisites for the fast PR group
```

Generated checks validate their prerequisites before executing and provide
an installation hint when something is missing.

### Check catalog

Every check is available independently as `just anvil-<name>`. The tiers
above compose these recipes into the default policy:

* **Source and package hygiene:** [`rustfmt`][__link1]
  (`fmt`), [`Clippy`][__link2] (`clippy`),
  package-isolated target checks with
  [`cargo-each`][__link3] (`check-all-targets`),
  [`cargo-sort`][__link4], license headers with
  [`cargo-heather`][__link5],
  [`cargo-ensure-no-cyclic-deps`][__link6],
  [`cargo-ensure-no-default-features`][__link7],
  and [`cargo-unique-target-names`][__link8]
  (`unique-target-names`), which rejects workspace targets that uplift to the
  same file under `target/<profile>/` — the collisions Cargo reports as
  `output filename collision` — across the whole workspace, because a target
  in a changed package can collide with a target in an unchanged package.
* **Documentation and repository policy:** Cargo documentation
  (`doc-build`), documentation tests (`doc-test`), generated README checks
  with [`cargo-doc2readme`][__link9],
  [`cargo-spellotron`][__link10], and
  [Conventional Commits][__link11] pull-request
  titles.
* **Dependencies and public API:** [`cargo-deny`][__link12],
  [`cargo-audit`][__link13],
  [`cargo-aprz`][__link14],
  [`cargo-udeps`][__link15],
  [`cargo-unused-deps`][__link16],
  [`cargo-check-external-types`][__link17].
* **Tests and coverage:** tests under the declared MSRV, coverage with
  [`cargo-llvm-cov`][__link18] and
  [`cargo-coverage-gate`][__link19],
  documentation tests, example compilation, and execution of selected examples.
* **Runtime analysis:** [`Miri`][__link20],
  [`cargo-careful`][__link21],
  [`Loom`][__link22], and
  [`Bolero`][__link23].
* **Broader validation:** diff-scoped and full
  [`cargo-gamma`][__link24] runs,
  [`cargo-hack`][__link25] feature-powerset
  checks, and benchmark compilation.

### Configuring checks

Customize behavior through the configuration understood by each underlying
tool, package metadata, and source attributes. This keeps policy close to
the code it governs and lets the same configuration work with Anvil,
direct Cargo commands, and editor integrations.

cargo-anvil updates owned recipe and workflow files, plus marked regions in
shared configuration files. Checksums in `.anvil/manifest.toml` record the generated
state. Repository configuration outside `anvil-managed` regions is
preserved. If generated content is edited directly, cargo-anvil preserves
the edit and writes changed catalog content to an `.anvil-proposed` sibling
rather than overwriting it.

For normal repository policy, configure the tool instead of editing the
generated recipe.

#### Formatting and linting

Rust formatting follows `rustfmt.toml`. Rust and Clippy lint policy lives in
workspace and package `Cargo.toml` lint tables, with Clippy-specific
configuration in `clippy.toml`. Add repository rules outside the generated
regions so catalog updates can continue to maintain the shared baseline.

#### Dependencies and public API

License, source, advisory, and duplicate-dependency policy lives in
`deny.toml`. Dependency features and version requirements remain ordinary
`Cargo.toml` declarations. Intentional public exposure of third-party types
is recorded with `cargo-check-external-types` package metadata, next to the
API surface that requires the exception.

#### Spelling

`anvil-spellcheck` runs `cargo spellotron check` over the repository.
Anvil enables Spellotron’s built-in programming and Rust vocabularies in the
root `Cargo.toml` metadata. Add project names, acronyms, and domain terms to
a word list, one term per line, and name it in a repository-owned
`spellotron.toml`:

```toml
[vocabulary]
word-files = ["words.txt"]
```

Repositories migrating from cargo-spellcheck can delete `spellcheck.toml`
once its settings are carried over, and move the words in `.spelling` into
a configured word list. Anvil reports both files until then.

#### Coverage

[`cargo-coverage-gate`][__link26]
metadata controls workspace and package thresholds, target-specific policy,
and intentional exclusions. The generated check delegates both supported
feature configurations to `cargo coverage-gate run`, which filters coverage
to released Cargo library and binary surfaces before atomically publishing
`target/coverage/lcov-all-features.info` and
`target/coverage/lcov-no-default.info`. The local gate and hosted reporting
consume those exact files, so provably test-only regions such as
`#[cfg(test)]` modules and their assertion guards or helpers need no
`coverage(off)` annotations merely to stay out of production coverage.
Feature-exposed helpers such as `cfg(feature = "test-util")` remain part of
the released surface and are still counted. Hosted coverage remains
reporting rather than the source of the verdict.

Impact selection controls which packages are tested and gated, while the
released-surface source index validates every target in the workspace.
Unsupported or ambiguous module layouts anywhere in the workspace therefore
fail closed. Adoption may require semantics-preserving changes to test
fixtures so their source remains available to parser or discovery tests
without mounting an unsupported layout as a Cargo target.

The generated recipe intentionally uses the invoking rustc host target.
`cargo coverage-gate run` passes that target explicitly, overriding
`CARGO_BUILD_TARGET` and Cargo `build.target`; each Anvil matrix leg measures
its native target. Repositories that require non-host coverage need a native
runner for that target or a documented repository-specific check until the
catalog supports explicit coverage-target configuration.

#### Miri

Anvil compiles the selected package scope together once with all features
enabled, then uses cargo-each’s JSON-record mode to run the emitted Miri test
executables from their package roots. `ANVIL_MIRI_JOBS` controls concurrent
artifact processes while cargo-each provides deterministic output,
process-tree cleanup, and aggregate failure. Local callers can use
`--package` to override impact scope, `--test` to select libtest names, or
`--example` with `--package` to run one example instead of the test suite.

A package whose own test targets should not run under Miri can opt out while
remaining available as a dependency:

```toml
[package.metadata.anvil.miri]
exclude = true
```

Reserve this package-wide switch for constraints that apply to every test
target. Prefer per-test ignores with reasons for narrower or temporary
suppressions.

Tests that cannot run in the interpreter can carry an ordinary ignore:

```text
#[cfg_attr(miri, ignore = "spawns a process")]
```

Pull-request and direct `anvil-miri` runs do not set
`cfg(anvil_miri_exhaustive)`, so adopter tests can use representative
inputs there. The scheduled runtime-analysis group enables
`cfg(anvil_miri_exhaustive)` for adopter tests to use in its four Miri
profiles. Cargo fingerprints the input mode.

If `CARGO_ENCODED_RUSTFLAGS` is present, including an empty value, Anvil
selects it and retains its existing arguments. Otherwise, Anvil selects
`RUSTFLAGS` and retains its existing arguments. Cargo does not merge this
environment source with `build.rustflags` or `target.*.rustflags`. Put any
required extra flags in the selected environment variable. Cargo Careful
and Loom keep their normal compiler environments.

Generated `Cargo.toml` lint configuration also lists
`cfg(anvil_miri_exhaustive)` in
`[workspace.lints.rust].unexpected_cfgs.check-cfg`. Rust 1.80 and later
therefore accept the cfg without an `unexpected_cfgs` warning. An adopter
that takes ownership of this lint assignment must keep the entry.

```text
#[cfg(any(not(miri), anvil_miri_exhaustive))]
let inputs = exhaustive_inputs();
#[cfg(all(miri, not(anvil_miri_exhaustive)))]
let inputs = representative_inputs();
```

The scheduled Tree Borrows, strict-provenance, and race-coverage profiles
each define their own cfg so a test can opt out of one profile without
disappearing from the others:

```text
#[cfg_attr(miri_tree_borrows, ignore = "exceeds the runner memory limit")]
#[cfg_attr(miri_strict_provenance, ignore = "uses an intentional integer-to-pointer cast")]
#[cfg_attr(miri_race_coverage, ignore = "not deterministic across seeds")]
```

#### Loom

A crate opts into concurrency model checking with a `loom` feature, a
dedicated test target, and a cfg-gated dependency:

```toml
[features]
loom = []

[[test]]
name = "loom"
required-features = ["loom"]

[target.'cfg(loom)'.dependencies]
loom = "0.7"
```

Source can then select Loom synchronization primitives with `#[cfg(loom)]`.
Anvil detects the target from Cargo metadata and fails loudly when a crate
declares Loom support but exposes no matching test target.

#### Examples

`anvil-examples` always builds and runs selected examples, whether invoked
directly or through PR and scheduled tests. Runs use `ANVIL_EXAMPLE=1`, no
application arguments, and a 30-second per-example timeout. Nonzero exits
and timeouts fail the check. Unfiltered runs skip interactive, credentialed,
service-dependent, or otherwise unsuitable examples declared by their package:

```toml
[package.metadata.anvil.examples]
no-run = ["interactive-demo", "needs-production-credentials"]
```

Excluded examples still compile.
Explicit `--package` and `--example` selection overrides the default
exclusion because the caller has deliberately chosen that example.

#### Scheduled failure reporting

The generated GitHub scheduled workflow creates or updates an
`[Anvil] Scheduled checks failed` issue. Set the Actions repository
variable `ANVIL_PUBLISH_FAILURE_ISSUE` to `false` to disable publication
without taking ownership of the workflow.

### Containerized local execution

Any generated command can run in an optional content-addressed Linux
container:

```console
just anvil-container just anvil-pr
just anvil-container just anvil-clippy
just anvil-container cargo build
```

`GITHUB_TOKEN` is not forwarded by default, and the launcher never acquires
host GitHub CLI credentials. To use an explicitly supplied token, run
`just anvil-container --github-token just anvil-aprz` (or omit the command
for an authenticated shell). A missing token fails before engine resolution.
Only use credentials with reviewed, trusted code: recipes and hooks run on
the host, and opt-in prevents accidental exposure, not malicious code.

The image installs pinned Rust toolchains and minimum-versioned Cargo catalog
tools through `just anvil-setup binstall`.
Its tag is derived from the Dockerfile and its ignore file, the generated
recipe tree, the declared root MSRV, and a root `rust-toolchain` file where
the repository owns one, so changes to those inputs select a different
image. Docker is
supported; Podman is available on a best-effort basis. Repositories that
need private feeds can add a host-side credential hook without embedding
credentials in the image or command line. See
`docs/design/containers.md` for setup, security boundaries, and advanced
customization.

### Building another tool on the engine

The crate also exposes the catalog engine used by `cargo-anvil`. A
downstream tool can start from [`Catalog::anvil`][__link27], add, replace, or remove
[`Artifact`][__link28] values, select its own CLI identity, and pass the result to
[`run_app`][__link29]:

```rust
use std::process::ExitCode;

use cargo_anvil::{Artifact, Catalog, artifacts};

fn catalog() -> Catalog {
    Catalog::anvil()
        .into_builder()
        .subcommand("myforge")
        .with_artifact(Artifact::owned_file_section(
            ".anvil/checks.just",
            "source:myforge/checks/extra.just",
            "# generated by myforge\n",
        ))
        .replace_artifact(
            artifacts::justfile::checks::clippy().with_body("# custom clippy recipe\n"),
        )
        .without_artifact(artifacts::region::clippy())
        .build()
        .expect("the customized catalog has one artifact per target")
}

fn main() -> ExitCode {
    cargo_anvil::run_app(catalog())
}
```

The engine format remains `anvil`-named on disk. Only one tool manages a
repository at a time; switching tools requires `--force` and preserves the
normal content-conflict protections.

### In-process catalog updates

[`update`][__link30] runs the same update engine as the CLI with explicit
[`UpdateOptions`][__link31] and caller-supplied [`UpdateIo`][__link32]. It parses the workspace
and lock, plans changes, and applies them through that boundary, without
reading process arguments, initializing tracing, consulting Git, or
accessing the host environment or current directory.

Implement `UpdateIo` over an in-memory repository to test a downstream
catalog’s actual generation and upgrade behavior, not a mocked result.
[`UpdateResult`][__link33] reports drift, refusals, diagnostics, and the plan summary;
inspect generated files and `.anvil/manifest.toml` in the supplied repository.
Use `dry_run` to perform the same planning without writes or deletions.
An empty backend set explicitly selects local-only generation.

These APIs are supported without any dependency feature, including with
`default-features = false`; do not enable `test-util` or use `test_support`.
The `memory_catalog` example includes a complete downstream catalog and
an in-memory `UpdateIo` implementation. Historical fixtures can be loaded
using `include_str!` rather than read or copied at test runtime.

More detailed design and operational guidance is available in the
`docs/design/` folder.


<hr/>
<sub>
This crate was developed as part of <a href="../..">The Oxidizer Project</a>. Browse this crate's <a href="https://github.com/microsoft/ox-tools/tree/main/crates/cargo-anvil">source code</a>.
</sub>

 [__cargo_doc2readme_dependencies_info]: ggGmYW0CYXZlMC43LjNhdIQblRYhli3L8qob_NSi_WYo69wbWnMVqZw3jJwb3u56HnT6RDphYvRhcoQbEHQjjPur9mIbJuKETBdex_wb__OAIPgz2WIbLLdpykQ1c8JhZIGDa2NhcmdvLWFudmlsZjAuMzkuMGtjYXJnb19hbnZpbA
 [__link0]: https://github.com/casey/just
 [__link1]: https://rust-lang.github.io/rustfmt/
 [__link10]: https://crates.io/crates/cargo-spellotron
 [__link11]: https://www.conventionalcommits.org/
 [__link12]: https://embarkstudios.github.io/cargo-deny/
 [__link13]: https://crates.io/crates/cargo-audit
 [__link14]: https://crates.io/crates/cargo-aprz
 [__link15]: https://crates.io/crates/cargo-udeps
 [__link16]: https://crates.io/crates/cargo-unused-deps
 [__link17]: https://crates.io/crates/cargo-check-external-types
 [__link18]: https://crates.io/crates/cargo-llvm-cov
 [__link19]: https://crates.io/crates/cargo-coverage-gate
 [__link2]: https://doc.rust-lang.org/clippy/
 [__link20]: https://github.com/rust-lang/miri
 [__link21]: https://crates.io/crates/cargo-careful
 [__link22]: https://crates.io/crates/loom
 [__link23]: https://crates.io/crates/bolero
 [__link24]: https://crates.io/crates/cargo-gamma
 [__link25]: https://crates.io/crates/cargo-hack
 [__link26]: https://crates.io/crates/cargo-coverage-gate
 [__link27]: https://docs.rs/cargo-anvil/0.39.0/cargo_anvil/?search=Catalog::anvil
 [__link28]: https://docs.rs/cargo-anvil/0.39.0/cargo_anvil/?search=Artifact
 [__link29]: https://docs.rs/cargo-anvil/0.39.0/cargo_anvil/fn.run_app.html
 [__link3]: https://crates.io/crates/cargo-each
 [__link30]: https://docs.rs/cargo-anvil/0.39.0/cargo_anvil/?search=update
 [__link31]: https://docs.rs/cargo-anvil/0.39.0/cargo_anvil/?search=UpdateOptions
 [__link32]: https://docs.rs/cargo-anvil/0.39.0/cargo_anvil/?search=UpdateIo
 [__link33]: https://docs.rs/cargo-anvil/0.39.0/cargo_anvil/?search=UpdateResult
 [__link4]: https://crates.io/crates/cargo-sort
 [__link5]: https://crates.io/crates/cargo-heather
 [__link6]: https://crates.io/crates/cargo-ensure-no-cyclic-deps
 [__link7]: https://crates.io/crates/cargo-ensure-no-default-features
 [__link8]: https://crates.io/crates/cargo-unique-target-names
 [__link9]: https://crates.io/crates/cargo-doc2readme
