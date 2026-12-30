// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![doc(html_logo_url = "https://media.githubusercontent.com/media/microsoft/ox-tools/refs/heads/main/crates/cargo-anvil/logo.png")]
#![doc(html_favicon_url = "https://media.githubusercontent.com/media/microsoft/ox-tools/refs/heads/main/crates/cargo-anvil/favicon.ico")]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "panic-on-failure idioms are appropriate in tests"
    )
)]

//! # cargo-anvil
//!
//! `cargo-anvil` gives a Rust repository a complete, maintained set of build
//! checks for local development and continuous integration. It standardizes
//! common engineering work, including formatting, linting, tests, coverage, dependency
//! policy, minimum-Rust-version testing, undefined-behavior checks, and
//! mutation testing, without requiring each repository to design and maintain
//! that infrastructure independently.
//!
//! Run it once to add the build system to a repository. Run it again whenever
//! the repository should adopt a newer cargo-anvil release. The generated
//! files are committed with the source, so builds do not download or execute
//! cargo-anvil itself.
//!
//! ## What you get
//!
//! A generated setup includes:
//!
//! - commands for individual checks, groups of related checks, and complete
//!   pull-request or scheduled validation tiers;
//! - pinned Rust nightly toolchains and minimum-versioned Cargo tools;
//! - impact analysis that limits pull-request work to affected crates while
//!   retaining full-workspace scheduled validation;
//! - GitHub Actions workflows, Azure DevOps pipelines, or both;
//! - shared formatting, lint, dependency, spelling, and impact-analysis
//!   configuration;
//! - repository-wide agent instructions for setup, complete PR validation,
//!   and efficient iteration on individual failures;
//! - a repository skill for completing adoption in an existing Rust codebase,
//!   including policy migration and removal of duplicate build infrastructure;
//! - safe update metadata that distinguishes generated content from
//!   repository-owned customization.
//!
//! The default catalog is opinionated. Its purpose is to provide one strong,
//! coherent baseline rather than a collection of switches that every
//! repository must assemble differently.
//!
//! ## Install and adopt
//!
//! Supported adopter toolchains are **Rust and Cargo 1.95 or newer**, including
//! the repository's declared MSRV. Building this release of cargo-anvil from
//! source requires **Rust 1.97 or newer**. Generated recipes require
//! **Just 1.53.0 or newer**, Git, and rustup. PowerShell 7 (`pwsh`) is
//! needed for container commands and as the recipe interpreter on Windows.
//! They target one Cargo workspace or single-crate package, at the repository
//! root or in a nested directory. Generated files stay at the Git root.
//! Older adopter toolchains and multi-workspace orchestration are unsupported.
//! Container bootstrap requires a repository-root `Cargo.toml`; nested
//! workspaces use the native generated checks.
//!
//! Install the generator:
//!
//! ```console
//! cargo install --locked cargo-anvil
//! ```
//!
//! From the root of a Rust repository, generate the local commands and
//! autodetect the cloud provider from the `origin` remote:
//!
//! ```console
//! cargo anvil
//! ```
//!
//! A backend can also be selected explicitly:
//!
//! ```console
//! cargo anvil --backend github
//! cargo anvil --backend ado
//! cargo anvil --backend github --backend ado
//! cargo anvil --no-backends
//! ```
//!
//! Commit the generated files. Teammates and CI runners need the generated
//! files and their declared tools, but they do not need the cargo-anvil binary.
//!
//! `cargo anvil --dry-run` reports drift without writing. It exits unsuccessfully
//! when an update is pending, generated state is inconsistent, or content
//! cannot be inspected safely. `cargo anvil --force` permits an intentional
//! switch from another tool built on the cargo-anvil engine.
//!
//! With the GitHub backend, Anvil also adds its generated workflow and action
//! files to existing GitHub Actions Dependabot jobs' `exclude-paths`. It preserves
//! repository settings and updates for repository-owned workflows; it does not
//! enable Dependabot or suppress security updates. Catalog source repositories
//! can retain generated-action update PRs by putting the exact comment
//! `# anvil: keep-generated-action-updates` in the configuration's leading
//! comment block. Existing exclusions are never removed.
//!
//! The GitHub backend also generates `codecov.yml` as a managed owned file.
//! Anvil retains per-platform coverage uploads, enables manual Codecov
//! notification triggering (`codecov.notify.manual_trigger: true`), and adds a
//! non-blocking `Publish Codecov` job that calls `send-notifications` after all
//! test legs finish. It disables `codecov/project` (overall coverage) and
//! `codecov/patch` (changed-line coverage), while Anvil's coverage gate
//! continues to determine the verdict. Customizing `codecov.yml` transfers
//! ownership to the repository under the standard owned-file contract.
//!
//! ## Running checks
//!
//! The generated command interface uses
//! [`just`](https://github.com/casey/just), a cross-platform command runner.
//! A repository's `Justfile` imports the `.anvil/anvil.just` hub, which loads
//! generated checks, groups, helpers, setup, and container recipe files.
//!
//! For a nested workspace, Anvil sets Just's global working directory to that
//! workspace. Remove any repository-owned `set working-directory` declaration:
//! Just rejects duplicate settings even when their values match. Recipes that
//! need the repository root can use `[working-directory: justfile_directory()]`.
//! A relative `"."` still resolves under the global workspace directory.
//! Root workspaces do not add a global setting.
//!
//! Run the complete pull-request tier locally:
//!
//! ```console
//! just anvil-pr
//! ```
//!
//! Run only the fast checks when a change cannot affect executable behavior:
//!
//! ```console
//! just anvil-pr-fast
//! ```
//!
//! Other useful entry points are:
//!
//! ```console
//! just anvil-build
//! just anvil-build --package my-crate
//! just anvil-doc-build --open
//! just anvil-examples
//! just anvil-fmt --fix
//! just anvil-miri --package my-crate --example basic
//! just anvil-readme --fix
//! just anvil-scheduled
//! just anvil-full
//! ```
//!
//! Individual checks are also available as `anvil-<check>` recipes. Run
//! `just --list` to see the generated interface and `just --usage <recipe>` to
//! see a recipe's options.
//!
//! ## Pull-request and scheduled validation
//!
//! The pull-request tier uses impact analysis to identify changed workspace
//! packages and their dependents, then gives each scoped check the inputs it
//! needs. Independent groups run in parallel in the generated cloud workflow:
//!
//! - **fast checks** cover formatting, Clippy, documentation, dependency
//!   policy, spelling, README drift, API compatibility, and metadata;
//! - **tests and coverage** run tests, documentation tests, coverage gates,
//!   example compilation, and execution of selected examples;
//! - **MSRV tests** execute affected tests with the repository's declared
//!   minimum supported Rust version;
//! - **fuzzing** runs a short Bolero fuzzing pass on Linux;
//! - **mutation testing** tests mutants in the pull-request diff.
//!
//! The tier also checks packaged archives for release candidates across the
//! workspace, independently of impact analysis. A failed release check does
//! not fail the tier. To run it directly and get a nonzero exit status on
//! failure, run `just anvil-release-dependencies` with `cargo-ark` installed
//! (`just anvil-pr-release-setup` installs Ark). The check targets crates.io.
//!
//! The scheduled tier runs full-workspace backstops and expensive checks that
//! do not belong on every pull request, including runtime analysis (Miri
//! profiles, cargo-careful, and Loom), full mutation testing, feature-powerset
//! checks, and benchmark compilation. GitHub scheduled failures can be
//! published to a durable issue.
//!
//! Local and cloud runs call the same generated recipes with the same check
//! arguments. Cloud workflows add orchestration for matrices, permissions,
//! artifacts, comments, and status reporting, but do not re-implement the
//! checks.
//!
//! ## Rust toolchains and tools
//!
//! Ordinary checks select Rust deterministically, in this order:
//!
//! 1. a caller-provided `RUSTUP_TOOLCHAIN`;
//! 2. a `rust-toolchain` or `rust-toolchain.toml` discovered from the Cargo
//!    workspace directory through its ancestors;
//! 3. the selected package or workspace `rust-version`.
//!
//! Repositories with none of these fail instead of silently using a runner's
//! ambient compiler. Nightly-only checks use catalog pins. The MSRV group
//! separately installs and tests the minimum version declared by the
//! repository.
//! Cargo catalog tools use inclusive minimum versions: setup installs the
//! latest available release at or above each minimum, while validation accepts
//! any installed version at or above it.
//!
//! Tool installation is explicit:
//!
//! ```console
//! just anvil-setup         # install every tool and toolchain in the catalog
//! just anvil-pr-fast-setup # install only prerequisites for the fast PR group
//! ```
//!
//! Generated checks validate their prerequisites before executing and provide
//! an installation hint when something is missing.
//!
//! ## Check catalog
//!
//! Every check is available independently as `just anvil-<name>`. The tiers
//! above compose these recipes into the default policy:
//!
//! - **Source and package hygiene:** [`rustfmt`](https://rust-lang.github.io/rustfmt/)
//!   (`fmt`), [`Clippy`](https://doc.rust-lang.org/clippy/) (`clippy`),
//!   package-isolated target checks with
//!   [`cargo-each`](https://crates.io/crates/cargo-each) (`check-all-targets`),
//!   [`cargo-sort`](https://crates.io/crates/cargo-sort), license headers with
//!   [`cargo-heather`](https://crates.io/crates/cargo-heather),
//!   [`cargo-ensure-no-cyclic-deps`](https://crates.io/crates/cargo-ensure-no-cyclic-deps),
//!   [`cargo-ensure-no-default-features`](https://crates.io/crates/cargo-ensure-no-default-features),
//!   and [`cargo-unique-target-names`](https://crates.io/crates/cargo-unique-target-names)
//!   (`unique-target-names`), which rejects workspace targets that uplift to the
//!   same file under `target/<profile>/` — the collisions Cargo reports as
//!   `output filename collision` — across the whole workspace, because a target
//!   in a changed package can collide with a target in an unchanged package.
//! - **Documentation and repository policy:** Cargo documentation
//!   (`doc-build`), documentation tests (`doc-test`), generated README checks
//!   with [`cargo-doc2readme`](https://crates.io/crates/cargo-doc2readme),
//!   [`cargo-spellotron`](https://crates.io/crates/cargo-spellotron), and
//!   [Conventional Commits](https://www.conventionalcommits.org/) pull-request
//!   titles.
//! - **Dependencies and public API:** [`cargo-deny`](https://embarkstudios.github.io/cargo-deny/),
//!   [`cargo-audit`](https://crates.io/crates/cargo-audit),
//!   [`cargo-aprz`](https://crates.io/crates/cargo-aprz),
//!   [`cargo-udeps`](https://crates.io/crates/cargo-udeps),
//!   [`cargo-unused-deps`](https://crates.io/crates/cargo-unused-deps),
//!   [`cargo-check-external-types`](https://crates.io/crates/cargo-check-external-types).
//! - **Tests and coverage:** tests under the declared MSRV, coverage with
//!   [`cargo-llvm-cov`](https://crates.io/crates/cargo-llvm-cov) and
//!   [`cargo-coverage-gate`](https://crates.io/crates/cargo-coverage-gate),
//!   documentation tests, example compilation, and execution of selected examples.
//! - **Runtime analysis:** [`Miri`](https://github.com/rust-lang/miri),
//!   [`cargo-careful`](https://crates.io/crates/cargo-careful),
//!   [`Loom`](https://crates.io/crates/loom), and
//!   [`Bolero`](https://crates.io/crates/bolero).
//! - **Broader validation:** diff-scoped and full
//!   [`cargo-gamma`](https://crates.io/crates/cargo-gamma) runs,
//!   [`cargo-hack`](https://crates.io/crates/cargo-hack) feature-powerset
//!   checks, and benchmark compilation.
//!
//! ## Configuring checks
//!
//! Customize behavior through the configuration understood by each underlying
//! tool, package metadata, and source attributes. This keeps policy close to
//! the code it governs and lets the same configuration work with Anvil,
//! direct Cargo commands, and editor integrations.
//!
//! cargo-anvil updates owned recipe and workflow files, plus marked regions in
//! shared configuration files. Checksums in `.anvil/manifest.toml` record the generated
//! state. Repository configuration outside `anvil-managed` regions is
//! preserved. If generated content is edited directly, cargo-anvil preserves
//! the edit and writes changed catalog content to an `.anvil-proposed` sibling
//! rather than overwriting it.
//!
//! For normal repository policy, configure the tool instead of editing the
//! generated recipe.
//!
//! ### Formatting and linting
//!
//! Rust formatting follows `rustfmt.toml`. Rust and Clippy lint policy lives in
//! workspace and package `Cargo.toml` lint tables, with Clippy-specific
//! configuration in `clippy.toml`. Add repository rules outside the generated
//! regions so catalog updates can continue to maintain the shared baseline.
//!
//! ### Dependencies and public API
//!
//! License, source, advisory, and duplicate-dependency policy lives in
//! `deny.toml`. Dependency features and version requirements remain ordinary
//! `Cargo.toml` declarations. Intentional public exposure of third-party types
//! is recorded with `cargo-check-external-types` package metadata, next to the
//! API surface that requires the exception.
//!
//! ### Spelling
//!
//! `anvil-spellcheck` runs `cargo spellotron check` over the repository.
//! Anvil enables Spellotron's built-in programming and Rust vocabularies in the
//! root `Cargo.toml` metadata. Add project names, acronyms, and domain terms to
//! a word list, one term per line, and name it in a repository-owned
//! `spellotron.toml`:
//!
//! ```toml
//! [vocabulary]
//! word-files = ["words.txt"]
//! ```
//!
//! Repositories migrating from cargo-spellcheck can delete `spellcheck.toml`
//! once its settings are carried over, and move the words in `.spelling` into
//! a configured word list. Anvil reports both files until then.
//!
//! ### Coverage
//!
//! [`cargo-coverage-gate`](https://crates.io/crates/cargo-coverage-gate)
//! metadata controls workspace and package thresholds, target-specific policy,
//! and intentional exclusions. The generated check delegates both supported
//! feature configurations to `cargo coverage-gate run`, which filters coverage
//! to released Cargo library and binary surfaces before atomically publishing
//! `target/coverage/lcov-all-features.info` and
//! `target/coverage/lcov-no-default.info`. The local gate and hosted reporting
//! consume those exact files, so provably test-only regions such as
//! `#[cfg(test)]` modules and their assertion guards or helpers need no
//! `coverage(off)` annotations merely to stay out of production coverage.
//! Feature-exposed helpers such as `cfg(feature = "test-util")` remain part of
//! the released surface and are still counted. Hosted coverage remains
//! reporting rather than the source of the verdict.
//!
//! Impact selection controls which packages are tested and gated, while the
//! released-surface source index validates every target in the workspace.
//! Unsupported or ambiguous module layouts anywhere in the workspace therefore
//! fail closed. Adoption may require semantics-preserving changes to test
//! fixtures so their source remains available to parser or discovery tests
//! without mounting an unsupported layout as a Cargo target.
//!
//! The generated recipe intentionally uses the invoking rustc host target.
//! `cargo coverage-gate run` passes that target explicitly, overriding
//! `CARGO_BUILD_TARGET` and Cargo `build.target`; each Anvil matrix leg measures
//! its native target. Repositories that require non-host coverage need a native
//! runner for that target or a documented repository-specific check until the
//! catalog supports explicit coverage-target configuration.
//!
//! ### Miri
//!
//! Anvil compiles the selected package scope together once with all features
//! enabled, then uses cargo-each's JSON-record mode to run the emitted Miri test
//! executables from their package roots. `ANVIL_MIRI_JOBS` controls concurrent
//! artifact processes while cargo-each provides deterministic output,
//! process-tree cleanup, and aggregate failure. Local callers can use
//! `--package` to override impact scope, `--test` to select libtest names, or
//! `--example` with `--package` to run one example instead of the test suite.
//!
//! A package whose own test targets should not run under Miri can opt out while
//! remaining available as a dependency:
//!
//! ```toml
//! [package.metadata.anvil.miri]
//! exclude = true
//! ```
//!
//! Reserve this package-wide switch for constraints that apply to every test
//! target. Prefer per-test ignores with reasons for narrower or temporary
//! suppressions.
//!
//! Tests that cannot run in the interpreter can carry an ordinary ignore:
//!
//! ```text
//! #[cfg_attr(miri, ignore = "spawns a process")]
//! ```
//!
//! Pull-request and direct `anvil-miri` runs do not set
//! `cfg(anvil_miri_exhaustive)`, so adopter tests can use representative
//! inputs there. The scheduled runtime-analysis group enables
//! `cfg(anvil_miri_exhaustive)` for adopter tests to use in its four Miri
//! profiles. Cargo fingerprints the input mode.
//!
//! If `CARGO_ENCODED_RUSTFLAGS` is present, including an empty value, Anvil
//! selects it and retains its existing arguments. Otherwise, Anvil selects
//! `RUSTFLAGS` and retains its existing arguments. Cargo does not merge this
//! environment source with `build.rustflags` or `target.*.rustflags`. Put any
//! required extra flags in the selected environment variable. Cargo Careful
//! and Loom keep their normal compiler environments.
//!
//! Generated `Cargo.toml` lint configuration also lists
//! `cfg(anvil_miri_exhaustive)` in
//! `[workspace.lints.rust].unexpected_cfgs.check-cfg`. Rust 1.80 and later
//! therefore accept the cfg without an `unexpected_cfgs` warning. An adopter
//! that takes ownership of this lint assignment must keep the entry.
//!
//! ```text
//! #[cfg(any(not(miri), anvil_miri_exhaustive))]
//! let inputs = exhaustive_inputs();
//! #[cfg(all(miri, not(anvil_miri_exhaustive)))]
//! let inputs = representative_inputs();
//! ```
//!
//! The scheduled Tree Borrows, strict-provenance, and race-coverage profiles
//! each define their own cfg so a test can opt out of one profile without
//! disappearing from the others:
//!
//! ```text
//! #[cfg_attr(miri_tree_borrows, ignore = "exceeds the runner memory limit")]
//! #[cfg_attr(miri_strict_provenance, ignore = "uses an intentional integer-to-pointer cast")]
//! #[cfg_attr(miri_race_coverage, ignore = "not deterministic across seeds")]
//! ```
//!
//! ### Loom
//!
//! A crate opts into concurrency model checking with a `loom` feature, a
//! dedicated test target, and a cfg-gated dependency:
//!
//! ```toml
//! [features]
//! loom = []
//!
//! [[test]]
//! name = "loom"
//! required-features = ["loom"]
//!
//! [target.'cfg(loom)'.dependencies]
//! loom = "0.7"
//! ```
//!
//! Source can then select Loom synchronization primitives with `#[cfg(loom)]`.
//! Anvil detects the target from Cargo metadata and fails loudly when a crate
//! declares Loom support but exposes no matching test target.
//!
//! ### Examples
//!
//! `anvil-examples` always builds and runs selected examples, whether invoked
//! directly or through PR and scheduled tests. Runs use `ANVIL_EXAMPLE=1`, no
//! application arguments, and a 30-second per-example timeout. Nonzero exits
//! and timeouts fail the check. Unfiltered runs skip interactive, credentialed,
//! service-dependent, or otherwise unsuitable examples declared by their package:
//!
//! ```toml
//! [package.metadata.anvil.examples]
//! no-run = ["interactive-demo", "needs-production-credentials"]
//! ```
//!
//! Excluded examples still compile.
//! Explicit `--package` and `--example` selection overrides the default
//! exclusion because the caller has deliberately chosen that example.
//!
//! ### Scheduled failure reporting
//!
//! The generated GitHub scheduled workflow creates or updates an
//! `[Anvil] Scheduled checks failed` issue. Set the Actions repository
//! variable `ANVIL_PUBLISH_FAILURE_ISSUE` to `false` to disable publication
//! without taking ownership of the workflow.
//!
//! ## Containerized local execution
//!
//! Any generated command can run in an optional content-addressed Linux
//! container:
//!
//! ```console
//! just anvil-container just anvil-pr
//! just anvil-container just anvil-clippy
//! just anvil-container cargo build
//! ```
//!
//! `GITHUB_TOKEN` is not forwarded by default, and the launcher never acquires
//! host GitHub CLI credentials. To use an explicitly supplied token, run
//! `just anvil-container --github-token just anvil-aprz` (or omit the command
//! for an authenticated shell). A missing token fails before engine resolution.
//! Only use credentials with reviewed, trusted code: recipes and hooks run on
//! the host, and opt-in prevents accidental exposure, not malicious code.
//!
//! The image installs pinned Rust toolchains and minimum-versioned Cargo catalog
//! tools through `just anvil-setup binstall`.
//! Its tag is derived from the Dockerfile and its ignore file, the generated
//! recipe tree, the declared root MSRV, and a root `rust-toolchain` file where
//! the repository owns one, so changes to those inputs select a different
//! image. Docker is
//! supported; Podman is available on a best-effort basis. Repositories that
//! need private feeds can add a host-side credential hook without embedding
//! credentials in the image or command line. See
//! `docs/design/containers.md` for setup, security boundaries, and advanced
//! customization.
//!
//! ## Building another tool on the engine
//!
//! The crate also exposes the catalog engine used by `cargo-anvil`. A
//! downstream tool can start from [`Catalog::anvil`], add, replace, or remove
//! [`Artifact`] values, select its own CLI identity, and pass the result to
//! [`run_app`]:
//!
//! ```no_run
//! use std::process::ExitCode;
//!
//! use cargo_anvil::{Artifact, Catalog, artifacts};
//!
//! fn catalog() -> Catalog {
//!     Catalog::anvil()
//!         .into_builder()
//!         .subcommand("myforge")
//!         .with_artifact(Artifact::owned_file_section(
//!             ".anvil/checks.just",
//!             "source:myforge/checks/extra.just",
//!             "# generated by myforge\n",
//!         ))
//!         .replace_artifact(
//!             artifacts::justfile::checks::clippy().with_body("# custom clippy recipe\n"),
//!         )
//!         .without_artifact(artifacts::region::clippy())
//!         .build()
//!         .expect("the customized catalog has one artifact per target")
//! }
//!
//! fn main() -> ExitCode {
//!     cargo_anvil::run_app(catalog())
//! }
//! ```
//!
//! The engine format remains `anvil`-named on disk. Only one tool manages a
//! repository at a time; switching tools requires `--force` and preserves the
//! normal content-conflict protections.
//!
//! ## In-process catalog updates
//!
//! [`update`] runs the same update engine as the CLI with explicit
//! [`UpdateOptions`] and caller-supplied [`UpdateIo`]. It parses the workspace
//! and lock, plans changes, and applies them through that boundary, without
//! reading process arguments, initializing tracing, consulting Git, or
//! accessing the host environment or current directory.
//!
//! Implement `UpdateIo` over an in-memory repository to test a downstream
//! catalog's actual generation and upgrade behavior, not a mocked result.
//! [`UpdateResult`] reports drift, refusals, diagnostics, and the plan summary;
//! inspect generated files and `.anvil/manifest.toml` in the supplied repository.
//! Use `dry_run` to perform the same planning without writes or deletions.
//! An empty backend set explicitly selects local-only generation.
//!
//! These APIs are supported without any dependency feature, including with
//! `default-features = false`; do not enable `test-util` or use `test_support`.
//! The `memory_catalog` example includes a complete downstream catalog and
//! an in-memory `UpdateIo` implementation. Historical fixtures can be loaded
//! using `include_str!` rather than read or copied at test runtime.
//!
//! More detailed design and operational guidance is available in the
//! `docs/design/` folder.

