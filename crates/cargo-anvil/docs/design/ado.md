# Azure DevOps Pipelines integration

`cargo anvil --backend ado` generates PR and scheduled pipelines that run the
same [check groups](./checks.md) as the [local recipes](./local.md).
Generated files follow the [owned-file update contract](./updates.md):
repository edits survive regeneration; conflicting updates produce
`.anvil-proposed` siblings.

## Pipeline configuration

The roots `.pipelines/anvil-pr.yml` and `.pipelines/anvil-scheduled.yml` select triggers,
pools, secrets, and any compliance-template composition. They include
`.anvil/ado/pr.yml` and `scheduled.yml`, which arrange stages and invoke
per-group templates under `.anvil/ado/steps/`.

For Azure Repos, configure PR build validation through branch policies;
YAML `pr:` triggers do not enable it. The generated PR root disables push
triggers. The scheduled root runs daily at 06:00 UTC on existing `main` and
`master` branches, including when nothing changed.

Both stages templates accept `linuxPool` and `windowsPool` objects, defaulting
to `ubuntu-latest` and `windows-latest`. For example:

```yaml
stages:
  - template: ../.anvil/ado/pr.yml
    parameters:
      linuxPool: { name: my-linux-pool }
      windowsPool: { name: my-windows-pool }
```

The default jobs target Linux and Windows x64, except PR fuzzing, which is
Linux-only. **No ARM jobs are generated.** Self-hosted ARM coverage or other
matrix changes require customizing the stages templates; an empty pool object
does not remove a job. Excluding a check does not remove its stage or setup.

Generated steps that invoke Anvil recipes set `JUST_VERBOSE=1` so the pipeline
log shows which recipes ran, including their dependencies. Just writes recipe
names and line commands to stderr without adding script-body dumps. The
PowerShell steps fail on nonzero exit codes, not on stderr output alone. The
setting does not apply to repository hooks or local runs.

## Repository extension points

