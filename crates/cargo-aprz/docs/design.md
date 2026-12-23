# cargo-aprz design

`cargo-aprz` gives developers and CI pipelines fast appraisals of public
crates.io dependencies. It reuses shared maturity metrics, applies each
caller's policy locally, and renders the resulting evidence in useful reports.
Callers do not clone or analyze public repositories locally, and they do not
consume upstream rate limits.

## Terminology

- A **Fact** is a raw, typed observation collected about a crate, version, or
  repository.
- A **Metric** is a named value derived from facts and exposed to checks and
  reports.
- A **Check** is a named boolean test in `aprz.toml`, written in Common
  Expression Language (CEL). It has two kinds:
  - A **Required check** (`high_risk`) marks a crate high-risk when it
    evaluates to `false`.
  - A **Weighted check** (`eval`) awards configured points toward a crate's
    score when it evaluates to `true`.
- A **Policy** is the caller's local `aprz.toml` configuration: checks, risk
  thresholds, `bug_labels`, and an allow-list.
- An **Appraisal** is the policy result for one crate version, including its
  risk level, score, point totals, and check outcomes.
- A **Report** is a rendered output in console, JSON, HTML, CSV, or Excel form
  that presents metrics and appraisals for selected crates.
- The **Appraisal Service** is the shared public service that collects and
  caches caller-independent facts.
- The **Catalog** is the daily snapshot of public crates.io packages and
  RustSec advisories.

## Core design goals

### Cheap and efficient at great scale

Collect each public crate's facts once and reuse them globally across all
users. The Appraisal Service therefore exposes caller-independent static
resources: many `cargo-aprz` runs share the expensive public analysis instead
of repeating it.

### Hands-off, low-maintenance operation

Keep moving parts to a minimum. Automated daily catalog refreshes and
asynchronous analysis let the service maintain itself, while rich
observability shows operators where time and cost go. Upgrades require no
caller migration beyond the normal `cargo-aprz` release process.

### Honest, accepted latency

Use daily catalog snapshots and refresh shared facts asynchronously. The
system accepts and communicates the resulting latency instead of adding
complex live fallback paths. A newly published crate or advisory can take up
to about a day to appear.

### Best-effort, fail-open appraisal

Missing or temporarily unavailable metrics never falsely block a build.
Only an explicit `false` result from a required check triggers a required-gate
failure. An inconclusive check remains visible in reports, and scoring
excludes inconclusive weighted checks from both point totals.

### Local privacy and local policy

Keep private, workspace, path, git, and private-registry crate identities on
the client. Every caller applies its own `aprz.toml` locally, including bug
classification, allow-list matching, thresholds, and rejection choices.

## User experience

A developer can appraise explicit crate versions or select dependencies from a
Cargo workspace. A CI pipeline can use the same policy and request a non-zero
exit status for selected risk levels. Both paths receive the same metrics and
appraisal model in every report format.

The Client traverses the complete Cargo dependency graph to discover public
crates.io dependencies. It sends only canonical public crate and version
identifiers to the Appraisal Service. It evaluates policy and renders reports
on the caller's machine.

The Appraisal Service gathers package metadata, advisories, source quality,
documentation, repository health, and maintenance activity. Independent
providers can be unavailable without discarding facts from other providers.

## End-to-end pipeline

```text
Cargo graph or explicit target
           |
           v
      select public crates
           |
           v
  Appraisal Service facts
           |
           v
 local metrics and checks
           |
           v
 appraisals and reports
```

```mermaid
flowchart LR
    subgraph Client["Client"]
        A[Select public targets] --> B[Retrieve shared facts]
        B --> C[Normalize metrics]
        C --> D[Apply local policy]
        D --> E[Render reports]
        D --> F[Choose process exit status]
    end

    subgraph Service["Appraisal Service"]
        G[Refresh daily catalog] --> H[Collect crate facts]
        H --> I[Analyze versions asynchronously]
        H --> J[Analyze repositories asynchronously]
        I --> K[Expose caller-independent facts]
        J --> K
    end

    K --> B
```

## System boundary

The Client owns:

- argument parsing, command routing, and Cargo metadata traversal;
- public crates.io package filtering;
- bounded waiting for shared facts;
- local bug classification with configured `bug_labels` and local `now`;
- metric normalization, check evaluation, allow-list matching, reports, and
  exit status.

The Appraisal Service owns:

- daily crates.io and RustSec catalog ingestion;
- version-level `.crate` tarball and documentation analysis;
- repository-level git, CI, coverage, and public hosting collection;
- independent fact availability, asynchronous refresh, and failure expiry;
- shared, caller-independent public facts.

The Client never sends manifests, private package names, local source, policy
checks, or caller-specific issue classifications to the Appraisal Service.

## Design chapters

The primary chapters define user-visible contracts:

| Chapter | Contract |
| --- | --- |
| [CLI and selection](design/cli-and-selection.md) | Commands, package selection, public crates.io scope, configuration, waiting, and exit status. |
| [Facts and metrics](design/facts-and-metrics.md) | Fact ownership, typed metrics, timestamps, collection sizes, issue and bug classification. |
| [Policy and evaluation](design/policy-and-evaluation.md) | Required and weighted checks, inconclusive behavior, appraisal states, and rejection. |
| [Reporting](design/reporting.md) | Console, JSON, HTML, CSV, and Excel output contracts. |

The secondary chapter defines the service protocol:

| Chapter | Contract |
| --- | --- |
| [Backend API](design/backend-api.md) | Service protocol, resources, caching, freshness, and compact hosting payloads. |
