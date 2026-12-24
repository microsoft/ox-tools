# Policy and evaluation

The client evaluates each target crate after it receives all requested facts.
Policy runs locally, so callers can choose thresholds, labels, checks, and
allow-list values without changing the Fact Service.

## Two-phase evaluation

The evaluator loads `high_risk` and `eval` checks from `aprz.toml`. Each check
has a name, boolean expression text, an optional description, and, for a
weighted check, optional `points`. An omitted weighted point value is one.

Phase 1 evaluates required checks. When any required check produces `false`,
evaluation stops immediately without entering Phase 2. The appraisal records
only required-check outcomes, and the evaluator never runs weighted checks. The
appraisal is unscored and high risk. An inconclusive required check does not
trigger the gate; the evaluator records its `inconclusive` disposition.

Phase 2 evaluates weighted checks:

```text
awarded_points   = sum(points for true weighted checks)
available_points = sum(points for false or true weighted checks)
score            = awarded_points / available_points * 100
```

A zero-weight check participates in check outcomes but contributes to neither
point total. An inconclusive weighted check contributes to neither point
total. A `false` weighted check contributes its points only to
`available_points`.

The calculated score maps to:

| Score | Risk |
| --- | --- |
| below `medium_risk_threshold` | high |
| at or above `medium_risk_threshold` and below `low_risk_threshold` | medium |
| at or above `low_risk_threshold` | low |

When no positive-weight check produces a boolean result, Phase 2 produces low
risk with the neutral score `100`. Both thresholds accept values in
`0.0..=100.0` and preserve the strict ordering
`medium_risk_threshold < low_risk_threshold`. Defaults use `30.0` and `70.0`,
respectively.

## Inconclusive check outcomes

An inconclusive check outcome means a check could not produce a boolean
result, including when a referenced metric is missing. It records the
evaluation error. Missing or unavailable metrics therefore remain visible as
policy uncertainty rather than becoming false numeric values.

For required checks, only `false` triggers the gate. For weighted checks,
`inconclusive` removes the check from both the numerator and denominator.
The crate's score reflects only checks that produced a boolean result. Reports
preserve every check outcome produced during evaluation so users can see which
evidence the appraisal could not use.

## Appraisal state invariants

An appraisal with numeric score and point totals has a threshold-derived risk
of low, medium, or high and sets `required_check_failure` to `false`. A
required-gate failure has high risk and no numeric score or point totals.

The appraisal is optional. The client omits it when both `high_risk` and
`eval` are empty and no risk-rejection flag is active. Selecting a
risk-rejection flag runs evaluation even with an empty policy.

The evaluator retains check outcomes in configured order. A required-gate
failure never includes weighted-check outcomes because Phase 2 does not run.
Passing checks remain name-only where report layout permits. Failed and
inconclusive checks include their description or, when no description exists,
their raw expression text.

## Allow-list and rejection behavior

An allow-list item contains an exact crate name and a SemVer requirement. The
requirement can pin an exact version, a compatibility range, or any supported
SemVer set. Matching occurs after appraisal, so an allowed crate keeps its
metrics, risk, and check outcomes in all reports.

Only process rejection is suppressed. The following rejection behavior applies
when a requested risk exit option finds a non-allow-listed crate:

- failed required and weighted checks identify the desired condition with the
  label `expected`;
- inconclusive checks show both `expected` and the evaluation error;
- the diagnostic includes at most 20 crates and 10 non-passing check outcomes
  per crate;
- truncation points the user to complete console, JSON, or other report
  output.

The diagnostic distinguishes an evaluated policy failure from an inability to
retrieve the target. It never presents a check description as the observed
cause of a rejection.

## Policy-only fail-open behavior

Inconclusive policy checks do not fail an appraisal, whereas a failure to run
the tool (such as a connectivity error or timeout) is still a fatal error. An
unreachable Fact Service, an expired `--wait-timeout`, or a request where all
targets return `not_found` exits with a non-zero status. If only some targets
return `not_found`, the client writes warnings to standard error and reports
the remaining targets.