#![deny(unsafe_code)]

pub(crate) mod anvil;
pub(crate) mod backend;
pub(crate) mod catalog;
pub(crate) mod checksum;
pub(crate) mod cli;
pub(crate) mod decision;
pub(crate) mod dependabot;
pub(crate) mod emit;
pub(crate) mod io;
pub(crate) mod manifest;
pub(crate) mod plan;
pub(crate) mod region;
pub(crate) mod run;
pub(crate) mod update;
pub(crate) mod workspace;

/// Engine internals exposed **only** for this crate's own integration tests
/// (under `tests/`). This is not part of the public API: it is hidden from
/// the docs and may change or disappear at any time. Downstream tool authors
/// must not depend on it — use the crate-root surface (`Catalog`, `Artifact`,
/// `artifacts`, `run_app`, …) instead.
#[doc(hidden)]
#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(coverage_nightly, coverage(off))]
pub mod test_support {
    pub use crate::checksum::checksum_str;
    pub use crate::cli::Cli;
    pub use crate::decision::Decision;
    pub use crate::manifest::{MANIFEST_FILE_NAME as MANIFEST_PATH, Manifest, RegionKey};
    pub use crate::plan::Target;
    pub use crate::region::upsert_region;
    pub use crate::run::{RunOutcome, run_update};

