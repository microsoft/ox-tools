# Reporting

Every Report format uses the same sorted crate, Metric, and Appraisal
structures. A Report therefore shows the same facts and Policy decision
regardless of output format.

## Shared report model

For each crate, the report model contains:

- package name and exact version;
- typed metrics that are present;
- an optional Appraisal in one valid state;
- ordered check outcomes.

The Report omits the Appraisal when both `high_risk` and `eval` are empty and
no risk exit option is active. A risk exit option still runs evaluation.
See [Policy and evaluation](policy-and-evaluation.md) for scoring and check
outcome rules.

File Report flags can be combined. The console appears automatically only when
no file Report is generated and no risk exit option is selected. An explicit
`--console` choice selects appraisal, reasons, and metric sections separately
or together.

Crates sort by name and version so repeated runs produce stable row order.

## Console report

When appraisal output is enabled and packages are present, the console report
ends with a trailing `Analyzed N packages:` summary grouped into High, Medium,
and Low risk. The singular form is `Analyzed 1 package:`. Empty risk groups
display `none`; packages that policy did not appraise appear in a fourth
group. Repeated package names include their versions so each selected version
remains distinct.
The summary wraps long package lists to the terminal width and uses risk colors
only when the command enables colored output.

Console text wraps to the terminal's detected display width. It uses 80
columns when terminal width is unavailable. Wrapping uses display columns
rather than UTF-8 byte count or Unicode character count. Combining characters
consume no additional column, and wide characters consume two.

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
  "result": "LOW RISK (75.0)",
  "risk": "low",
  "required_check_failure": false,
  "score": 75.0,
  "awarded_points": 3,
  "available_points": 4,
  "reasons": ["Published crate has no advisories"],
  "outcomes": [
    {
      "name": "no advisories",
      "description": "The crate version has no advisories",
      "disposition": "passed",
      "evaluation_error": null
    }
  ]
}
```

The JSON exposes the Appraisal state:

- a scored Appraisal sets `required_check_failure` to `false` and uses numeric
  score and point fields;
- a failed Required check sets `required_check_failure` to `true`;
- a failed Required check uses `null` for score and point fields;
- `evaluation_error` is non-null only when `disposition` is `inconclusive`.

`result` and `reasons` provide compact display text. Machine consumers should
use `risk`, `required_check_failure`, score fields, and check outcomes for
decisions.

A failed Required check records only Required-check outcomes. An inconclusive
Required check appears in `outcomes` but does not set
`required_check_failure`. An inconclusive Weighted check appears in `outcomes`
and contributes to neither `awarded_points` nor `available_points`.

## HTML report

HTML is a self-contained local report. It renders the shared metrics and
appraisal state without fetching assets from the Fact Service. The report
header uses the caller's local time.

## CSV and Excel reports

CSV and Excel preserve numeric Metric values without modification. Text values
remain text, including list rendering and policy descriptions.

CSV treats crate headers, Metric names, and text Metric values as untrusted
spreadsheet input. This prevents spreadsheet apps from running cell values as
formulas. If the first non-whitespace character is `=`, `+`, `-`, or `@`, the
writer adds an apostrophe before ordinary RFC-style escaping. The writer adds
that apostrophe before escaping commas, quotes, carriage returns, and newlines.
CSV has no native numeric cell type. Numeric Metric values remain unquoted and
unchanged where applicable instead of receiving text protection.

Excel writes textual metrics as string cells and integer or floating-point
metrics as numeric cells. Missing metrics produce empty cells rather than
fabricated defaults.
