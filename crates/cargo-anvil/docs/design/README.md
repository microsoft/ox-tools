# cargo-anvil design

`cargo-anvil` generates a shared Rust check catalog for local development,
GitHub Actions, and Azure DevOps. Repositories commit the generated files;
developers and CI execute them with `just`, without running the generator.
This keeps check behavior shared while each repository controls its triggers,
credentials, runner pools, and additional checks.

## Requirements and limitations

- **Adopter toolchains must use Rust and Cargo 1.95 or newer**, including the
  declared MSRV. Older versions are outside the supported contract.
- **Building this checkout of cargo-anvil requires Rust 1.97 or newer**, as
  declared in the workspace `Cargo.toml`. This is separate from the minimum
  supported toolchain in an adopting repository.
- Generated recipes require **Just 1.53.0 or newer**, Git, rustup, and the
  prerequisites of the selected checks. PowerShell Core (`pwsh`) is required
  for container orchestration and as the recipe interpreter on Windows.
  Impact analysis uses cargo-delta's managed snapshots and portable Just logic.
  `just anvil-setup` installs minimum-versioned Cargo catalog tools and pinned
  public Rust toolchains; it does not provision private toolchains, credentials,
  compliance infrastructure, or arbitrary native libraries.
- Generation is anchored at the Git repository root, including when invoked
  inside a nested Cargo workspace. Cargo lint regions target the discovered
  workspace manifest and its members, not a synthesized root manifest.
  A root `Cargo.toml` takes precedence. Otherwise discovery uses Git's tracked
  and non-ignored untracked manifest inventory and requires one workspace
  or standalone package.
  Workspace and member manifest paths must fit the portable ownership format:
  repository-relative UTF-8 paths, without literal backslashes or drive prefixes.
  Incompatible paths are rejected before generation writes any files, including
  literal backslash components that Unix permits.
  Multiple independent workspaces, including standalone packages outside the
  selected workspace's members, are rejected rather than selected arbitrarily.
  Member discovery respects workspace exclusions and follows local path
  dependencies, including inherited and target-specific dependencies and
  edition-2021 `build_dependencies`/`dev_dependencies` aliases. Hyphenated
  dependency tables take precedence over their legacy aliases.
  A workspace's root package is a member even without an explicit `"."` entry
  or a `members` key. Virtual workspaces still require a nonempty member selection.
  Exclusions are literal directory prefixes, not glob patterns. Excluded
  directories also keep their descendant path dependencies out of
  automatic membership and lint edits, unless an explicitly listed member
  prefix selects them.
  Explicit members may be siblings of a nested workspace when their paths
  stay inside the repository. This layout currently cannot run mutation checks:
  Gamma at the catalog minimum refuses source files outside the Cargo workspace
  root because they cannot be placed safely inside its scratch copy. Other
  nested layouts with members beneath the workspace root do not have this
  limitation.
  The root Justfile runs recipes from the selected workspace. GitHub and Azure
  DevOps bootstrap install that workspace's toolchain before Cargo inventory
  or tool installation; recursive Anvil recipes keep selecting
  the generated root Justfile even if the workspace has its own Justfile.
  Impact analysis treats Cargo configuration, toolchain, Clippy, and formatting
  inputs at the selected workspace and each in-repository ancestor as trip wires.
  Cargo-home caches include configuration and toolchain files along the same
  ancestry. Azure cache fingerprints distinguish each file's checkout-relative
  location as well as its contents. An ancestor toolchain file prevents recipes from overriding the
  workspace-aware bootstrap with an explicit MSRV toolchain.
  Both `rust-toolchain` and `rust-toolchain.toml` trigger full impact selection.
  License-header checks apply a repository-root `.cargo-heather.toml` and its
  repository-relative exclusions across the checkout; without that policy,
  Heather retains its workspace Cargo-license fallback.
  Explicit check reports stay under the repository's `target/` directory for CI publication;
  Cargo's build target directory remains controlled by Cargo configuration.
  Gamma at the catalog minimum still emits workspace-relative source locations
  in SARIF and workflow annotations. For nested workspaces these locations
  omit the workspace directory prefix and do not point to the correct checkout
  files. Root-level report placement does not correct this known reporting
  limitation.
  Repository-wide Git diffs for unsafe-change detection and mutation selection
  include member files outside the workspace directory. Mutation diffs contain
  only Rust files, so changes without Rust files produce an empty mutation
  selection. A diff containing a standalone Rust file outside a nested workspace
  can still fail as an unmatched path in Gamma at the catalog minimum. This is
  a known limitation; Anvil does not discard outside-workspace Rust paths
  because they can also belong to workspace members or modules.
  For a nested workspace, Anvil owns the global Just `working-directory`
  setting. Remove any repository-owned declaration before running Just:
  duplicate settings fail to parse even when their values match. Mark
  repository-owned recipes needing the repository root with
  `[working-directory: justfile_directory()]`; a relative `"."` still resolves
  under the global workspace directory. Root workspaces need no generated
  setting and retain any repository-owned declaration.
  Container image bootstrap still requires a root workspace manifest.
- Supported CI backends are GitHub Actions and Azure DevOps Pipelines.
  macOS is not part of the default CI matrix. See the backend documents for
  runner and group restrictions.
