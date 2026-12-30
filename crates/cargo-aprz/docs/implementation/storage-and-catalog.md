# Storage and catalog

## Purpose

The backend uses Blob, Table, and Queue services from one Azure Storage account. All blobs use one Blob container, selected by the `--storage-container` command-line argument. The container holds the catalog manifest, immutable Catalog Generations, and worker-backed URL artifacts. The `pre01`, dev, and minimal local environments use `aprz`; each real-Azure test
uses its own Blob container named from
`aprz-it-t<unix-seconds><short-random-value>`. Table and Queue names use the
same isolation suffix. Table holds activity, refresh, and Claim state. Queue
carries small, at-least-once jobs.

## Authentication and transport

The Storage client is a hybrid: official `azure_identity` credentials acquire
Entra access tokens, while the backend's direct `fetch`-based adapter builds
and sends Azure Blob, Queue, and Table REST requests.

Deployed workloads construct `ManagedIdentityCredential`, including the
user-assigned identity selected by `AZURE_CLIENT_ID`. Local developer
environments fall back to `DeveloperToolsCredential` when no managed identity
endpoint is configured. Azure Identity receives a `fetch_azure` HTTP
transport backed by the same Tokio-enabled, rustls `fetch` client used for
provider traffic. The backend caches the successful credential and its
`AccessToken`, serializing initial acquisition and refresh, and renews it
before expiry with a safety margin.

An explicitly configured managed identity endpoint is authoritative: a token
failure returns an error instead of falling through to local tooling. Each
Storage REST request receives the current Entra Bearer token. Local Azurite
uses SharedKey authentication and the documented development account; the
adapter performs Blob, Queue, and Table canonicalization and signs the
request directly.

## URL and Blob mapping

The backend exposes independent resources:

| URL | Source | Worker blob and job |
| --- | --- | --- |
| `GET /v1/crates/{name}` | Active daily Catalog Generation | No worker artifact or job |
| `GET /v1/crates/{name}/{version}` | Active daily Catalog Generation | No worker artifact or job |
| `GET /v1/crates/{name}/{version}/code` | Published `.crate` tarball analysis and `example_count` | `code` |
| `GET /v1/crates/{name}/{version}/docs` | docs.rs rustdoc JSON metrics | `docs` |
| `GET /v1/repos/{host}/{owner}/{repo}/git` | Blobless partial clone and Git history | `git` |
| `GET /v1/repos/{host}/{owner}/{repo}/hosting` | Raw label-interned hosting issues and pull requests | `hosting` |
| `GET /v1/repos/{host}/{owner}/{repo}/coverage` | Codecov coverage metrics | `coverage` |

The crate URL returns catalog identity and release information. The version URL returns version metadata, version advisories, and the optional `repo_spec`. Neither catalog URL starts a worker job.

Blob Storage uses this layout:

```text
catalog-manifest.json
catalog/
  <generation-id>/
    crates.snapshot
    versions.snapshot
    repos.snapshot
    advisories.snapshot
    generation.json

worker-artifacts/
  code/<encoded-crate>/<encoded-version>.json
  docs/<encoded-crate>/<encoded-version>.json
  git/<encoded-host>/<encoded-owner>/<encoded-repo>.json
  hosting/<encoded-host>/<encoded-owner>/<encoded-repo>.json
  coverage/<encoded-host>/<encoded-owner>/<encoded-repo>.json
```

The daily ingest job builds a Catalog Generation in a new path and validates every file. `crates.snapshot` and `versions.snapshot` use the `APRZSN01` framed format: each frame has a little-endian compressed-length and line-count header followed by one standard zstd frame containing at most 64 newline-delimited JSON entries and about 64 KiB of uncompressed data. `repos.snapshot`, `advisories.snapshot`, and `generation.json` remain plain JSON. `advisories.snapshot` contains only version identities whose advisory counts are nonzero.

Ingest reads the crates.io archive in four streaming passes. The first pass collects crate identities and compact ownership, category, and keyword tables. The second builds the version-to-crate index and stops decompression after `versions.csv`. The third collects selected relationships and a 90-day month window, then releases the large dependency and version maps. The fourth pass streams version payloads directly into framed output. It retains only per-crate summaries, repository identities, duplicate-version fingerprints, and the compact month arrays. The job uploads complete snapshot files as Azure Block Blobs without materializing whole snapshots in memory.

The five generation files are published before the manifest advances. Each Catalog Generation contains exactly the five blobs shown above: four data snapshots and `generation.json`. The job then replaces `catalog-manifest.json` in one atomic operation. Readers resolve the manifest once and use that Catalog Generation for the rest of the operation. They see either the previous complete generation or the next complete generation.

After the atomic manifest update succeeds, the ingest job prunes the oldest Catalog Generations until fewer than 10 remain. Published Catalog Generations cannot change, and every generation includes a canonical `RepoSpec` index.

Each worker-backed URL owns one blob. The blob has exactly one `status`, `schema_version`, and `collected_at`. An `unavailable` blob also has `expires_at`. A `ready` blob contains only the data promised by that URL.

