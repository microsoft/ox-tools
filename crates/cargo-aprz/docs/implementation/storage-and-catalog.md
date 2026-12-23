# Storage and catalog

## Purpose

The backend uses Blob, Table, and Queue services from one Azure Storage account. This arrangement matches the workloads: immutable catalog generations, conditionally updated worker artifacts, small mutable tracking records, and tiny at-least-once jobs.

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

The daily ingest job builds a catalog generation in a new path, validates it, and then atomically replaces `catalog-manifest.json` after all generation files are durable. Readers resolve the manifest once and use that generation consistently, so they observe either the complete previous generation or the complete next generation.

The generation remains immutable after publication. That property enables safe concurrent reads during ingest and supports validation or diagnosis without changing the active response. Old generations remain available according to the configured retention policy. Each generation includes a canonical `RepoSpec` index published by bulk ingest.

Worker artifacts remain independent per target. A version artifact contains `schema_version`, `collected_at`, and component outcomes for docs and `.crate` analysis. A repository artifact contains the raw hosting payload, Codecov result, and repository Git and CI facts. Each component records one of these outcomes:

| Outcome | Meaning |
| --- | --- |
| `found` | The worker collected a valid value. |
| `unavailable` | The upstream confirms that this component is not available. |
| `error` | A bounded collection attempt failed. |

A successful version component remains cached permanently and independently. A docs `unavailable` or `error` result expires and retries without discarding a successful `.crate` result, and the same rule applies in reverse. The origin serves successful components while an expired failed sibling produces asynchronous retry work.

Repository components refresh independently. A successful component remains available as stale data when a refresh fails, while a failed sibling expires and retries. `unavailable` and `error` results remain available only until their component expiry; the origin then treats that component as pending and requests new work.

## Catalog publication

```mermaid
sequenceDiagram
    participant Job as Ingest Job
    participant Stage as generation path
    participant Manifest as catalog-manifest
    participant API as API origin

    Job->>Stage: stream crates.io and RustSec inputs
    Job->>Stage: write immutable snapshot and metadata
    Job->>Stage: validate indexes and counts
    Job->>Manifest: conditionally replace generation ID
    API->>Manifest: resolve active generation
    API->>Stage: perform catalog point lookup
```

Workers publish version and repository artifacts independently with conditional Blob writes.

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

The origin writes `last_requested_at` with a 24-hour debounce, updating it only when the stored value is older than that interval. A fresh edge hit does not reach origin at all, so the value intentionally represents observed origin activity rather than every client request. Its purpose is only to stop automatic refresh of inactive targets.

The refresh sweep job paginates the tracking table and selects:

```text
last_requested_at >= now - 30 days
AND next_refresh_at <= now
```

It adds no grace buffer. A target outside that window receives a refresh after a caller requests it again.

## Queue and claim lifecycle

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

    API->>T: create expiring claim conditionally
    API->>Q: enqueue target
    API-->>API: return cacheable pending response
    W->>Q: dequeue with visibility timeout
    W->>W: collect and analyze target
    W->>B: conditionally upsert if still current
    W->>T: clear claim after valid publication
    W->>Q: delete message
```

Creating a Table claim and enqueuing a Queue message are not atomic across services. The origin reconciles this gap by:

1. Reading the artifact and claim.
2. Creating an expiring claim only when absent or expired.
3. Enqueuing the job.
4. Treating an enqueue failure as a recoverable condition; a later origin hit retries after the claim expiry.

Workers also handle duplicate or replayed messages. They verify current artifact state, use conditional Blob writes, and delete Queue messages only after the durable artifact and claim transitions succeed. A later duplicate then observes the completed output and exits without replacing it with older data.

The initial queue visibility timeout exceeds the hard job deadline, or the Worker renews it while processing. If a message repeatedly returns, the Worker copies its diagnostic identity to the poison collection and deletes the Queue message. Poison processing remains idempotent because copy and delete are themselves at-least-once operations.

The Worker reserves execution slots for `jobs-ondemand`. Refresh work uses the remaining slots and pauses GitHub-dependent jobs when the shared quota row falls below the 20% reserve used to protect interactive requests.

## API origin composition

The `serve-api` role composes the active catalog generation with independent worker artifacts. It never performs upstream collection while a request waits.

For `GET /v1/repos/{host}/{owner}/{repo}`, the origin verifies that the canonical repository belongs to the active generation's `RepoSpec` index before reading an artifact, creating a claim, or enqueuing work. An unindexed repository returns `not_found` and never enters `pending`.

```text
AFD request
    |
    +-- crate tier ----------> active catalog generation
    |
    +-- version tier --------> catalog version + version artifact
    |
    +-- repository tier -----> active catalog RepoSpec entry
             |
             +-- unavailable -> "not_found"
             |
             +-- available ---> repository artifact
                                  |
                                  +-- missing/cold -> claim + Queue + "pending"
                                  +-- found --------> "ready"; refresh async when stale
                                  +-- expired failure -> claim + Queue + "pending"
                                  +-- current failure -> "ready"; preserve until expiry
```

The origin sets the edge lifetime by envelope state and resource tier: `pending` uses 30 seconds, `not_found` uses 300 seconds, ready crate and version responses use 3,600 seconds, and ready repository responses use 86,400 seconds. When a `ready` response contains any `error` or `unavailable` component, the API clamps `Cache-Control: public, max-age=...` to `min(tier_edge_ttl, remaining_origin_expiry_seconds)`. It sets `Last-Modified` to the latest timestamp contributing to the composed body. Front Door need not perform conditional revalidation on that header.

Independent resources can temporarily expire at different times. A repository artifact can therefore become ready before a version response cached at the edge supplies the `repo_spec` needed for the second request wave. The client treats each resource independently and continues polling only resources in `pending`; this lets edge skew recover without a cross-resource transaction.
