# Policy and evaluation

The client evaluates each target crate after it receives all requested facts.
Policy runs locally. Callers can choose thresholds, labels, checks, and
allow-list values without changing the Fact Service.

## Two-phase evaluation

The evaluator loads `high_risk` and `eval` checks from `aprz.toml`. Each Check
has a name, boolean expression text, and an optional description. A Weighted
check also has optional `points`. An omitted point value is one.

Phase 1 evaluates Required checks. If any Required check produces `false`,
evaluation stops without entering Phase 2. The Appraisal records only
Required-check outcomes, and the evaluator never runs Weighted checks. The
Appraisal has no score and is high risk. An inconclusive Required check does
not fail the Appraisal. The evaluator records its `inconclusive` disposition.

Phase 2 evaluates weighted checks:

```text
awarded_points   = sum(points for true weighted checks)
available_points = sum(points for false or true weighted checks)
score            = awarded_points / available_points * 100
```

A zero-weight check appears in check outcomes but does not contribute to
either point total. An inconclusive Weighted check contributes to neither
point total. A `false` Weighted check contributes its points only to
`available_points`.

The calculated score maps to:

| Score | Risk |
| --- | --- |
| below `medium_risk_threshold` | high |
| at or above `medium_risk_threshold` and below `low_risk_threshold` | medium |
| at or above `low_risk_threshold` | low |

When no positive-weight Check produces a boolean result, Phase 2 produces low
risk with the neutral score `100`. Both thresholds accept values in
`0.0..=100.0` and preserve the strict ordering
`medium_risk_threshold < low_risk_threshold`. Defaults use `30.0` and `70.0`,
respectively.

## Inconclusive check outcomes

An inconclusive Check outcome means that a Check could not produce a boolean
result. This can happen when a referenced Metric is missing. The outcome
records the evaluation error. Missing or unavailable Metrics remain clearly
visible in the Report instead of becoming false numeric values.

For Required checks, only `false` makes the check fail. For Weighted checks,
`inconclusive` removes the check from both the numerator and denominator.
The crate's score reflects only checks that produced a boolean result. Reports
keep every check outcome produced during evaluation so users can see which
evidence the appraisal could not use.

## Appraisal state invariants

An Appraisal with a numeric score and point totals gets its low, medium, or
high risk level from the thresholds. It sets `required_check_failure` to
`false`. A failed Required check makes the Appraisal high risk and leaves it
without a numeric score or point totals.

The Appraisal is optional. The client omits it when both `high_risk` and
`eval` are empty and no risk exit option is active. Selecting a risk exit
option runs evaluation even with an empty Policy.

The evaluator keeps each Check result in the order listed in `aprz.toml`. A
failed Required check never includes Weighted-check outcomes because Phase 2
does not run. Passing checks remain name-only where the Report layout permits
it. Failed and inconclusive checks include their description or, when no
description exists, their raw expression text.

## Allow-list and error exits

An allow-list item contains an exact crate name and a SemVer requirement. The
requirement can pin an exact version, a compatibility range, or any supported
SemVer set. Matching occurs after appraisal, so an allowed crate keeps its
metrics, risk, and check outcomes in all reports.

An allow-list match only prevents the command from exiting with an error. When
a requested risk exit option finds a non-allow-listed crate:

- failed required and weighted checks identify the desired condition with the
  label `expected`;
- inconclusive checks show both `expected` and the evaluation error;
- the diagnostic includes at most 20 crates and 10 non-passing check outcomes
  per crate;
- shortened output points the user to the complete console, JSON, or other Report
  output.

The diagnostic distinguishes a failed Policy check from an inability to
retrieve the target. It never presents a Check description as the observed
cause of an error exit.

## Continue when Policy data is missing

Inconclusive Policy checks do not fail an Appraisal. A failure to run the tool,
such as a connectivity error or timeout, is still a fatal error. An
unreachable Fact Service, an expired `--wait-timeout`, or a request where all
targets return `unavailable` for their crate or version catalog URL makes the
command exit with a non-zero status. If only some targets return `unavailable`
from the catalog, the client writes warnings to standard error and reports the
remaining targets. A newly published crate or version can remain absent for up
to one day while the next crates.io daily dump is published and ingested.