`code` and `docs` blobs do not change after `ready`. `git`, `hosting`, and `coverage` blobs refresh while the repository remains active. A failed refresh never replaces an existing `ready` blob with `unavailable`. The last-known-good blob remains available until a later refresh succeeds.

If a cold-miss job fails, the worker writes an `unavailable` blob with a one-hour `expires_at`. The Origin always serves that state with `Cache-Control: public, max-age=300`. This edge-relative lifetime is intentionally independent of the origin's retry expiry. After the origin expiry, the next Origin request creates a Claim, enqueues the job, and returns `pending` with `max-age=30`.

An unindexed worker-backed repository or version never enters the queue. The Origin returns `unavailable` until the next Catalog Generation publishes the target. This response uses `max-age=300`.

## Wire status

Every public URL uses only `ready`, `pending`, or `unavailable`.

- `ready` means the URL's data is available.
- `pending` means the Origin started or found a worker job and the caller should poll.
- `unavailable` means the URL cannot provide data for this run. The client treats the facts as missing and does not poll.

The catalog URLs return `unavailable` when the active Catalog Generation lacks the crate or version. The client warns that the crates.io daily dump publication pipeline can delay a newly published crate or version for up to one day.

Worker-backed URLs return `unavailable` when the target is absent from the active catalog, the upstream has no data, or collection fails. Catalog-indexed worker failures become eligible for retry after the blob expiry. Unindexed targets stay `unavailable` until a later daily catalog publishes them.

## Publishing a new catalog

```mermaid
sequenceDiagram
    participant Job as Ingest job
    participant Stage as generation path
    participant Manifest as catalog-manifest
    participant API as API Origin

    Job->>Stage: stream crates.io and RustSec inputs
    Job->>Stage: write framed crate and version snapshots plus compact metadata
    Job->>Stage: validate indexes and counts
    Job->>Manifest: replace active generation ID atomically
    API->>Manifest: resolve active Catalog Generation
    API->>Stage: stream snapshots to local disk and validate compact indexes
    API->>Stage: random-access one compressed frame for a catalog request
```

An API process downloads the two framed snapshots to a temporary directory when a new generation becomes active. It validates every row while building compact sorted crate and version indexes with string pools and frame coordinates. The retained catalog state holds the temporary files, read-only file handles, compact index arrays, frame spans, and canonical repository identities. Exact crate and version lookups identify one frame and decompress only that frame; worker admission checks use the in-memory exact-version index without disk I/O. Removing the old cached index closes its handles and deletes its temporary snapshot directory.

## Table layout

```text
Table: TargetTracking
  PartitionKey = encoded worker-backed URL class
  RowKey       = encoded canonical target key
  last_requested_at: Int64 Unix seconds
  next_refresh_at: Int64 Unix seconds

Table: JobClaims
  PartitionKey = code | docs | git | hosting | coverage
  RowKey       = encoded canonical target key
  created_at: Int64 Unix seconds
  claim_expires_at: Int64 Unix seconds
  enqueue_token

Table: ServiceRateState
  PartitionKey = shared
  RowKey       = github | codeberg | codecov | docs_rs | crates_io | rustsec | git
  remaining: optional Int64
  reset_at: Int64 Unix seconds
  cooldown_until: Int64 Unix seconds
```

Table stores timestamps as `Int64` Unix seconds. This avoids serializer-specific date representations and keeps Azurite and Azure Storage behavior aligned. Partition and Row keys encode or hash `/`, `\`, `#`, and `?`, because those characters cannot safely pass through Table key encoding without loss or reinterpretation.

The Origin writes `last_requested_at` at most once every 24 hours. It updates the value only when the stored value is older than that interval. A fresh CDN response does not reach the Origin, so the value records requests that reached the Origin rather than every client request. The value only prevents automatic refresh of inactive repositories.

The daily `run-refresh-sweep` schedule runs at `0 3 * * *` or an equivalent daily time in local configuration. It paginates the tracking table and selects:

```text
last_requested_at >= now - 30 days
AND next_refresh_at <= now
```

It adds no grace buffer. `git`, `hosting`, and `coverage` use a seven-day refresh interval. `code` and `docs` become immutable after a successful collection and do not enter the scheduled refresh sweep.

### Shared service rate state

`GithubQuota` is generalized to one `ServiceRateState` row per upstream
service. The row key is the stable service ID used by `UpstreamRateController`;
rows use `PartitionKey = shared`, so every API, Worker, and ingest process sees
the same durable state. `remaining` is optional because not every provider
reports quota metadata. `reset_at` is zero when no reset is known.
`cooldown_until` can represent a reactive `Retry-After`, a reset-derived
backoff, or the 60-second fallback.

Updates use optimistic concurrency with the Table entity's `ETag`. The writer
reads the service row and ETag, merges its new observation with the existing
state, and replaces only when `If-Match` still succeeds. The merge preserves
the previous value of an unreported field, keeps the maximum effective reset
and cool-down deadlines, and does not let an unrelated, stale observation
shorten another worker's backoff. On `412 Precondition Failed`, the writer
re-reads the current entity and merges again. This prevents concurrent
services from overwriting one another and prevents concurrent observations of
one service from losing a longer cool-down.

