# Spellotron distribution

Spellotron is currently released one way: as the `cargo-spellotron` crate on crates.io, through this
repository's ordinary crate release process. Users install it with
`cargo install cargo-spellotron --locked`.

The repository also holds everything needed to distribute Spellotron through many other channels:
prebuilt archives on GitHub Releases, `cargo binstall`, a GitHub Action, a container image, PyPI and
npm launchers, Visual Studio Code and Open VSX extensions, a Zed extension, pre-commit hooks,
Homebrew, Scoop, and winget. That material is **dormant**. It is kept and reviewed as source, but no
CI workflow runs it, nothing publishes it, and the user documentation does not mention it.

This guide describes each dormant artifact and the exact steps to activate and publish it.

* [What ships today](#what-ships-today)
* [Inventory of dormant material](#inventory-of-dormant-material)
* [How the pieces depend on each other](#how-the-pieces-depend-on-each-other)
* [Activating the integration CI](#activating-the-integration-ci)
* [Activating the release pipeline](#activating-the-release-pipeline)
  * [1. Configure the repository](#1-configure-the-repository)
  * [2. Move the workflows back](#2-move-the-workflows-back)
  * [3. Restore the host release jobs](#3-restore-the-host-release-jobs)
  * [4. Add draft releases to the Ark release publisher](#4-add-draft-releases-to-the-ark-release-publisher)
  * [5. Restore the `cargo binstall` metadata](#5-restore-the-cargo-binstall-metadata)
  * [6. Restore the Dependabot entries](#6-restore-the-dependabot-entries)
  * [7. Refresh pins and versions, then validate](#7-refresh-pins-and-versions-then-validate)
  * [8. Update the user documentation](#8-update-the-user-documentation)
* [Channels](#channels)
  * [Prebuilt archives on GitHub Releases](#prebuilt-archives-on-github-releases)
  * [`cargo binstall`](#cargo-binstall)
  * [The GitHub Action](#the-github-action)
  * [Container image on GHCR](#container-image-on-ghcr)
  * [PyPI](#pypi)
  * [npm](#npm)
  * [Visual Studio Code and Open VSX](#visual-studio-code-and-open-vsx)
  * [Zed](#zed)
  * [pre-commit hooks](#pre-commit-hooks)
  * [Homebrew](#homebrew)
  * [Scoop](#scoop)
  * [winget](#winget)
* [Release governance](#release-governance)
  * [Release flow](#release-flow)
  * [Workflow controls](#workflow-controls)
  * [Trust per install channel](#trust-per-install-channel)
  * [Required repository settings](#required-repository-settings)
  * [Audit process](#audit-process)
* [Release checklist](#release-checklist)

## What ships today

A Spellotron release uses the same process as every other crate in this repository:

1. Run `.\scripts\release-crate.ps1 <crate> [version]` for each Spellotron crate being released and
   submit the result as a pull request.
2. Once it merges, the repository automation tags the commit (`cargo-spellotron-v<version>` and so
   on) and publishes the crates to crates.io.
3. The `Publish GitHub Release` workflow creates an ordinary GitHub release for each tag, with notes
   generated from the commit messages and no attached assets.

The crates published are `cargo-spellotron`, `cargo-spellotron-lib`, `cargo-spellotron-lsp`,
`cargo-spellotron-engine`, `cargo-spellotron-extract`, and `cargo-spellotron-text`. Only
`cargo-spellotron` is a supported interface; the others are internal implementation details,
published so that `cargo install` can resolve them.

Before a release, check that every crate still packages. `cargo package` reports each package's
compressed size, which must stay under crates.io's 10 MB upload limit; the crates carrying
dictionary data are the ones to watch:

```console
$ python3 spellotron/ci/package-crates.py
```

The Spellotron crates are otherwise validated by the workspace's generated Anvil checks, like
every other crate here.

## Inventory of dormant material

| Path | What it is |
| --- | --- |
| [`distribution/workflows/spellotron.yml`](distribution/workflows/spellotron.yml) | The integration CI workflow: editor client tests, package validation, release-infrastructure tests, flaky-test and duration reporting, container lint, portability, and release dry runs |
| [`distribution/workflows/spellotron-action.yml`](distribution/workflows/spellotron-action.yml) | Tests the GitHub Action on Linux, Windows, and macOS against a build of the commit under review |
| [`distribution/workflows/spellotron-release.yml`](distribution/workflows/spellotron-release.yml) | The reusable distribution workflow: builds, attests, and publishes every artifact for a release tag |
| [`distribution/.pre-commit-hooks.yaml`](distribution/.pre-commit-hooks.yaml) | The pre-commit hook definitions; pre-commit reads them only at the repository root |
| [`action/action.yml`](action/action.yml) | The composite GitHub Action |
| [`Dockerfile`](Dockerfile) | The container image recipe |
| [`editors/vscode/`](editors/vscode) | The Visual Studio Code extension |
| [`editors/zed/`](editors/zed) | The Zed extension |
| [`editors/tests/`](editors/tests) | End-to-end tests of the Helix, Neovim, and Visual Studio Code clients against the real server |
| [`packaging/pypi/`](packaging/pypi) | The PyPI launcher package |
| [`packaging/npm/`](packaging/npm) | The npm launcher package |
| [`packaging/homebrew/`](packaging/homebrew) | The Homebrew formula |
| [`packaging/scoop/`](packaging/scoop) | The Scoop manifest |
| [`packaging/winget/`](packaging/winget) | The winget manifests |
| [`ci/`](ci) | Packaging, validation, and release-verification scripts, and their tests |

The scripts under `ci/` and the dormant workflows refer to the workflows by their active paths under
`.github/workflows/` and to the hooks file at the repository root. That is intentional: those paths
become correct again when the material is activated.

A few pieces of active configuration were removed when the material went dormant. Their exact
contents are reproduced in the activation steps below:

* the Spellotron jobs in `.github/workflows/publish-gh-release.yml`,
* a `--draft` switch for `cargo ark publish-github-release`,
* the `[package.metadata.binstall]` table in `crates/cargo-spellotron/Cargo.toml`,
* the npm, Docker, and pip entries in `.github/dependabot.yml`,
* the nextest `ci` profile in `.config/nextest.toml`.

## How the pieces depend on each other

Two groups can be activated separately.

* **The integration CI** (`spellotron.yml` and `spellotron-action.yml`) only validates. It needs no
  secrets, publishes nothing, and can run on pull requests before any channel is released.
* **The release pipeline** (`spellotron-release.yml`, called from `publish-gh-release.yml`) builds
  eight prebuilt archives, attaches them to a draft GitHub release, verifies them, publishes the
  release, and then publishes the package channels.

Almost every channel consumes the release archives, so the release pipeline is a prerequisite for
all of them except the editor extensions' build. The release archive names are part of the published
interface: `spellotron-<target>.tar.gz` for the six Unix targets and `spellotron-<target>.zip` for
the two Windows ones. Changing them breaks `cargo binstall`, the Homebrew formula, the Scoop
manifest, the winget manifests, the Dockerfile, the launchers, and the GitHub Action at once;
`ci/artifact-interface.test.py` checks that they all agree.

| Channel | Needs the release pipeline | Published by | Needs an external account or secret |
| --- | --- | --- | --- |
| Prebuilt archives | yes | `spellotron-release.yml` | no |
| `cargo binstall` | yes | crates.io metadata | no |
| GitHub Action | yes | the tag itself | no |
| Container image | yes | `publish-container` | no (uses `GITHUB_TOKEN`) |
| PyPI | yes | `publish-pypi` | PyPI trusted publisher |
| npm | yes | `publish-npm` | npm trusted publisher |
| Visual Studio Code and Open VSX | for publishing | `publish-vscode` | `VSCE_PAT`, `OVSX_PAT` |
| Zed | for publishing | a maintainer's pull request | no |
| pre-commit hooks | no | the tag itself | no |
| Homebrew, Scoop, winget | yes | a maintainer's submission | an account on the target repository |

## Activating the integration CI

1. Move the two validation workflows back:

   ```console
   $ git mv spellotron/distribution/workflows/spellotron.yml .github/workflows/spellotron.yml
   $ git mv spellotron/distribution/workflows/spellotron-action.yml .github/workflows/spellotron-action.yml
   ```

2. Move the pre-commit hooks back, because the `tests` job runs them:

   ```console
   $ git mv spellotron/distribution/.pre-commit-hooks.yaml .pre-commit-hooks.yaml
   ```

3. Restore the nextest `ci` profile at the end of `.config/nextest.toml`. The `tests` job runs it,
   and the flake and duration checks read its JUnit report:

   ```toml
   # The Spellotron test job in `.github/workflows/spellotron.yml` runs this profile. A test that
   # passes only on retry is reported as flaky in the JUnit file at `target/nextest/ci/junit.xml`,
   # which `spellotron/ci/flake-report.sh` and `spellotron/ci/test-duration.py` read.
   [profile.ci]
   retries = 2
   fail-fast = false

   [profile.ci.junit]
   path = "junit.xml"
   ```

4. Re-add the Dependabot entries from [step 6](#6-restore-the-dependabot-entries), so the
   Visual Studio Code lock file, the container base image, and the CI scripts' Python requirements
   receive updates.

5. Refresh the workflows' action pins (see [step 7](#7-refresh-pins-and-versions-then-validate)).

6. The `infrastructure` job runs the release-governance tests, which require the release pipeline to
   be active. Until it is, remove `release-governance.test.py` and the `gov-*` fixtures of
   `guard-fixtures.test.sh` from that job, or activate both groups together.

7. Add the new required checks to the repository's branch protection if they should gate merges.

The jobs of `spellotron.yml`:

| Job | What it checks |
| --- | --- |
| `editor-tests` | the Neovim, Helix, Visual Studio Code, and Generic LSP Client end-to-end tests; that [the editor guide](../crates/cargo-spellotron/docs/EDITORS.md) matches the tested fixtures; the Zed extension's tests, lints, and dependency policy |
| `packaging` | builds and validates the PyPI, npm, Visual Studio Code, and Zed packages, and runs the launchers' tests |
| `infrastructure` | action pins, artifact-name agreement, release governance, release checksums, the shell test suite under `ci/`, and `package-crates.py` |
| `tests` | the Spellotron crates' tests under the nextest `ci` profile; fails on any test that passed only on retry, and when the run exceeds 300 seconds or one test exceeds 10 seconds; runs the pre-commit hooks as pre-commit does |
| `container` | validates the Dockerfile and the container publishing job, and lints the Dockerfile without building |
| `portability` | checks the text, extraction, and engine crates on `wasm32-unknown-unknown`, `x86_64-unknown-linux-musl`, and `aarch64-unknown-linux-gnu` |
| `release-dry-run` | on pull requests, cross-builds and runs the binary for the musl and ARM64 targets |

While the workflow is dormant, the portability constraint (no C, no `build.rs`, and no generated
grammars in the text, extraction, and engine crates) is enforced only by review. Check it by hand
after changing their dependencies:

```console
$ rustup target add wasm32-unknown-unknown
$ cargo check --locked --target wasm32-unknown-unknown -p cargo-spellotron-text -p cargo-spellotron-extract -p cargo-spellotron-engine
```

Any script under `ci/` can be run locally from the repository root. Install the YAML parser some of
them need first:

```console
$ pip install --require-hashes -r spellotron/ci/requirements.txt
$ python3 spellotron/ci/artifact-interface.test.py
$ bash spellotron/ci/validate-archive.test.sh
```

## Activating the release pipeline

Do these steps in one pull request, after the integration CI is active.

### 1. Configure the repository

Configure the `release` environment, the tag ruleset, immutable releases, the trusted publishers,
and the secrets listed under [Required repository settings](#required-repository-settings). These
cannot be set from repository files and must exist before the first tag is pushed.

### 2. Move the workflows back

```console
$ git mv spellotron/distribution/workflows/spellotron-release.yml .github/workflows/spellotron-release.yml
```

### 3. Restore the host release jobs

In `.github/workflows/publish-gh-release.yml`, Spellotron tags must be released by a gated job that
creates a draft, followed by a call to the distribution workflow. Make three changes.

Extend the header comment:

```yaml
# A Spellotron release is created
# as a draft, which `spellotron-release.yml` publishes once every asset is
# attached and verified.
```

Exclude Spellotron tags from the ordinary job, and stop its checkout from persisting credentials:

```yaml
  create-release:
    # Spellotron releases are created by `create-spellotron-release` instead, behind the gated
    # `release` environment, whose deployment policy admits only Spellotron tags.
    if: ${{ !startsWith(inputs.tag || github.ref_name, 'cargo-spellotron-v') }}
    runs-on: ubuntu-latest
    permissions:
      contents: write
    steps:
    - name: Checkout
      uses: actions/checkout@<pin>
      with:
        fetch-depth: 0
        lfs: true
        persist-credentials: false
```

Append the two Spellotron jobs, using the same checkout pin as the existing job:

```yaml
  # A Spellotron release starts as a draft: the distribution workflow attaches and verifies every
  # asset, then publishes it.
  create-spellotron-release:
    if: startsWith(inputs.tag || github.ref_name, 'cargo-spellotron-v')
    runs-on: ubuntu-latest
    environment: release
    permissions:
      contents: write
    steps:
    - name: Checkout
      uses: actions/checkout@<pin>
      with:
        fetch-depth: 0
        lfs: true
        persist-credentials: false

    - name: Install Rust
      # With no explicit toolchain, rustup uses the pin in rust-toolchain.toml.
      run: rustup toolchain install --profile minimal --no-self-update

    - name: Create the draft GitHub Release
      env:
        GH_TOKEN: ${{ github.token }}
        RELEASE_REPO: ${{ github.repository }}
        RELEASE_TAG: ${{ inputs.tag || github.ref_name }}
      run: cargo run --locked --package cargo-ark -- publish-github-release "$RELEASE_TAG" --repo "$RELEASE_REPO" --draft

  spellotron-distribution:
    needs: create-spellotron-release
    if: startsWith(inputs.tag || github.ref_name, 'cargo-spellotron-v')
    permissions:
      contents: write
      attestations: write
      id-token: write
      packages: write
    uses: ./.github/workflows/spellotron-release.yml
    with:
      tag: ${{ inputs.tag || github.ref_name }}
    secrets:
      VSCE_PAT: ${{ secrets.VSCE_PAT }}
      OVSX_PAT: ${{ secrets.OVSX_PAT }}
```

Also add a sentence to the "GitHub Release Notes" section of the root `README.md`:

```markdown
Spellotron tags (`cargo-spellotron-v*`) are created with `--draft`, which creates the
release as a draft; Spellotron's distribution workflow attaches and verifies the binaries
before it publishes the release.
```

### 4. Add draft releases to the Ark release publisher

In `crates/cargo-ark/src/publish_github_release.rs`, add a `--draft` field to `Args`:

```rust
    /// Create an unpublished draft for a later job to publish once all assets are attached.
    #[arg(long)]
    pub(super) draft: bool,
```

Pass it on in `create_release`:

```rust
    let mut command = vec!["release", "create", &args.tag, "--repo", repo, "--title", &title, "--notes", body];
    if args.draft {
        command.push("--draft");
    }
    gh(&command)
```

Add `draft: false` to every `Args` literal in the tests, and a test for the new switch:

```rust
    #[test]
    fn draft_creates_an_unpublished_release() -> Result<(), AppError> {
        let args = Args {
            tag: "sample-v1.0.0".to_owned(),
            repo: Some("microsoft/ox-tools".to_owned()),
            dry_run: false,
            draft: true,
        };
        let mut called = false;
        create_release(&args, "sample", "1.0.0", "release notes", |args| {
            assert_eq!(args.first().copied(), Some("release"));
            assert_eq!(args.last().copied(), Some("--draft"));
            assert_eq!(args.iter().filter(|arg| **arg == "--draft").count(), 1);
            called = true;
            Ok(())
        })?;
        assert!(called);
        Ok(())
    }
```

### 5. Restore the `cargo binstall` metadata

Add this to `crates/cargo-spellotron/Cargo.toml`, after the dependencies. It takes effect with the
next crates.io release of `cargo-spellotron`, so publish the crate only once the pipeline has
uploaded archives for that version:

```toml
# Lets `cargo binstall cargo-spellotron` fetch a released archive instead of compiling one, which is
# the difference between a five-second install and a five-minute one. The URL and layout have to
# match what the release workflow uploads, so the two are changed together or not at all.
[package.metadata.binstall]
pkg-url = "https://github.com/microsoft/ox-tools/releases/download/cargo-spellotron-v{ version }/spellotron-{ target }{ archive-suffix }"
bin-dir = "{ bin }{ binary-ext }"
pkg-fmt = "tgz"

[package.metadata.binstall.overrides.x86_64-pc-windows-msvc]
pkg-fmt = "zip"

[package.metadata.binstall.overrides.aarch64-pc-windows-msvc]
pkg-fmt = "zip"
```

### 6. Restore the Dependabot entries

Append to `.github/dependabot.yml`:

```yaml
# The Visual Studio Code extension's build and publishing toolchain.
- package-ecosystem: "npm"
  directory: "/spellotron/editors/vscode"
  schedule:
    interval: "weekly"
    day: "monday"
    time: "07:00"
    timezone: "UTC"
  commit-message:
    prefix: "chore: "
  cooldown:
    default-days: 7

# The Spellotron container's digest-pinned base image.
- package-ecosystem: "docker"
  directory: "/spellotron"
  schedule:
    interval: "monthly"
  commit-message:
    prefix: "chore: "

# The hashed Python requirements of the Spellotron CI scripts.
- package-ecosystem: "pip"
  directory: "/spellotron/ci"
  schedule:
    interval: "monthly"
  commit-message:
    prefix: "chore: "
```

### 7. Refresh pins and versions, then validate

* Dormant workflows receive no Dependabot updates. Update every `uses:` pin in the three workflows
  and `action/action.yml` to a current release, pinned by full commit SHA with a version comment;
  `ci/action-pins.test.py` rejects anything else. Refresh the digest of the Alpine base image in
  `Dockerfile` and the hashes in `ci/requirements.txt`.
* Set the versions in `packaging/pypi/pyproject.toml` and `packaging/npm/package.json` to the
  release version; the publish jobs refuse a tag that does not match.
* Run the infrastructure checks locally:

  ```console
  $ pip install --require-hashes -r spellotron/ci/requirements.txt
  $ python3 spellotron/ci/action-pins.test.py
  $ python3 spellotron/ci/artifact-interface.test.py
  $ python3 spellotron/ci/cargo-package-selectors.test.py
  $ python3 spellotron/ci/release-governance.test.py
  $ python3 spellotron/ci/release-checksums.test.py
  $ for test in spellotron/ci/*.test.sh; do bash "$test"; done
  ```

* Rehearse with a prerelease tag before the first real release, and confirm every channel in the
  [release checklist](#release-checklist).

### 8. Update the user documentation

The user documentation describes only `cargo install`. As each channel goes live, document it for
users; the text removed when distribution went dormant can be recovered from the Git history of
these files:

* [`guide.md`](../crates/cargo-spellotron/docs/guide.md): a "prebuilt binary" installation section
  with the archive table and the attestation check, `cargo binstall`, the GitHub Action (inputs,
  pull-request diff gating, SARIF upload), the pre-commit hooks, and Docker.
* [`EDITORS.md`](../crates/cargo-spellotron/docs/EDITORS.md): installing the Visual Studio Code
  extension and the Zed extension. Keep the "As a task" and "As a language server" sections intact:
  `editors/tests/check_docs_sync.py` compares their code blocks with the tested fixtures.
* The design document's system context, which names the GitHub Action and the editor adapters.
* The Zed extension's "not on the PATH" error message, which recommends `cargo binstall`.

## Channels

Each channel below lists what it is, the files involved, how to activate it, how a release
publishes it, and how to verify the result.

### Prebuilt archives on GitHub Releases

**What it is.** Eight archives per release, each holding both executable names (`spellotron` and
`cargo-spellotron`), the README, and the project and bundled-data license notices. Each archive is
accompanied by two checksum sidecars (`<archive>.sha256` and `spellotron-<target>.sha256`) and a
Sigstore attestation bundle (`<archive>.sigstore.json`), 32 assets in total:

| Platform | Archive |
| --- | --- |
| Linux, x86-64 | `spellotron-x86_64-unknown-linux-gnu.tar.gz` |
| Linux, x86-64, static | `spellotron-x86_64-unknown-linux-musl.tar.gz` |
| Linux, ARM64 | `spellotron-aarch64-unknown-linux-gnu.tar.gz` |
| Linux, ARM64, static | `spellotron-aarch64-unknown-linux-musl.tar.gz` |
| macOS, Intel | `spellotron-x86_64-apple-darwin.tar.gz` |
| macOS, Apple silicon | `spellotron-aarch64-apple-darwin.tar.gz` |
| Windows, x86-64 | `spellotron-x86_64-pc-windows-msvc.zip` |
| Windows, ARM64 | `spellotron-aarch64-pc-windows-msvc.zip` |

**Files.** `spellotron-release.yml` (`build-assets`, `attest-assets`, `verify-action`,
`publish-release`), `ci/validate-archive.py`, `ci/verify-release.sh`, and the host jobs in
`publish-gh-release.yml`.

**Activate.** Follow [Activating the release pipeline](#activating-the-release-pipeline).

**Publish.** Pushing a `cargo-spellotron-v<version>` tag (the normal crate release automation does
this) runs the pipeline. The release build replaces the raised `target-cpu` that
`.cargo/config.toml` sets with the architecture baseline, and uses the `dist` profile.

**Verify.** The release is no longer a draft and has all 32 assets. Check one archive:

```console
$ VERSION=0.1.0
$ TARGET=x86_64-unknown-linux-musl
$ BASE=https://github.com/microsoft/ox-tools/releases/download/cargo-spellotron-v$VERSION
$ curl -fsSLO "$BASE/spellotron-$TARGET.tar.gz"
$ curl -fsSLO "$BASE/spellotron-$TARGET.tar.gz.sha256"
$ curl -fsSLO "$BASE/spellotron-$TARGET.tar.gz.sigstore.json"
$ sha256sum --check "spellotron-$TARGET.tar.gz.sha256"
$ gh attestation verify "spellotron-$TARGET.tar.gz" \
    --bundle "spellotron-$TARGET.tar.gz.sigstore.json" --repo microsoft/ox-tools \
    --signer-workflow microsoft/ox-tools/.github/workflows/spellotron-release.yml \
    --source-ref "refs/tags/cargo-spellotron-v$VERSION" --deny-self-hosted-runners
```

### `cargo binstall`

**What it is.** Metadata in the `cargo-spellotron` manifest telling `cargo binstall` where to find
the prebuilt archive, so `cargo binstall cargo-spellotron` downloads instead of compiling.

**Files.** The `[package.metadata.binstall]` table in `crates/cargo-spellotron/Cargo.toml`.

**Activate.** [Step 5](#5-restore-the-cargo-binstall-metadata).

**Publish.** The metadata ships with the next crates.io release of `cargo-spellotron`.

**Verify.** `cargo binstall --dry-run cargo-spellotron` resolves to the GitHub release URL rather
than to a source build.

### The GitHub Action

**What it is.** A composite action that downloads the archive for the runner, verifies its checksum
and attestation, puts the binary on `PATH`, and runs `spellotron check`. It is versioned by the
crate tags: `uses: microsoft/ox-tools/spellotron/action@cargo-spellotron-v<version>`. There is no
moving `v1` tag in this multi-crate repository.

**Files.** `action/action.yml`, `spellotron-action.yml`, and the `verify-action` release job.

**Activate.** Activate the release pipeline and `spellotron-action.yml`, which exercises the action
on all three runner operating systems against a binary built from the commit under review, and runs
the download, checksum, attestation, validation, and unpack path against a release-shaped archive
through the `release_url` input with a recording stand-in for `gh`.

**Publish.** Nothing to publish: the release tag is the version. `verify-action` runs the real path
against the unpublished assets before the release is published. Listing the action on the GitHub
Marketplace would need an `action.yml` at a repository root, which this layout does not have.

**Verify.** A workflow using the new tag runs and annotates a deliberate misspelling.

### Container image on GHCR

**What it is.** A small Alpine image, `ghcr.io/microsoft/cargo-spellotron`, holding the static musl
binary and Alpine's `hunspell-en` and running as an unprivileged `spellotron` user. Nothing is
compiled: the Dockerfile fetches and verifies the release archive for its `VERSION` argument, so the
image can only be built once that release exists.

**Files.** `Dockerfile`, `ci/validate-container.py`, the `publish-container` release job, and the
`container` CI job.

**Activate.** Activate the release pipeline. The job authenticates with the workflow's
`GITHUB_TOKEN`; no other secret is needed. After the first push, make the package public in the
organization's package settings and link it to this repository.

**Publish.** `publish-container` builds for `linux/amd64` and `linux/arm64`, pushes the version tag
together with the moving `<major>.<minor>`, `<major>`, and `latest` tags, and attaches provenance to
the published digest.

**Verify.** Build locally from the repository root, then run the published image:

```console
$ docker build -f spellotron/Dockerfile --build-arg VERSION=0.1.0 -t spellotron:0.1.0 .
$ docker run --rm -v "$PWD:/work" ghcr.io/microsoft/cargo-spellotron:0.1.0 check
```

`fix` can update a bind mount only when the container user's mapped UID can write the files.

### PyPI

**What it is.** A `spellotron` package on PyPI that is a thin launcher, not a build of the tool.
Installing it compiles nothing and pulls in no dependencies; the first run downloads the release
archive for the host, checks it against a SHA-256 digest embedded in the package, unpacks it into a
per-user cache, and runs it. The package version is the release it fetches.

**Files.** `packaging/pypi/`, `ci/package-pypi.py` (builds the wheel and sdist from the standard
library alone and validates them), `ci/release_checksums.py`, and the `publish-pypi` release job.

**Activate.**

1. Activate the release pipeline.
2. Claim the `spellotron` project name on PyPI.
3. Register a trusted publisher for `microsoft/ox-tools`, environment `release`, with the workflow
   file PyPI's documentation names for reusable workflows (currently the caller,
   `publish-gh-release.yml`). No PyPI token is stored.

**Publish.** Set `version` in `packaging/pypi/pyproject.toml` to the release version in the release
pull request. `publish-pypi` verifies every archive's attestation, records their digests, embeds
them as `spellotron/_checksums.py`, checks the version against the tag, and publishes through
trusted publishing. The launcher trusts only the embedded digests, never the release page's
sidecars, so a package built without them refuses to download anything.

**Verify.** `pipx run spellotron --version` prints the release version. The launcher's offline tests
run with `python3 -m unittest` in `packaging/pypi`.

### npm

**What it is.** A `spellotron` package on npm built the same way as the PyPI one: a dependency-free
Node launcher that downloads, verifies, caches, and runs the release binary on first use. Nothing is
fetched during `npm install`.

**Files.** `packaging/npm/`, `ci/package-npm.py` (validates the manifest and that `npm pack` ships
only the launcher), and the `publish-npm` release job.

**Activate.**

1. Activate the release pipeline.
2. Claim the `spellotron` package name on npm.
3. Register a trusted publisher for `microsoft/ox-tools`, environment `release`, with the workflow
   file as npm matches it for reusable workflows. The caller is `publish-gh-release.yml` and the
   publishing job is in `spellotron-release.yml`; confirm which one npm expects with a prerelease.
4. Set the package to disallow token publishing, and revoke any `NPM_TOKEN`.

**Publish.** Set `version` in `packaging/npm/package.json` to the release version in the release
pull request. `publish-npm` checks the version against the tag, embeds the attested archive digests
as `lib/checksums.json`, validates the package, and runs `npm publish --provenance` through trusted
publishing. It selects Node.js using `SPELLOTRON_NPM_PUBLISH_NODE` in
[`tooling-versions.env`](editors/vscode/tooling-versions.env) and requires npm 11.5.1 or newer.

**Verify.** `npx spellotron --version` prints the release version, and the package page shows the
provenance statement. The launcher's offline tests run with `npm test` in `packaging/npm`.

### Visual Studio Code and Open VSX

**What it is.** A small TypeScript extension that finds the `spellotron` binary (from the
`spellotron.path` setting, then `PATH`) and starts the language server, so Visual Studio Code gets
live diagnostics and quick fixes without a generic client. Open VSX is the registry that VSCodium,
Gitpod, and several other editors read instead of the Marketplace.

**Files.** `editors/vscode/`, `ci/package-vscode.py`, and the `package-vscode` and `publish-vscode`
release jobs.

**Activate.**

1. Create a Visual Studio Marketplace publisher at
   [marketplace.visualstudio.com/manage](https://marketplace.visualstudio.com/manage), and a
   personal access token with only the *Marketplace: Manage* scope and the shortest expiry allowed.
   Store it as the `VSCE_PAT` secret of the `release` environment.
2. Create an [Open VSX](https://open-vsx.org) account, claim the namespace, and store its token as
   the `OVSX_PAT` secret of the `release` environment.
3. Activate the release pipeline.

**Publish.** The VS Code build and publisher jobs select the `SPELLOTRON_TOOLING_NODE` major from
[`tooling-versions.env`](editors/vscode/tooling-versions.env). For local builds, use that major
with a patch that meets the `engines.node` requirement of
[locked Mocha](editors/vscode/package-lock.json#L2529-L2558).
The unprivileged `package-vscode` job installs the locked dependencies without
lifecycle scripts, compiles the extension, packages `spellotron-<version>.vsix` with `@vscode/vsce`,
and validates it. The gated `publish-vscode` job publishes that artifact with `vsce publish` and
`ovsx publish`, using locked publisher CLIs and tokens read from the environment. The extension's
version is its own and need not match the tool's, but a release that changes the language server's
behavior should be followed by an extension release.

**Verify.** The extension appears on both registries, and installing it into a clean profile starts
the server. To build and install it by hand:

```console
$ cd spellotron/editors/vscode
$ npm ci --ignore-scripts
$ npm run package
$ code --install-extension spellotron-<version>.vsix
```

The real-editor tests download the VS Code version from `SPELLOTRON_TEST_EDITOR` in
[`tooling-versions.env`](editors/vscode/tooling-versions.env) unless `VSCODE_VERSION` overrides it.
The extension host uses the editor's embedded Node.js, not the external build runtime.

### Zed

**What it is.** A Zed extension, a small WebAssembly module that registers `spellotron` as a
language server and uses the `lsp.spellotron.binary.path` setting or the binary on `PATH`. Zed
starts only servers an extension registers, so there is no configuration-only route for Zed.

**Files.** `editors/zed/`, `ci/package-zed.py`, and the `prepare-zed` release job.

**Activate.** Activate the release pipeline. Zed has no registry to publish to directly; an
extension reaches users through a pull request against
[zed-industries/extensions](https://github.com/zed-industries/extensions) that adds it as a
submodule and an entry in `extensions.toml`.

**Publish.** `prepare-zed` builds the extension for `wasm32-wasip2`, validates it, and uploads the
compiled artifact with the exact `extensions.toml` entry the submission needs. A maintainer opens the
pull request with that entry. After the first acceptance, later releases are a version bump in
`extension.toml` and another small pull request.

**Verify.** The extension appears in Zed's extension list. To try it before submission, run
`rustup target add wasm32-wasip2`, then `zed: install dev extension` from the command palette and
choose `spellotron/editors/zed`.

### pre-commit hooks

**What it is.** Two [pre-commit](https://pre-commit.com) hooks: `spellotron` checks the staged files
and `spellotron-fix` writes corrections back. They are `language: system` and run the `spellotron`
already on the user's `PATH`. The alternative, `language: rust`, would have pre-commit run
`cargo install --path .` against this repository's virtual workspace manifest, which cannot be
installed, and would require a Rust toolchain of every contributor to every project using the hook.

**Files.** `distribution/.pre-commit-hooks.yaml` and `ci/pre-commit-hook.test.py`.

**Activate.** pre-commit reads the file only at the repository root:

```console
$ git mv spellotron/distribution/.pre-commit-hooks.yaml .pre-commit-hooks.yaml
```

Keep the installation routes listed in the file's header comment true; they name channels that may
not be active yet.

**Publish.** Nothing to publish and no registry to submit to. A user names the repository and a tag:

```yaml
repos:
  - repo: https://github.com/microsoft/ox-tools
    rev: cargo-spellotron-v0.1.0
    hooks:
      - id: spellotron
```

**Verify.** `pre-commit try-repo https://github.com/microsoft/ox-tools spellotron --all-files` in
another repository, with `spellotron` installed.

### Homebrew

**What it is.** A formula that installs the prebuilt archive for both macOS architectures and both
GNU/Linux ones. Nothing is compiled. Its `test do` block writes a two-word dictionary and checks that
a misspelling is reported, a real end-to-end run.

**Files.** `packaging/homebrew/spellotron.rb`, the source of truth; Homebrew never reads it from here.

**Activate.** Activate the release pipeline. Then choose between a tap of your own, which users
install with `brew tap <owner>/tap`, and `homebrew-core`, which needs no tap but has its own
acceptance criteria. Start with a tap.

**Publish.** Copy the formula into the tap's `Formula/` directory, replace the version and the four
`sha256` placeholders with the first field of each archive's `.sha256` sidecar, and open a pull
request. For later releases, `brew bump-formula-pr --version=<version> <owner>/tap/spellotron` does
the same edit.

**Verify.** `brew install <owner>/tap/spellotron && brew test spellotron`.

### Scoop

**What it is.** A Scoop manifest for the two Windows targets, with `checkver` and `autoupdate`
blocks, so Scoop's own tooling finds new releases and fills in hashes from the `.sha256` sidecars.

**Files.** `packaging/scoop/spellotron.json`.

**Activate.** Activate the release pipeline, then create a bucket: a repository named `scoop-bucket`
with the manifest in `bucket/`. Scoop has no central registry, so announce the bucket. Once the tool
has users, submitting to the `extras` bucket removes the `scoop bucket add` step.

**Publish.** The first time, commit the manifest with the version and hashes filled in. Afterwards,
the bucket's `autoupdate` handles new releases.

**Verify.** `scoop bucket add spellotron <bucket URL>`, then `scoop install spellotron`.

### winget

**What it is.** The three winget manifests (version, installer, and default locale) for the package
identifier `Geeknoid.Spellotron`. The installer type is `zip` with a nested portable executable, and
the installed alias is `spellotron`.

**Files.** `packaging/winget/`.

**Activate.** Activate the release pipeline.

**Publish.** Open a pull request against
[microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs) placing the three files under
`manifests/g/Geeknoid/Spellotron/<version>/`, with the version, both `InstallerSha256` digests, and
`ReleaseDate` filled in. After the first acceptance, `wingetcreate update` generates the files for a
new release from its URLs.

**Verify.** `winget install Geeknoid.Spellotron`, then `spellotron --version`.

## Release governance

These controls protect the release pipeline once it is active. `ci/release-governance.test.py`
verifies the workflow-side controls against `spellotron-release.yml` and the host
`publish-gh-release.yml`, and checks that every job in the `release` environment is listed in this
section; `ci/guard-fixtures.test.sh` proves it rejects workflows with each control removed. The
external controls must be configured in the repository settings and audited by a person.

### Release flow

1. The host workflow's `create-spellotron-release` job, gated by the `release` environment, creates
   the GitHub release for a `cargo-spellotron-v*` tag as a **draft**. Other crates' tags are
   released by the ungated `create-release` job, whose condition excludes Spellotron tags.
2. `build-assets` compiles the eight archives with only `contents: read`, no OIDC, no environment,
   and a checkout that does not persist credentials. The build action runs in dry-run mode, so it
   never touches the release; the archives and their checksums are handed off as workflow
   artifacts.
3. `attest-assets` runs no project or dependency code: it downloads each artifact (the artifact
   service verifies its digest), checks the checksums, requires the release to still be a draft,
   attests the archive, and attaches the archive, both checksum sidecars, and the attestation bundle
   to the draft without `--clobber`.
4. `verify-action` runs the GitHub Action's download, checksum, provenance, validation, and unpack
   path on Linux, Windows, and macOS against the unpublished assets and attestations.
5. `publish-release` requires all 32 expected assets and only then publishes the draft. Every
   package channel (`publish-pypi`, `publish-npm`, `publish-vscode`, `prepare-zed`,
   `publish-container`) needs it, so nothing is published when an asset is missing or the Action
   cannot install the release.

A failed run leaves an unpublished draft. Because uploads never replace an asset, rerunning
`attest-assets` after a partial upload fails; delete the draft's assets (or the draft itself and
recreate it from the host workflow) before rerunning.

### Workflow controls

- **Host release integration**: the host workflow calls the reusable distribution workflow only for
  `cargo-spellotron-v*` tags, after the draft exists. Manual reruns must select the release tag as
  their workflow source so the attestation's source ref matches the release.
- **Environment-gated jobs**: every job that holds a write permission, OIDC, or a publishing secret
  uses the `release` environment. The gated jobs are `create-spellotron-release`, `attest-assets`,
  `publish-release`, `publish-pypi`, `publish-npm`, `publish-vscode`, `prepare-zed`, and
  `publish-container`. The validator fails on any ungated privileged job and on any of these that
  does not exist. The only exemptions are the reusable workflow call (its permissions are a ceiling
  for the gated jobs it calls) and the host `create-release` job for other crates, whose condition
  excludes Spellotron tags; the `release` environment's deployment policy admits only Spellotron
  tags, so gating that job would block every other crate's release.
- **No compilation with credentials**: no job that holds a write permission, OIDC, or a publishing
  secret in the distribution workflow runs `cargo`, `rustc`, `cross`, `npm run`, or the binary build
  action.
- **Credentials do not persist**: every checkout in a job that holds a write permission, OIDC, or a
  secret, or that runs in the `release` environment, sets `persist-credentials: false`.
- **Locked publisher CLIs without lifecycle scripts**: `@vscode/vsce` and `ovsx` are installed from
  the reviewed lock file with `npm ci --ignore-scripts`; the extension is built and packaged by the
  unprivileged `package-vscode` job.
- **Named secrets only**: the host passes `VSCE_PAT` and `OVSX_PAT` by name; `secrets: inherit` is
  rejected. Tokens are read from the environment, and a `--pat` or `--token` argument that expands a
  variable or secret is rejected.
- **Launcher digests from attested archives**: `publish-pypi` and `publish-npm` download the release
  archives and their attestation bundles, verify each with `verify-release.sh`, record every
  archive's SHA-256 with `release_checksums.py`, and pass the result to their package script with
  `--checksums`, which embeds it in the published package.
- **Trusted publishing**: PyPI and npm publish through OIDC trusted publishing; `NODE_AUTH_TOKEN`
  and `NPM_TOKEN` are rejected.
- **Draft, then publish**: releases are drafts until `publish-release`, every asset upload precedes
  publication, and `--clobber` is rejected.
- **Portable binaries**: the release build replaces the raised `target-cpu` that
  `.cargo/config.toml` sets with the architecture baseline, and builds with the `dist` profile (fat
  LTO, one codegen unit).
- **Least privilege**: both workflows default to `contents: read`; individual jobs elevate only what
  they need.
- **Pinned build inputs**: actions are pinned to commit SHAs (`action-pins.test.py`), and the
  container's Alpine base image is pinned by digest (`validate-container.py`). The CI scripts'
  Python dependencies install from the hashed `ci/requirements.txt`, and the editor-test downloads
  and the typos corpus refresh verify recorded SHA-256 values. Once the Dependabot entries are
  restored, it tracks the Visual Studio Code npm lock file, the base image, and the Python
  requirements alongside Cargo and Actions. The Alpine packages that `apk add` installs into the
  image are not version-pinned.

### Trust per install channel

| Channel | What it verifies before running the binary |
| --- | --- |
| GitHub Action | SHA-256 sidecar, then `gh attestation verify` bound to this repository, the release workflow, and the release tag |
| Container image | Same as the Action, during the image build |
| npm launcher | SHA-256 embedded in the published package by the release workflow from the attestation-verified archives; the release-page sidecar is not consulted, and a target without an embedded digest is refused |
| PyPI launcher | Same as the npm launcher |
| `cargo binstall` | Nothing beyond HTTPS to the release page; binstall supports only minisign signatures, not Sigstore bundles |
| Scoop | Hash read from the same release's `.sha256` sidecar |
| Homebrew | Hashes rendered into the formula from the same sidecars at submission time |
| winget | Hashes entered into the manifests at submission time |

The Action and the container verify provenance themselves. The npm and PyPI launchers trust their
registry package instead of the release page: replacing a release asset, sidecar and all, cannot
change what they run, but anyone who can publish to the registry can. That trust rests on trusted
publishing from the gated `release` environment. Every other channel trusts the release page, which
rests on the external controls below: draft-then-publish releases, immutable releases and assets,
and protected tags.

### Required repository settings

These settings cannot be verified from repository files. Capture evidence (a settings screenshot or
the API response) for each when it is first configured and at every audit.

**Environment protection: `release`**

| Control | Required value |
| --- | --- |
| Required reviewers | at least one independent reviewer (not the tag author); prevent self-review |
| Deployment branches and tags | tags matching `cargo-spellotron-v*` only |
| Admin bypass | disabled |

**Tag protection (repository ruleset)**

| Control | Required value |
| --- | --- |
| Tag pattern | `*-v*` (every crate's release tags, including `cargo-spellotron-v*`) |
| Restrict creation | maintainers only |
| Restrict update and deletion | enabled (tags cannot be moved or deleted) |

**Release and asset immutability**

| Control | Required value |
| --- | --- |
| Immutable releases | enabled, so a published release's assets and tag cannot change |
| Releases | cannot be deleted by non-admins |

**Trusted publishers**

| Registry | Configuration |
| --- | --- |
| PyPI | trusted publisher for `microsoft/ox-tools`, environment `release`, with the workflow file named in PyPI's documentation for reusable workflows (currently the caller, `publish-gh-release.yml`) |
| npm | trusted publisher for `microsoft/ox-tools`, environment `release`, workflow file as npm matches it for reusable workflows (confirm with a prerelease); then disallow token publishing and revoke any `NPM_TOKEN` |

**Secret scoping and rotation**

| Secret | Scoped to | Owner | Rotation |
| --- | --- | --- | --- |
| `VSCE_PAT` | `release` environment only | Spellotron maintainers | every 90 days, and immediately after a suspected exposure |
| `OVSX_PAT` | `release` environment only | Spellotron maintainers | every 90 days, and immediately after a suspected exposure |

No npm or PyPI token is stored.

### Audit process

Quarterly, and before the first release after any change to these settings, a maintainer who did not
make the change:

1. Reviews the organization and repository audit log for changes to the `release` environment,
   rulesets, the immutable-release setting, Actions permissions, and secrets since the previous
   audit.
2. Re-captures the evidence for every table above and compares it with the required values.
3. Confirms each secret's age is within its rotation interval.
4. Records the result (date, auditor, deviations, follow-up) in the repository's security tracking
   issue.

## Release checklist

Once the release pipeline is active, a Spellotron release is:

1. In the release pull request, run `scripts/release-crate.ps1` for the Rust crates, and set the
   version in `packaging/pypi/pyproject.toml` and `packaging/npm/package.json` to match, so the
   gated publish jobs accept the tag.
2. After the merge, the host workflow creates the draft `cargo-spellotron-v<version>` release and
   calls the distribution workflow, which builds, attests, attaches, and verifies every asset before
   publishing the release. Approve the `release` environment deployments when asked.
3. Confirm the release has all 32 assets, and that the PyPI and npm packages, the GHCR image, the
   Visual Studio Code and Open VSX extensions, and the Zed submission artifact were published.
4. Fetch the eight `.sha256` sidecars, then bump and submit the Homebrew formula, the Scoop manifest,
   and the winget manifests.
5. If the Zed extension changed, open the Zed pull request from the uploaded `extensions.toml` entry.
