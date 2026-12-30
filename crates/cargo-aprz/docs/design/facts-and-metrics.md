# Facts and metrics

Facts contain observations collected independently about a crate, its
published version, and its public repository. Each public URL owns one fact
source and reports its own top-level availability. The client converts the
available facts into one typed map. Checks and every Report generator use this
map.

## Independent fact sources

| URL | Facts |
| --- | --- |
| `/v1/crates/{name}` | Crate catalog metadata, overall RustSec advisory counts, and latest version. |
| `/v1/crates/{name}/{version}` | Version catalog metadata, version-specific RustSec advisories, and optional `repo_spec`. |
| `/v1/crates/{name}/{version}/code` | Static source metrics from the exact published `.crate` tarball, including `example_count`. |
| `/v1/crates/{name}/{version}/docs` | Docs.rs rustdoc JSON metrics. |
| `/v1/repos/{host}/{owner}/{repo}/git` | Repository git history and CI workflow metrics. |
| `/v1/repos/{host}/{owner}/{repo}/hosting` | Raw label-interned GitHub or Codeberg issues and pull requests. |
| `/v1/repos/{host}/{owner}/{repo}/coverage` | Codecov coverage metrics. |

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

Each URL can return `ready` or `unavailable` independently. The analyzed URLs
can also return `pending` while work is queued or running. An `unavailable`
docs URL leaves documentation metrics absent without affecting code metrics.
An `unavailable` coverage URL leaves coverage metrics absent without affecting
git history or hosting metrics. The client never uses a status from one URL to
replace the fact data from another URL.

Catalog and version URLs return `unavailable` when the requested item is absent
from the active daily Catalog. The crates.io daily dump can delay a newly
published crate or version for up to one day before the next Catalog recognizes
it. An analyzed URL returns `unavailable` when the target is absent from the
Catalog, the upstream source has no data, or collection fails. The client
treats that URL's metrics as missing under fail-open Policy and does not poll
the terminal result.

Successful code and docs results are immutable. Repository results refresh on
a seven-day cycle for active repositories.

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
instant. Check evaluation cannot represent an absolute UTC offset of 24 hours
or more, so such an offset produces an inconclusive outcome.

```text
source instant ---- timestamps -----> metrics -----> check now comparisons
       |
       +-- date-only data -- UTC civil day --> rolling 90/180/365 day counts

absolute local UTC offset < 24h: valid check timestamp
absolute local UTC offset >= 24h: inconclusive evaluation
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

List size counts elements. Duplicate owners count separately.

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
shows how often issues have labels. Policy can use it to tell a small bug count
from a repository that does not label issues. When hosting data is available,
an empty `bug_labels` list turns off bug classification and leaves bug counts
at zero. When hosting data is unavailable, the related metrics remain absent
rather than becoming zero.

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
