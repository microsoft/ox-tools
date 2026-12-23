# Policy and evaluation

The client evaluates each target crate after it receives all requested facts.
Policy runs locally, so callers can choose thresholds, labels, checks, and
allow-list values without changing the Appraisal Service.

## Terminology

- An **Inconclusive Check Outcome** means a check could not produce a boolean
  result, including when a referenced metric is missing.
- A **Risk Level** is `low`, `medium`, or `high`.
- An **Appraisal State** records whether a crate has a scored appraisal or a
  required-gate failure.

## Two-phase evaluation

The evaluator loads `high_risk` and `eval` checks from `aprz.toml`. Each check
has a name, boolean expression text, an optional description, and, for a
weighted check, optional `points`. An omitted weighted point value is one.

Phase 1 evaluates every required check. Only an explicit `false` result
triggers a required-gate failure. The evaluator then produces an unscored
high-risk appraisal and does not evaluate weighted checks for scoring.
An inconclusive required check does not trigger the gate; the evaluator
records its `inconclusive` disposition.

Phase 2 evaluates weighted checks:

```text
awarded_points   = sum(points for true weighted checks)
available_points = sum(points for false or true weighted checks)
score            = awarded_points / available_points * 100
```

A zero-weight check participates in check outcomes but contributes to neither
point total. An inconclusive weighted check contributes to neither point
total. A `false` weighted check contributes its points only to
`available_points`. When no positive-weight check produces a boolean result,
both point totals are zero and the score uses the neutral value.

The configured score maps to:

| Score | Risk |
| --- | --- |
| below `medium_risk_threshold` | high |
| at or above `medium_risk_threshold` and below `low_risk_threshold` | medium |
| at or above `low_risk_threshold` | low |

Both thresholds accept values in `0.0..=100.0` and preserve the strict
ordering `medium_risk_threshold < low_risk_threshold`. Defaults use `30.0` and
`70.0`, respectively. If no positive-weight check produces a boolean result,
Phase 2 produces low risk with the neutral score `100`. This rule covers a
policy with no positive-weight checks and a policy whose positive-weight
checks all produce inconclusive outcomes.

```mermaid
flowchart TD
    A[Evaluate required checks] --> B{Any required check is false?}
    B -- yes --> C[High risk: Required-Gate Failure]
    B -- no --> D[Evaluate weighted checks]
    D --> E{Any positive-weight check has a boolean result?}
    E -- no --> F[Scored: low risk, score 100]
    E -- yes --> G[Exclude inconclusive checks from both point totals]
    G --> H[Compute awarded / available score]
    H --> I{Apply thresholds}
    I --> J[Scored: low, medium, or high risk]
```

## Inconclusive check outcomes

An inconclusive check outcome records the evaluation error. Missing or
unavailable metrics therefore remain visible as policy uncertainty rather
than becoming false numeric values.

For required checks, only `false` triggers the gate. For weighted checks,
`inconclusive` removes the check from both the numerator and denominator.
The crate's score reflects only checks that produced a boolean result. Reports
preserve every check outcome so users can see which evidence the appraisal
could not use.

## Appraisal state invariants

An appraisal occupies exactly one state:

| State | Risk | Score and points |
| --- | --- | --- |
| Scored | threshold-derived low, medium, or high | numeric |
| Required-Gate Failure | high | unavailable; at least one required check evaluated to `false` |

The state determines the risk, point totals, and score availability as one
unit. A required-gate failure never includes a numeric score, and a scored
appraisal never includes a required-gate failure flag.

The appraisal is optional. The client omits it when both `high_risk` and
`eval` are empty and no risk-rejection flag is active. Selecting a
risk-rejection flag runs evaluation even with an empty policy.

The evaluator retains every check outcome in configured order. Passing checks
remain name-only where report layout permits. Failed and inconclusive checks
include their description or, when no description exists, their raw expression
text.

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

The `policy_only_fail_open` contract applies to policy checks, not fact
retrieval. An unreachable Appraisal Service, an expired `--wait-timeout`, or a
request where all targets return `not_found` exits with a non-zero status. If
only some targets return `not_found`, the client writes warnings to standard
error and reports the remaining targets.
