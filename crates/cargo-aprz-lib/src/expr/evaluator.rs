// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Evaluator for determining crate acceptance status using expressions
//!
//! This module provides functionality to evaluate crates against configured
//! expressions and determine if they should be ACCEPTED, DENIED, or NOT EVALUATED.

use std::sync::{Arc, LazyLock};

use cel::objects::Map;
use cel::{Context, Program, Value};
use chrono::{DateTime, FixedOffset, Utc};
use jiff::{Timestamp, ZonedDateTime};
use ohno::app_err;

use super::{Appraisal, Expression, ExpressionDisposition, ExpressionOutcome, Risk};
use crate::metrics::{METRIC_DEFINITIONS, Metric, MetricValue};

#[derive(Clone, Copy)]
enum PositiveWeightProgress {
    NoneConfigured,
    AllInconclusive,
    SomeConclusive,
}

/// Evaluate expressions against metrics and determine risk level
///
/// # Evaluation order:
///
/// 1. First, evaluate ALL `high_risk` expressions, collecting outcomes
/// 2. If ANY high-risk expression is false or fails to evaluate, return HIGH RISK with all outcomes
/// 3. If no high-risk expressions or all are true, continue to eval expressions
/// 4. Evaluate ALL `eval` expressions, summing granted vs possible points
/// 5. Count inconclusive positive-weight checks as available but unawarded points
/// 6. If every positive-weight expression fails to evaluate, return HIGH RISK without a score
/// 7. Compute score `=` granted / configured points * 100, compare against thresholds
/// 8. If no expressions defined, returns LOW RISK with score 100
///
/// Expression evaluation failures are captured as [`ExpressionDisposition::Failed`]
/// rather than causing the function to fail.
///
/// Expressions without explicit points default to 1 point each.
///
/// # Errors
///
/// Returns an error when the `now` time-zone offset cannot be represented by CEL.
pub fn evaluate(
    high_risk: &[Expression],
    eval: &[Expression],
    metrics: impl IntoIterator<Item: core::borrow::Borrow<Metric>>,
    now: &ZonedDateTime,
    medium_risk_threshold: f64,
    low_risk_threshold: f64,
) -> crate::Result<Appraisal> {
    let context = build_cel_context(metrics, now)?;

    // Evaluate all high-risk expressions, capturing outcomes for each
    let mut high_risk_triggered = false;
    let mut high_risk_outcomes = Vec::with_capacity(high_risk.len());

    for expr in high_risk {
        let disposition = match evaluate_expression(expr.program(), expr.name(), &context) {
            Ok(true) => ExpressionDisposition::True,
            Ok(false) => {
                high_risk_triggered = true;
                ExpressionDisposition::False
            }
            Err(e) => {
                high_risk_triggered = true;
                ExpressionDisposition::Failed(e)
            }
        };
        high_risk_outcomes.push(ExpressionOutcome::new(
            expr.name_arc(),
            expr.description_or_expression_arc(),
            disposition,
        ));
    }

    if high_risk_triggered {
        return Ok(Appraisal::required_check_failure(high_risk_outcomes));
    }

    if eval.is_empty() {
        return Ok(Appraisal::new(Risk::Low, high_risk_outcomes, 0, 0, 100.0));
    }

    let mut available_points: u32 = 0;
    let mut awarded_points: u32 = 0;
    let mut positive_weight_progress = PositiveWeightProgress::NoneConfigured;
    let mut outcomes = high_risk_outcomes;
    // #[gamma::skip(stmt.delete_call, tag = "trivial", reason = "reserve changes allocation behavior only and cannot affect the returned appraisal")]
    outcomes.reserve(eval.len());

    for expr in eval {
        let points = expr.points().unwrap_or(1);
        available_points += points;
        if points > 0 && matches!(positive_weight_progress, PositiveWeightProgress::NoneConfigured) {
            positive_weight_progress = PositiveWeightProgress::AllInconclusive;
        }

        let disposition = match evaluate_expression(expr.program(), expr.name(), &context) {
            Ok(true) => {
                awarded_points += points;
                if points > 0 {
                    positive_weight_progress = PositiveWeightProgress::SomeConclusive;
                }
                ExpressionDisposition::True
            }
            Ok(false) => {
                if points > 0 {
                    positive_weight_progress = PositiveWeightProgress::SomeConclusive;
                }
                ExpressionDisposition::False
            }
            Err(e) => ExpressionDisposition::Failed(e),
        };
        outcomes.push(ExpressionOutcome::new(
            expr.name_arc(),
            expr.description_or_expression_arc(),
            disposition,
        ));
    }

    if matches!(positive_weight_progress, PositiveWeightProgress::AllInconclusive) {
        return Ok(Appraisal::weighted_evaluation_failure(outcomes));
    }

    // Empty or zero-weight policies have nothing weighted to fail.
    let score = if available_points > 0 {
        f64::from(awarded_points) / f64::from(available_points) * 100.0
    } else {
        100.0
    };

    let risk = if score >= low_risk_threshold {
        Risk::Low
    } else if score >= medium_risk_threshold {
        Risk::Medium
    } else {
        Risk::High
    };

    Ok(Appraisal::new(risk, outcomes, available_points, awarded_points, score))
}

/// Evaluates a pre-parsed boolean expression against a context
fn evaluate_expression(program: &Program, name: &str, context: &Context) -> Result<bool, String> {
    match program.execute(context).map_err(|e| e.to_string())? {
        Value::Bool(b) => Ok(b),
        other => Err(format!("expression '{name}' did not return a boolean, got '{other:?}' instead")),
    }
}

