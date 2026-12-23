# Workers and providers

## Purpose

Workers convert external public data into stable backend artifacts. They bound subprocesses, network transfers, archive extraction, retries, and rate consumption so one target cannot consume the whole service.

## Terminology

- **Tarball Analysis**: immutable source analysis of one published `.crate` archive.
- **Repository Analysis**: evolving Git, workflow, hosting, and coverage analysis of a repository.
- **Gentle Customer Mode**: unauthenticated GitHub access with conservative concurrency and pacing.
- **Whole-Transfer Retry**: a retry that discards an incomplete or invalid response and restarts the transfer.
- **Cache Lease**: the expiring Queue visibility period for one dequeued job.

## Daily bulk ingest

```text
static.crates.io: db-dump.tar.gz     RustSec advisory archive
        |                                      |
        v                                      v
   bounded stream                         bounded staged extract
        |                                      |
        +------> compact interned IDs ---------+
                        |
              derive dependents,
              rolling downloads,
              advisory mappings
                        |
                        v
             immutable generation
                        |
                 validate, then switch
                 catalog manifest
```

`run-ingest` streams the crates.io dump rather than loading the full archive into memory. Compact interned IDs and write-time indexing keep peak memory around 1–3 GiB while still supporting the 8 GiB scheduled-job limit. The parser derives reverse dependents and rolling download windows. For each `users.csv` row, it prefers `username` over the legacy `gh_login` identity and rejects the row when both columns are missing.

Local development accepts `--filter-crates`, whose default includes the `tokio` and `serde` crate families. The filter selects a useful small catalog without introducing a separate ingestion algorithm. The production schedule runs without the filter.

The RustSec provider acquires a `.tar.gz` archive, accepts the `crates/` root or one enclosing directory, and validates the entire compressed stream. Limits bound entry count and expanded size. The extractor accepts regular files and directories only, rejects links, rejects unexpected entry types, and stages parsing before publication. A BLAKE3 fingerprint ties the parsed result to its downloaded archive. This path needs no Git executable.

## Worker dispatch

```mermaid
flowchart TD
    D[Worker dispatcher] --> OD{jobs-ondemand available?}
    OD -->|yes| O[Claim reserved slot]
    OD -->|no| RF{GitHub quota permits refresh?}
    RF -->|yes| R[Run jobs-refresh]
    RF -->|no| WAIT[Wait and renew telemetry]
    O --> KIND{Job kind}
    R --> KIND
    KIND -->|version| V[.crate + docs.rs analysis]
    KIND -->|repository| P[hosting + coverage + git/CI]
    V --> PUT[Conditional Blob upsert]
    P --> PUT
    PUT --> CLEAR[Clear claim and delete message]
    CLEAR --> D
```

The Worker continuously holds some slots for `jobs-ondemand`. Refresh jobs use the remaining capacity. GitHub-dependent refresh work pauses below the shared reserve threshold, while on-demand work can continue to use the reserved quota.

## Immutable version analysis

The Worker downloads the published archive from `static.crates.io` and extracts it into ephemeral scratch storage. It analyzes regular `.rs` files below the configured size limit and rejects paths that escape the scratch root. The source analyzer runs `ra_ap_syntax` over the archived source and records analyzed-file counts, production lines, test lines, comment lines, unsafe occurrences, and errors.

The Worker runs `cargo metadata --no-deps` inside the normalized packaged archive to obtain `example_count`. Packaged `Cargo.toml` files contain the normalized workspace information needed for that offline command. The Worker treats the published archive, rather than a repository checkout, as the source of historical version truth.

The docs provider fetches the matching rustdoc JSON from docs.rs. A docs failure does not discard the `.crate` result; the version artifact stores component outcomes independently.

## Repository analysis

The Worker uses `git clone --filter=blob:none --single-branch --no-tags` to create a blobless partial clone in ephemeral scratch storage. The clone retains the full commit history needed for lifetime commit counts, the first commit, contributors, and rolling windows while avoiding unnecessary blob downloads. Workflow detection inspects `.github/workflows` via `git ls-tree` and targeted blob reads or sparse fetch rather than a full working-tree checkout so the clone does not fetch unrelated repository blobs. The process environment sets `GIT_TERMINAL_PROMPT=0`, disables submodule recursion, and sets `core.hooksPath=/dev/null`. Network policy restricts outbound destinations to the upstream hosts required by the canonical repository specification.

Repository analysis derives:

- contributor count;
- commit count and first and last commit timestamps;
- 90-, 180-, and 365-day commit counts;
- GitHub Actions, Miri, and Clippy workflow detection;
- raw GitHub or Codeberg issue and pull-request records;
- Codecov coverage when available.

The raw hosting payload interns label strings and separates issues from pull requests. It preserves `created_at`, `closed_at`, `merged_at`, and `is_open` independently so the frontend can handle reopened items. The combined collection stays within 1,000 records and a 10-year `updated_since` window.

Repository analysis does not run `cargo metadata`; package-level metadata belongs to the immutable `.crate` path.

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

The Worker starts `git` and `cargo metadata` only through `offspring`. A hard deadline or backend `SIGTERM` terminates the complete child process tree before scratch cleanup starts. This ordering prevents a detached child from holding files, continuing network activity, or writing into a directory that the Worker has removed.

The Worker releases its Queue lease only by deleting the completed message. Interrupted work retains the lease until visibility expiry, allowing another Worker to replay it without changing the completed result.

## HTTP transport

`fetch` uses a direct Tokio and rustls transport. It does not trust environment proxy configuration, which keeps service behavior independent from host environment variables. Runtime construction is lazy so configuration and unit tests do not open a network stack unnecessarily.

Small responses use a one-minute body deadline. Large transfers use a whole-transfer Seatbelt wrapper so a retry starts from a clean state instead of resuming from an ambiguous partial body. The client retries transport failures, 5xx responses, 429 responses, and 403 responses with `Retry-After` up to the bounded retry policy. Redirect handling permits at most 10 redirects and removes sensitive `Authorization` values when the origin changes.

Requests send `User-Agent: cargo-aprz`. Hosting calls pause for at most one hour when the upstream provides a rate-limit reset. Request instrumentation records transfer duration and bytes without putting crate names or repository specifications on metric labels.

## GitHub authentication

The Worker operates without a personal access token. With GitHub App configuration, it reads the private key from a versionless Key Vault reference, creates a short-lived installation token, and renews that token as needed. Multi-key rotation uploads a new secret version, refreshes the Key Vault reference, verifies traffic, and then revokes the old GitHub App key.

Without GitHub App configuration, the Worker enters gentle customer mode:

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

The backend shares no provider credentials with the frontend. A local PEM path provides the same authenticated behavior for local development, while unauthenticated mode remains usable for a filtered catalog.

## Provider testing

Unit tests use channel-controlled in-memory `fakeable` I/O and `future_assert` to prove cancellation, lease, and retry behavior without relying on wall-clock delays. Native provider tests use Wiremock for HTTP request and response behavior, including pagination, retry headers, malformed bodies, redirect policy, and cancellation.

The testing boundary exercises provider behavior at the HTTP and process interface rather than asserting that specific implementation helpers were called. Azurite tests cover claim, Queue, Blob, and expiry behavior independently of the public providers.
