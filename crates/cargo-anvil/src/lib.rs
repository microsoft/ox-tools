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
//! `cargo-anvil` generates Rust build checks you can run locally, in GitHub Actions,
//! or in Azure Pipelines. Pull requests check affected crates; scheduled runs check
//! the whole workspace. Both use the same recipes you commit to the repository.
//!
//! ## Prerequisites
//!
//! - **Repository:** Start with one Cargo workspace or package at the Git repository
//!   root. Declare its minimum Rust version with [`rust-version`](https://doc.rust-lang.org/cargo/reference/rust-version.html).
//!   The generated recipes support Rust and Cargo **1.95 or newer**.
//! - **Local tools:** Install [Git](https://git-scm.com/downloads), [Rust via rustup](https://rustup.rs/),
//!   and [just 1.51.0 or newer](https://just.systems/man/en/installation.html).
//!   Building the generator with `cargo install` requires **Rust 1.97 or newer**;
//!   it does not raise your project's minimum to 1.97. Install
//!   [PowerShell (`pwsh`)](https://learn.microsoft.com/powershell/scripting/install/installing-powershell)
//!   on Windows or if you use the container recipes.
//! - **GitHub Actions only:** The generated mutation jobs upload Gamma's results
//!   to GitHub code scanning as a SARIF report. On private or internal repositories,
//!   have an administrator [enable GitHub Code Security in the repository settings](https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/enabling-features-for-your-repository/managing-security-and-analysis-settings-for-your-repository).
//!   Public repositories can use code scanning without a paid license. If GitHub
//!   rejects the upload, the job fails even when mutation testing passes. See
//!   [GitHub's SARIF upload guide](https://docs.github.com/en/code-security/how-tos/find-and-fix-code-vulnerabilities/integrate-with-existing-tools/upload-sarif-file).
//!   Local checks and Azure Pipelines do not need GitHub Code Security.
//! - **Azure Repos only:** After generation, create pipelines from `.pipelines/anvil-pr.yml`
//!   and `.pipelines/anvil-scheduled.yml`. Add the PR pipeline to the target branch's
//!   [build validation policy](https://learn.microsoft.com/azure/devops/repos/git/branch-policies#build-validation);
//!   committing the YAML alone does not trigger validation on pull requests.
//!
//! ## Quick start
//!
//! From the repository root:
//!
//! ```console
//! cargo install --locked cargo-anvil
//! cargo anvil
//! just anvil-setup
//! just anvil-pr
//! ```
//!
//! `cargo anvil` selects a CI backend from the `origin` remote. To choose
//! explicitly, use `--backend github`, `--backend ado`, both flags together,
//! or `--no-backends` for local checks only. Review and commit the generated files.
//! Teammates and CI do not need to install the generator.
//!
//! ## Running checks
//!
//! - `just anvil-pr-fast` checks formatting, Clippy lints, documentation,
//!   dependency policy, and public API types. Use it for quick feedback.
//! - `just anvil-pr` runs the full PR tier: the fast checks plus tests, coverage,
//!   examples, minimum-Rust-version tests, fuzzing, and mutation testing.
//! - `just anvil-scheduled` checks the whole workspace, including runtime analysis
//!   with Miri, cargo-careful, and Loom, feature combinations, benchmark compilation,
//!   and a full mutation campaign.
//!
//! To reproduce a failure, rerun the `anvil-<check>` recipe named in the output.
//! Use `just --list` to discover checks and `just --usage <recipe>` for options.
//! See the [tool guide](https://github.com/microsoft/ox-tools/blob/main/crates/cargo-anvil/docs/tools.md)
//! for the full check catalog and configuration references.
//!
//! ## Configuring checks
//!
//! On GitHub, Anvil's coverage gate determines whether coverage passes. Codecov
//! reports results after all test jobs finish; its project and patch checks are
//! disabled by default. Editing the generated `codecov.yml` makes the repository
//! responsible for that file. See [GitHub coverage reporting](https://github.com/microsoft/ox-tools/blob/main/crates/cargo-anvil/docs/design/github.md#coverage).
//!
//! Configure the underlying tool rather than editing its generated recipe.
//! For example, set formatting rules in `rustfmt.toml`, lint levels in `Cargo.toml`,
//! and dependency license policy in `deny.toml`. Add project terms to `.spelling`,
//! one per line. Keep repository settings outside Anvil-managed regions so updates
//! preserve them.
//!
//! ## Updating an existing setup
//!
//! Install the newer `cargo-anvil` release, then run `cargo anvil --dry-run`
//! to preview changes without writing. Run `cargo anvil` to apply them and
//! review the diff.
//!
//! If an update conflicts with edits to a file Anvil owns, it keeps your file
//! and writes the new template alongside it as `<path>.anvil-proposed`.
//! If you edited a marked region inside a shared file, Anvil refuses to
//! overwrite it and does not write a proposal. Move your settings outside
//! the markers, empty the region between them, and rerun `cargo anvil`.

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
