# GitHub Actions integration

`cargo anvil --backend github` generates PR and scheduled validation workflows
that run the same [check groups](./checks.md) as the [local recipes](./local.md).
Generated files follow the [owned-file update contract](./updates.md):
repository edits are preserved; conflicting updates produce `.anvil-proposed`
siblings.

## Workflow configuration

The root workflows, `.github/workflows/anvil-pr.yml` and
`anvil-scheduled.yml`, control triggers, permissions, secrets, and runner
overrides. They call `anvil-pr-impl.yml` and `anvil-scheduled-impl.yml`,
which arrange the jobs and invoke shared actions under
`.anvil/github/actions/`.
Customize the roots for repository policy; changing the job graph requires
editing the implementation workflows.

The PR root handles `pull_request` and `merge_group`. A newer run cancels an
older run for the same branch. The scheduled root runs daily at 07:00 UTC and
supports manual dispatch.

Both reusable workflows accept string runner labels:

- `linux_runner`: `ubuntu-latest`
- `windows_runner`: `windows-latest`
- `linux_arm_runner`: `ubuntu-24.04-arm`
- `windows_arm_runner`: `windows-11-arm`

For example, add these overrides to the existing reusable-workflow call:

```yaml
with:
  linux_runner: self-hosted-rust
  windows_runner: self-hosted-rust-win
  linux_arm_runner: self-hosted-rust-arm
  windows_arm_runner: self-hosted-rust-win-arm
  base_ref: ${{ github.event.merge_group.base_sha || 'HEAD^1' }}
  publish_commit_statuses: ${{ github.event_name == 'pull_request' }}
```

The last two inputs are PR-only: `base_ref` is required;
`publish_commit_statuses` defaults to `false` and the generated root enables it
for pull requests. Runner inputs change labels, not matrix membership.
Additional preparation on self-hosted runners belongs in the reusable
implementation; a caller cannot prepend steps to a reusable-workflow job.

Most groups run on Linux and Windows, x64 and ARM64. PR fuzzing runs only on
Linux x64 and ARM64; scheduled exhaustive checks run only on Linux and Windows
x64. Changing these axes requires customizing the implementation workflows.
Excluding a check from the catalog does not remove its workflow job.

Generated steps that invoke Anvil recipes set `JUST_VERBOSE=1` so the job log
shows which recipes ran, including their dependencies. Just writes recipe
names and line commands to stderr without adding script-body dumps. Keep
secrets in the shell environment rather than interpolating them into Just
command text. Local Just runs are unchanged.

The GitHub backend emits the `code-review` skill
(`.github/skills/code-review/SKILL.md`) and the `writing-tests` skill
(`.github/skills/writing-tests/SKILL.md`). The code-review skill links to and
enforces the test-writing expectations alongside findings from development and
build tooling, including changes to test-only inputs or settings supplied by
Cargo crate build scripts. The writing-tests skill prioritizes contractual,
deterministic integration tests; controlled fakes and clocks; fast and isolated
execution; private test helpers; production-equivalent code; focused assertions;
and explicit handling of synchronization, Miri, mutation testing, and flaky
tests. It rejects test-only build-script steps while allowing standard
production code-generation patterns to supply test inputs.

These are agent guidance, not CI jobs.
The adoption skill and repository-wide Anvil instructions under `.github/`
are emitted for all backends.

## Impact scoping

`base_ref` tells impact analysis, Miri selection, mutation testing, and
release discovery which revision to compare against the checkout.
For `pull_request` runs, GitHub tests a temporary merge, not the PR branch
alone. The target branch can advance between opening the PR and that test.

Suppose a PR opens when `main` is at `A`. A package version then increases
from `0.9.1` to `0.9.2` on `main` alone. The next push to the PR triggers a
run that tests `M`, the result of merging the updated PR head `D` into `B`.

```mermaid
flowchart LR
    A["A: main when the PR opened<br/>0.9.1"] --> B["B: target for this run<br/>0.9.2 (HEAD^1)"]
    A --> C["C: initial PR head<br/>0.9.1"] --> D["D: updated PR head<br/>0.9.1 (HEAD^2)"]
    B --> M["M: tested merge<br/>0.9.2 (HEAD)"]
    D --> M
```