    /// The rustfmt managed-region id, for integration tests.
    ///
    /// Tests use it to exercise the region opt-out / leave-alone behavior.
    /// Exposed as an accessor (rather than a re-export) so the underlying
    /// constant stays `pub(crate)`.
    #[must_use]
    pub fn rustfmt_region_id() -> &'static str {
        crate::anvil::artifacts::region::RUSTFMT_REGION_ID
    }
}

use std::process::ExitCode;

// Crate-root re-exports are limited to what a downstream tool author needs to
// describe a catalog and run it: the process-level `run_app`, the in-process
// update boundary and result, the catalog builder surface, the artifact model,
// the backend enum, and the `artifacts` registry. Everything else — the manifest,
// plan, decision table, region splicing, workspace discovery, the CLI parser,
// and the checksum helpers — is engine internals; it stays crate-private and
// is deliberately not surfaced at the crate root.
pub use anvil::artifacts;
pub use backend::Backend;
pub use catalog::{
    Artifact, Catalog, CatalogBuilder, CliMeta, HostSelector, JsonArrayRegionSpec, OwnedFileSectionSpec, OwnedFileSpec, RegionId,
    RegionSpec, TomlArrayRegionSpec,
};
pub use region::CommentSyntax;
pub use update::{RepositoryEntry, UpdateIo, UpdateOptions, UpdateResult, update};

