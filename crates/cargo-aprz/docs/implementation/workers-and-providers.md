# Workers and providers

## Purpose

Workers convert each external fact source into one stable URL artifact. They limit subprocesses, network transfers, archive extraction, retries, and rate use. One job cannot consume the whole service.

## Daily bulk ingest

```text
static.crates.io: db-dump.tar.gz     RustSec advisory archive
        |                                      |
        v                                      v
   limited stream                         limited temporary extract
        |                                      |
        +------> compact interned IDs ---------+
                        |
              derive dependents,
              rolling downloads,
              advisory mappings
                        |
                        v
          read-only Catalog Generation
                        |
                 validate, then switch
                 catalog manifest
```

`run-ingest` streams the crates.io dump instead of loading the full archive into memory. `MultiGzDecoder` drains every concatenated gzip member before the tar parser stops at its configured boundary. Compact interned IDs and indexes written during ingest keep peak memory around 1–3 GiB, below the 4 GiB scheduled-job limit. The parser calculates reverse dependents and rolling download windows. For each `users.csv` row, it prefers `username` over the legacy `gh_login` identity. It rejects the row when both columns are missing.

Local development accepts `--filter-crates`, whose default includes the `tokio`, `arty`, and `serde` crate families. The local configuration can override that list or disable filtering. The filter selects a useful small catalog without introducing a separate ingestion algorithm. The production schedule runs without the filter.

The RustSec provider downloads a `.tar.gz` archive. `MultiGzDecoder` validates and drains the entire concatenated gzip stream. The extractor accepts the `crates/` root or one enclosing directory and caps the entry count and expanded size. It accepts only regular files and directories, rejects links and unexpected entry types, then parses the extracted data before saving it. A BLAKE3 fingerprint ties the parsed result to the downloaded archive. This path does not need Git.

## Worker dispatch

```mermaid
flowchart TD
    D[Worker dispatcher] --> OD{On-demand slot available?}
    OD -->|yes| Q[Dequeue jobs-ondemand]
    OD -->|no| RQ[Dequeue jobs-refresh]
    Q --> K{Job kind}
    RQ --> KH{hosting job?}
    KH -->|no| K
    KH -->|yes| GQ{GitHub quota permits refresh?}
    GQ -->|yes| K
    GQ -->|no| WAIT[Wait and emit job telemetry]
    K -->|code| CODE[Published .crate analysis]
    K -->|docs| DOCS[docs.rs rustdoc JSON]
    K -->|git| GIT[Git history and workflow analysis]
    K -->|hosting| HOST[Hosting issues and pull requests]
    K -->|coverage| COV[Codecov metrics]
    CODE --> SAVE[Save or preserve the URL artifact]
    DOCS --> SAVE
    GIT --> SAVE
    HOST --> SAVE
    COV --> SAVE
    SAVE --> CLEAR[Clear Claim and delete message]
    CLEAR --> D
```

The worker job kinds are:

| Job | URL artifact |
| --- | --- |
| `code` | `.crate` source analysis and `example_count` |
| `docs` | docs.rs rustdoc JSON metrics |
| `git` | Git history, contributors, rolling commit windows, and `.github/workflows` facts |
| `hosting` | Raw label-interned GitHub or Codeberg issues and pull requests |
| `coverage` | Codecov coverage metrics |

The Worker continuously holds some slots for `jobs-ondemand`. Refresh jobs use the remaining capacity. Only `hosting` refresh jobs check the shared GitHub quota row and pause below the reserve threshold. `git` and `coverage` jobs run independently of GitHub API quota.

Each job writes one artifact for one URL. A `ready` artifact contains `schema_version`, `collected_at`, and that URL's data. A cold-miss failure writes `unavailable`, `schema_version`, `collected_at`, and `expires_at`. A failed active-repository refresh leaves the existing `ready` blob intact. `code` and `docs` become immutable after they reach `ready`.

## Version jobs

The `code` job downloads the published archive from `static.crates.io` and extracts it to temporary local disk space. `MultiGzDecoder` drains concatenated gzip members and the extractor bounds expanded bytes, entry count, and source-file count. It analyzes regular `.rs` files below the configured size limit and rejects paths that escape the temporary root. The source analyzer runs `ra_ap_syntax` over the archived source and records analyzed-file counts, production lines, test lines, comment lines, unsafe occurrences, and errors.

The `code` job also runs `cargo metadata --no-deps` inside the normalized packaged archive to obtain `example_count`. Packaged `Cargo.toml` files contain the normalized workspace information needed for that offline command. The published archive, rather than a repository checkout, provides historical version truth.

The `docs` job fetches matching rustdoc JSON from docs.rs. The registered parsers accept rustdoc-types format versions 50 through 61, including their feature and item-shape differences. An unsupported format produces `unavailable` for that URL. A `docs` failure affects only the `/docs` artifact. It cannot change the `/code` artifact.

## Repository jobs