`github.event.pull_request.base.sha` can still point to `A`. Comparing `A`
with `M` would incorrectly attribute the version bump to the PR. Anvil uses
the merge's first parent (`HEAD^1`) instead. Comparing `B` with `M` shows
`0.9.2` on both sides, so the package is not a release candidate. This
comparison stays the same even if `main` moves again before the job runs.

Merge groups use `github.event.merge_group.base_sha`. For pull requests,
starting with Anvil 0.38.1, the generated caller passes `HEAD^1` instead of
a literal SHA. After fetching enough history to resolve the base commit,
custom Bash steps that need a SHA can use `git rev-parse --verify
"${BASE_REF}^{commit}"`. If you replace GitHub's default checkout, supply
a `base_ref` that resolves to the intended target commit in that checkout.

Two preparation jobs compute impact on Linux and Windows and upload
`anvil-impact-Linux` and `anvil-impact-Windows`. PR groups download their OS
family's artifact into `target/anvil/impact/`; ARM legs reuse the corresponding
x64 result. **Impact is per OS family, not per architecture:** ARM-only
dependency differences do not receive a separate impact computation.
Impact preparation fails if its checkout is dirty; only the normal clean cache
path is eligible for upload.

Most PR groups depend on both preparation jobs; fuzzing depends only on Linux
impact. A failed preparation blocks its dependent groups. Successful impact
does not skip most jobs: scoped recipes can no-op while unscoped checks still
run, including on documentation-only PRs. The exception is `pr-miri`, which runs only when `impact-linux` reports
`unsafe_touched == 'true'` (a best-effort heuristic for changed `.rs` files
containing `unsafe`; scheduled runtime analysis remains the full backstop).

PR groups consume the downloaded cache without recomputing it. Scheduled groups
disable impact and check the full workspace. Both local and cloud impact load
`.delta.toml`, including repository-owned exclusions, parsers, and comparison
settings. Existing top-level `trip_wire_patterns` are preserved rather than
duplicated in the managed region. See [local impact scoping](./local.md).

Configure branch protection or rulesets to require **`PR Job / Required Anvil
checks`**. This aggregate runs after both impact jobs and all PR groups and
fails if any dependency fails, is cancelled, or is skipped (except `pr-miri`,
which is allowed to skip when `impact-linux` reports `unsafe_touched == 'false'`).
It has the same name for pull requests and merge groups, so matrix changes do
not require enumerating new required checks.

Release observations run on all four PR runner platforms, without consuming
impact artifacts. They log each check's outcome. The jobs are non-blocking
and are not dependencies of `Required Anvil checks`; do not add them to the
repository's required contexts.

`pr-fast` retrieves the current PR title from GitHub immediately before running
each matrix leg. Reruns therefore validate title edits, not the original event
payload. Lookup failures fail the leg; merge-group runs skip title validation.

## Toolchains, setup, and caches

Every generated job ends with a non-blocking `Report disk usage` step, including
impact preparation, no-op matrix legs, and result publication. One PowerShell
command logs filesystem drives and their used/free space, including Windows C:
and D:, even after earlier failures. It writes no files and scans no directories.
Reporting failures do not change the checks' verdict. These are final
observations, not peak usage; runner termination can prevent reporting.

The generated configuration requires Rust/Cargo 1.95 or newer and Just 1.53.0
or newer. Individual tools can impose higher requirements. Stable-toolchain
selection follows the [local contract](./local.md): caller
`RUSTUP_TOOLCHAIN`, then native rustup toolchain-file selection, then the root
manifest's MSRV, then Cargo's default toolchain when none is declared. The
dedicated MSRV group uses the root MSRV and skips when none is declared.

Setup expects rustup proxies on `PATH`, bootstraps cargo-binstall and Just, and
installs the selected group's tools and public toolchains. Custom/path
toolchains remain the runner owner's responsibility. Self-hosted runners must
provision system dependencies themselves.

The cargo-binstall action receives up to three outer attempts with bounded
delays. Any action failure is retryable, including HTTP responses that the
action's internal curl policy omits and failures from its platform-specific
installer. Exhausting the attempts fails setup; a missing bootstrap never
silently degrades later checks.

