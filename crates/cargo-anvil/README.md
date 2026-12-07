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

`cargo-anvil` generates Rust build checks you can run locally, in GitHub Actions,
or in Azure Pipelines. Pull requests check affected crates; scheduled runs check
the whole workspace. Both use the same recipes you commit to the repository.

### Prerequisites

* **Repository:** Start with one Cargo workspace or package at the Git repository
  root. Declare its minimum Rust version with [`rust-version`][__link0].
  The generated recipes support Rust and Cargo **1.95 or newer**.
* **Local tools:** Install [Git][__link1], [Rust via rustup][__link2],
  and [just 1.51.0 or newer][__link3].
  Building the generator with `cargo install` requires **Rust 1.97 or newer**;
  it does not raise your project’s minimum to 1.97. Install
  [PowerShell (`pwsh`)][__link4]
  on Windows or if you use the container recipes.
* **GitHub Actions only:** The generated mutation jobs upload Gamma’s results
  to GitHub code scanning as a SARIF report. On private or internal repositories,
  have an administrator [enable GitHub Code Security in the repository settings][__link5].
  Public repositories can use code scanning without a paid license. If GitHub
  rejects the upload, the job fails even when mutation testing passes. See
  [GitHub’s SARIF upload guide][__link6].
  Local checks and Azure Pipelines do not need GitHub Code Security.
* **Azure Repos only:** After generation, create pipelines from `.pipelines/anvil-pr.yml`
  and `.pipelines/anvil-scheduled.yml`. Add the PR pipeline to the target branch’s
  [build validation policy][__link7];
  committing the YAML alone does not trigger validation on pull requests.

### Quick start

From the repository root:

```console
cargo install --locked cargo-anvil
cargo anvil
just anvil-setup
just anvil-pr
```

`cargo anvil` selects a CI backend from the `origin` remote. To choose
explicitly, use `--backend github`, `--backend ado`, both flags together,
or `--no-backends` for local checks only. Review and commit the generated files.
Teammates and CI do not need to install the generator.

### Running checks

* `just anvil-pr-fast` checks formatting, Clippy lints, documentation,
  dependency policy, and public API types. Use it for quick feedback.
* `just anvil-pr` runs the full PR tier: the fast checks plus tests, coverage,
  examples, minimum-Rust-version tests, fuzzing, and mutation testing.
* `just anvil-scheduled` checks the whole workspace, including runtime analysis
  with Miri, cargo-careful, and Loom, feature combinations, benchmark compilation,
  and a full mutation campaign.

To reproduce a failure, rerun the `anvil-<check>` recipe named in the output.
Use `just --list` to discover checks and `just --usage <recipe>` for options.
See the [tool guide][__link8]
for the full check catalog and configuration references.

### Configuring checks

On GitHub, Anvil’s coverage gate determines whether coverage passes. Codecov
reports results after all test jobs finish; its project and patch checks are
disabled by default. Editing the generated `codecov.yml` makes the repository
responsible for that file. See [GitHub coverage reporting][__link9].

Configure the underlying tool rather than editing its generated recipe.
For example, set formatting rules in `rustfmt.toml`, lint levels in `Cargo.toml`,
and dependency license policy in `deny.toml`. Add project terms to `.spelling`,
one per line. Keep repository settings outside Anvil-managed regions so updates
preserve them.

### Updating an existing setup

Install the newer `cargo-anvil` release, then run `cargo anvil --dry-run`
to preview changes without writing. Run `cargo anvil` to apply them and
review the diff.

If an update conflicts with edits to a file Anvil owns, it keeps your file
and writes the new template alongside it as `<path>.anvil-proposed`.
If you edited a marked region inside a shared file, Anvil refuses to
overwrite it and does not write a proposal. Move your settings outside
the markers, empty the region between them, and rerun `cargo anvil`.


<hr/>
<sub>
This crate was developed as part of <a href="../..">The Oxidizer Project</a>. Browse this crate's <a href="https://github.com/microsoft/ox-tools/tree/main/crates/cargo-anvil">source code</a>.
</sub>

 [__link0]: https://doc.rust-lang.org/cargo/reference/rust-version.html
 [__link1]: https://git-scm.com/downloads
 [__link2]: https://rustup.rs/
 [__link3]: https://just.systems/man/en/installation.html
 [__link4]: https://learn.microsoft.com/powershell/scripting/install/installing-powershell
 [__link5]: https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/enabling-features-for-your-repository/managing-security-and-analysis-settings-for-your-repository
 [__link6]: https://docs.github.com/en/code-security/how-tos/find-and-fix-code-vulnerabilities/integrate-with-existing-tools/upload-sarif-file
 [__link7]: https://learn.microsoft.com/azure/devops/repos/git/branch-policies#build-validation
 [__link8]: https://github.com/microsoft/ox-tools/blob/main/crates/cargo-anvil/docs/tools.md
 [__link9]: https://github.com/microsoft/ox-tools/blob/main/crates/cargo-anvil/docs/design/github.md#coverage
