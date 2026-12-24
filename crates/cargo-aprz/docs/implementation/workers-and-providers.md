# Workers and providers

## Purpose

Workers convert external public data into stable backend artifacts. They limit subprocesses, network transfers, archive extraction, retries, and rate use. One target cannot consume the whole service.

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

`run-ingest` streams the crates.io dump instead of loading the full archive into memory. Compact interned IDs and indexes written during ingest keep peak memory around 1–3 GiB, below the 8 GiB scheduled-job limit. The parser calculates reverse dependents and rolling download windows. For each `users.csv` row, it prefers `username` over the legacy `gh_login` identity. It rejects the row when both columns are missing.

Local development accepts `--filter-crates`, whose default includes the `tokio` and `serde` crate families. The filter selects a useful small catalog without introducing a separate ingestion algorithm. The production schedule runs without the filter.

The RustSec provider downloads a `.tar.gz` archive. It accepts the `crates/` root or one enclosing directory and validates the entire compressed stream. Limits cap the entry count and expanded size. The extractor accepts only regular files and directories. It rejects links and unexpected entry types, then parses the extracted data before saving it. A BLAKE3 fingerprint ties the parsed result to the downloaded archive. This path does not need Git.

## Worker dispatch

```mermaid
flowchart TD
    D[Worker dispatcher] --> OD{jobs-ondemand available?}
    OD -->|yes| O[Run jobs-ondemand]
    OD -->|no| RF[Select jobs-refresh]
    RF --> GH{GitHub-dependent refresh?}
    GH -->|no| R[Run refresh job]
    GH -->|yes| Q{GitHub quota permits refresh?}
    Q -->|yes| R
    Q -->|no| WAIT[Wait and emit job telemetry]
    O --> KIND{Job kind}
    R --> KIND
    KIND -->|version| V[.crate + docs.rs analysis]
    KIND -->|repository| P[hosting + coverage + git/CI]
    V --> PUT[Save Blob if still current]
    P --> PUT
    PUT --> CLEAR[Clear Claim and delete message]
    CLEAR --> D
```

The Worker continuously holds some slots for `jobs-ondemand`. Refresh jobs use the remaining capacity. GitHub-dependent refresh work pauses below the shared reserve threshold, while on-demand work can continue to use the reserved quota.

## Version analysis

The Worker downloads the published archive from `static.crates.io` and extracts it to temporary local disk space. It analyzes regular `.rs` files below the configured size limit and rejects paths that escape the temporary root. The source analyzer runs `ra_ap_syntax` over the archived source. It records analyzed-file counts, production lines, test lines, comment lines, unsafe occurrences, and errors.

The Worker runs `cargo metadata --no-deps` inside the normalized packaged archive to obtain `example_count`. Packaged `Cargo.toml` files contain the normalized workspace information needed for that offline command. The Worker treats the published archive, rather than a repository checkout, as the source of historical version truth.

The docs provider fetches the matching rustdoc JSON from docs.rs. A docs failure does not discard the `.crate` result; the version artifact stores component outcomes independently.

## Repository analysis

The Worker uses `git clone --filter=blob:none --no-checkout --single-branch --no-tags` to create a blobless partial clone in temporary local disk space. The clone retains the full commit history needed for lifetime commit counts, the first commit, contributors, and rolling windows. It does this without checking out `HEAD` or downloading its working-tree blobs. Workflow detection inspects `.github/workflows` through `git ls-tree` and targeted blob reads or sparse fetch. The clone therefore does not fetch unrelated repository blobs. The process environment sets `GIT_TERMINAL_PROMPT=0`, disables submodule recursion, and sets `core.hooksPath=/dev/null`. Network policy limits outbound connections to the upstream hosts required by the canonical repository specification.

Repository analysis calculates:

- contributor count;
- commit count and first and last commit timestamps;
- 90-, 180-, and 365-day commit counts;
- GitHub Actions, Miri, and Clippy workflow detection;
- raw GitHub or Codeberg issue and pull-request records;
- Codecov coverage when available.

The raw hosting payload stores each label string once and separates issues from pull requests. It keeps `created_at`, `closed_at`, `merged_at`, and `is_open` as separate values so the client can handle reopened items. The combined collection stays within 1,000 records and a 10-year `updated_since` window.

Repository analysis does not run `cargo metadata`. Package-level metadata belongs to the published `.crate` path, whose content cannot change.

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

The Worker starts `git` and `cargo metadata` only through `offspring`. A hard deadline or backend `SIGTERM` terminates the complete child process tree before temporary-file cleanup starts. This order prevents a detached child from holding files, continuing network activity, or writing into a directory that the Worker removed.

The Worker deletes a completed message before its queue visibility timeout expires. If processing stops, the message becomes visible when the timeout expires, allowing another Worker to replay it without changing the completed result.

## HTTP transport

`fetch` uses a direct Tokio and rustls transport. It does not trust environment proxy configuration, which keeps service behavior independent from host environment variables. Runtime construction is lazy so configuration and unit tests do not open a network stack unnecessarily.

Small responses use a one-minute body deadline. Large transfers discard incomplete bodies and restart the limited transfer from a clean state. They do not resume from an unclear partial body. The client retries transport failures, 5xx responses, 429 responses, and 403 responses with `Retry-After`. It follows the configured retry limit. Redirect handling permits at most 10 redirects and removes sensitive `Authorization` values when the origin changes.

Requests send `User-Agent: cargo-aprz`. Hosting calls pause for at most one hour when the upstream provides a rate-limit reset. Request instrumentation records transfer duration and bytes without putting crate names or repository specifications on metric labels.

## GitHub authentication

The Worker operates without a personal access token. With GitHub App configuration, the Worker reads the private key from a versionless Key Vault reference. It creates a short-lived installation token and renews that token as needed. Multi-key rotation uploads a new secret version, refreshes the Key Vault reference, and verifies traffic. It then revokes the old GitHub App key.

Without GitHub App configuration, the Worker uses unauthenticated GitHub access:

```text
GitHub call scheduler
  concurrency = 1
        |
        v
  client-side pacing comfortably below 60 requests/hour
        |
        v
  X-RateLimit-Remaining and Retry-After remain safety limits
```

The backend shares no provider credentials with the client. A local PEM path provides the same authenticated behavior for local development, while unauthenticated GitHub access remains usable for a filtered catalog.

## Provider testing

Unit tests use channel-controlled in-memory `fakeable` I/O and `future_assert`. They verify cancellation, queue visibility timeout, and retry behavior without waiting for the wall clock. Native provider tests use Wiremock to check HTTP requests and responses, including pagination, retry headers, malformed bodies, redirect policy, and cancellation.

Azurite tests cover Claim, Queue, Blob, and expiry behavior independently of the public providers.
