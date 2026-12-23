# Facts and metrics

Facts represent independently collected observations about a crate, its
published version, and its public repository. Metric extraction converts those
facts into one typed map that checks and every report generator consume.

## Terminology

- A **Fact Provider Outcome** states whether a provider found data, found none,
  or failed.
- A **Normalized Metric** is a stable name and typed value derived from one or
  more facts.
- An **Immutable Version Fact** belongs to one published crates.io artifact and
  does not describe mutable repository state.
- An **Evolving Repository Fact** describes the public repository at analysis
  time.
- A **Bug Label Pattern** is a case-insensitive regular expression used to
  select the bug subset of issues.

## Fact domains and immutability

The system assembles the following domains:

| Domain | Ownership and contents |
| --- | --- |
| Catalog and advisories | Crates.io metadata, owners, downloads, dependents, release windows, yanked state, and RustSec advisory counts. |
| Immutable version facts | Docs.rs API metrics and static metrics collected from the exact published `.crate` tarball. |
| Evolving repository facts | Raw issues and pull requests, repository counters, coverage, git history, and CI workflow signals. |

Version code analysis reads the published artifact. It reports
`source_files_analyzed`, `source_files_with_errors`, `production_lines`,
`test_lines`, `comment_lines`, `unsafe_count`, and `example_count`. It does not
produce `code.transitive_dependencies`; a tarball does not contain a resolved
dependency graph.

Metric normalization maps those facts to `code.source_files`,
`code.source_files_with_errors`, `code.code_lines`, `code.test_lines`,
`code.comment_lines`, `trust.unsafe_blocks`, and
`docs.standalone_examples`.

Repository analysis separately reports contributors, commit windows and total,
first and last commit timestamps, and detected CI, Miri, and Clippy workflows.
This split keeps historical version code metrics attached to the exact artifact
while allowing repository activity to evolve.

Component outcomes remain independent. A missing docs result does not discard
catalog facts, and an unavailable hosting result does not discard version code
metrics.

```text
daily catalog + RustSec ----+
                            |
version `.crate` + docs -----+--> CrateFacts --> typed Metrics map
                            |
repository + coverage ------+

failure of one fact component affects its own metrics, not its siblings
```

## Metric representation and missing data

Metric values use stable domains:

| Type | Examples |
| --- | --- |
| unsigned integer | file, issue, download, contributor, and commit counts |
| floating-point | percentages and ratios |
| boolean | yanked state and detected CI tooling |
| string | package metadata, URLs, and descriptions |
| timestamp | publication and commit instants |
| list | categories, keywords, features, and owners |

Unavailable data produces an absent or `null` metric. It does not become a
fabricated zero. This distinction lets policy report an inconclusive check
outcome when information is missing.

Metric families retain their established names:

- `crate.*` describes package metadata and owners.
- `usage.*` describes downloads and dependents.
- `stability.*` describes publication, update, release-window, and yanked
  state.
- `docs.*` describes documentation and examples.
- `advisories.*` separates total and selected-version counts by severity and
  warning kind.
- `community.*` describes repository popularity and contributors.
- `activity.*` describes commits, issues, bugs, pull requests, and age
  distributions.
- `code.*` describes `.crate` source analysis.
- `trust.*` describes unsafe usage, coverage, and CI signals.

Age and responsiveness metrics use `avg`, `p50`, `p75`, `p90`, and `p95`
forms. Activity windows use `90`, `180`, and `365` days plus `total` where the
source supports it. Pull-request merged-age metrics measure the interval from
open to merge.

## Time and date semantics

The system represents instants as timestamps and interprets date-only values as
UTC civil dates. Crates.io download tables encode days from the Unix epoch.
Out-of-range day counts are malformed and ignored.

The `now` value used by checks comes from the local system clock and retains
the local offset. HTML report headers and diagnostics also use local time. At
the check-evaluation boundary, timestamp conversion preserves the represented
instant. Check evaluation cannot represent UTC offsets of 24 hours or more,
so such an offset produces an inconclusive outcome.

```text
source instant ---- timestamps -----> metrics -----> check now comparisons
       |
       +-- date-only data -- UTC civil day --> rolling 90/180/365 day counts

local offset < 24h: valid check timestamp
local offset >= 24h: inconclusive evaluation
```

## Check collection sizing

Check functions `size(value)` and `value.size()` use the same rules.

String size counts Unicode scalar values, not UTF-8 bytes, UTF-16 code units,
or grapheme clusters:

| String | Size |
| --- | ---: |
| `""` | 0 |
| `"rust"` | 4 |
| `U+00E9` | 1 |
| `U+1F980` | 1 |
| `e` followed by `U+0301` | 2 |

List size counts elements. For example, a list with duplicate textual owner
elements count each item independently.

## Issue and bug classification

Every bug is also an issue. The `issue` family counts all issue records; the
`bug` family counts the matching subset. Consequently, each bug count is
bounded by its corresponding issue count.

`bug_labels` contains case-insensitive regular expressions. Matching is
unanchored unless the pattern supplies `^` or `$`. A pattern such as `bug`
matches `C-bug`, `type: bug`, and `kind/bug`. The client compiles valid
patterns once per run into a regular-expression set and applies them to labels
from the raw hosting payload. Invalid patterns fail configuration loading.

Issues without labels are not bugs. The `activity.labeled_issue_ratio` metric
exposes labeling coverage so policy can distinguish a small bug population
from a repository that does not label issues. An empty `bug_labels` list
disables bug classification and leaves bug metrics at zero.

Pull requests never participate in bug matching. Reopened issues retain both
their `closed_at` timestamp and open state, so the client can include the
record in the applicable closed-window and current-open calculations without
contradictory assumptions.

```mermaid
flowchart LR
    R[Raw issue records] --> L{Has labels?}
    L -- no --> I[Count in issue metrics]
    L -- yes --> M{Any bug pattern matches?}
    M -- yes --> B[Count in issue and bug metrics]
    M -- no --> I
    P[Raw pull requests] --> PM[Compute pull-request metrics]
```
