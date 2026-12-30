# cargo-aprz design

`cargo-aprz` gives developers and CI pipelines fast appraisals of public
crates.io dependencies. It reuses shared maturity metrics, applies each
caller's policy locally, and renders the resulting evidence in useful reports.
Callers do not clone or analyze public repositories locally, and they do not
consume upstream rate limits.

## Terminology

- A **Fact** is a raw, typed observation about a crate, version, or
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
- The **Fact Service** is the shared public service that collects and caches
  facts that are identical for all callers.
- The **Catalog** is the daily snapshot of public crates.io packages and
  RustSec advisories.

## Core design goals

### Cheap and efficient at great scale

Collect each public crate's facts once and reuse them for all users. The Fact
Service exposes static resources that are identical for every caller. Many
`cargo-aprz` runs can share the expensive public analysis instead of repeating
it.

### Hands-off, low-maintenance operation

Keep the service simple. The service refreshes the catalog daily and runs
analysis in the background. Detailed monitoring shows operators where the
service spends time and money. Upgrades require no caller migration beyond the
normal `cargo-aprz` release process.

### Honest, accepted latency

Use daily catalog snapshots and refresh shared facts in the background. The
system accepts and communicates the resulting delay instead of adding complex
live fallback paths. A newly published crate or advisory can take up to about a
day to appear.

### Continue appraisal when policy data is missing

Missing or temporarily unavailable metrics never make policy evaluation block
a build by mistake. Only an explicit `false` result from a Required check
makes the check fail. An inconclusive check remains visible in reports.
Scoring excludes inconclusive Weighted checks from both point totals.
Inconclusive Policy checks do not fail an Appraisal. A failure to run the tool,
such as a connectivity error or timeout, is still a fatal error.

### Local privacy and local policy

Keep private, workspace, path, git, and private-registry crate identities on
the client. Every caller applies its own `aprz.toml` locally, including bug
classification, allow-list matching, thresholds, and risk exit options.

## User experience

A developer can appraise explicit crate versions or select dependencies from a
Cargo workspace. A CI pipeline can use the same policy and request a non-zero
exit status for selected risk levels. Both paths receive the same metrics and
appraisal model in every report format.

For `cargo aprz deps`, the client traverses the complete Cargo dependency graph
to discover public crates.io dependencies. Commands with explicit crate
targets do not traverse a Cargo graph. The client sends only canonical public
crate and version identifiers to the Fact Service. It applies Policy and
renders reports on the caller's machine.

The Fact Service gathers package metadata, advisories, source quality,
documentation, repository health, and maintenance activity. It exposes each
independent fact source through its own URL with one top-level availability
status. An unavailable source does not discard facts from another URL.

## End-to-end pipeline

```mermaid
flowchart LR
    subgraph client["client"]
        A[Select public targets] --> B[Retrieve shared facts]
        B --> C[Normalize metrics]
        C --> D[Apply local policy]
        D --> E[Render reports]
        D --> F[Choose process exit status]
    end

    subgraph Service["Fact Service"]
        G[Refresh daily catalog] --> H[Collect crate facts]
        H --> I[Analyze versions asynchronously]
        H --> J[Analyze repositories asynchronously]
        I --> K[Expose caller-independent facts]
        J --> K
    end

    K --> B
```

## System boundary

The client owns:

- parsing command-line arguments and reading Cargo workspace metadata;
- choosing which packages to analyze;
- classifying issues with configured `bug_labels` and the local clock;
- computing metrics, evaluating checks, applying the allow-list, rendering
  reports, and choosing the exit status.

The Fact Service owns:

- daily crates.io and RustSec catalog ingestion;
- separate version-level `.crate` tarball and documentation URLs;
- separate repository-level git, CI, coverage, and public hosting URLs;
- facts that can be available independently, background refresh, and
  failure expiry;
- public facts shared by all callers.

The client never sends manifests, private package names, local source, policy
checks, or caller-specific issue classifications to the Fact Service.

## Design chapters

| Chapter | Contract |
| --- | --- |
| [CLI and selection](design/cli-and-selection.md) | Commands, package selection, public crates.io scope, configuration, waiting, and exit status. |
| [Facts and metrics](design/facts-and-metrics.md) | Fact ownership, typed metrics, timestamps, collection sizes, issue and bug classification. |
| [Policy and evaluation](design/policy-and-evaluation.md) | Required and weighted checks, inconclusive behavior, appraisal states, and non-zero exit behavior. |
| [Reporting](design/reporting.md) | Console, JSON, HTML, CSV, and Excel output contracts. |
| [Backend API](design/backend-api.md) | Service protocol, resources, caching, freshness, and compact hosting payloads. |
| [Development and deployment](design/development-and-deployment.md) | Local development modes, cloud deployment, testing, and operator experience. |
