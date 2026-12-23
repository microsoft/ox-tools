# Backend API

The Appraisal Service exposes anonymous, caller-independent resources. A public
CDN caches these resources by URL, so users share analysis work and the Origin
primarily handles cache misses and freshness transitions.

## Terminology

- The **Appraisal Service** exposes public data through its **Origin**, which
  reads stored artifacts, starts analysis, and supplies responses to the CDN.
- A **CDN** is the public cache layer in front of the Origin.
- The **Edge TTL** controls how long the CDN may serve a response without
  contacting the Origin.
- An **Artifact** is a cached Appraisal Service analysis result that contributes
  to one public data resource.
- A **Component Outcome** is `found`, `unavailable`, or `error` and describes
  one independent fact provider inside a ready resource.
- A **Repository Specification (`RepoSpec`)** is the canonical host, owner,
  and repository identifier used to authorize and retrieve repository facts.

## Static-resource model

Every network endpoint accepts only read-only `GET` requests. The public
resource response depends only on its URL, not on the caller, authentication,
policy, local clock, or configuration. The client uses HTTP/2 multiplexing to
fetch many resources over a shared connection.

```text
GET /v1/crates/{name}
        |
        +-- catalog, overall advisories, latest version

GET /v1/crates/{name}/{version}
        |
        +-- version catalog, version advisories, docs, .crate metrics
        +-- normalized repository specification

GET /v1/repos/{host}/{owner}/{repo}
        |
        +-- raw hosting, coverage, repository git and CI metrics

        all responses: 200 OK JSON
```

The API does not require credentials. It evaluates only public crates.io
packages and never accepts workspace manifests, source trees, private package
identities, or user policy in a request.

## Resource catalog

### Crate resource

`GET /v1/crates/{name}` returns:

- overall crate metadata, owners, dependents, downloads, category, keyword,
  release-count, and repository data;
- total RustSec advisory counts;
- `latest_version`, selected by the stable non-yanked fallback rule;
- `catalog_updated_at`, identifying the bulk catalog generation.

The daily catalog loads known crates. A known crate returns ready catalog data
without entering `pending`; a name absent from the loaded catalog returns
`not_found`. The service does not provide spelling suggestions.

### Version resource

`GET /v1/crates/{name}/{version}` returns:

- version catalog fields, including downloads and `yanked`;
- per-version RustSec advisories;
- docs.rs metrics;
- immutable `.crate` tarball code metrics;
- an optional normalized `repo_spec`.

Version endpoints preserve semantic-version build metadata and package-name
case in their URLs. The API treats semantically distinct URL spellings as
canonical resource keys rather than silently dropping `+build` data.

### Repository resource

`GET /v1/repos/{host}/{owner}/{repo}` returns:

- compact raw hosting records;
- code coverage;
- repository-level git history and CI workflow metrics.

The request is authorized against the active catalog's canonical repository
index. Canonicalization uses one normalized spelling in endpoint URLs, storage
keys, and cross-resource references. A repository that does not appear in that
index returns `not_found`; the Appraisal Service neither claims the repository
nor enqueues analysis for it.

Repository canonicalization respects host, owner, and repository boundaries.
The resulting `RepoSpec` is stable enough to deduplicate a repository shared by
many crates.

## Status envelope and HTTP caching

The service uses `200 OK` for all application-level resource states:

```json
{"status":"ready","schema_version":1,"data":{}}
```

```json
{"status":"pending","schema_version":1,"retry_after_seconds":30}
```

```json
{"status":"not_found","schema_version":1}
```

`status` controls client waiting. A ready resource can contain independent
Component Outcome values of `found`, `unavailable`, or `error`. The client
treats those outcomes as fact availability rather than replacing the entire
resource.

| Response | Edge `Cache-Control` | Meaning |
| --- | --- | --- |
| `pending` | `public, max-age=30` | Analysis is in progress or queued. |
| `not_found` | `public, max-age=300` | The canonical resource is absent from the current catalog. |
| ready crate or version | `public, max-age=3600` | The resource composition is ready. |
| ready repository | `public, max-age=86400` | The repository composition is ready. |

When any component in a `ready` response has an `error` or `unavailable`
outcome, the response uses
`public, max-age=min(tier_edge_ttl, remaining_origin_expiry_seconds)`. The
remaining expiry is the minimum remaining Origin expiry across those
components, so the Edge TTL never permits an edge to serve a terminal failure
after its Origin expiry.