The configured refresh reserve is a policy value, not a storage field:
100 for `github`, 20 for `codeberg`, 10 for `codecov`, and zero for `docs_rs`,
`crates_io`, `rustsec`, and `git`. On refresh work, the Worker defers before
provider admission when reported `remaining` is at or below the policy reserve and a
future reset exists. The controller still permits on-demand work until quota is
actually exhausted or a cool-down is active.

## Queue and Claim lifecycle

The backend uses `jobs-ondemand` for cache misses and `jobs-refresh` for active-repository refresh. Every message names one independent worker job:

```json
{
  "job_kind": "hosting",
  "target_key": "<canonical-key>",
  "enqueued_at": 1766480400,
  "correlation_id": "<request-correlation-id>"
}
```

```mermaid
sequenceDiagram
    participant API
    participant T as Table claims
    participant Q as Storage Queue
    participant W as Worker
    participant B as URL artifact blob

    API->>T: create Claim if absent or expired
    API->>Q: enqueue one focused job
    API-->>API: return pending
    W->>Q: dequeue with visibility timeout
    W->>W: collect one independent fact source
    W->>B: write ready or cold-miss unavailable blob
    W->>T: clear Claim after saving the result
    W->>Q: delete message
```

Creating a Table Claim and adding a Queue message do not happen as one atomic operation across services. The Origin handles this gap by reading the artifact and Claim, creating an expiring Claim only when absent or expired, enqueuing the job, and treating a Queue failure as recoverable. A later Origin request retries after the Claim expires.

`ClaimEntity.created_at` is durable `Int64` Unix seconds and is set when a
caller acquires a new or expired Claim. A rejected acquisition returns the
active Claim's `created_at`. The Origin uses that value to calculate the
`pending` payload's adaptive polling hint:

```text
retry_after_seconds = clamp(30, 600, now - Claim.created_at)
```

If a legacy Claim has no positive `created_at`, the Origin uses 30 seconds.
The payload hint lengthens as the same job remains pending, from 30 through
600 seconds. It does not change the fixed HTTP edge policy:
`Cache-Control: public, max-age=30`.

Workers handle duplicate or replayed messages. They verify the target and current artifact state before writing. A cold-miss failure produces `unavailable`. A refresh failure preserves a `ready` blob. A worker deletes the Queue message only after its durable Blob and Claim updates succeed. A later duplicate exits without replacing the completed output with older data.

The initial queue visibility timeout exceeds the hard job deadline, or the Worker renews it while processing. If a message repeatedly returns, the Worker copies its diagnostic identity to the poison collection and deletes the Queue message. Poison processing remains idempotent because copy and delete are themselves at-least-once operations.

The Worker reserves execution slots for `jobs-ondemand`. Refresh work uses
the remaining slots. Every refresh message resolves to one of the seven
services and consults that service's `ServiceRateState` reserve. `git`,
`hosting`, and `coverage` remain independently scheduled; a Codecov or
Codeberg deferral cannot inherit a GitHub cool-down, and a GitHub deferral
cannot stop Git or Codecov refresh work.

## Origin response flow

The `serve-api` role reads the active Catalog Generation and the URL-specific worker blob. It never collects from an upstream service while a request waits.

```mermaid
flowchart TD
    Request[URL request] --> Catalog{Catalog has target?}
    Catalog -->|no| U1[unavailable; max-age 300]
    Catalog -->|yes, catalog URL| C[read daily generation and return ready]
    Catalog -->|yes, worker URL| Blob{Artifact state}
    Blob -->|ready| R[serve ready]
    Blob -->|unavailable and unexpired| U2[serve unavailable; edge max-age 300]
    Blob -->|missing or unavailable expired| Claim[claim and enqueue focused job]
    Claim --> Pending[pending; max-age 30]
```

For each worker-backed repository URL, the Origin authorizes the canonical repository against the active generation's `RepoSpec` index before reading a blob, creating a Claim, or enqueuing work. The version catalog uses the in-memory version index before `code` or `docs` work, so worker requests do not decompress a snapshot frame.

`ready` catalog and version responses use `max-age=3600`. Ready worker
artifacts use a long edge lifetime appropriate to their refresh interval.
`pending` always uses the fixed `Cache-Control: public, max-age=30` even though
the JSON `retry_after_seconds` hint is adaptive from 30 to 600 seconds.
`unavailable` always uses the edge-relative `max-age=300`, independent of the
artifact's one-hour origin retry expiry. The Origin sets `Last-Modified` from
the catalog or URL artifact timestamp. Front Door does not need to revalidate
the response with that header.

The client launches repository requests as soon as `/v1/crates/{name}/{version}` supplies `repo_spec`. It does not wait for `/code` or `/docs`. It polls only URLs that return `pending`.
