# Backend API

The Fact Service exposes anonymous resources that are identical for every
caller. A public CDN caches these resources by URL. Users share analysis work,
and the Origin mainly handles cache misses and changes in data freshness.

## Terminology

- The **Fact Service** exposes public data through its **Origin**, which
  reads stored artifacts, starts analysis, and supplies responses to the CDN.
- A **CDN** is the public cache layer in front of the Origin.
- The **Edge TTL** controls how long the CDN may serve a response without
  contacting the Origin.
- An **Artifact** is a cached analysis result for one public URL.
- A **Repository Specification (`RepoSpec`)** is the canonical host, owner,
  and repository identifier used to authorize and retrieve repository facts.

## Static-resource model

Every public URL accepts only read-only `GET` requests. Its response depends
only on its URL. It does not depend on the caller, authentication, Policy,
local clock, or configuration. The client uses HTTP/2 multiplexing to fetch
independent resources over a shared connection.

### Wave 1: crate and version URLs

```text
GET /v1/crates/{name}
        |
        +-- catalog metadata, overall advisories, latest version

GET /v1/crates/{name}/{version}
        |
        +-- version catalog metadata, version advisories, optional repo_spec
```

Wave 1 ends for a package when its version response arrives. The crate and
version URLs serve directly from the daily Catalog. They answer immediately
with `ready` or `unavailable`.

### Wave 2: analyzed URLs

```text
GET /v1/crates/{name}/{version}/code
        |
        +-- .crate tarball source metrics and example_count

GET /v1/crates/{name}/{version}/docs
        |
        +-- docs.rs rustdoc JSON metrics
```

The client starts Wave 2 as a stream for each package. It launches code and
docs requests immediately after that package's version response. When the
version also provides `repo_spec`, the same package starts git, hosting, and
coverage requests. Packages do not wait at a global Wave 1 barrier for all
other catalog requests.

```text
GET /v1/repos/{host}/{owner}/{repo}/git
        |
        +-- git history and CI workflow metrics

GET /v1/repos/{host}/{owner}/{repo}/hosting
        |
        +-- raw, label-interned issues and pull requests

GET /v1/repos/{host}/{owner}/{repo}/coverage
        |
        +-- Codecov coverage metrics
```

The client fetches these URLs after the version URL returns a `repo_spec`. A
repository URL contains facts from one independent source and has its own
availability lifecycle.

The API does not require credentials. It evaluates only public crates.io
packages and never accepts workspace manifests, source trees, private package
identities, or user policy in a request.

## Resource catalog

### Crate URL

`GET /v1/crates/{name}` returns:

- overall crate metadata, owners, dependents, downloads, category, keyword,
  release-count, and repository data;
- total RustSec advisory counts;
- `latest_version`, selected by the stable non-yanked fallback rule;
- `catalog_updated_at`, identifying the bulk catalog generation.

The daily Catalog contains known crates. A known crate returns `ready` catalog
data without entering `pending`. A name absent from the loaded Catalog returns
`unavailable`. The service does not provide spelling suggestions.

The publisher writes each Catalog Generation as immutable blobs before it
advances the active manifest. Republishing an existing generation identifier
fails without changing the active Catalog. Historical generation pruning keeps
fewer than 10 generations and never removes the active generation.

### Version URL

`GET /v1/crates/{name}/{version}` returns:

- version catalog fields, including downloads and `yanked`;
- version-specific RustSec advisories;
- an optional normalized `repo_spec`.

A known crate version returns `ready`. An absent crate or version returns
`unavailable`.

Version URLs preserve semantic-version build metadata and package-name case in
their URLs. The API treats semantically distinct URL spellings as canonical
resource keys rather than silently dropping `+build` data.

### Code URL

`GET /v1/crates/{name}/{version}/code` returns source metrics collected from
the exact published `.crate` tarball, including `example_count`. A `ready`
result is immutable. The URL returns `unavailable` when the crate version is
absent from the active Catalog or the source cannot produce the fact.

### Docs URL