The default job wrapper appends a non-blocking `Report disk usage` step after
artifact publication, with `condition: always()`. The same single PowerShell
command as [GitHub jobs](./github.md#toolchains-setup-and-caches) logs filesystem
drives and used/free space. It writes no files, scans no directories, and does
not change the checks' verdict. Command failures are logged as warnings and
the reporting script exits successfully. Terminated runners cannot report.
Repository-owned job wrappers must retain or add this step to get diagnostics;
custom stages outside the wrapper are not instrumented.

### Custom stages

Each root also includes `.anvil/ado/custom/pr-stages.yml` or
`.anvil/ado/custom/scheduled-stages.yml`. These empty stage templates accept
the same pool parameters and provide space for repository-specific validation,
deployment, or downstream triggers without editing the generated roots.
Repository additions are preserved by the owned-file flow.

ADO stages depend on the preceding stage by default. Give custom stages an
explicit `dependsOn` when they need to wait for several Anvil stages or run
independently. The first custom PR stage follows `pr_mutants` by default, not
the advisory `pr_release` stage.

### Automated Anvil updates

`.anvil/ado/update.yml` is an opt-in stage template. Include it from
`.anvil/ado/custom/scheduled-stages.yml` to enable automated update pull
requests for the managing Anvil-family tool recorded in `.anvil/manifest.toml`
(or legacy `.anvil.lock`).

The template accepts:

- `linuxPool`: runner pool for update jobs (default `{ vmImage: ubuntu-latest }`).
- `registry`: Cargo registry name (default `crates-io`).
- `prepareSteps`: optional Cargo authentication or setup steps in `generate`.
- `acquireWriterTokenSteps`: steps in `publish` that set the secret
  `ANVIL_UPDATE_TOKEN` variable.
- `publishSteps`: optional replacement for the built-in Git/REST publisher.
- `agentSteps`: optional steps run after a new PR is created.

The stage contains two jobs. `generate` detects the target without credentials,
uses `System.AccessToken` only in a separate repository-metadata step, then runs
the exact newer generator without that token and uploads a binary Git patch.
It preserves every backend already adopted by the repository. The Linux pool
must provide Cargo, Bash, Git, `curl`, and `jq`. Cargo's version-requirement
parser enforces SemVer ordering. `publish` downloads and applies the patch
without running repository code, then uses
`ANVIL_UPDATE_TOKEN` to push a branch and open a pull request. It exposes
`ANVIL_UPDATE_PR_ID`, `ANVIL_UPDATE_PR_URL`, branch, tool, package, current and
target versions, exact generator arguments, and the generated skill path before
running `agentSteps`.
Public Anvil does not choose an ADO agent; downstream catalogs can provide an
internal agent adapter without changing update logic. Custom `publishSteps`
must set the PR ID and URL variables before `agentSteps`. If an agent step
fails, the PR remains open and the publish job fails.

### Compliance templates and job wrapper

Anvil emits plain Azure Pipelines YAML. A repository requiring 1ESPT,
SubstratePT, or another compliance harness composes it in its root pipeline,
for example:

```yaml
resources:
  repositories:
    - repository: 1ESPipelineTemplates
      type: git
      name: 1ESPipelineTemplates/1ESPipelineTemplates
      ref: refs/tags/release

extends:
  template: v1/1ES.Unofficial.PipelineTemplate.yml@1ESPipelineTemplates
  parameters:
    pool: { name: my-default-pool }
    stages:
      - template: /.anvil/ado/pr.yml@self
        parameters:
          linuxPool: { name: my-linux-pool }
          windowsPool: { name: my-windows-pool }
```

The harness's own permissions and template requirements still apply. Include
the custom-stages template too if the repository uses that extension point.

Every generated job passes through `.anvil/ado/steps/job.yml`. Customize
this wrapper for `templateContext`, compliance metadata, checkout, or artifact
handling while retaining its parameter contract:

- `name`: job name.
- `stage`: enclosing stage identifier, for compile-time customization. For
  `pr_release`, the default wrapper fetches full history before the hooks and
  sets `continueOnError` on the job. Customized wrappers should retain both
  behaviors for the release stage.
- `pool`: pool object.
- `steps`: supplied step list.
- `inputArtifacts`: optional `{ name, path }` entries to download before checks.
- `artifacts`: optional `{ name, path }` entries to publish after checks.

The default wrapper uses pipeline-artifact tasks. A compliance wrapper can
translate these lists into its harness's input/output declarations.
Customized wrapper bodies are preserved, but a stages update that passes a
new parameter must be adopted together with the matching proposed wrapper
declaration: ADO rejects undeclared parameters before running jobs.

### Before/after check hooks

Repository prerequisites and cleanup belong in
`.anvil/ado/hooks/before-checks.yml` and `after-checks.yml`. Both start
as empty step templates and preserve repository edits. For example:

```yaml
# .anvil/ado/hooks/before-checks.yml
steps:
  - template: /ci/native-prerequisites.yml
```

The hooks run once per job, including impact jobs, in both tiers. With default
checkout behavior, the before hook follows checkout and input-artifact
downloads and precedes setup. The after hook follows check steps and precedes
artifact publication. It is not a pipeline-completion callback: preserve files
needed for publication and agent post-job processing.

Hook steps use ADO's normal success condition unless overridden. Cleanup can
use `always()`, or `succeededOrFailed()` to exclude cancellation; agent
availability and cancellation timeouts still apply. Customized wrappers must
include these hook calls themselves—regeneration does not inject calls into
repository-owned bodies.

## Impact scoping

The `impact` stage computes Linux and Windows impact independently and
publishes `anvil-impact-linux` and `anvil-impact-windows`. Each impact-scoped PR group
depends on successful impact, downloads its OS artifact into
`target/anvil/impact/`, and consumes the cache without recomputing it.
Failure of either impact job blocks the dependent stages.
Impact preparation fails if its checkout is dirty; only the normal clean cache
path is eligible for publication.

Successful impact does not skip most stages: scoped recipes can no-op while
unscoped checks still run. The exception is `pr_miri`, which runs only when `impact` reports
`unsafe_touched == 'true'` (a best-effort heuristic for changed `.rs` files
containing `unsafe`; scheduled runtime analysis remains the full backstop). Scheduled groups run independently over the full
workspace with impact disabled. Cloud impact loads `.delta.toml`, including
repository-owned parsers, exclusions, and comparison settings; existing
top-level `trip_wire_patterns` are preserved rather than duplicated.

Per-group step templates can also be included directly in another pipeline.
Impact-scoped PR templates require a downloaded impact artifact. Release and
scheduled templates disable impact.

The independent `pr_release` stage runs on the same Linux and Windows pools
without impact inputs. It records release check outcomes in each job's logs;
these outcomes do not fail the pipeline.

Only `pr-fast` resolves the current PR title through the REST API using
`System.AccessToken`. A known PR whose metadata cannot be retrieved fails
validation; non-PR builds leave the title empty. The mutation recipe uses
ADO's predefined pull-request target branch.

## Toolchains, setup, and caches

The generated configuration requires Rust/Cargo 1.95 or newer and Just 1.53.0
or newer; individual tools can require newer versions. The runner or repository
bootstrap must provide Rust/rustup, Cargo, PowerShell, and native dependencies.
Generated command steps use `pwsh`, not Bash.

Stable-toolchain selection follows the [local contract](./local.md): inherit
`RUSTUP_TOOLCHAIN`, otherwise let rustup process a repository toolchain file,
otherwise select the root manifest MSRV, then Cargo's default toolchain when
none is declared. Setup installs catalog tools, pinned nightlies, and required
components; custom/path toolchains and the caller's default stable toolchain
remain the repository or runner's responsibility. The dedicated MSRV group
uses the declared root MSRV and skips if none exists.

`steps/setup.yml` restores Cargo downloads and installed tools before
bootstrapping Just. Its `group` parameter selects full setup when empty,
bootstrap-only setup for `none`, or that group's prerequisites otherwise.
ADO installs catalog tools from source with `--locked`; it does not use
cargo-binstall.

## Caching

Cache identity includes OS, architecture, optional Cargo configuration and
toolchain files at both the repository and selected workspace roots, and the
catalog minimums hashed from `.anvil/setup.just`. The key does not include
resolved tool versions, so warm caches preserve earlier-installed binaries.
Cold or expired caches, and separate OS or architecture matrix legs on the same
commit, can resolve newer releases matching the `>=` minimum. Absent Cargo
configuration files do not prevent cache lookup. Manifest and lockfile changes
do not invalidate installed tools. Build outputs, rustup toolchains, and
impact artifacts are not cached. Check steps disable incremental compilation.
The setup template exposes no cache-namespace override, so cached binaries
persist until the cache expires or `.anvil/setup.just` changes.

The root pipeline controls service connections, variable groups, and approval
gates. Keep scheduled-only credentials out of PR pipelines; compliance
composition does not grant permissions automatically.

## Coverage

Linux and Windows test jobs publish the released-surface-filtered
`target/coverage/lcov-*.info` reports through `PublishCodeCoverageResults@2`.
These are the same reports evaluated by the local coverage gate, not a second
coverage policy.

Publication runs after success or failure, but not cancellation. Missing
reports are allowed because unaffected coverage checks can no-op. Collection
or evaluation failures still fail the recipe. ADO's Code Coverage tab is an
informational view; the generated recipe determines the coverage verdict.

ADO retains group-stage and Just failure diagnostics in logs; it does not
publish GitHub-style supplemental commit statuses or scheduled failure issues.
