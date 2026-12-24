# CLI and selection

The command-line interface selects public crates.io packages, obtains shared
facts, applies local policy, and renders reports. It keeps private package
identities on the caller's machine while allowing Cargo workspaces to identify
their public dependencies.

## Commands and process boundary

The CLI writes normal report output to standard output and diagnostics to
standard error. A successful command exits with status `0`. A command error,
or risk high enough to trigger a selected policy option, exits with status
`1`.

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

`--error-if-high-risk` exits with an error for a high-risk Appraisal.
`--error-if-medium-risk` exits with an error for a medium- or high-risk
Appraisal. An allow-list item matches a crate name and semantic-version
requirement. A match leaves the Appraisal visible in every Report. It also
prevents that crate from making the command exit with an error.

## Target selection and crates.io scope

`cargo aprz crates` accepts crate names and exact `name@version` identifiers.
The Fact Service never searches private identities or offers typo suggestions.
An unknown crate name or version produces a terminal `not_found` result because
the active Catalog cannot appraise that crate version.

A missing or unindexed repository resource also produces `not_found`. The
client still appraises the crate from the available crate and version facts. It
omits repository metrics and evaluates Policy without the missing repository
data. The command prints a warning to standard error for each crate it cannot
appraise. It also reports every remaining target it can appraise.

A request with some valid and some missing targets exits with status `0`
unless another command or risk condition fails. A request where every target is
missing exits with a non-zero status after its diagnostics.

A recently published crate can remain absent until the next daily catalog
snapshot. The Fact Service then recognizes the crate during a later
analysis request.

For a name without a version, the client obtains `latest_version` from the crate
resource. The catalog selects the highest non-yanked stable version. If the
crate has no such release, it selects the highest remaining version.

`cargo aprz deps` asks Cargo for the resolved graph. It follows the complete
dependency graph through workspace, path, git, and registry packages. The
command applies package, feature, and dependency-type selections:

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

                nothing else crosses to the Fact Service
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
- the Fact Service base URL for local or alternate endpoints.

The client selects the Fact Service base URL from `--backend-url URL`,
`APRZ_BACKEND_URL`, the `backend_url` setting in `aprz.toml`, or the built-in
default URL, in that order. The built-in default points to the `pre01`
Fact Service endpoint.

```text
cargo aprz crates tokio --backend-url http://localhost:8080
cargo aprz crates tokio --backend-url https://aprz-pre01.azurefd.net
APRZ_BACKEND_URL=https://aprz-pre01.azurefd.net cargo aprz deps
```

The client does not expose upstream provider URLs, GitHub or Codeberg tokens,
cache bypass controls, or local advisory and database dump controls. The
Fact Service owns those relationships and credentials. All client reads
use the shared cached service; there is no `--ignore-cached` mode.

| Option | Role |
| --- | --- |
| `--manifest-path PATH` | Selects the `Cargo.toml` used for metadata and workspace discovery. |
| `-c, --config PATH` | Selects the policy file instead of the workspace `aprz.toml`. |
| `--backend-url URL` | Selects the Fact Service base URL with highest precedence. |
| `--wait-timeout DURATION` | Bounds the complete pending-data operation across both request waves. |
| `--console[=SECTIONS]` | Selects terminal appraisal, reason, and metric output. |
| `--html`, `--json`, `--csv`, `--excel` | Select one or more file reports. |
| `--error-if-high-risk`, `--error-if-medium-risk` | Makes the command exit with an error when risk is high enough. |

## Waiting and progress

The CLI starts the required requests in two waves. It always waits for
`pending` resources. `--wait-timeout` sets one overall deadline. The deadline
starts with the first request and continues across both waves and every
polling attempt. A `not_found` result is terminal in either wave and is never
polled.

The client polls according to the pending cache interval. A pending resource
does not reset the deadline. If the deadline expires, the command fails with a
single diagnostic that identifies the retrieval timeout. Ready data received
before expiry remains available for the current operation. The command does not
evaluate Policy or select an error exit for an incomplete target set.

```mermaid
sequenceDiagram
    participant C as cargo-aprz
    participant S as Fact Service
    C->>C: Start one wait deadline
    C->>S: Wave 1: retrieve crate and version facts
    alt ready
        S-->>C: Ready facts
    else not_found
        S-->>C: Terminal not_found
    else pending
        S-->>C: Analysis pending
        loop until terminal result or deadline
            C->>S: Retrieve pending resource
            S-->>C: Ready, not_found, or pending
        end
    end
    C->>C: Deduplicate repository identifiers
    C->>S: Wave 2: retrieve repository facts
    alt ready
        S-->>C: Ready repository facts
    else not_found
        S-->>C: Terminal not_found
    else pending
        S-->>C: Analysis pending
        loop until terminal result or deadline
            C->>S: Retrieve pending resource
            S-->>C: Ready, not_found, or pending
        end
    end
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
| Selected high- or medium-risk error condition | `1` unless the target is allow-listed |
| Otherwise successful completion | `0` |
