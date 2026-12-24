# Storage and catalog

## Purpose

The backend uses Blob, Table, and Queue services from one Azure Storage account. This arrangement fits the workloads: Catalog Generations that cannot change once published, worker artifacts that update only when still current, small tracking records that can change, and tiny at-least-once jobs.

## Blob layout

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
  version/<encoded-crate>/<encoded-version>.json
  repo/<encoded-host>/<encoded-owner>/<encoded-repo>.json
```

The daily ingest job builds a Catalog Generation in a new path and validates it. After the job durably stores all of its files, it replaces `catalog-manifest.json` in one atomic operation. Readers check the manifest once and use that Catalog Generation for the rest of the operation. They see either the complete previous Catalog Generation or the complete next Catalog Generation.

The Catalog Generation cannot change once published. Readers can therefore read it safely while ingest runs. Operators can also validate or diagnose it without changing the active response. Old Catalog Generations remain available according to the configured retention policy. Bulk ingest includes a canonical `RepoSpec` index in each generation.

Worker artifacts remain independent for each target. A version artifact contains `schema_version`, `collected_at`, and component outcomes for docs and `.crate` analysis. A repository artifact contains the raw hosting payload, Codecov result, and repository Git and CI facts. Each component records one of these outcomes:

| Outcome | Meaning |
| --- | --- |
| `found` | The worker collected a valid value. |
| `unavailable` | The upstream confirms that this component is not available. |
| `error` | A limited collection attempt failed. |

A successful version component remains cached permanently and independently. A docs `unavailable` or `error` result expires and retries without discarding a successful `.crate` result. The same rule applies in reverse. The Origin serves successful components. When a failed component expires, the Origin starts new work without waiting for the request to finish.

Repository components refresh independently. If a refresh fails, a successful component remains available as older data. A failed component expires and retries. `unavailable` and `error` results remain available only until that component expires. The Origin then marks the component as pending and requests new work.

## Publishing a new catalog

```mermaid
sequenceDiagram
    participant Job as Ingest Job
    participant Stage as generation path
    participant Manifest as catalog-manifest
    participant API as API Origin

    Job->>Stage: stream crates.io and RustSec inputs
    Job->>Stage: write read-only snapshot and metadata
    Job->>Stage: validate indexes and counts
    Job->>Manifest: replace generation ID if unchanged
    API->>Manifest: resolve active Catalog Generation
    API->>Stage: read one catalog entry
```

Workers save version and repository artifacts independently. Each Blob write succeeds only if the stored artifact is still the expected version.

## Table layout

```text
Table: TargetTracking
  PartitionKey = encoded target class
  RowKey       = encoded canonical target key
  last_requested_at: Int64 Unix seconds
  next_refresh_at: Int64 Unix seconds
  component expiry values: Int64 Unix seconds

Table: JobClaims
  PartitionKey = encoded job kind
  RowKey       = encoded canonical target key
  claim_expires_at: Int64 Unix seconds
  enqueue_token

Table: GithubQuota
  fixed shared row
  remaining: Int64
  reset_at: Int64 Unix seconds
```

Table stores timestamps as `Int64` Unix seconds. This avoids serializer-specific date representations and keeps Azurite and Azure Storage behavior aligned. Partition and Row keys encode or hash `/`, `\`, `#`, and `?`, because those characters cannot safely pass through Table key encoding without loss or reinterpretation.

The Origin writes `last_requested_at` at most once every 24 hours. It updates the value only when the stored value is older than that interval. A fresh CDN response does not reach the Origin, so the value records requests that reached the Origin rather than every client request. The value only prevents automatic refresh of targets that are no longer active.

The refresh sweep job paginates the tracking table and selects:

```text
last_requested_at >= now - 30 days
AND next_refresh_at <= now
```

It adds no grace buffer. A target outside that window receives a refresh after a caller requests it again.

## Queue and Claim lifecycle

The backend uses `jobs-ondemand` for cache misses and `jobs-refresh` for scheduled updates. Each message fits comfortably below 256 bytes and contains:

```json
{ "job_kind": "repo", "target_key": "<canonical-key>", "enqueued_at": 1766480400 }
```

```mermaid
sequenceDiagram
    participant API
    participant T as Table claims
    participant Q as Storage Queue
    participant W as Worker
    participant B as Blob artifacts

    API->>T: create Claim if absent or expired
    API->>Q: enqueue target
    API-->>API: return cacheable pending response
    W->>Q: dequeue with visibility timeout
    W->>W: collect and analyze target
    W->>B: save if still current
    W->>T: clear Claim after saving result
    W->>Q: delete message
```

Creating a Table Claim and adding a Queue message do not happen as one atomic operation across services. The Origin handles this gap by:

1. Reading the artifact and Claim.
2. Creating an expiring Claim only when absent or expired.
3. Enqueuing the job.
4. Treating a Queue failure as recoverable. A later Origin request retries after the Claim expires.

Workers also handle duplicate or replayed messages. They check the current artifact, write to Blob Storage only if the stored value is still current, and delete Queue messages only after the durable artifact and Claim updates succeed. A later duplicate finds the completed output and exits without replacing it with older data.

The initial queue visibility timeout exceeds the hard job deadline, or the Worker renews it while processing. If a message repeatedly returns, the Worker copies its diagnostic identity to the poison collection and deletes the Queue message. Poison processing remains idempotent because copy and delete are themselves at-least-once operations.

The Worker reserves execution slots for `jobs-ondemand`. Refresh work uses the remaining slots and pauses GitHub-dependent jobs when the shared quota row falls below the 20% reserve used to protect interactive requests.

## How the API Origin combines responses

The `serve-api` role combines the active Catalog Generation with independent worker artifacts. It never collects data from an upstream service while a request waits.

For `GET /v1/repos/{host}/{owner}/{repo}`, the Origin verifies that the canonical repository belongs to the active Catalog Generation's `RepoSpec` index before reading an artifact, creating a Claim, or enqueuing work. An unindexed repository returns `not_found` and never enters `pending`.

```text
AFD request
    |
    +-- crate tier ----------> active Catalog Generation
    |
    +-- version tier --------> catalog version + version artifact
    |
    +-- repository tier -----> active catalog RepoSpec entry
             |
             +-- unavailable -> "not_found"
             |
             +-- available ---> repository artifact
                                  |
                                  +-- missing/cold -> Claim + Queue + "pending"
                                  +-- found --------> "ready"; refresh async when stale
                                  +-- expired failure -> Claim + Queue + "pending"
                                  +-- current failure -> "ready"; preserve until expiry
```

The Origin sets the CDN cache lifetime from the envelope state and resource tier. `pending` uses 30 seconds, and `not_found` uses 300 seconds. Ready crate and version responses use 3,600 seconds, while ready repository responses use 86,400 seconds. If a `ready` response contains an `error` or `unavailable` component, the API limits `Cache-Control: public, max-age=...` to `min(tier_edge_ttl, remaining_origin_expiry_seconds)`. It sets `Last-Modified` from the latest timestamp used to build the response. Front Door does not need to revalidate the response with that header.

Independent resources can expire at different times. A repository artifact can therefore become ready before a cached version response supplies the `repo_spec` needed for the second request wave. The client handles each resource independently and polls only resources that remain `pending`. This lets differently timed cache entries catch up without one transaction across resources.