The Edge TTL and Origin state serve different purposes. `not_found` reflects
absence from the active daily catalog generation. The CDN caches that result
for `max-age=300`, while the Origin serves `not_found` directly from the active
catalog generation until the next daily catalog generation publishes. A ready
resource's Edge TTL does not shorten the state of its artifacts.

`Last-Modified` identifies the latest contributor to the composed response.
Clients may use that timestamp as information, but freshness does not depend on
conditional CDN revalidation.

Responses use JSON and advertise `schema_version`. Schema growth is additive:
an older client ignores new JSON fields. Eligible responses use `br` or `gzip`
compression.

## Freshness and failure expiry

The catalog and RustSec bulk inputs refresh daily. A newly published crate or
advisory can therefore take up to about 24 hours to appear. The catalog does
not use a sparse-index fallback when a daily snapshot lacks an item.

Successful `.crate` tarball metrics and docs metrics are immutable version
artifacts. A `found` Component Outcome for either artifact remains permanently
cacheable.
Active `found` repository artifacts for hosting, coverage, and repository git
or CI analysis follow stale-while-refresh with a seven-day refresh interval:

```text
found artifact
     |
     | after the refresh interval
     +--> serve last known good data
            |
            +--> schedule asynchronous refresh
                    |
                    +-- success: replace artifact
                    +-- failure: preserve last known good artifact
```

Terminal failure outcomes follow expire-and-retry. `unavailable` and `error`
components retain a fixed Origin invalidation lifetime. While valid, the Origin
returns the stored terminal outcome without re-enqueueing analysis. When that
lifetime expires, the component triggers retry: the next request returns
`pending` and starts new analysis. This retry applies only to the expired
component and does not invalidate successful sibling components or turn the
stale failure into a success.

The Origin can track approximate recent activity on requests that reach it.
That activity supports automatic refresh for resources used in approximately
the last 30 days. Edge caching makes the count intentionally approximate.

```mermaid
stateDiagram-v2
    [*] --> Pending: cold request queues analysis
    Pending --> ReadyFound: component succeeds
    ReadyFound --> ReadyFound: serve stale while refresh runs
    ReadyFound --> ReadyFound: successful refresh replaces artifact
    Pending --> ReadyTerminalFailure: unavailable or error
    ReadyTerminalFailure --> ReadyTerminalFailure: failure lifetime remains valid
    ReadyTerminalFailure --> Pending: failure lifetime expires
    [*] --> NotFound: identifier absent from catalog
```

Independent resources and CDN objects can have slight freshness skew. A new
catalog generation can become visible at the edge before related version or
advisory data. Callers wait only for `pending`; they do not reinterpret a
ready resource because another resource has a later timestamp.

## Compact raw hosting payload

Repository records preserve the inputs for client-local bug classification.
Labels use a repository-local intern table. Issues use `c`, `x`, `o`, and `l`;
pull requests use `c`, `x`, `m`, and `o`.

```json
{
  "schema_version": 1,
  "status": "ready",
  "data": {
    "hosting": {
      "status": "found",
      "collected_at": 1761100000,
      "stars": 27500,
      "forks": 2600,
      "subscribers": 310,
      "label_table": ["C-bug", "A-tokio", "E-easy", "regression"],
      "issues": [
        {"c":1760000000,"x":1759500000,"o":true,"l":[0,1]},
        {"c":1758000000,"x":1759000000,"o":false,"l":[0,3]}
      ],
      "pull_requests": [
        {"c":1761000000,"x":1761050000,"m":1761050000,"o":false}
      ]
    },
    "coverage": {"status":"found","code_coverage_percentage":84.2},
    "codebase_repo": {"status":"found","workflows_detected":true}
  }
}
```

`c` is `created_at`, `x` is `closed_at`, `m` is `merged_at`, `o` is
`is_open`, and `l` contains indices into `label_table`. `collected_at`, `c`,
`x`, and `m` use Unix epoch seconds. `o` determines current open or closed
state. A reopened issue has `o: true` and may retain a non-null `x` from its
prior close. `x` is `null` when the record has never closed, and `m` is `null`
when the pull request has never merged. Pull-request records carry no labels.

The combined issue and pull-request collection contains at most 1,000 records
and covers a rolling `updated_since` window of 10 years. The client can
therefore apply each user's `bug_labels` and local `now` without requesting
caller-specific data. When computing an open duration, the client guards
against an item timestamp later than its local `now` and does not report a
negative duration.
