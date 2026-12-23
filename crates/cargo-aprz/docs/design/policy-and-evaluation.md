# Policy and evaluation

The client evaluates each target crate after it receives all required facts.
Policy runs locally, so callers can choose thresholds, labels, expressions, and
allow-list entries without changing the shared backend resources.

## Terminology

- A **Required Check** is a `high_risk` expression that must evaluate to true.
- A **Weighted Check** is an `eval` expression that contributes configured
  points.
- An **Inconclusive Outcome** means CEL could not produce a boolean result,
  including when a required metric is missing.
- A **Risk Level** is `low`, `medium`, or `high`.
- An **Appraisal State** records whether a crate has a weighted score, failed a
  required check, or failed every positive-weight check inconclusively.

## Two-phase evaluation

The evaluator loads `high_risk` and `eval` entries from `aprz.toml`. Each entry
has a name, a CEL boolean expression, an optional description, and, for weighted
checks, optional `points`. An omitted weighted point value is one.

Phase one evaluates every required check. A false or inconclusive result
stops normal scoring and produces an unscored high-risk appraisal. CEL output
from weighted checks is not used when the required phase fails.

Phase two evaluates weighted checks:

```text
awarded_points   = sum(points for true weighted checks)
available_points = sum(points for every weighted check)
score            = awarded_points / available_points * 100
```

A zero-weight check participates in outcome reporting but contributes to
neither denominator nor numerator. A positive-weight inconclusive check stays
in `available_points` and awards no points. A false check also awards no points.

The configured score maps to:

| Score | Risk |
| --- | --- |
| below `medium_risk_threshold` | high |
| at or above `medium_risk_threshold` and below `low_risk_threshold` | medium |
| at or above `low_risk_threshold` | low |

Both thresholds accept values in `0.0..=100.0` and must preserve the strict
ordering `medium_risk_threshold < low_risk_threshold`. Defaults use `30.0` and
`70.0`, respectively. When evaluation runs with no positive-weight `eval`
checks, Phase 2 produces low risk with the neutral score `100`. When every
configured positive-weight check is inconclusive, evaluation fails closed as
high risk without a score.

```mermaid
flowchart TD
    A[Required checks] --> B{Any false or inconclusive?}
    B -- yes --> C[High risk: required-gate failure]
    B -- no --> D[Weighted checks]
    D --> E{Positive weight exists?}
    E -- no --> F[Low risk: score 100]
    E -- yes --> G{Every positive-weight check inconclusive?}
    G -- yes --> H[High risk: total weighted-evaluation failure]
    G -- no --> I[Compute awarded / available score]
    I --> J{Apply thresholds}
    J --> K[Low, medium, or high risk]
```

## Inconclusive outcomes and fail-closed rules

An inconclusive outcome records the expression's evaluation error. Missing or
unavailable metrics therefore produce visible policy uncertainty instead of a
false numeric value.

For weighted checks, fail-closed scoring prevents partial provider loss from
raising a score by shrinking the denominator. For required checks, a false or
inconclusive result has the same risk consequence: the crate is high risk.
Reports preserve the individual dispositions so users can distinguish the
causes.

## Appraisal state invariants

An appraisal occupies exactly one state:

| State | Risk | Score and points |
| --- | --- | --- |
| Scored | threshold-derived low, medium, or high | numeric |
| Required-Gate Failure | high | unavailable |
| Total Weighted-Evaluation Failure | high | unavailable |

The state determines the risk, point totals, and score availability as one
unit. This prevents invalid combinations such as a required-gate failure with
a numeric score or a scored appraisal with a failure flag.

Appraisal is optional. The client omits it when both `high_risk` and `eval` are
empty and no risk-rejection flag is active. Selecting a risk-rejection flag
runs evaluation even with an empty policy.

The evaluator retains every expression outcome in configured order. Passing
checks remain name-only where report layout permits; false and inconclusive
checks include their description or expression text.

## Allow-list and rejection behavior

An allow-list entry contains an exact crate name and a SemVer requirement. The
requirement can pin an exact version, a compatibility range, or any supported
SemVer set. Matching occurs after appraisal, so an allowed crate keeps its
metrics, risk, and outcomes in all reports.

Only process rejection is suppressed. The following rejection behavior applies
when the requested risk exit option finds one or more non-allow-listed crates:

- failed required and weighted checks identify the desired condition with the
  label `expected`;
- inconclusive checks show both `expected` and the evaluation error;
- the diagnostic includes at most 20 crates and 10 non-passing outcomes per
  crate;
- truncation points the user to complete console, JSON, or other report output.

The error distinguishes a completed policy failure from an inability to
evaluate policy. It never presents an expression description as the observed
cause of a rejection.
