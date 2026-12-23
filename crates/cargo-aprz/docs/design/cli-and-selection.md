# CLI and selection

The command-line interface selects public crates.io packages, obtains shared
facts, applies local policy, and renders reports. It keeps private package
identities on the caller's machine while allowing Cargo workspaces to identify
their public dependencies.

## Terminology

- A **Target Crate** is a public crates.io package and, after version
  resolution, an exact semantic version.
- **Dependency Traversal** follows the complete Cargo dependency graph through
  workspace, path, git, and registry packages.
- The **Wait Deadline** is the single deadline controlled by
  `--wait-timeout`.
- An **Allow-list Item** matches a crate name and semantic-version requirement
  and suppresses a policy-based process failure.

## Commands and process boundary

The published executable is a thin process adapter over the command dispatcher.
It writes normal report output to standard output and diagnostics to standard
error. A successful command exits with status `0`. Command errors and requested
policy rejection exit with status `1`.

The command surface provides:

| Command | User-visible behavior |
| --- | --- |
| `cargo aprz crates [CRATE ...]` | Appraises explicit `name` or `name@version` targets. |
| `cargo aprz deps` | Resolves and appraises selected public dependencies from Cargo metadata. |
| `cargo aprz init [PATH]` | Writes a default `aprz.toml`, using the workspace root when `PATH` is absent. |
| `cargo aprz validate [PATH]` | Loads and validates policy configuration, including check syntax. |

Common report choices are `--console[=SECTIONS]`, `--html`, `--json`, `--csv`,
and `--excel`. Console output appears by default when no file report is
requested and no risk exit option is active. `--color` controls terminal
color, and `--log-level` controls diagnostics.

`--error-if-high-risk` rejects a high-risk appraisal.
`--error-if-medium-risk` rejects a medium- or high-risk appraisal. An allow-list
match leaves the appraisal visible in every report but prevents that crate from
causing a policy rejection.

## Target selection and crates.io scope

`cargo aprz crates` accepts crate names and exact `name@version` identifiers.
The backend never searches private identities or offers typo suggestions.
An unknown name, missing version, or unindexed repository produces a terminal
`not_found` result and is not polled. The command diagnoses missing or
otherwise unanalyzable targets to standard error and reports every remaining
analyzable target. A mixed request exits with status `0` unless another
command or rejection condition fails. A request where every target is missing
exits with a non-zero status after its diagnostics.

A recently published crate can remain absent until the next daily catalog
snapshot. The Appraisal Service then recognizes the crate during a later
analysis request.

For a name without a version, the client obtains `latest_version` from the crate
resource. The catalog selects the highest non-yanked stable version. If the
crate has no such release, it selects the highest remaining version.

`cargo aprz deps` asks Cargo for the resolved graph and traverses it completely.
It honors package, feature, and dependency-type selection:

- `--package` selects named workspace packages; `--workspace` selects every
  workspace package.
- `--features`, `--all-features`, and `--no-default-features` configure Cargo
  feature resolution.
- `--dependency-types` selects `standard`, `dev`, and `build` dependency
  traversal.

Traversal is wider than evaluation. Workspace, path, git, and private-registry
packages participate in graph discovery, but only crates.io packages enter the
evaluation set. Their private identity and metadata never leave the client.

```text
workspace root
  |
  +-- path/private package --------> traverse only
  |      |
  |      +-- public crates.io crate -> send canonical name + version
  |
  +-- git package -----------------> traverse only
         |
         +-- public crates.io crate -> send canonical name + version

                nothing else crosses to the Appraisal Service
```

## Configuration

The CLI loads an explicit `--config` path or `aprz.toml` at the workspace root.
Omitting `--config` uses the workspace `aprz.toml` when it exists and otherwise
falls back to the embedded default policy. An explicitly passed `--config` path
must exist, and a missing path fails configuration loading. `cargo aprz
validate` targets a file: it fails when that explicit or workspace-default file
is missing instead of falling back to embedded defaults. Unknown configuration
fields, invalid checks, or invalid regular expressions fail configuration
loading.

The configuration controls:

- `high_risk` required policy checks;
- `eval` weighted policy checks and their `points`;
- `medium_risk_threshold` and `low_risk_threshold`;
- `bug_labels` regular-expression patterns;
- `allow_list` crate-and-version requirements;
- the Appraisal Service base URL for local or alternate endpoints.

The frontend selects the Appraisal Service base URL from `--backend-url URL`,
`APRZ_BACKEND_URL`, the `backend_url` setting in `aprz.toml`, or the built-in
default URL, in that order.

```text
cargo aprz crates tokio --backend-url http://localhost:8080
cargo aprz crates tokio --backend-url https://aprz-pre01.azurefd.net
APRZ_BACKEND_URL=https://aprz-pre01.azurefd.net cargo aprz deps
```

The client does not expose upstream provider URLs, GitHub or Codeberg tokens,
cache bypass controls, or local advisory and database dump controls. The
backend owns those relationships and credentials. All frontend reads use the
shared cached service; there is no `--ignore-cached` mode.

Common controls retain their process role:

| Option | Role |
| --- | --- |
| `--manifest-path PATH` | Selects the `Cargo.toml` used for metadata and workspace discovery. |
| `-c, --config PATH` | Selects the policy file instead of the workspace `aprz.toml`. |
| `--backend-url URL` | Selects the Appraisal Service base URL with highest precedence. |
| `--wait-timeout DURATION` | Bounds the complete pending-data operation across both request waves. |
| `--console[=SECTIONS]` | Selects terminal appraisal, reason, and metric output. |
| `--html`, `--json`, `--csv`, `--excel` | Select one or more file reports. |
| `--error-if-high-risk`, `--error-if-medium-risk` | Selects policy-based exit failure. |

## Waiting and progress

The CLI starts the required requests in two waves. It always waits for
`pending` resources. `--wait-timeout` defines one overall deadline that begins
with the first request and continues across both waves and all polling
iterations.

The client polls according to the pending cache interval. A pending resource
does not reset the deadline. If the deadline expires, the command fails with
one diagnostic that identifies the retrieval timeout. Ready data received
before expiry remains available for the current operation, but the command
does not evaluate or reject an incomplete target set.

```mermaid
sequenceDiagram
    participant C as cargo-aprz
    participant S as Appraisal Service
    C->>C: Start one wait deadline
    C->>S: Wave 1: retrieve crate and version facts
    alt ready
        S-->>C: Ready facts
    else pending
        S-->>C: Analysis pending
        loop until ready or deadline
            C->>S: Retrieve pending resource
            S-->>C: Ready or pending
        end
    end
    C->>C: Deduplicate repository identifiers
    C->>S: Wave 2: retrieve repository facts
    S-->>C: Repository facts
    C->>C: Aggregate, evaluate, and report
```

Progress phase labels use the command's explicit color policy. Colored labels
are bold cyan. Plain mode emits no ANSI styling.

## Process outcomes

| Condition | Exit status |
| --- | --- |
| Retrieval, configuration, report, or command failure | `1` |
| `pending` data reaches the overall wait deadline | `1` |
| Every requested target returns `not_found` | `1` |
| Some targets return `not_found` while others remain reportable | `0`, with warnings to standard error, unless another failure applies |
| Requested high- or medium-risk rejection | `1` unless the target is allow-listed |
| Otherwise successful completion | `0` |