## Caching

Cargo binaries, install ledgers, and registry downloads in `~/.cargo` are cached
by OS, architecture, Cargo configuration and toolchain files at both the
repository and selected workspace roots, the catalog minimums hashed from
`.anvil/setup.just`, and job. Restore uses an `anvil-v5-...-<job>.restore`
sentinel that is never saved, with fallbacks first to the same job and then to
any sibling job in the same cache generation. Setup always installs or upgrades
to the latest release matching each `>= minimum`. Afterward,
`cargo install --list --root "$HOME/.cargo"` crate headers are sorted and
SHA-256 hashed to key a conditional cache save on the exact installed tool
versions in `~/.cargo` (tools installed outside `~/.cargo` are not cached). When
the restored entry already matches the computed save key for this job, nothing
is uploaded again; on a miss, a sibling-job restore (which seeds this job's
key), or a tool upgrade, the cache is saved under the computed key. GitHub may
also save the tools installed so far after a partial setup failure (unless the
run was cancelled) so a retry can reuse that progress. This split restore/save
allows the next run to restore upstream releases immediately, including after
the impact setup installs both `cargo-each` and `cargo-delta`. Both legacy and
TOML configuration filenames participate when present. Jobs can restore other
jobs' installs within the same cache generation. `Cargo.lock` changes do not
invalidate installed tools. Build outputs and impact artifacts are not part of
this cache.

The test and MSRV jobs enable disk cleanup on GitHub-hosted runners, removing
unused preinstalled non-Rust toolchains. Cleanup is disabled by default in the
shared action and never runs on self-hosted runners.

## Permissions and publication

Reusable workflows default to `contents: read`. Their callers grant the upper
permission bound; individual jobs restore only their publication scopes:

- PR groups receive `statuses: write`; only `pr-fast` also receives
  `pull-requests: read` to fetch the current pull request title for
  Conventional Commits validation.
- Mutation jobs receive `actions: read` and `security-events: write` for SARIF.
- The scheduled failure publisher receives only `issues: write`, without
  repository-content access.

Commit-status writes are restricted to same-repository `pull_request` events,
even if an administrator enables write tokens for forks. Merge-group jobs
still receive their declared write scopes but do not perform those writes.
Code-scanning uploads are separate and also run for merge groups. Keep
scheduled-only credentials out of PR workflows; the generated roots use
`secrets: inherit`.

Third-party actions are pinned by commit SHA in the source templates. The
shared actions are implementation details, not a public per-group action API.

### Failure attribution and commit statuses

Just's failed-recipe diagnostic appears as an annotation, and the group step
returns Just's exit status with its complete output. Opt-in supplemental
commit statuses identify the failed recipe, for example:

```text
Anvil / license-headers [pr-fast] (linux-x64)
```

These statuses target the PR head SHA and link to the workflow run. Setup
failures report `error`; recipe failures report `failure`. Clean runs add no
new status, but supersede earlier failures for the same group and runner with
`success`. A rerun leaves the prior failure visible until its result is known.

GitHub cannot delete commit statuses: superseded rows and their context names
remain repository metadata. **Do not require supplemental status contexts.**
Publication and reconciliation are best-effort and non-atomic; cancellation
or concurrent reruns can leave stale presentation rows. The aggregate native
check remains authoritative.

### Coverage

PR and scheduled test groups set both `CARGO_PROFILE_DEV_DEBUG` and
`CARGO_PROFILE_TEST_DEBUG` to `line-tables-only` to reduce instrumented build
sizes while retaining coverage line information. Keeping both profiles aligned
also keeps nested Cargo builds and nextest binary inventories consistent.
These overrides apply only to the GitHub test-group steps.

PR and scheduled test jobs upload the same released-surface-filtered LCOV
files evaluated by the local gate. Both `lcov-all-features.info` and
`lcov-no-default.info` must exist; completed reports can upload after a group
failure. Windows ARM is excluded because its LLVM profiles are unusable.
Uploads carry per-OS flags, plus `scheduled` for scheduled runs.

Both reusable workflows accept optional `CODECOV_TOKEN`, forwarded by the
default roots. Configure it for repositories requiring authenticated uploads.
The generated workflow does not enable Codecov OIDC authentication. Codecov
upload errors are non-blocking; the local coverage gate determines the verdict.