- Containers provide a Linux environment, not isolation from untrusted
  repository code. Docker is supported; Podman is best-effort.
- One anvil-family tool owns a repository at a time. Catalogs are compiled
  into that tool; there are no runtime plugins.
- Updates preserve repository edits but are not repository-wide transactions.
  A refusal can coexist with independent safe updates. Review the summary and
  working-tree diff before committing.

## Adoption and updates

Install the generator and run it from the repository root:

```sh
cargo install --locked cargo-anvil
cargo anvil
```

By default, Anvil selects the CI backend from the `origin` remote. Explicit
selection supports one backend, both, or local recipes only:

```sh
cargo anvil --backend github
cargo anvil --backend ado
cargo anvil --backend github --backend ado
cargo anvil --no-backends
```

The same command performs initial adoption and subsequent updates; there is no
`init` or `update` subcommand. Commit the generated files and
`.anvil/manifest.toml`.

`--dry-run` plans without writing. Exit 0 means no pending changes or refusals;
exit 1 means drift, a refusal, or an error. `--version` reports the binary
version and catalog checksum. `--force` permits a deliberate switch from
another anvil-family tool; it does **not** override content conflicts.

### Automated updates

The GitHub workflow and ADO stage template are opt-in. Each installs the current
tool, queries `cargo search` for `cargo-<tool>`, rejects downgrades and duplicate
pull requests, installs the exact new version, regenerates, and opens a
published pull request when files changed. A read-only generation job uploads
a Git patch; a separate publication job receives the writer credential and
applies the patch without running repository code. GitHub can attach per-PR
Agent Merge through an eligible user token. ADO can run repository-provided
`agentSteps` after PR creation. Repositories own their schedule, Cargo
authentication, writer credential, and optional agent credential. The optional
agents handle ongoing review feedback, CI repair, and merge-conflict resolution.

## Running checks

```sh
just anvil-pr          # complete pull-request tier; also available as `just anvil`
just anvil-pr-fast     # partial validation, not a substitute for the complete tier
just anvil-scheduled  # full-workspace backstops and expensive checks
just anvil-full       # both tiers
just --list           # individual checks and groups
```

Local and cloud runs use the same check recipes. CI adds matrices, artifacts,
permissions, and reporting; it does not reproduce the checks in workflow code.
The [check catalog](checks.md) defines each group's scope and verdict.

Ordinary checks select the caller's `RUSTUP_TOOLCHAIN`, then a workspace or root
toolchain file, then the workspace manifest's `rust-version`. Without any
selection they use Cargo's default toolchain. Nightly checks use catalog pins;
the MSRV group separately tests the declared minimum.

PR checks use committed-change impact analysis. A dirty local tree analyzes
the files on disk and scopes each tier from that fresh result; scheduled checks
run unscoped. Cloud impact jobs require a clean checkout. CI computes impact
per OS family, with ARM jobs sharing their OS family's result rather than
computing an architecture-specific dependency graph.

Plain `cargo build`, `cargo test`, and other Cargo commands remain available.
They do not reproduce the full Anvil policy.

## Ownership and customization

`.anvil/manifest.toml` records generated content checksums. There are two update
models:

- **Owned files:** clean files update automatically. Edited files are preserved;
  changed catalog content is offered in a `.anvil-proposed` sibling.
- **Managed regions:** marked blocks belong to the catalog. Nonempty edits are
  refused until reconciled; emptying a body requests regeneration, not opt-out.
  Repository settings belong outside the markers.

Deleting a live generated artifact requests regeneration. Removing an artifact
from the catalog or deselecting a backend retires it: clean content is removed,
while customized content is protected. See [updates](updates.md) before
reconciling conflicts or removing a backend.

For repository-specific policy, use the underlying tool's configuration or
compose additional recipes and workflows. Add lint keys immediately after the
matching namespace's closing marker, without repeating its table header or
managed keys. Anvil does not own `.cargo/config.toml` or root toolchain files.

Generated implementation files live under `.anvil/`, except for conventional
discovery locations such as GitHub workflow roots, ADO root pipeline stubs,
Copilot guidance, and repository configuration hosts. The root `Justfile`
imports `.anvil/anvil.just`, which composes checks, groups, helpers, setup, and
optional container recipes. Shared files such as `Justfile`, `Cargo.toml`,
`deny.toml`, and formatting/spelling configuration contain managed regions.
Agent guidance, the adoption skill, and the update skill are emitted for every
backend selection.

## Contract reference

- [Checks](checks.md): groups, feature configurations, scope, and check results.
- [Local execution](local.md): setup, toolchains, recipe options, and impact analysis.
- [Updates](updates.md): adoption, preservation, refusals, proposals, and retirement.
- [GitHub Actions](github.md): workflow inputs, matrices, permissions, and reporting.
- [Azure DevOps](ado.md): pipeline composition, pools, hooks, and compliance integration.
- [Containers](containers.md): image inputs, credentials, execution, and restrictions.
- [Extensibility](extensibility.md): downstream catalogs and in-process updates.
- [Shared arrays](array-regions.md): required TOML and JSON string entries.

Contributor instructions live in the crate's [AGENTS.md](../../AGENTS.md).
