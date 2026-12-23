# Reporting

Every report format consumes the same sorted crate, metric, and appraisal
structures. A report therefore reflects the same facts and policy decision
regardless of output format.

## Terminology

- **Display Column Width** is the terminal width measured in rendered columns,
  including wide and combining characters.
- **Formula Neutralization** changes formula-like spreadsheet text so spreadsheet
  applications treat it as a string.
- A **Structured Appraisal Object** is the machine-readable state, score, and
  check-outcome representation in JSON.

## Shared report model

For each crate, the report model contains:

- package name and exact version;
- typed metrics that are present;
- an optional appraisal with one valid state;
- ordered check outcomes.

The report omits the appraisal when both `high_risk` and `eval` are empty and no
risk-rejection flag is active. A risk-rejection flag still runs evaluation.
When that evaluation runs with no positive-weight `eval` checks, Phase 2 yields
low risk with the neutral score `100`.

File report flags can be combined. The console remains implicit only when no
file report is generated and no risk rejection flag is selected. An explicit
`--console` choice selects appraisal, reasons, and metric sections individually
or together.

```text
crate facts
    -> typed metrics
    -> optional appraisal
    -> shared ReportableCrate
          +-> console
          +-> JSON
          +-> HTML
          +-> CSV
          +-> Excel
```

Crates sort by name and version so repeated runs produce stable row order.

## Console report

Console text wraps to the detected terminal display width, with an
80-column fallback when terminal width is unavailable. Wrapping uses display
columns rather than UTF-8 byte count or Unicode character count. Combining
characters consume no additional column, and wide characters consume two.

The first line includes the metric-name prefix in its width budget.
Continuation lines reserve the same prefix width as indentation. Words that fit
stay together, including at an exact boundary. An oversized word stays intact
rather than being split or discarded.

```text
activity.closed_issue_age_last_365_days_p90: 145
^ metric prefix consumes first-line width ^
                                              < terminal edge

If the value wraps:
activity.issues...: The text on this line fits
                    continuation lines reserve
                    the same prefix width
```

Colored progress labels use the explicit command color policy; plain output
contains no ANSI styling.

## JSON report

The top-level object contains a `crates` array. Each crate contains `name`,
`version`, metrics, and an `appraisal` when policy ran. Metric values preserve
unsigned integers, floating-point values, booleans, strings, and lists.
Timestamps render as strings.

The appraisal contract is:

```json
{
  "result": "HIGH RISK (...)",
  "risk": "low | medium | high",
  "required_check_failure": false,
  "score": 75.0,
  "awarded_points": 3,
  "available_points": 4,
  "reasons": ["display string"],
  "outcomes": [
    {
      "name": "check name",
      "description": "expected policy condition",
      "disposition": "passed | failed | inconclusive",
      "evaluation_error": null
    }
  ]
}
```

State invariants are visible in the JSON:

- a scored appraisal sets `required_check_failure` to `false` and uses numeric
  score and point fields;
- required-gate failure sets `required_check_failure` to `true`;
- required-gate failure uses `null` for score and point fields;
- `evaluation_error` is non-null only when `disposition` is `inconclusive`.

`result` and `reasons` provide compact display text. Machine consumers should
use `risk`, the required-gate state, score fields, and check outcomes for
decisions.

An inconclusive required check appears in `outcomes` but does not set
`required_check_failure`. An inconclusive weighted check appears in `outcomes`
and contributes to neither `awarded_points` nor `available_points`. If no
positive-weight check produces a boolean result, the scored appraisal has low
risk and the neutral score `100`.

## HTML report

HTML is a self-contained local report. It renders the shared metrics and
appraisal state without fetching assets from the Appraisal Service. The report
header uses the caller's local time.

## CSV and Excel reports

CSV and Excel preserve numeric metrics as numeric values. Text values remain
text, including list rendering and policy descriptions.

CSV treats crate headers, metric names, and textual metric values as untrusted
spreadsheet input. If the first non-whitespace character is `=`, `+`, `-`, or
`@`, the writer prefixes an apostrophe before ordinary RFC-style escaping.
This neutralization occurs before comma, quote, carriage-return, and newline
escaping. Numeric metrics do not pass through text neutralization, which keeps
their cell type numeric.

Excel writes textual metrics as string cells and integer or floating-point
metrics as numeric cells. Missing metrics produce empty cells rather than
fabricated defaults.