With the GitHub backend, Anvil generates `codecov.yml` as a standard owned
file tracked in `.anvil/manifest.toml`. The generated policy enables
`codecov.notify.manual_trigger: true` and disables `coverage.status.project`
and `coverage.status.patch`. Customizing `codecov.yml` transfers ownership to
the repository under the [owned-file update contract](./updates.md): repository
edits are preserved, and future template changes produce `codecov.yml.anvil-proposed`.

The coverage matrices continue to make one upload per supported native
platform. After all `pr-test` (or `scheduled-test`) matrix legs finish —
including partial test failures, but not after cancellation or skip — a
non-blocking `Publish Codecov` job runs `codecov/codecov-action` with
`run_command: send-notifications` to publish the combined report without
hardcoding an upload count in `codecov.yml`. `Required Anvil checks` and
`Publish scheduled failure` do not depend on `Publish Codecov`. Upload and
notification errors remain non-blocking; the local coverage gate still
determines the verdict.

### Gamma reports and code scanning

After PR mutation or scheduled exhaustive checks, completed Gamma reports
upload even if the group fails. The artifact
`gamma-<group>-<runner.os>-<runner.arch>-<run_attempt>` retains JSON, HTML,
SARIF, diagnostics, performance advice, and promoted root `gamma-hints.yaml`
for 30 days, subject to repository retention policy. The hints file alone
does not trigger an upload; scratch and compiled outputs are excluded.

GitHub mutation recipes force reports into `target/cargo-gamma`, overriding
`gamma.toml`'s artifact directory. Local and ADO runs retain native directory
configuration.

Available SARIF is also uploaded to code scanning, categorized by group, OS,
and architecture. Repositories must enable code scanning; private/internal
repositories need GitHub Code Security availability. SARIF upload errors fail
the job. Downloadable-artifact and SARIF uploads are independently guarded so
one failure does not suppress the other.

### Scheduled failure issues

Any failed scheduled group triggers an issue or comment containing the failed
groups and run link, not logs or environment data. Skips and cancellations
alone do not publish. Set the Actions repository variable
`ANVIL_PUBLISH_FAILURE_ISSUE` to `false` to disable publication.

The publisher identifies an open incident by the exact body marker
`<!-- anvil scheduled failure -->`, not its title. It comments on a matching
issue or creates `[Anvil] Scheduled checks failed`. A single search considers
at most 100 results; eventual indexing and concurrent runs can create
duplicates. Successful runs do not close incidents. After a maintainer closes
one, a later failure creates a new issue.

Issues must be enabled and the caller must retain `issues: write`; publication
errors fail the publishing job rather than silently dropping the notification.

## Dependabot ownership

With the GitHub backend selected, Anvil adds exact catalog-owned workflow and
action-manifest paths to existing `github-actions` Dependabot jobs'
`exclude-paths`. It escapes glob metacharacters and preserves scan directories,
so repository-owned workflows remain eligible even when they use the same
actions.

This is an additive patch, not file ownership. Existing exclusions, comments,
formatting, schedules, groups, cooldowns, other settings, and other ecosystems
are preserved. Missing configurations or update jobs are not created; rerun
Anvil after adding one. Existing exclusions are never removed.

Both `.github/dependabot.yml` and `.github/dependabot.yaml` are recognized.
If both exist, neither is patched. Whole-file retirements are excluded from
that check and are not recreated. Refused region retirement blocks patching;
successful region removal permits patching the remaining content.

Malformed or ambiguous YAML is left unchanged with an actionable refusal.
Read-only lookup supports aliases and merged defaults: explicit settings win,
and merge sequences use the first matching setting. Unrelated anchors and
already-complete shared exclusion lists remain unchanged. An insertion that
would edit a shared or merged container is refused; cyclic defaults are also
refused.

Catalog source repositories can retain generated-action update PRs with this
exact comment in the configuration's leading comment block:

```yaml
# anvil: keep-generated-action-updates
```

It disables new exclusions without removing existing ones. Dependabot
`exclude-paths` affects version updates, **not security updates**, which may
still need reconciliation with the source catalog.