/// Interned CEL map keys for every dotted metric name.
///
/// The keys a metric contributes to the CEL context are derived purely from its name, which is
/// `&'static str`, so they are identical for every crate. Building them once and handing out
/// `Arc` clones avoids allocating a fresh `String` per metric per crate, which would otherwise
/// scale with the size of the dependency graph.
#[expect(clippy::rc_buffer, reason = "cel's map keys are Arc<String>")]
static METRIC_KEYS: LazyLock<crate::HashMap<&'static str, Arc<String>>> = LazyLock::new(|| {
    let mut keys = crate::hash_map_with_capacity(METRIC_DEFINITIONS.len());
    for def in METRIC_DEFINITIONS {
        let (_, suffix) = def
            .name
            .split_once('.')
            .expect("built-in metric definitions use category.name keys");
        let _ = keys.insert(def.name, Arc::new(suffix.to_string()));
    }
    keys
});

/// Returns the interned CEL key for a metric's suffix, falling back to a fresh allocation for
/// names that are not part of the built-in metric set (as used by some tests).
#[expect(clippy::rc_buffer, reason = "cel's map keys are Arc<String>")]
fn metric_key(name: &str, suffix: &str) -> Arc<String> {
    METRIC_KEYS.get(name).map_or_else(|| Arc::new(suffix.to_string()), Arc::clone)
}

fn build_cel_context(
    metrics: impl IntoIterator<Item: core::borrow::Borrow<Metric>>,
    now: &ZonedDateTime,
) -> crate::Result<Context<'static, 'static>> {
    use core::borrow::Borrow;

    let offset_seconds = now.offset().seconds();
    let offset = FixedOffset::east_opt(offset_seconds).ok_or_else(|| {
        app_err!(
            "CEL cannot represent the current time-zone offset of {offset_seconds} seconds; use a time zone with an offset between -23:59:59 and +23:59:59"
        )
    })?;
    let mut context = Context::default();

    // Build nested map structure for dotted metric names
    // #[gamma::skip(literal.int_decrement, literal.int_increment, literal.int_to_one, literal.int_to_zero, tag = "equivalent", reason = "initial map capacity only affects allocation; inserted CEL variables and their values are unchanged")]
    let mut root_map: crate::HashMap<&str, std::collections::HashMap<Arc<String>, Value>> = crate::hash_map_with_capacity(16);
    let mut flat_vars: Vec<(&str, Value)> = Vec::new();

    for metric in metrics {
        let metric: &Metric = metric.borrow();
        let cel_value = metric.value.as_ref().map_or(Value::Null, convert_metric_value);
        let name = metric.name();

        // Split on first dot only
        if let Some((prefix, suffix)) = name.split_once('.') {
            let _ = root_map.entry(prefix).or_default().insert(metric_key(name, suffix), cel_value);
        } else {
            // No dot, add as flat variable
            flat_vars.push((name, cel_value));
        }
    }

    // Add nested structures to context
    for (prefix, fields) in root_map {
        let cel_map = Map::from(fields);
        context.add_variable_from_value(prefix, Value::Map(cel_map));
    }

    // Add flat variables
    for (name, value) in flat_vars {
        context.add_variable_from_value(name, value);
    }

    // Add now variable
    context.add_variable_from_value("now", Value::Timestamp(to_cel_timestamp(now.timestamp(), offset)));

    Ok(context)
}

/// Convert a `MetricValue` to a CEL Value
fn convert_metric_value(value: &MetricValue) -> Value {
    match value {
        MetricValue::UInt(u) => Value::UInt(*u),
        MetricValue::Float(f) => Value::Float(*f),
        MetricValue::Boolean(b) => Value::Bool(*b),
        MetricValue::String(s) => Value::String(Arc::new(s.to_string())),
        MetricValue::DateTime(dt) => Value::Timestamp(to_cel_timestamp(
            *dt,
            FixedOffset::east_opt(0).expect("UTC's zero offset is always representable in Chrono"),
        )),
        MetricValue::List(values) => {
            // Recursively convert each MetricValue to CEL Value
            let cel_values: Vec<Value> = values.iter().map(convert_metric_value).collect();
            Value::List(Arc::new(cel_values))
        }
    }
}

