# Tools and configuration

The [check catalog](design/checks.md) lists the tools in each pull-request and
scheduled group and explains what each check validates. The
[local setup guide](design/local.md#setup-and-version-policy) explains how to
install the tools for one check, a group, or the full catalog.

## Source, documentation, and dependencies

| Tool | What it does or where to configure it |
|---|---|
| rustfmt | Formats Rust source. Set [formatting options](https://github.com/rust-lang/rustfmt/blob/master/Configurations.md) in `rustfmt.toml`. |
| Clippy | Lints Rust code. Set [lint levels](https://github.com/rust-lang/cargo/blob/master/doc/book/src/reference/manifest.md#the-lints-section) in `Cargo.toml` and Clippy-specific options in `clippy.toml`. |
| `cargo-sort` | Checks dependency ordering and formatting in Cargo manifests. |
| `cargo-heather` | Checks source files for license headers. See the [tool guide](../../cargo-heather/README.md). |
| `cargo-doc2readme` | Generates crate READMEs from rustdoc. See [README checks and package opt-outs](design/checks.md#pr-fast). |
| `cargo-spellcheck` and `cargo-spellcheck-helper` | Check spelling and prepare the dictionary. Add project terms to `.spelling`, one per line. |
| `cargo-deny` | Checks dependency licenses, bans, sources, and advisories. Set policy in `deny.toml`; see [license settings](https://github.com/EmbarkStudios/cargo-deny/blob/main/docs/src/checks/licenses/cfg.md). |
| `cargo-audit` | Checks `Cargo.lock` against RustSec advisories. See [PR and scheduled advisory checks](design/checks.md#scheduled-advisories). |
| `cargo-aprz` | Reports on dependency health. See the [tool guide](../../cargo-aprz/README.md). |
| `cargo-ensure-no-cyclic-deps` | Rejects dependency cycles between workspace packages. |
| `cargo-ensure-no-default-features` | Checks the workspace's default-feature policy. |
| `cargo-ensure-no-test-features` | Rejects test-only features in production dependencies. Override the defaults in [`.anvil/deny-test-features.json`](design/checks.md#test-only-features). |
| `cargo-unused-deps` and `cargo-udeps` | Find unused dependencies. The former also checks workspace dependency inheritance; see [unused dependency checks](design/local.md#unused-dependencies). |
| `cargo-check-external-types` | Checks third-party types exposed in public library APIs. Declare allowed types in the package's `Cargo.toml` metadata. |

## Testing and coverage

| Tool | What it does or where to configure it |
|---|---|
| `cargo-nextest` | Runs test binaries, including [scheduled Loom tests](design/checks.md#scheduled-runtime-analysis). Cargo and rustdoc run documentation tests separately. |
| `cargo-llvm-cov` and `cargo-coverage-gate` | Collect coverage and enforce thresholds. Configure the [coverage gate](../../cargo-coverage-gate/README.md) in Cargo metadata. |
| Miri | Interprets Rust tests to detect undefined behavior. See [package and test exclusions](design/local.md#5-miri-execution-customization). |
| `cargo-careful` | Runs tests against a debug-instrumented standard library to catch additional runtime errors. |
| Loom | Explores thread interleavings. Opt in with a `loom` feature and a dedicated test target. |
| `cargo-bolero` | Runs [fuzz targets](design/checks.md#pr-fuzzing) on Linux. |
| `cargo-gamma` | Runs mutation tests on the PR diff or the full workspace. Configure campaigns in [`gamma.toml`](../../cargo-gamma/README.md). |
| `cargo-hack` | Checks feature combinations in the [scheduled exhaustive group](design/checks.md#scheduled-exhaustive). |

## Setup and execution

| Tool | Role |
|---|---|
| `cargo-anvil` | Generates and updates the repository's checks. It is not required to run them afterward. |
| `just` | Runs the generated checks locally and in CI. Use `just --list` to discover commands. |
| Git and `cargo-delta` | Identify changes and select affected packages. See [impact scope controls](design/local.md#scope-controls). |
| `cargo-each` | Runs Cargo commands across selected workspace packages. |
| rustup, Cargo, rustc, and rustdoc | Install toolchains, build packages, and build and test documentation. Setup also installs `rust-src` and `llvm-tools` for checks that need them. See [toolchain selection](design/local.md#the-stable-rust-toolchain). |
| `cargo-binstall` | Optionally installs prebuilt Cargo tools instead of compiling them. See [setup and version policy](design/local.md#setup-and-version-policy). |
| PowerShell (`pwsh`), Docker, and Podman | PowerShell runs Windows recipes and the optional container launcher. Docker is supported for [container runs](design/containers.md); Podman is best effort. |