`GET /v1/crates/{name}/{version}/docs` returns metrics collected from docs.rs
rustdoc JSON. A `ready` result is immutable. The URL returns `unavailable`
when the crate version is absent from the active Catalog or docs.rs cannot
produce the fact.

### Repository URLs

The `/git`, `/hosting`, and `/coverage` URLs return their source-specific
facts:

- `/git` returns repository history, commit metrics, and CI workflow metrics;
- `/hosting` returns compact raw GitHub or Codeberg issues and pull requests;
- `/coverage` returns Codecov coverage metrics.

The Origin authorizes requests against the active Catalog's canonical
repository index. Canonicalization uses one normalized spelling in URLs,
storage keys, and cross-resource references. A repository absent from that
index returns `unavailable`; the Fact Service neither claims the repository nor
enqueues analysis for it. A catalog-indexed repository can also return
`unavailable` when its upstream source has no data or collection fails.

Repository canonicalization respects host, owner, and repository boundaries.
The resulting `RepoSpec` remains stable enough to deduplicate a repository
shared by many crates. It stores decoded UTF-8 owner and repository text,
removes a trailing case-insensitive `.git` suffix, and applies case folding only
for host identities that use case-insensitive names. Canonical repository URLs
always use `https` and encode reserved path-segment characters, so encoded
separators and literal percent sequences remain distinct.

## Status envelope and HTTP caching

Every public URL returns `200 OK` JSON for application-level states and uses a
single top-level `status`. The complete status set is `ready`, `pending`, and
`unavailable`. The response shape contains fact data only for a `ready` URL:

```json
{"status":"ready","schema_version":1,"data":{}}
```

```json
{"status":"pending","schema_version":1,"retry_after_seconds":30}
```

The shown 30-second value is the minimum for a newly acquired Claim. For any
pending request, the Origin calculates the JSON polling hint from the durable
Claim timestamp:

```text
retry_after_seconds = clamp(30, 600, now - Claim.created_at)
```

`ClaimEntity.created_at` is the Unix-second time at which the current Claim
was acquired, including a takeover after expiry. Rejected acquisitions use
the existing Claim timestamp. A legacy timestamp that is not positive falls back to
30 seconds.

```json
{"status":"unavailable","schema_version":1}
```

No response stores per-provider status fields inside `data`. Each URL exposes
the availability of its own fact source only.

| Status | Edge `Cache-Control` | Meaning |
| --- | --- | --- |
| `ready` for `/v1/crates/{name}` or `/v1/crates/{name}/{version}` | `public, max-age=3600` | The daily Catalog contains the requested fact data. |
| `ready` for `/code`, `/docs`, `/git`, `/hosting`, or `/coverage` | `public, max-age=86400` | Analysis data is present in `data`. |
| `pending` | `public, max-age=30` | Analysis is queued or running. The payload's adaptive `retry_after_seconds` is independent of this fixed edge lifetime. |
| `unavailable` | `public, max-age=300` | The requested item is absent from the active Catalog, the upstream source has no data, or analysis fails. |

On the crate and version Catalog URLs, `unavailable` means that the crate or
version is absent from the active daily Catalog. The result is terminal for
the current run, and the Origin continues to derive it from the Catalog until
the next daily generation publishes. The crates.io daily dump can add up to
one day between a package publication and its appearance in a new Catalog.

On analyzed URLs, `unavailable` means that the target is absent from the
active Catalog, the upstream source has no data, or collection fails. The
result is terminal for the current run, and the client does not poll it. For a
catalog-indexed target, the Origin caches the result for one hour. After that
expiry, the next Origin request transitions the URL to `pending` and starts a
new attempt. For a target absent from the Catalog, the Origin enqueues no work
and keeps returning `unavailable` until the next daily Catalog generation.
The CDN never serves an expired origin failure as stale.
Unavailable worker artifacts always include both `collected_at` and
`expires_at`.