The `git` job uses `git clone --filter=blob:none --no-checkout --single-branch --no-tags` to create a blobless partial clone in temporary local disk space. The clone retains full commit history for lifetime commit counts, the first commit, contributors, and rolling windows. It does not check out `HEAD` or download its working-tree blobs. Workflow detection inspects `.github/workflows` through `git ls-tree` and targeted blob reads. The process environment sets `GIT_TERMINAL_PROMPT=0`, disables submodule recursion, and sets `core.hooksPath=/dev/null`. Network policy limits outbound connections to the hosts in the canonical repository specification.

The `git` artifact provides contributor count, commit counts, first and last commit timestamps, rolling commit counts, and GitHub Actions, Miri, and Clippy workflow detection.

The `hosting` artifact stores each label string once and separates issues from pull requests. It keeps `created_at`, `closed_at`, `merged_at`, and `is_open` as separate values so the client handles reopened items. Collection stays within 1,000 records and a 10-year `updated_since` window.

The `coverage` job reads Codecov coverage metrics. It does not consult GitHub API quota. Repository jobs do not run `cargo metadata`; package-level metadata belongs to the published `.crate` path.

The daily `run-refresh-sweep` schedules `git`, `hosting`, and `coverage` independently for active repositories after the seven-day refresh interval. A failure in one job leaves that URL's last-known-good `ready` artifact intact and does not affect another job.

## Subprocess lifecycle

```mermaid
stateDiagram-v2
    [*] --> ScratchCreated
    ScratchCreated --> ProcessRunning: offspring starts git or cargo
    ProcessRunning --> ArtifactWritten: process succeeds
    ProcessRunning --> TreeTerminated: hard timeout
    ProcessRunning --> TreeTerminated: SIGTERM
    TreeTerminated --> ScratchRemoved
    ArtifactWritten --> ScratchRemoved
    ScratchRemoved --> [*]
```

The Worker starts `git` and `cargo metadata` only through `offspring::Launcher` on a `tokio::task::spawn_blocking` task. The launcher places each command in a platform process group on Unix or a Job Object on Windows. A hard deadline terminates the complete child tree. A cancellation guard sends the same termination request when the asynchronous owner is dropped, including replica shutdown or request cancellation. Cleanup starts only after the launcher returns, so a detached descendant cannot hold files, continue network activity, or write into a removed directory.

The Worker deletes a completed message before its queue visibility timeout expires. If processing stops, the message becomes visible after the timeout and another Worker can replay it without changing a completed result.

## HTTP transport

`fetch` uses a direct Tokio and rustls transport. It does not trust environment proxy configuration, which keeps service behavior independent from host environment variables. Runtime construction is lazy so configuration and unit tests do not open a network stack unnecessarily.

Small responses use a one-minute body deadline. Large transfers discard incomplete bodies and restart the limited transfer from a clean state. They do not resume from an unclear partial body. General provider requests retry transport failures and 5xx responses within the configured retry limit. GitHub hosting requests expose rate-limit responses immediately so Queue visibility, rather than an in-flight worker, controls the retry delay. Redirect handling permits at most 10 redirects and removes sensitive `Authorization` values when the origin changes.

Requests send `User-Agent: cargo-aprz`. Hosting calls honor reactive GitHub rate-limit backoff. A rate-limited GitHub job is re-enqueued with Queue visibility before the Worker releases its Claim or writes an artifact. Request instrumentation records transfer duration and bytes without putting crate names or repository specifications on metric labels.

## GitHub authentication

Only the `hosting` job uses the GitHub API and GitHub quota. The Worker operates without a personal access token. With GitHub App configuration, it reads the private key from a versionless Key Vault reference, creates a short-lived installation token, and renews it as needed. Multi-key rotation uploads a new secret version, refreshes the Key Vault reference, and verifies traffic. The Worker then revokes the old GitHub App key.

Without GitHub App configuration, the hosting Worker uses unauthenticated GitHub access:

```text
Hosting API call scheduler
  concurrency = 1
        |
        v
  check shared reactive backoff deadline
        |
        v
  apply X-RateLimit-Remaining, X-RateLimit-Reset, and Retry-After
```

GitHub requests proceed without proactive spacing while quota remains. When a `github.com` response exhausts `X-RateLimit-Remaining`, returns 403 with `Retry-After`, or returns 429, the Worker defers the job through Queue visibility until the later of `Retry-After` and `X-RateLimit-Reset`. The deferral releases the in-flight job rather than sleeping in the Worker. Codeberg remains on an independent queue and does not inherit GitHub backoff. `git` and `coverage` requests also remain independent because they do not consume GitHub API quota.

The backend shares no provider credentials with the client. A local PEM path provides the same authenticated behavior for local development.

## Provider testing

Unit tests use channel-controlled in-memory `fakeable` I/O and `future_assert`. They verify cancellation, queue visibility timeout, and retry behavior without waiting for the wall clock. Native provider tests use Wiremock to check HTTP requests and responses, including pagination, retry headers, malformed bodies, redirect policy, and cancellation.

Azurite tests cover independent URL artifacts, Claim, Queue, Blob, cold-miss expiry, active-repository refresh preservation, and job-specific quota behavior.
