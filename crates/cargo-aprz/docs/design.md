# cargo-aprz design

`cargo-aprz` appraises public crates.io dependencies. It combines a small
command-line frontend with a shared, anonymous Appraisal Service. The service
collects caller-independent facts; the client applies local policy and creates
reports.

## Terminology

- An **Appraisal** is the policy result for one exact crate version, including
  risk, point totals, score, and expression outcomes.
- A **Fact** is a typed observation collected about a crate, version, or
  repository.
- A **Metric** is a stable named value derived from facts for CEL expressions
  and reports.
- A **Policy** is the required checks, weighted checks, thresholds, bug-label
  patterns, and allow-list configured by the caller.
- The **Appraisal Service** is the public backend origin behind the CDN.
- The **Catalog** is the daily bulk snapshot of crates.io and RustSec data.
- A **Repository Specification** (`RepoSpec`) is a canonical host, owner, and
  repository identifier.
- An **Artifact** is a cached backend analysis result that contributes to one
  public API resource.

## Goals

The system provides a shared view of package metadata, advisories, source
quality, documentation, repository health, and maintenance activity. It then
lets each caller choose what those facts mean.

The core goals are:

- evaluate only public crates.io packages while traversing a wider Cargo graph;
- keep private, local, workspace, git, and private-registry crate identities on
  the client;
- let users share expensive upstream collection without sharing policy or
  request-specific analysis;
- distinguish missing information from legitimate zero values;
- fail policy evaluation closed when required or positive-weight evidence is
  missing;
- serve reports and rejection decisions from the same typed appraisal model.

## Guiding design tenets

### Public anonymous shared cache

Every backend request is a caller-independent `GET` resource. The response does
not depend on credentials, policy, repository checkout state, local clock, or
user-specific labels. The CDN can therefore cache one result for all callers.

### Honest latency

The service loads a daily crates.io database dump and daily RustSec
advisory catalog. It does not query a sparse index or another live fallback when
the catalog lacks an item. A newly published crate or advisory can take up to
about 24 hours to appear, and the CLI reports `not_found` rather than guessing.

### Public crates.io scope

The `deps` command follows Cargo's complete dependency graph, including
workspace, path, git, and private-registry packages. That traversal discovers
public dependencies. Only crates.io packages enter the evaluation set; no
private package identity or local source crosses the client boundary.

### Client-side policy and caller settings

The backend returns facts. The client loads `aprz.toml`, computes issue and bug
metrics with the caller's `bug_labels`, uses its local `now`, evaluates CEL,
and renders reports. A configuration change takes effect without a new backend
artifact.

### Fresh data with bounded waiting

The service serves last-known-good artifacts while refreshing them
asynchronously. Terminal `unavailable` and `error` outcomes expire and trigger
fresh analysis instead of becoming stale successful-looking data. The client
always waits for `pending` resources, with `--wait-timeout` providing one
overall deadline.

### Typed, fail-closed evaluation

Each fact component reports its own outcome. Missing facts remain absent
metrics rather than becoming zero. Required checks and positive-weight weighted
checks therefore fail closed when data cannot be evaluated.

## End-to-end pipeline

```text
selection
   |
   v
Cargo graph or explicit target
   |
   v
catalog + version GET wave ---------------------+
   |                                            |
   +-- repo identifiers --> repository GET wave-+
                                                v
                         backend facts and raw hosting records
                                                |
                                                v
                         local aggregation + typed metrics
                                                |
                                                v
                             local CEL policy evaluation
                                                |
                                                v
                          reports + optional process rejection
```

The client and service own different parts of this pipeline:

```mermaid
flowchart LR
    subgraph Client["cargo-aprz client"]
        A[Select targets] --> B[Resolve two GET waves]
        B --> C[Wait within one deadline]
        C --> D[Aggregate HostingData locally]
        D --> E[Normalize Metrics]
        E --> F[Evaluate CEL Policy]
        F --> G[Render reports and choose exit status]
    end

    subgraph Shared["CDN and Appraisal Service"]
        H[Daily Catalog] --> I[Static crate resources]
        J[Version analysis] --> K[Static version resources]
        L[Repository analysis] --> M[Static repository resources]
        I --> N[Caller-independent JSON artifacts]
        K --> N
        M --> N
    end

    N --> B
```

## System boundary

The client owns:

- argument parsing, command routing, and Cargo metadata traversal;
- crates.io package filtering;
- bounded polling for pending resources;
- local `HostingData` aggregation with configured `bug_labels` and local
  `now`;
- metric normalization, CEL evaluation, allow-list matching, reports, and exit
  status.

The Appraisal Service owns:

- daily crates.io and RustSec catalog ingestion;
- version-level `.crate` tarball and documentation analysis;
- repository-level git, CI, coverage, and raw hosting collection;
- component outcomes, refresh, and failure expiry;
- canonical URL and artifact composition.

The public API never receives manifests, private package names, local source,
policy expressions, or caller-specific issue classifications.

## API shape

The service exposes cacheable `GET` resources:

| Resource | Main facts |
| --- | --- |
| `/v1/crates/{name}` | crate catalog, overall advisories, latest version, catalog freshness |
| `/v1/crates/{name}/{version}` | version data, version advisories, docs, immutable tarball metrics, optional `RepoSpec` |
| `/v1/repos/{host}/{owner}/{repo}` | raw hosting, coverage, repository git and CI metrics |

Each returns `200 OK` with a JSON status envelope whose state is `ready`,
`pending`, or `not_found`. The response's edge lifetime depends on its state
and resource tier. JSON supports `br` and `gzip` compression and additive
schema evolution.

## Design chapters

| Chapter | Contract |
| --- | --- |
| [CLI and selection](design/cli-and-selection.md) | Commands, package selection, public crates.io scope, configuration, waiting, and exit status. |
| [Backend API](design/backend-api.md) | Public resources, status envelopes, caching, freshness, and compact hosting payloads. |
| [Facts and metrics](design/facts-and-metrics.md) | Fact ownership, typed metrics, timestamps, CEL sizes, issue and bug classification. |
| [Policy and evaluation](design/policy-and-evaluation.md) | Required and weighted checks, inconclusive behavior, appraisal states, and rejection. |
| [Reporting](design/reporting.md) | Console, JSON, HTML, CSV, and Excel output contracts. |
