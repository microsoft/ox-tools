# Backend API

The Appraisal Service exposes anonymous, caller-independent resources. A public
CDN caches these resources by URL, so users share analysis work and the origin
primarily handles cache misses and freshness transitions.

## Terminology

- A **Status Envelope** is a cacheable `200 OK` JSON response that carries
  `ready`, `pending`, or `not_found`.
- The **Edge TTL** controls how long the CDN may serve a response without
  contacting the origin.
- The **Origin Invalidation TTL** controls when the origin stops reusing a
  stored terminal outcome and requests new analysis.
- The **Refresh TTL** marks when a successful artifact becomes stale and
  eligible for asynchronous refresh.
- A **Canonical Identifier** is the normalized spelling used consistently in
  URLs, storage keys, and cross-resource references.
- A **Component Outcome** is `found`, `unavailable`, or `error` and describes
  one independent fact provider inside a ready resource.
- An **Artifact** is a cached backend analysis result that contributes to one
  public API resource.
- A **Repository Specification (`RepoSpec`)** is the canonical host, owner,
  and repository identifier used to authorize and retrieve repository facts.
- A **CDN** is the public cache layer in front of the service's origin.
- The **Origin** is the Appraisal Service endpoint that reads stored artifacts,
  starts analysis, and supplies responses to the CDN.

## Static-resource model

Every public endpoint is a read-only `GET`. The response depends only on its
URL, not on the caller, authentication, policy, local clock, or configuration.
The client uses HTTP/2 multiplexing to fetch many URLs over a shared connection.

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

        all responses: 200 OK JSON status envelope
```

The API does not require credentials. It evaluates only public crates.io
packages and never accepts workspace manifests, source trees, private package
identities, or user policy in a request.

## Endpoint catalog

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

Version URLs preserve semantic-version build metadata and package-name case.
The API treats semantically distinct URL spellings as canonical resource keys
rather than silently dropping `+build` data.

### Repository resource

`GET /v1/repos/{host}/{owner}/{repo}` returns:

- compact raw hosting records;
- code coverage;
- repository-level git history and CI workflow metrics.

The request is authorized against the active catalog's canonical repository
index. A repository that does not appear in that index returns `not_found`;
the service neither claims the repository nor enqueues analysis for it.

Repository canonicalization respects host, owner, and repository boundaries.
The normalized identifier is stable enough to deduplicate a repository shared
by many crates.

## Status envelope and HTTP caching

The service uses `200 OK` for all application-level resource states:

```json
{"status":"ready","schema_version":1,"data":{...}}
{"status":"pending","schema_version":1,"retry_after_seconds":30}
{"status":"not_found","schema_version":1}
```

`status` controls frontend waiting. A ready envelope can contain independent
components with `found`, `unavailable`, or `error` outcomes. The frontend treats
those outcomes as fact availability rather than replacing the entire resource.

| Response | Edge `Cache-Control` | Meaning |
| --- | --- | --- |
| `pending` | `public, max-age=30` | Analysis is in progress or queued. |
| `not_found` | `public, max-age=300` | The canonical resource is absent from the current catalog. |
| ready crate or version | `public, max-age=3600` | The endpoint composition is ready. |
| ready repository | `public, max-age=86400` | The repository composition is ready. |

When any component in a `ready` response has an `error` or `unavailable`
outcome, the response uses
`public, max-age=min(tier_edge_ttl, remaining_origin_expiry_seconds)`. The
remaining expiry is the minimum remaining origin expiry across those
components, so an edge never serves a terminal failure after its origin expiry.

The edge lifetime and origin lifetime serve different purposes. For example, a
`not_found` response leaves the CDN edge after 300 seconds, while the origin
retains that absence from the catalog for 3600 seconds before a fresh lookup can
start. A ready response's shorter or longer edge lifetime similarly does not
shorten the origin's artifact state.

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
artifacts. A `found` result for either artifact remains permanently cacheable.
Active `found` repository artifacts for hosting, coverage, and repository git
or CI analysis follow stale-while-refresh with an approximately weekly
seven-day refresh TTL:

```text
found artifact
     |
     | after refresh TTL
     +--> serve last known good data
            |
            +--> schedule asynchronous refresh
                    |
                    +-- success: replace artifact
                    +-- failure: preserve last known good artifact
```

Terminal failure outcomes follow expire-and-retry. `unavailable` and `error`
components retain a fixed origin invalidation TTL. While valid, the origin
returns the stored terminal outcome without re-enqueueing analysis. When that
TTL expires, the next request returns `pending`, starts new analysis, and
never serves the stale failure as a success.

The origin can track approximate recent activity on requests that reach it.
That activity supports automatic refresh for resources used in approximately
the last 30 days. Edge caching makes the count intentionally approximate.

```mermaid
stateDiagram-v2
    [*] --> Pending: cold request queues analysis
    Pending --> ReadyFound: component succeeds
    ReadyFound --> ReadyFound: serve stale while refresh runs
    ReadyFound --> ReadyFound: successful refresh replaces artifact
    Pending --> ReadyTerminalFailure: unavailable or error
    ReadyTerminalFailure --> ReadyTerminalFailure: origin TTL remains valid
    ReadyTerminalFailure --> Pending: origin invalidation TTL expires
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
        {"c":1760000000,"x":null,"o":true,"l":[0,1]},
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
`x`, and `m` use Unix epoch seconds. `x` and `m` are nullable; an open record
has `x: null`, and an unmerged pull request has `m: null`. The service
preserves `is_open` independently of `closed_at`, which accurately represents
reopened issues. Pull-request records carry no labels.

The combined issue and pull-request collection contains at most 1,000 records
and covers a rolling `updated_since` window of 10 years. The frontend can
therefore apply each user's `bug_labels` and local `now` without requesting
caller-specific data. When computing an open duration, the client guards
against an item timestamp later than its local `now` and does not report a
negative duration.