/// One-call entry point for a tool built on the anvil engine.
///
/// This is the body of `cargo-anvil`'s own `main`, generalized over a
/// [`Catalog`]: it initializes tracing, parses argv against the catalog's
/// CLI identity, runs the update, and maps the result to an [`ExitCode`].
/// A downstream binary's entire `main` is therefore one line:
///
/// ```no_run
/// use std::process::ExitCode;
///
/// use cargo_anvil::Catalog;
///
/// fn main() -> ExitCode {
///     cargo_anvil::run_app(Catalog::anvil())
/// }
/// ```
#[must_use]
#[cfg_attr(coverage_nightly, coverage(off))]
#[expect(
    clippy::needless_pass_by_value,
    reason = "public one-call entry point that owns the catalog for the process lifetime by design"
)]
pub fn run_app(catalog: Catalog) -> ExitCode {
    use tracing_subscriber::fmt::format::FmtSpan;

    tracing_subscriber::fmt()
        .with_target(false)
        .with_level(false)
        .with_span_events(FmtSpan::NONE)
        .without_time()
        .init();

    let cli = match cli::Cli::parse_from_cargo_args(&catalog, std::env::args_os()) {
        Ok(cli) => cli,
        Err(err) => {
            // clap formats and prints the help/error itself.
            err.exit();
        }
    };

    match run::run(&catalog, &cli) {
        Ok(0) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