Origin status expiration and CDN content expiration are intentionally
independent. Edge TTL is always edge-relative: `max-age=300` for
`unavailable`, `max-age=30` for `pending`, `max-age=3600` for catalog `ready`,
and `max-age=86400` for worker `ready`. It is never tied to Origin expiry
timestamps. This keeps edge nodes desynchronized so they do not poll the
Origin again in a single burst. A ready analyzed URL's Edge TTL also does not
shorten the lifetime of its Artifact.

The pending payload hint and the pending HTTP cache policy deliberately serve
different purposes. The Origin always emits the fixed header
`Cache-Control: public, max-age=30`, so every edge object remains short lived.
The payload hint grows with the age of the same durable Claim, bounded to
30..600 seconds, so cooperative clients can back off on a long-running job
without extending the CDN object lifetime.

`Last-Modified` identifies the timestamp of the fact data in a response.
Clients may use that timestamp as information, but freshness does not depend on
conditional CDN revalidation. Responses use JSON and advertise
`schema_version`. New fields can be added without breaking older clients, and
an older client ignores them. Eligible responses use `br` or `gzip`
compression.

## Freshness and failure expiry

The Catalog and RustSec bulk inputs refresh daily. A newly published crate or
advisory can therefore take about 24 hours to appear. The Catalog does not use
a sparse-index fallback when a daily snapshot lacks an item.

Successful `/code` and `/docs` facts are immutable version Artifacts. A ready
result remains cacheable without re-analysis.

Active `/git`, `/hosting`, and `/coverage` Artifacts use stale-while-refresh
with a seven-day refresh interval. A daily active-repository refresh sweep
finds the Artifacts whose interval has elapsed and schedules their independent
refreshes:

```text
ready artifact
     |
     | after the refresh interval
     +--> serve last known good data
            |
            +--> schedule asynchronous refresh
                    |
                    +-- success: replace artifact
                    +-- failure: preserve last known good artifact
```

The Origin can track approximate recent activity on requests that reach it.
That activity supports automatic refresh for resources used in approximately
the last 30 days. Edge caching makes the count intentionally approximate.

```mermaid
stateDiagram-v2
    [*] --> Pending: cold analyzed URL
    Pending --> Ready: analysis succeeds
    Pending --> Unavailable: source has no data or analysis fails
    Unavailable --> Unavailable: retry TTL remains valid
    Unavailable --> Unavailable: target remains outside active catalog
    Unavailable --> Pending: indexed target retry TTL expires
    Ready --> Ready: serve immutable artifact
    Ready --> Ready: refresh repository artifact while serving last known good data
    [*] --> Ready: catalog URL exists
    [*] --> Unavailable: identifier absent from active catalog
```

The client waits only for `pending`. It treats `unavailable` as terminal for
the current run and evaluates Policy with that URL's metrics absent.
Independent URLs and CDN objects can have slight timing differences. A new
Catalog generation can become visible at the edge before related analyzed
facts. Callers do not reinterpret one URL because another URL has a later
timestamp.

## Compact raw hosting payload

The `/hosting` URL preserves the inputs for client-local bug classification.
Labels use a repository-local intern table. Issues use `c`, `x`, `o`, and `l`;
pull requests use `c`, `x`, `m`, and `o`.

```json
{
  "schema_version": 1,
  "status": "ready",
  "data": {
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
  }
}
```

`c` is `created_at`, `x` is `closed_at`, `m` is `merged_at`, `o` is
`is_open`, and `l` contains indices into `label_table`. `collected_at`, `c`,
`x`, and `m` use Unix epoch seconds. `o` determines current open or closed
state. A reopened issue has `o: true` and may retain a non-null `x` from its
prior close. `x` is `null` when the record has never closed, and `m` is `null`
when the pull request has never merged. Pull-request records carry no labels.

The issue and pull-request collection contains at most 1,000 records and
covers a rolling `updated_since` window of 10 years. The client can therefore
apply each user's `bug_labels` and local `now` without requesting
caller-specific data. When computing an open duration, the client guards
against an item timestamp later than its local `now` and does not report a
negative duration.
