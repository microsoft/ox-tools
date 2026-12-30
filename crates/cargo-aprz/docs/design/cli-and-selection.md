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
An unknown crate name or version produces a terminal `unavailable` result
because the active Catalog cannot appraise that crate version. The command
warns that a newly published crate or version can take up to a day to appear.

A repository URL returns terminal `unavailable` when the repository is absent
from the active Catalog or its fact source cannot provide data. The client
still appraises the crate from other available facts. It omits the affected
repository metrics and evaluates Policy without that missing data. The command
prints a warning to standard error for each crate it cannot appraise. It also
reports every remaining target it can appraise.

A request with some valid and some missing targets exits with status `0`
unless another command or risk condition fails. A request where every target is
missing exits with a non-zero status after its diagnostics.

A recently published crate or version can remain absent because the crates.io
daily dump has a publication delay of up to one day. The Fact Service
recognizes it when the next daily Catalog includes it.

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
cargo aprz crates tokio --backend-url https://aprz-pre01-d9byhch2d9gmddhv.b02.azurefd.net
APRZ_BACKEND_URL=https://aprz-pre01-d9byhch2d9gmddhv.b02.azurefd.net cargo aprz deps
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
| `--wait-timeout DURATION` | Sets an optional overall deadline for pending Fact Service data. |
| `--console[=SECTIONS]` | Selects terminal appraisal, reason, and metric output. |
| `--html`, `--json`, `--csv`, `--excel` | Select one or more file reports. |
| `--error-if-high-risk`, `--error-if-medium-risk` | Makes the command exit with an error when risk is high enough. |

## Waiting and progress

The CLI always waits for `pending` resources. By default, pending polling waits
indefinitely and the user can cancel it with Ctrl+C. `--wait-timeout DURATION`
sets an optional overall deadline that starts with the first resource fetch and
continues across the full collection and every polling attempt.

The `Collecting` phase starts one concurrent collection for each deduplicated
crate reference. Each collection reuses one memoized crate Catalog resource for
its crate name, then fetches its version Catalog resource. For a target that
omits a version, the crate Catalog resource supplies `latest_version`. Catalog
states are terminal immediately.

As soon as a found version is ready, the client starts that package's `/code`
and `/docs` requests without waiting for other package versions. If the version has a
`repo_spec`, the client also joins the memoized repository collection. Each
unique repository issues `/git`, `/hosting`, and `/coverage` once, while all
references using that repository wait on the shared result. This streaming
Wave 2 launch has no global Wave 1 barrier: a slow package does not delay
analysis for a package whose version response has arrived.

The analyzed resources can return `pending`; the client polls each pending URL
according to the pending cache interval. A pending URL does not reset the
deadline. `unavailable` is terminal for the current run and is never polled.
The client treats the affected metrics as missing under fail-open Policy.

The client limits Fact Service request initiation with a 100-token bucket
refilled at 100 tokens per second. It also limits the number of outstanding
requests to 10 to keep response bodies within the client CPU and memory budget.
Requests wait in two FIFO lanes: initial probes take priority over retries,
while each lane preserves arrival order. Progress includes queued requests
that are waiting for either rate or outstanding-request capacity.

The HTTP transport performs one attempt at a time. The client then applies one
exponential retry schedule to recoverable transport failures and `408`, `429`,
and `5xx` responses. The client also treats HTTP/2 `REFUSED_STREAM` and
`GOAWAY(NO_ERROR)` connection resets as recoverable for Fact Service `GET`
requests. It preserves the underlying failure when retries finish.
Numeric `Retry-After` guidance on `429` and `503` adjusts the applicable delay
within the schedule's bounds. Other `4xx` responses, response decoding
failures, URL construction failures, and the overall `--wait-timeout` remain
permanent. The retry limiter releases in-flight capacity before every backoff.

If the deadline expires, the command fails with a single diagnostic that
identifies the retrieval timeout. Ready data received before expiry remains
available for the current operation. The command does not evaluate Policy or
select an error exit for an incomplete target set.

```mermaid
sequenceDiagram
    participant C as cargo-aprz
    participant S as Fact Service
    C->>C: Start one wait deadline
    Note over C,S: Collecting
    par Fetch and memoize crate Catalog resources
        C->>S: GET /v1/crates/{name}
        S-->>C: ready or unavailable
    end
    par Fetch each version Catalog as soon as its crate Catalog is ready
        C->>S: GET /v1/crates/{name}/{version}
        S-->>C: ready with repo_spec, or unavailable
    end
    par Fetch found-version resources
        C->>S: GET /v1/crates/{name}/{version}/code
        S-->>C: ready, pending, or unavailable
    and
        C->>S: GET /v1/crates/{name}/{version}/docs
        S-->>C: ready, pending, or unavailable
    and
        C->>S: GET /v1/repos/{host}/{owner}/{repo}/git
        S-->>C: ready, pending, or unavailable
    and
        C->>S: GET /v1/repos/{host}/{owner}/{repo}/hosting
        S-->>C: ready, pending, or unavailable
    and
        C->>S: GET /v1/repos/{host}/{owner}/{repo}/coverage
        S-->>C: ready, pending, or unavailable
    end
    loop while an analyzed resource remains pending
        C->>S: Poll /code, /docs, /git, /hosting, or /coverage
        S-->>C: ready, pending, or unavailable
    end
    C->>C: Aggregate, evaluate, and report
```

Progress phase labels use the command's explicit color policy. Colored labels
are bold cyan. Plain mode emits no ANSI styling.
The progress display reports one determinate `Collecting` phase. Its initial
total counts the unique crate Catalog resources plus one version Catalog
resource for each package. It adds code and docs resources for every found
version and git, hosting, and coverage resources when a unique repository
enters the shared collection. The summary reads `loading facts for 2 packages
(4/5 resources)` when no request is pending. With pending work, the summary
reads `loading facts for 2 packages (4/5 resources done, 1 waiting for
analysis)`. The summary also reports requests as `queued` when the limiter
holds them before HTTP initiation.
A second line uses `Waiting on serde/code (7s)` and lists the oldest pending
resources, with a maximum of three live entries. Remaining entries appear as
`and N others`. Each entry uses a ceiling-rounded `(Ns)` countdown while
sleeping, `(queued)` while awaiting limiter admission, and `(now)` while its
retry request is in flight. Repository resource labels collapse matching
owner and repository names, so `serde/serde` appears as `serde`. Entries leave
the second line when their resource resolves; when no requests remain pending,
the progress display returns to the single summary line. Once appraisal
reporting runs, the console ends with a trailing `Analyzed N packages:` risk
summary.

## Process outcomes

| Condition | Exit status |
| --- | --- |
| Retrieval, configuration, report, or command failure | `1` |
| `pending` data reaches an explicitly configured wait deadline | `1` |
| Every requested target is `unavailable` from the crate or version URL | `1` |
| Some targets are `unavailable` from the crate or version URL while others remain reportable | `0`, with warnings to standard error, unless another failure applies |
| Selected high- or medium-risk error condition | `1` unless the target is allow-listed |
| Otherwise successful completion | `0` |