fn to_cel_timestamp(timestamp: Timestamp, offset: FixedOffset) -> DateTime<FixedOffset> {
    let seconds = timestamp.as_second();
    let nanoseconds = timestamp.subsec_nanosecond();
    let (seconds, nanoseconds) = if nanoseconds < 0 {
        (seconds - 1, nanoseconds + 1_000_000_000)
    } else {
        (seconds, nanoseconds)
    };
    let utc = DateTime::<Utc>::from_timestamp(seconds, nanoseconds.cast_unsigned())
        .expect("Jiff timestamps are within Chrono's supported calendar range");
    utc.with_timezone(&offset)
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::iter::empty;

    use super::*;

    const MEDIUM_THRESHOLD: f64 = 30.0;
    const LOW_THRESHOLD: f64 = 70.0;

    fn evaluate(
        high_risk: &[Expression],
        eval: &[Expression],
        metrics: impl IntoIterator<Item: core::borrow::Borrow<Metric>>,
        now: &ZonedDateTime,
        medium: f64,
        low: f64,
    ) -> Appraisal {
        super::evaluate(high_risk, eval, metrics, now, medium, low).expect("the test offset is representable by CEL")
    }

    fn test_timestamp() -> ZonedDateTime {
        jiff::tz::TimeZone::system()
            .to_zoned_datetime(jiff::civil::date(2024, 1, 15).at(10, 30, 0, 0))
            .expect("the test date is valid in the system time zone")
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_not_evaluated_when_no_expressions() {
        let high_risk_expressions = vec![];
        let eval_expressions = vec![];
        let metrics = vec![];

        let outcome = evaluate(
            &high_risk_expressions,
            &eval_expressions,
            &metrics,
            &test_timestamp(),
            MEDIUM_THRESHOLD,
            LOW_THRESHOLD,
        );
        assert_eq!(outcome.risk, Risk::Low);
        assert!(outcome.expression_outcomes.is_empty());
    }

    #[test]
    fn metric_datetime_preserves_fractional_pre_epoch_time_at_the_cel_boundary() {
        let timestamp = "1969-12-31T23:59:59.5Z"
            .parse::<Timestamp>()
            .expect("the fixed pre-epoch timestamp is valid");

        let Value::Timestamp(converted) = convert_metric_value(&MetricValue::DateTime(timestamp)) else {
            panic!("datetime metrics must become CEL timestamps");
        };

        assert_eq!(converted.timestamp(), -1);
        assert_eq!(converted.timestamp_subsec_nanos(), 500_000_000);
        assert_eq!(converted.offset().local_minus_utc(), 0);
    }

    #[test]
    fn cel_timestamp_preserves_the_requested_offset() {
        let timestamp = "2024-01-15T10:30:45.123Z"
            .parse::<Timestamp>()
            .expect("the fixed timestamp is valid");

        let converted = to_cel_timestamp(timestamp, FixedOffset::east_opt(19_800).unwrap());

        assert_eq!(converted.timestamp(), timestamp.as_second());
        assert_eq!(converted.offset().local_minus_utc(), 19_800);
    }

    #[test]
    fn cel_offset_boundaries_are_checked_even_for_empty_policies() {
        for seconds in [-93_599, -86_400, 86_400, 93_599] {
            let offset = jiff::tz::Offset::from_seconds(seconds).unwrap();
            let now = Timestamp::UNIX_EPOCH.to_zoned_datetime(jiff::tz::TimeZone::fixed(offset));
            let error = super::evaluate(&[], &[], empty::<Metric>(), &now, MEDIUM_THRESHOLD, LOW_THRESHOLD).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "CEL cannot represent the current time-zone offset of {seconds} seconds; use a time zone with an offset between -23:59:59 and +23:59:59"
                )
            );
        }
        for seconds in [-86_399, 86_399] {
            let offset = jiff::tz::Offset::from_seconds(seconds).unwrap();
            let now = Timestamp::UNIX_EPOCH.to_zoned_datetime(jiff::tz::TimeZone::fixed(offset));
            let appraisal = super::evaluate(&[], &[], empty::<Metric>(), &now, MEDIUM_THRESHOLD, LOW_THRESHOLD).unwrap();
            assert_eq!(appraisal.risk, Risk::Low);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "CEL execution is prohibitively slow under Miri")]
    fn an_empty_scored_policy_keeps_low_risk_independent_of_thresholds() {
        let required = Expression::new("required", None, "true", None).unwrap();
        for (medium, low) in [(30.0, 70.0), (101.0, 102.0), (f64::NAN, f64::NAN)] {
            for high_risk in [Vec::new(), vec![required.clone()]] {
                let appraisal = evaluate(&high_risk, &[], empty::<Metric>(), &test_timestamp(), medium, low);
                assert_eq!(appraisal.risk(), Risk::Low);
                assert_eq!(appraisal.point_totals(), Some((0, 0)));
                assert_eq!(appraisal.weighted_score(), Some(100.0));
                assert_eq!(appraisal.expression_outcomes.len(), high_risk.len());
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn implicit_one_point_checks_preserve_weight_and_failure_semantics() {
        let passed = Expression::new("passed", None, "true", None).unwrap();
        let outcome = evaluate(
            &[],
            &[passed],
            empty::<Metric>(),
            &test_timestamp(),
            MEDIUM_THRESHOLD,
            LOW_THRESHOLD,
        );
        assert_eq!(outcome.point_totals(), Some((1, 1)));
        assert_eq!(outcome.weighted_score(), Some(100.0));

        let failed = Expression::new("failed", None, "missing_metric > 0", None).unwrap();
        let outcome = evaluate(
            &[],
            &[failed],
            empty::<Metric>(),
            &test_timestamp(),
            MEDIUM_THRESHOLD,
            LOW_THRESHOLD,
        );
        assert!(outcome.is_weighted_evaluation_failure());
        assert_eq!(outcome.point_totals(), None);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_evaluation_outcome_creation() {
        let outcomes = vec![
            ExpressionOutcome::new("r1".into(), "reason 1".into(), ExpressionDisposition::True),
            ExpressionOutcome::new("r2".into(), "reason 2".into(), ExpressionDisposition::False),
        ];
        let outcome = Appraisal::new(Risk::Low, outcomes, 2, 1, 50.0);
        assert_eq!(outcome.risk, Risk::Low);
        assert_eq!(outcome.expression_outcomes.len(), 2);

        let denied = Appraisal::new(
            Risk::High,
            vec![ExpressionOutcome::new("r".into(), "reason".into(), ExpressionDisposition::False)],
            1,
            0,
            0.0,
        );
        assert_eq!(denied.risk, Risk::High);
        assert_eq!(denied.expression_outcomes.len(), 1);
    }

    // Tests from expr_evaluator
    use crate::metrics::{MetricCategory, MetricDef};

    static STARS_DEF: MetricDef = MetricDef {
        name: "stars",
        description: "Stars",
        category: MetricCategory::Community,
        extractor: |_| None,
        default_value: || None,
    };

    static COVERAGE_DEF: MetricDef = MetricDef {
        name: "coverage",
        description: "Coverage",
        category: MetricCategory::Trustworthiness,
        extractor: |_| None,
        default_value: || None,
    };

    static MISSING_VALUE_DEF: MetricDef = MetricDef {
        name: "missing_value",
        description: "Missing",
        category: MetricCategory::Metadata,
        extractor: |_| None,
        default_value: || None,
    };

    static CREATED_AT_DEF: MetricDef = MetricDef {
        name: "created_at",
        description: "Creation date",
        category: MetricCategory::Metadata,
        extractor: |_| None,
        default_value: || None,
    };

    fn eval_expr(expr: &str, metrics: &[Metric]) -> Result<bool, String> {
        let program = Program::compile(expr).map_err(|e| format!("could not compile expression: {e}"))?;
        let context = build_cel_context(metrics, &test_timestamp()).expect("the test offset is representable by CEL");
        evaluate_expression(&program, "test", &context)
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_basic_comparison() {
        let metrics = vec![
            Metric::with_value(&STARS_DEF, MetricValue::UInt(150)),
            Metric::with_value(&COVERAGE_DEF, MetricValue::Float(85.5)),
        ];

        // Test simple comparisons
        assert!(eval_expr("stars > 100", &metrics).unwrap());
        assert!(eval_expr("coverage >= 80.0", &metrics).unwrap());
        assert!(eval_expr("stars > 100 && coverage >= 80.0", &metrics).unwrap());
        assert!(!eval_expr("stars > 200", &metrics).unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_null_handling() {
        let metrics = vec![
            Metric::with_value(&STARS_DEF, MetricValue::UInt(150)),
            Metric::new(&MISSING_VALUE_DEF),
        ];

        // Test null checks with ternary operator
        assert!(eval_expr("stars > 100", &metrics).unwrap());
        assert!(eval_expr("missing_value == null", &metrics).unwrap());
        assert!(eval_expr("missing_value != null ? false : true", &metrics).unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_now_variable_available() {
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        // Test that "now" variable is available and is a valid timestamp
        assert!(eval_expr("now != null", &metrics).unwrap());

        // Test that "now" can be compared with itself
        assert!(eval_expr("now == now", &metrics).unwrap());

        // Test that we can use "now" in expressions with metrics
        assert!(eval_expr("stars > 100 && now != null", &metrics).unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_now_variable_with_datetime_metric() {
        // Create a datetime metric set to a fixed past date
        let past_date = "2023-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let metrics = vec![Metric::with_value(&CREATED_AT_DEF, MetricValue::DateTime(past_date))];

        // Test that "now" is greater than a past date
        assert!(eval_expr("now > created_at", &metrics).unwrap());

        // Test that the past date is less than now
        assert!(eval_expr("created_at < now", &metrics).unwrap());
    }

    // Test dotted metric names (e.g., usage.downloads)
    static USAGE_DOWNLOADS_DEF: MetricDef = MetricDef {
        name: "usage.downloads",
        description: "Download count",
        category: MetricCategory::Community,
        extractor: |_| None,
        default_value: || None,
    };

    static USAGE_RECENT_DEF: MetricDef = MetricDef {
        name: "usage.recent_downloads",
        description: "Recent downloads",
        category: MetricCategory::Community,
        extractor: |_| None,
        default_value: || None,
    };

    static METADATA_NAME_DEF: MetricDef = MetricDef {
        name: "metadata.name",
        description: "Crate name",
        category: MetricCategory::Metadata,
        extractor: |_| None,
        default_value: || None,
    };

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_dotted_metric_names() {
        let metrics = vec![
            Metric::with_value(&USAGE_DOWNLOADS_DEF, MetricValue::UInt(1000)),
            Metric::with_value(&USAGE_RECENT_DEF, MetricValue::UInt(500)),
        ];

        // Test accessing dotted names
        assert!(eval_expr("usage.downloads > 900", &metrics).unwrap());
        assert!(eval_expr("usage.recent_downloads == 500", &metrics).unwrap());
        assert!(eval_expr("usage.downloads > usage.recent_downloads", &metrics).unwrap());
    }

    #[test]
    fn dotted_metric_names_create_a_map_without_splitting_other_characters() {
        static XRAY_DEF: MetricDef = MetricDef {
            name: "xray.count",
            description: "A metric whose prefix contains x",
            category: MetricCategory::Community,
            extractor: |_| None,
            default_value: || None,
        };
        let metrics = [
            Metric::with_value(&XRAY_DEF, MetricValue::UInt(7)),
            Metric::with_value(&STARS_DEF, MetricValue::UInt(9)),
        ];
        let context = build_cel_context(&metrics, &test_timestamp()).expect("the test offset is representable by CEL");
        assert_eq!(
            Program::compile("xray").unwrap().execute(&context).unwrap(),
            Value::Map(Map::from(std::collections::HashMap::from([(
                Arc::new("count".to_owned()),
                Value::UInt(7),
            )])))
        );
        assert_eq!(Program::compile("stars").unwrap().execute(&context).unwrap(), Value::UInt(9));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_multiple_dotted_prefixes() {
        let metrics = vec![
            Metric::with_value(&USAGE_DOWNLOADS_DEF, MetricValue::UInt(1000)),
            Metric::with_value(&METADATA_NAME_DEF, MetricValue::String("tokio".into())),
        ];

        // Test accessing different prefixes
        assert!(eval_expr("usage.downloads > 500", &metrics).unwrap());
        assert!(eval_expr("metadata.name == 'tokio'", &metrics).unwrap());
        assert!(eval_expr("usage.downloads > 500 && metadata.name == 'tokio'", &metrics).unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_mixed_flat_and_dotted_names() {
        let metrics = vec![
            Metric::with_value(&STARS_DEF, MetricValue::UInt(150)),
            Metric::with_value(&USAGE_DOWNLOADS_DEF, MetricValue::UInt(1000)),
        ];

        // Test mixing flat and dotted names
        assert!(eval_expr("stars > 100", &metrics).unwrap());
        assert!(eval_expr("usage.downloads > 500", &metrics).unwrap());
        assert!(eval_expr("stars > 100 && usage.downloads > 500", &metrics).unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_dotted_name_with_null_value() {
        let metrics = vec![
            Metric::new(&USAGE_DOWNLOADS_DEF), // No value set
            Metric::with_value(&USAGE_RECENT_DEF, MetricValue::UInt(500)),
        ];

        // Test null handling with dotted names
        assert!(eval_expr("usage.downloads == null", &metrics).unwrap());
        assert!(eval_expr("usage.recent_downloads != null", &metrics).unwrap());
    }

    // Additional tests for error paths and edge cases

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_high_risk_expression_evaluation_error() {
        let expr = Expression::new("bad_expr", None, "undefined_var > 100", None).unwrap();
        let metrics = vec![];
        let appraisal = evaluate(&[expr], &[], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert!(matches!(
            appraisal.expression_outcomes[0].disposition,
            ExpressionDisposition::Failed(_)
        ));
        assert_eq!(appraisal.risk(), Risk::High);
        assert!(appraisal.is_required_check_failure());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_eval_expression_evaluation_error() {
        let expr = Expression::new("bad_expr", None, "undefined.field", None).unwrap();
        let metrics = vec![];
        let appraisal = evaluate(&[], &[expr], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert!(matches!(
            appraisal.expression_outcomes[0].disposition,
            ExpressionDisposition::Failed(_)
        ));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_expression_returns_non_boolean() {
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let result = eval_expr("stars", &metrics);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("did not return a boolean"));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_expression_returns_string() {
        let metrics = vec![Metric::with_value(&METADATA_NAME_DEF, MetricValue::String("tokio".into()))];
        let result = eval_expr("metadata.name", &metrics);
        let _ = result.unwrap_err();
    }

    #[test]
    fn test_string_size_counts_unicode_scalar_values() {
        let description_def = METRIC_DEFINITIONS
            .iter()
            .find(|def| def.name == "crate.description")
            .expect("crate.description must be registered as a built-in metric");

        for (description, size) in [("", 0), ("rust", 4), ("\u{00e9}", 1), ("\u{1f980}", 1), ("e\u{0301}", 2)] {
            let metrics = [Metric::with_value(description_def, MetricValue::String(description.into()))];

            for expression in [
                format!("size(crate.description) == {size}"),
                format!("crate.description.size() == {size}"),
            ] {
                let result = eval_expr(&expression, &metrics)
                    .unwrap_or_else(|error| panic!("could not evaluate {expression} for {description:?}: {error}"));
                assert!(result, "{expression} for {description:?}");
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_high_risk_true_no_description() {
        // Expression is true => crate passes this high-risk check => not high risk
        let expr = Expression::new("high_stars", None, "stars > 100", None).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[expr], &[], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::Low);
        assert!(outcome.expression_outcomes[0].name.contains("high_stars"));
        assert!(matches!(outcome.expression_outcomes[0].disposition, ExpressionDisposition::True));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_eval_false_no_description() {
        // Single eval expression that fails => score 0/1 = 0% => High risk
        let expr = Expression::new("high_stars", None, "stars > 200", None).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[], &[expr], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::High);
        assert!(matches!(outcome.expression_outcomes[0].disposition, ExpressionDisposition::False));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_high_risk_false_with_empty_eval() {
        // Expression is false => crate fails this high-risk check => high risk
        let high_risk_expr = Expression::new("d", None, "stars > 200", None).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        let outcome = evaluate(&[high_risk_expr], &[], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::High);
        assert_eq!(outcome.expression_outcomes.len(), 1);
        assert!(matches!(outcome.expression_outcomes[0].disposition, ExpressionDisposition::False));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_metric_value_list_conversion() {
        static LIST_DEF: MetricDef = MetricDef {
            name: "tags",
            description: "Tags",
            category: MetricCategory::Metadata,
            extractor: |_| None,
            default_value: || None,
        };

        let list_value = MetricValue::List(vec![MetricValue::String("rust".into()), MetricValue::String("async".into())]);
        let metrics = vec![Metric::with_value(&LIST_DEF, list_value)];

        assert!(eval_expr("tags.size() == 2", &metrics).unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_nested_list_conversion() {
        static NESTED_LIST_DEF: MetricDef = MetricDef {
            name: "nested",
            description: "Nested",
            category: MetricCategory::Metadata,
            extractor: |_| None,
            default_value: || None,
        };

        let nested = MetricValue::List(vec![
            MetricValue::List(vec![MetricValue::UInt(1), MetricValue::UInt(2)]),
            MetricValue::List(vec![MetricValue::UInt(3)]),
        ]);
        let metrics = vec![Metric::with_value(&NESTED_LIST_DEF, nested)];

        assert!(eval_expr("nested.size() == 2", &metrics).unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_boolean_metric_value() {
        static BOOL_DEF: MetricDef = MetricDef {
            name: "has_tests",
            description: "Has tests",
            category: MetricCategory::Trustworthiness,
            extractor: |_| None,
            default_value: || None,
        };

        let metrics = vec![Metric::with_value(&BOOL_DEF, MetricValue::Boolean(true))];
        assert!(eval_expr("has_tests == true", &metrics).unwrap());
        assert!(eval_expr("has_tests", &metrics).unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_eval_multiple_all_true() {
        let expr1 = Expression::new("e1", Some("desc1"), "stars > 100", None).unwrap();
        let expr2 = Expression::new("e2", Some("desc2"), "coverage > 50.0", None).unwrap();
        let metrics = vec![
            Metric::with_value(&STARS_DEF, MetricValue::UInt(150)),
            Metric::with_value(&COVERAGE_DEF, MetricValue::Float(85.5)),
        ];

        let outcome = evaluate(&[], &[expr1, expr2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::Low);
        assert_eq!(outcome.expression_outcomes.len(), 2);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_eval_first_false() {
        // 1 of 2 expressions pass => score 50% => Medium risk (between 30 and 70)
        let expr1 = Expression::new("e1", None, "stars > 200", None).unwrap();
        let expr2 = Expression::new("e2", None, "coverage > 50.0", None).unwrap();
        let metrics = vec![
            Metric::with_value(&STARS_DEF, MetricValue::UInt(150)),
            Metric::with_value(&COVERAGE_DEF, MetricValue::Float(85.5)),
        ];

        let outcome = evaluate(&[], &[expr1, expr2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::Medium);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_eval_middle_false() {
        // 2 of 3 expressions pass => score ~66.7% => Medium risk (between 30 and 70)
        let expr1 = Expression::new("e1", None, "stars > 100", None).unwrap();
        let expr2 = Expression::new("e2", None, "coverage > 90.0", None).unwrap();
        let expr3 = Expression::new("e3", None, "stars < 200", None).unwrap();
        let metrics = vec![
            Metric::with_value(&STARS_DEF, MetricValue::UInt(150)),
            Metric::with_value(&COVERAGE_DEF, MetricValue::Float(85.5)),
        ];

        let outcome = evaluate(
            &[],
            &[expr1, expr2, expr3],
            &metrics,
            &test_timestamp(),
            MEDIUM_THRESHOLD,
            LOW_THRESHOLD,
        );
        assert_eq!(outcome.risk, Risk::Medium);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_eval_with_explicit_points() {
        // expr1: 10 points, true; expr2: 5 points, false => 10/15 = 66.7% => Medium
        let expr1 = Expression::new("e1", None, "stars > 100", Some(10)).unwrap();
        let expr2 = Expression::new("e2", None, "stars > 200", Some(5)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        let outcome = evaluate(&[], &[expr1, expr2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::Medium);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_eval_weighted_points_high_risk() {
        // expr1: 1 point, true; expr2: 10 points, false => 1/11 = 9.1% => High (below 30)
        let expr1 = Expression::new("e1", None, "stars > 100", Some(1)).unwrap();
        let expr2 = Expression::new("e2", None, "stars > 200", Some(10)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        let outcome = evaluate(&[], &[expr1, expr2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::High);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_eval_all_false_is_high_risk() {
        // 0 of 2 pass => score 0% => High risk
        let expr1 = Expression::new("e1", None, "stars > 200", None).unwrap();
        let expr2 = Expression::new("e2", None, "coverage > 90.0", None).unwrap();
        let metrics = vec![
            Metric::with_value(&STARS_DEF, MetricValue::UInt(150)),
            Metric::with_value(&COVERAGE_DEF, MetricValue::Float(85.5)),
        ];

        let outcome = evaluate(&[], &[expr1, expr2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::High);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_eval_reasons_include_all_expressions() {
        // All expressions evaluated, reasons include both passed and failed
        let expr1 = Expression::new("e1", Some("good"), "stars > 100", None).unwrap();
        let expr2 = Expression::new("e2", Some("bad"), "stars > 200", None).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        let outcome = evaluate(&[], &[expr1, expr2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.expression_outcomes.len(), 2);
        assert_eq!(&*outcome.expression_outcomes[0].name, "e1");
        assert_eq!(&*outcome.expression_outcomes[0].description, "good");
        assert!(matches!(outcome.expression_outcomes[0].disposition, ExpressionDisposition::True));
        assert_eq!(&*outcome.expression_outcomes[1].name, "e2");
        assert_eq!(&*outcome.expression_outcomes[1].description, "bad");
        assert!(matches!(outcome.expression_outcomes[1].disposition, ExpressionDisposition::False));
    }

    // --- Points calculation tests ---

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_no_expressions_returns_zero_points_and_perfect_score() {
        let outcome = evaluate(&[], &[], Vec::<Metric>::new(), &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.available_points, 0);
        assert_eq!(outcome.awarded_points, 0);
        assert!((outcome.score - 100.0).abs() < 0.001);
        assert_eq!(outcome.risk, Risk::Low);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_high_risk_triggered_returns_zero_points() {
        // Expression is false => high risk triggered
        let expr = Expression::new("hr", None, "stars > 200", None).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[expr], &[], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::High);
        assert_eq!(outcome.available_points, 0);
        assert_eq!(outcome.awarded_points, 0);
        assert!((outcome.score - 0.0).abs() < 0.001);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_high_risk_triggered_skips_eval_expressions() {
        // hr expression is false => high risk triggered, eval expressions skipped
        let hr = Expression::new("hr", None, "stars > 200", None).unwrap();
        let ev = Expression::new("ev", None, "stars > 0", Some(5)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[hr], &[ev], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::High);
        // Only the high-risk outcome should be present; eval expression should not be evaluated
        assert_eq!(outcome.expression_outcomes.len(), 1);
        assert_eq!(&*outcome.expression_outcomes[0].name, "hr");
        assert_eq!(outcome.available_points, 0);
        assert_eq!(outcome.awarded_points, 0);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_single_eval_true_default_points() {
        let expr = Expression::new("e1", None, "stars > 100", None).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[], &[expr], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.available_points, 1);
        assert_eq!(outcome.awarded_points, 1);
        assert!((outcome.score - 100.0).abs() < 0.001);
        assert_eq!(outcome.risk, Risk::Low);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_single_eval_false_default_points() {
        let expr = Expression::new("e1", None, "stars > 200", None).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[], &[expr], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.available_points, 1);
        assert_eq!(outcome.awarded_points, 0);
        assert!((outcome.score - 0.0).abs() < 0.001);
        assert_eq!(outcome.risk, Risk::High);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_explicit_points_all_true() {
        let e1 = Expression::new("e1", None, "stars > 100", Some(3)).unwrap();
        let e2 = Expression::new("e2", None, "coverage > 50.0", Some(7)).unwrap();
        let metrics = vec![
            Metric::with_value(&STARS_DEF, MetricValue::UInt(150)),
            Metric::with_value(&COVERAGE_DEF, MetricValue::Float(85.5)),
        ];
        let outcome = evaluate(&[], &[e1, e2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.available_points, 10);
        assert_eq!(outcome.awarded_points, 10);
        assert!((outcome.score - 100.0).abs() < 0.001);
        assert_eq!(outcome.risk, Risk::Low);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_explicit_points_mixed() {
        // e1: 3 pts true, e2: 7 pts false => awarded 3/10 = 30% => Medium (exactly at medium threshold)
        let e1 = Expression::new("e1", None, "stars > 100", Some(3)).unwrap();
        let e2 = Expression::new("e2", None, "stars > 200", Some(7)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[], &[e1, e2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.available_points, 10);
        assert_eq!(outcome.awarded_points, 3);
        assert!((outcome.score - 30.0).abs() < 0.001);
        assert_eq!(outcome.risk, Risk::Medium);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_failed_expression_counts_as_unawarded_configured_points() {
        let e1 = Expression::new("e1", None, "stars > 100", Some(5)).unwrap();
        let e2 = Expression::new("e2", None, "undefined_var > 0", Some(5)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[], &[e1, e2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.available_points, 10);
        assert_eq!(outcome.awarded_points, 5);
        assert!((outcome.score - 50.0).abs() < 0.001);
        assert_eq!(outcome.risk, Risk::Medium);
        assert!(matches!(
            outcome.expression_outcomes[1].disposition,
            ExpressionDisposition::Failed(_)
        ));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_mostly_inconclusive_policy_cannot_report_a_perfect_score() {
        let mut expressions = vec![Expression::new("passing", None, "stars > 100", Some(10)).unwrap()];
        for index in 0..9 {
            let name = format!("inconclusive-{index}");
            let expression = format!("undefined_{index} > 0");
            expressions.push(Expression::new(&name, None, &expression, Some(10)).unwrap());
        }
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        let outcome = evaluate(&[], &expressions, &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);

        assert_eq!(outcome.point_totals(), Some((10, 100)));
        assert_eq!(outcome.weighted_score(), Some(10.0));
        assert_eq!(outcome.risk(), Risk::High);
        assert!(!outcome.is_weighted_evaluation_failure());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_all_expressions_fail_closed_without_a_score() {
        let e1 = Expression::new("e1", None, "undefined_a > 0", Some(3)).unwrap();
        let e2 = Expression::new("e2", None, "undefined_b > 0", Some(7)).unwrap();
        let outcome = evaluate(
            &[],
            &[e1, e2],
            Vec::<Metric>::new(),
            &test_timestamp(),
            MEDIUM_THRESHOLD,
            LOW_THRESHOLD,
        );
        assert_eq!(outcome.available_points, 0);
        assert_eq!(outcome.awarded_points, 0);
        assert_eq!(outcome.weighted_score(), None);
        assert!(outcome.is_weighted_evaluation_failure());
        assert_eq!(outcome.risk, Risk::High);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_zero_weight_expressions_keep_default_perfect_score() {
        let e1 = Expression::new("e1", None, "stars > 100", Some(0)).unwrap();
        let e2 = Expression::new("e2", None, "undefined > 0", Some(0)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        let outcome = evaluate(&[], &[e1, e2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);

        assert_eq!(outcome.weighted_score(), Some(100.0));
        assert_eq!(outcome.risk, Risk::Low);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_zero_weight_success_does_not_make_positive_failures_conclusive() {
        let zero_weight_success = Expression::new("zero", None, "stars > 100", Some(0)).unwrap();
        let positive_failure = Expression::new("failed", None, "undefined > 0", Some(5)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        let outcome = evaluate(
            &[],
            &[zero_weight_success, positive_failure],
            &metrics,
            &test_timestamp(),
            MEDIUM_THRESHOLD,
            LOW_THRESHOLD,
        );

        assert!(outcome.is_weighted_evaluation_failure());
        assert_eq!(outcome.weighted_score(), None);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_zero_weight_false_does_not_make_positive_failures_conclusive() {
        let zero_weight_false = Expression::new("zero", None, "stars > 200", Some(0)).unwrap();
        let positive_failure = Expression::new("failed", None, "undefined > 0", Some(5)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        let outcome = evaluate(
            &[],
            &[zero_weight_false, positive_failure],
            &metrics,
            &test_timestamp(),
            MEDIUM_THRESHOLD,
            LOW_THRESHOLD,
        );

        assert!(outcome.is_weighted_evaluation_failure());
        assert_eq!(outcome.weighted_score(), None);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_positive_weight_false_check_makes_policy_conclusive() {
        let false_check = Expression::new("false_check", None, "stars > 200", Some(5)).unwrap();
        let failed_check = Expression::new("failed_check", None, "undefined > 0", Some(5)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];

        let outcome = evaluate(
            &[],
            &[false_check, failed_check],
            &metrics,
            &test_timestamp(),
            MEDIUM_THRESHOLD,
            LOW_THRESHOLD,
        );

        assert_eq!(outcome.point_totals(), Some((0, 10)));
        assert_eq!(outcome.weighted_score(), Some(0.0));
        assert_eq!(outcome.risk(), Risk::High);
        assert!(!outcome.is_weighted_evaluation_failure());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_threshold_boundary_exactly_at_low() {
        // Score exactly at low_risk_threshold (70.0) should be Low
        // 7 of 10 points => 70%
        let e1 = Expression::new("e1", None, "stars > 100", Some(7)).unwrap();
        let e2 = Expression::new("e2", None, "stars > 200", Some(3)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[], &[e1, e2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.available_points, 10);
        assert_eq!(outcome.awarded_points, 7);
        assert!((outcome.score - 70.0).abs() < 0.001);
        assert_eq!(outcome.risk, Risk::Low);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_threshold_boundary_just_below_low() {
        // Score just below low_risk_threshold => Medium
        // 69 of 100 points => 69%
        let e1 = Expression::new("e1", None, "stars > 100", Some(69)).unwrap();
        let e2 = Expression::new("e2", None, "stars > 200", Some(31)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[], &[e1, e2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.available_points, 100);
        assert_eq!(outcome.awarded_points, 69);
        assert!((outcome.score - 69.0).abs() < 0.01);
        assert_eq!(outcome.risk, Risk::Medium);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_threshold_boundary_exactly_at_medium() {
        // Score exactly at medium_risk_threshold (30.0) should be Medium
        // 3 of 10 points => 30%
        let e1 = Expression::new("e1", None, "stars > 100", Some(3)).unwrap();
        let e2 = Expression::new("e2", None, "stars > 200", Some(7)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[], &[e1, e2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert!((outcome.score - 30.0).abs() < 0.001);
        assert_eq!(outcome.risk, Risk::Medium);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_threshold_boundary_just_below_medium() {
        // Score just below medium_risk_threshold => High
        // 29 of 100 points => 29%
        let e1 = Expression::new("e1", None, "stars > 100", Some(29)).unwrap();
        let e2 = Expression::new("e2", None, "stars > 200", Some(71)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[], &[e1, e2], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert!((outcome.score - 29.0).abs() < 0.01);
        assert_eq!(outcome.risk, Risk::High);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_high_risk_false_outcomes_appear_with_eval_outcomes() {
        // When high-risk expressions are all true (passed), their outcomes should be combined with eval outcomes
        let hr = Expression::new("hr1", None, "stars > 100", None).unwrap();
        let ev = Expression::new("ev1", None, "stars > 100", Some(5)).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[hr], &[ev], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::Low);
        assert_eq!(outcome.expression_outcomes.len(), 2);
        assert_eq!(&*outcome.expression_outcomes[0].name, "hr1");
        assert!(matches!(outcome.expression_outcomes[0].disposition, ExpressionDisposition::True));
        assert_eq!(&*outcome.expression_outcomes[1].name, "ev1");
        assert!(matches!(outcome.expression_outcomes[1].disposition, ExpressionDisposition::True));
        assert_eq!(outcome.available_points, 5);
        assert_eq!(outcome.awarded_points, 5);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_high_risk_only_no_eval_false_is_low_with_perfect_score() {
        // High-risk expressions that are all true (passed) and no eval => Low risk, score 100
        let hr1 = Expression::new("hr1", None, "stars > 100", None).unwrap();
        let hr2 = Expression::new("hr2", None, "stars > 50", None).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[hr1, hr2], &[], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::Low);
        assert_eq!(outcome.available_points, 0);
        assert_eq!(outcome.awarded_points, 0);
        assert!((outcome.score - 100.0).abs() < 0.001);
        assert_eq!(outcome.expression_outcomes.len(), 2);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_points_multiple_high_risk_one_triggers() {
        // Multiple high-risk expressions, only one false — still High risk, all outcomes captured
        let hr1 = Expression::new("hr1", None, "stars > 200", None).unwrap();
        let hr2 = Expression::new("hr2", None, "stars > 100", None).unwrap();
        let metrics = vec![Metric::with_value(&STARS_DEF, MetricValue::UInt(150))];
        let outcome = evaluate(&[hr1, hr2], &[], &metrics, &test_timestamp(), MEDIUM_THRESHOLD, LOW_THRESHOLD);
        assert_eq!(outcome.risk, Risk::High);
        assert_eq!(outcome.expression_outcomes.len(), 2);
        assert!(matches!(outcome.expression_outcomes[0].disposition, ExpressionDisposition::False));
        assert!(matches!(outcome.expression_outcomes[1].disposition, ExpressionDisposition::True));
    }
}
