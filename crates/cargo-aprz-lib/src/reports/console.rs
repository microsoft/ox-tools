// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Write;
use std::borrow::Cow;

use owo_colors::OwoColorize;
use rustc_hash::FxBuildHasher;
use strum::IntoEnumIterator;
use terminal_size::{Width, terminal_size};
use unicode_width::UnicodeWidthStr as _;

use super::{ReportableCrate, common};
use crate::expr::{Appraisal, Risk};
use crate::metrics::{Metric, MetricCategory};
use crate::{HashMap, Result};

/// Controls which sections are included in console output.
#[derive(Debug, Clone)]
pub struct ConsoleOutputMode {
    /// Show the appraisal risk level
    pub appraisal: bool,
    /// Show expression outcome reasons
    pub reasons: bool,
    /// Show individual metrics
    pub metrics: bool,
}

impl ConsoleOutputMode {
    /// All sections enabled.
    #[must_use]
    pub const fn full() -> Self {
        Self {
            appraisal: true,
            reasons: true,
            metrics: true,
        }
    }
}

pub fn generate<W: Write>(crates: &[ReportableCrate], use_colors: bool, mode: &ConsoleOutputMode, writer: &mut W) -> Result<()> {
    generate_with_width(crates, use_colors, mode, writer, get_terminal_width)
}

fn generate_with_width<W: Write>(
    crates: &[ReportableCrate],
    use_colors: bool,
    mode: &ConsoleOutputMode,
    writer: &mut W,
    mut terminal_width: impl FnMut() -> usize,
) -> Result<()> {
    for (index, crate_info) in crates.iter().enumerate() {
        if index > 0 && (mode.metrics || mode.reasons) {
            writeln!(writer)?;
            writeln!(writer, "═══════════════════════════════════════")?;
            writeln!(writer)?;
        }

        // Show appraisal if one is available
        if mode.appraisal {
            if let Some(eval) = &crate_info.appraisal {
                let status_str = common::format_appraisal_status(eval);
                let colored_status: Cow<'_, str> = if use_colors {
                    match eval.risk() {
                        Risk::Low => status_str.green().bold().to_string().into(),
                        Risk::Medium => status_str.yellow().bold().to_string().into(),
                        Risk::High => status_str.red().bold().to_string().into(),
                    }
                } else {
                    Cow::Owned(status_str)
                };
                writeln!(
                    writer,
                    "{} v{} is appraised as {colored_status}",
                    crate_info.name, crate_info.version
                )?;

                if mode.reasons {
                    for outcome in &eval.expression_outcomes {
                        writeln!(writer, "  {}", common::outcome_icon_name(outcome))?;
                    }
                }
            } else {
                writeln!(writer, "{} v{} was not appraised", crate_info.name, crate_info.version)?;
            }
        }

        if !mode.metrics {
            continue;
        }

        // Build per-crate lookup map for O(1) metric access
        let metric_map: HashMap<&str, &Metric> = crate_info.metrics.iter().map(|m| (m.name(), m)).collect();

        // Use common grouping function to get metric names by category
        let metrics_by_category = common::group_metrics_by_category(&crate_info.metrics);

        // Display metrics grouped by category
        for category in MetricCategory::iter() {
            if let Some(metric_names) = metrics_by_category.get(&category) {
                writeln!(writer)?;
                if use_colors {
                    let category_str = category.to_string();
                    writeln!(writer, "{}", category_str.bold())?;
                } else {
                    writeln!(writer, "{category}")?;
                }

                // Compute max metric name length for alignment
                // #[gamma::skip(literal.int_increment, reason = "metric_names is nonempty whenever its category exists, so the unwrap_or fallback is unreachable")]
                let max_name_len = metric_names.iter().map(|name| name.width()).max().unwrap_or(0);

                // Get terminal width and calculate available space for values
                let term_width = terminal_width();
                // Indent for metric lines: "  " (2) + metric_name + " : " (3)
                let value_indent = 2 + max_name_len + 3;

                for &metric_name in metric_names {
                    let &metric = metric_map
                        .get(metric_name)
                        .expect("metric_names was grouped from the very metrics that metric_map indexes, so every name resolves");
                    let formatted_value: Cow<'_, str> = metric
                        .value
                        .as_ref()
                        .map_or(Cow::Borrowed("n/a"), |v| Cow::Owned(common::format_metric_value(v)));

                    // Wrap the value text
                    let wrapped_lines = wrap_text(&formatted_value, term_width, value_indent);
                    let first_line = wrapped_lines
                        .first()
                        .expect("wrap_text always emits at least one line, even for empty input");

                    // Write first line with metric name
                    let padding = max_name_len - metric.name().width();
                    writeln!(writer, "  {}{:padding$} : {}", metric.name(), "", first_line)?;

                    // Write continuation lines
                    for line in wrapped_lines.iter().skip(1) {
                        writeln!(writer, "{line}")?;
                    }
                }
            }
        }
    }

    if mode.appraisal && !crates.is_empty() {
        if mode.metrics || mode.reasons {
            write!(writer, "\n═══════════════════════════════════════\n\n")?;
        } else {
            writeln!(writer)?;
        }
        write_summary(crates, use_colors, writer, &mut terminal_width)?;
    }

    Ok(())
}

/// Renders a compact appraisal summary after the detailed package report.
fn write_summary<W: Write>(
    crates: &[ReportableCrate],
    use_colors: bool,
    writer: &mut W,
    terminal_width: &mut impl FnMut() -> usize,
) -> Result<()> {
    let mut name_counts = HashMap::with_capacity_and_hasher(crates.len(), FxBuildHasher);
    for crate_info in crates {
        *name_counts.entry(crate_info.name.as_ref()).or_insert(0) += 1;
    }

    let mut high_risk = Vec::with_capacity(crates.len());
    let mut medium_risk = Vec::with_capacity(crates.len());
    let mut low_risk = Vec::with_capacity(crates.len());
    let mut not_appraised = Vec::with_capacity(crates.len());

    for crate_info in crates {
        let label = if name_counts.get(crate_info.name.as_ref()).is_some_and(|count| *count > 1) {
            format!("{} v{}", crate_info.name, crate_info.version)
        } else {
            crate_info.name.to_string()
        };

        match crate_info.appraisal.as_ref().map(Appraisal::risk) {
            Some(Risk::High) => high_risk.push(label),
            Some(Risk::Medium) => medium_risk.push(label),
            Some(Risk::Low) => low_risk.push(label),
            None => not_appraised.push(label),
        }
    }

    let package_word = if crates.len() == 1 { "package" } else { "packages" };
    let header = format!("Analyzed {} {package_word}:", crates.len());
    if use_colors {
        writeln!(writer, "{}", header.bold())?;
    } else {
        writeln!(writer, "{header}")?;
    }

    let high_risk_label = use_colors.then(|| "High risk".red().bold().to_string());
    let medium_risk_label = use_colors.then(|| "Medium risk".yellow().bold().to_string());
    let low_risk_label = use_colors.then(|| "Low risk".green().bold().to_string());
    write_summary_bucket("High risk", high_risk_label.as_deref(), &high_risk, writer, terminal_width)?;
    write_summary_bucket("Medium risk", medium_risk_label.as_deref(), &medium_risk, writer, terminal_width)?;
    write_summary_bucket("Low risk", low_risk_label.as_deref(), &low_risk, writer, terminal_width)?;

    if !not_appraised.is_empty() {
        write_summary_bucket("Not appraised", None, &not_appraised, writer, terminal_width)?;
    }

    Ok(())
}

/// Writes one wrapped summary bucket while keeping its first-line prefix plain-width aligned.
fn write_summary_bucket<W: Write>(
    plain_label: &str,
    colored_label: Option<&str>,
    labels: &[String],
    writer: &mut W,
    terminal_width: &mut impl FnMut() -> usize,
) -> Result<()> {
    let plain_prefix = format!("- {plain_label} ({}): ", labels.len());
    let list = if labels.is_empty() { "none".to_owned() } else { labels.join(", ") };
    let wrapped_lines = wrap_text(&list, terminal_width(), plain_prefix.width());
    let first_line = wrapped_lines
        .first()
        .expect("wrap_text always emits at least one line, even for an empty package list");
    let display_label = colored_label.unwrap_or(plain_label);
    writeln!(writer, "- {display_label} ({}): {first_line}", labels.len())?;
    for line in wrapped_lines.iter().skip(1) {
        writeln!(writer, "{line}")?;
    }
    Ok(())
}

/// Get the terminal width, defaulting to 80 if not detectable
fn get_terminal_width() -> usize {
    // #[gamma::skip(expr.decrement, expr.increment, reason = "the process terminal width is an OS adapter value that cannot be injected here; terminal_width_or_default tests detected and fallback widths deterministically")]
    terminal_width_or_default(terminal_size().map(|(Width(width), _)| usize::from(width)))
}

fn terminal_width_or_default(width: Option<usize>) -> usize {
    width.unwrap_or(80)
}

/// Word-wrap text to fit within a given width, with indentation for continuation lines
fn wrap_text(text: &str, width: usize, indent: usize) -> Vec<String> {
    if width <= indent {
        // Not enough space, return single line
        return vec![text.to_string()];
    }

    let mut lines = Vec::new();
    let mut current_line = String::new();
    let mut current_width = 0;
    let mut is_first_line = true;

    for word in text.split_whitespace() {
        let word_len = word.width();

        // Check if adding this word would exceed the width
        let separator_len = usize::from(!current_line.is_empty()); // space before word
        let line_width = indent + current_width;

        if !current_line.is_empty() && line_width + separator_len + word_len > width {
            // Start a new line
            if is_first_line {
                lines.push(current_line);
                is_first_line =
                // #[gamma::skip(assign_value.default, reason = "Default produces the same concrete false or None value as this assignment.", tag = "equivalent")]
                false;
            } else {
                lines.push(format!("{:indent$}{}", "", current_line, indent = indent));
            }
            current_line = word.to_string();
            current_width = word_len;
        } else {
            // Add word to current line
            if !current_line.is_empty() {
                current_line.push(' ');
            }
            current_line.push_str(word);
            current_width += separator_len + word_len;
        }
    }

    // Add the last line
    if
    // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "current_line is empty only when no words were read; the true branch then appends the same one empty first line as the empty-lines fallback")]
    !current_line.is_empty() {
        if is_first_line {
            lines.push(current_line);
        } else {
            lines.push(format!("{:indent$}{}", "", current_line, indent = indent));
        }
    }

    if lines.is_empty() {
        lines.push(String::new());
    }

    lines
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod display_tests {
    use std::sync::Arc;

    use super::*;
    use crate::metrics::{MetricDef, MetricValue};

    #[test]
    fn wrapping_counts_display_columns_for_accented_combining_and_wide_text() {
        for text in ["\u{e9}\u{e9} aa bb", "e\u{301}e\u{301} aa bb", "\u{4e2d} aa bb"] {
            let lines = wrap_text(text, 7, 2);
            let first = text.rsplit_once(' ').unwrap().0;
            assert_eq!(lines, [first.to_owned(), "  bb".to_owned()]);
            assert_eq!(lines.iter().map(|line| line.width()).collect::<Vec<_>>(), [5, 4]);
        }
    }

    #[test]
    fn metric_names_align_by_display_columns() {
        static WIDE: MetricDef = MetricDef {
            name: "\u{4e2d}",
            description: "",
            category: MetricCategory::Metadata,
            extractor: |_| None,
            default_value: || None,
        };
        static COMBINING: MetricDef = MetricDef {
            name: "e\u{301}",
            description: "",
            category: MetricCategory::Metadata,
            extractor: |_| None,
            default_value: || None,
        };
        let crate_info = ReportableCrate::new(
            "fixture".into(),
            Arc::new("1.0.0".parse().unwrap()),
            vec![
                Metric::with_value(&WIDE, MetricValue::String("aa bb cc".into())),
                Metric::with_value(&COMBINING, MetricValue::String("aa bb cc".into())),
            ],
            None,
        );
        let mut output = String::new();
        generate_with_width(
            &[crate_info],
            false,
            &ConsoleOutputMode {
                appraisal: false,
                reasons: false,
                metrics: true,
            },
            &mut output,
            || 12,
        )
        .unwrap();
        assert_eq!(
            output,
            "\nMetadata\n  \u{4e2d} : aa bb\n       cc\n  e\u{301}  : aa bb\n       cc\n"
        );
    }
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::expr::{ExpressionDisposition, ExpressionOutcome};
    use crate::metrics::{MetricDef, MetricValue};

    static NAME_DEF: MetricDef = MetricDef {
        name: "name",
        description: "Crate name",
        category: MetricCategory::Metadata,
        extractor: |_| None,
        default_value: || None,
    };

    static VERSION_DEF: MetricDef = MetricDef {
        name: "version",
        description: "Crate version",
        category: MetricCategory::Metadata,
        extractor: |_| None,
        default_value: || None,
    };

    static DESCRIPTION_DEF: MetricDef = MetricDef {
        name: "description",
        description: "Crate description",
        category: MetricCategory::Metadata,
        extractor: |_| None,
        default_value: || None,
    };

    fn create_test_crate(name: &str, version: &str, evaluation: Option<Appraisal>) -> ReportableCrate {
        let metrics = vec![
            Metric::with_value(&NAME_DEF, MetricValue::String(name.into())),
            Metric::with_value(&VERSION_DEF, MetricValue::String(version.into())),
        ];
        ReportableCrate::new(name.into(), Arc::new(version.parse().unwrap()), metrics, evaluation)
    }

    #[test]
    fn report_metric_wrapping_uses_the_exact_terminal_width() {
        let mode = ConsoleOutputMode {
            appraisal: false,
            reasons: false,
            metrics: true,
        };
        let crate_info = ReportableCrate::new(
            "fixture".into(),
            Arc::new("1.0.0".parse().unwrap()),
            vec![Metric::with_value(
                &DESCRIPTION_DEF,
                MetricValue::String("aaaa bbbb cccc dddd".into()),
            )],
            None,
        );
        let indent = "description".len() + 5;
        for (width, expected) in [
            (34, format!("  description : aaaa bbbb cccc\n{}dddd\n", " ".repeat(indent))),
            (35, "  description : aaaa bbbb cccc dddd\n".to_string()),
        ] {
            let mut output = String::new();
            generate_with_width(std::slice::from_ref(&crate_info), false, &mode, &mut output, || width).unwrap();
            assert!(output.contains(&expected), "width {width}: {output:?}");
            for line in output.lines().filter(|line| line.starts_with("  ")) {
                assert!(line.len() <= width, "width {width}: {line:?}");
            }
        }
    }

    #[test]
    fn test_generate_empty_crates() {
        let crates: Vec<ReportableCrate> = vec![];
        let mut output = String::new();
        let result = generate(&crates, false, &ConsoleOutputMode::full(), &mut output);
        result.unwrap();
        assert_eq!(output, "");
    }

    #[test]
    fn test_generate_single_crate_no_evaluation() {
        let crates = vec![create_test_crate("test_crate", "1.0.0", None)];
        let mut output = String::new();
        let result = generate(&crates, false, &ConsoleOutputMode::full(), &mut output);
        result.unwrap();
        // Output should contain crate information but no evaluation
        assert!(!output.contains("Evaluation Result"));
        assert!(!output.contains("RISK"));
    }

    #[test]
    fn test_generate_single_crate_with_evaluation_accepted() {
        let eval = Appraisal::new(
            Risk::Low,
            vec![ExpressionOutcome::new(
                "quality".into(),
                "Good quality".into(),
                ExpressionDisposition::True,
            )],
            1,
            1,
            100.0,
        );
        let crates = vec![create_test_crate("test_crate", "1.0.0", Some(eval))];
        let mut output = String::new();
        let result = generate(&crates, false, &ConsoleOutputMode::full(), &mut output);
        result.unwrap();
        assert!(output.contains("appraised as"));
        assert!(output.contains("LOW RISK"));
    }

    #[test]
    fn test_generate_single_crate_with_evaluation_denied() {
        let eval = Appraisal::new(
            Risk::High,
            vec![ExpressionOutcome::new(
                "security".into(),
                "Security issues".into(),
                ExpressionDisposition::False,
            )],
            1,
            0,
            0.0,
        );
        let crates = vec![create_test_crate("test_crate", "1.0.0", Some(eval))];
        let mut output = String::new();
        let result = generate(&crates, false, &ConsoleOutputMode::full(), &mut output);
        result.unwrap();
        assert!(output.contains("appraised as"));
        assert!(output.contains("HIGH RISK"));
    }

    #[test]
    fn test_generate_multiple_crates() {
        let crates = vec![create_test_crate("zebra", "1.0.0", None), create_test_crate("alpha", "2.0.0", None)];
        let mut output = String::new();
        let result = generate(&crates, false, &ConsoleOutputMode::full(), &mut output);
        result.unwrap();
        // Should have separator between crates
        assert!(output.contains("═══════════════════════════════════════"));
    }

    #[test]
    fn test_generate_color_mode_never() {
        let eval = Appraisal::new(Risk::Low, vec![], 0, 0, 100.0);
        let crates = vec![create_test_crate("test", "1.0.0", Some(eval))];
        let mut output = String::new();
        let result = generate(&crates, false, &ConsoleOutputMode::full(), &mut output);
        result.unwrap();
        // Should not contain ANSI color codes
        assert!(!output.contains("\x1b["));
    }

    #[test]
    fn test_wrap_text_short() {
        let text = "short text";
        let lines = wrap_text(text, 80, 10);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0], "short text");
    }

    #[test]
    fn test_wrap_text_long() {
        let text = "This is a very long text that should be wrapped at word boundaries when it exceeds the specified width";
        let lines = wrap_text(text, 40, 10);
        assert!(lines.len() > 1);
        // First line should not be indented
        assert!(!lines[0].starts_with(' '));
        // Continuation lines should be indented
        assert!(lines[1].starts_with("          ")); // 10 spaces
    }

    #[test]
    fn test_wrap_text_exact_fit() {
        let text = "word1 word2 word3";
        let lines = wrap_text(text, 22, 5);
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn test_wrap_text_empty() {
        let text = "";
        let lines = wrap_text(text, 80, 10);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0], "");
    }

    #[test]
    fn terminal_width_uses_detected_width_or_eighty_columns() {
        assert_eq!(terminal_width_or_default(Some(132)), 132);
        assert_eq!(terminal_width_or_default(None), 80);
    }

    static SUMMARY_DEF: MetricDef = MetricDef {
        name: "summary",
        description: "Crate summary",
        category: MetricCategory::Metadata,
        extractor: |_| None,
        default_value: || None,
    };

    #[test]
    fn colored_output_covers_every_risk_level() {
        for risk in [Risk::Low, Risk::Medium, Risk::High] {
            let eval = Appraisal::new(risk, vec![], 0, 0, 100.0);
            let crates = vec![create_test_crate("test", "1.0.0", Some(eval))];
            let mut output = String::new();
            generate(&crates, true, &ConsoleOutputMode::full(), &mut output).unwrap();

            assert!(output.contains("\x1b["), "expected ANSI styling for {risk:?}");
            assert!(output.contains("appraised as"));
        }
    }

    #[test]
    fn appraisal_summary_groups_packages_and_distinguishes_duplicate_names() {
        let crates = vec![
            create_test_crate("repeat", "1.0.0", Some(Appraisal::new(Risk::High, vec![], 0, 0, 0.0))),
            create_test_crate("repeat", "2.0.0", Some(Appraisal::new(Risk::High, vec![], 0, 0, 0.0))),
            create_test_crate("middle", "3.0.0", Some(Appraisal::new(Risk::Medium, vec![], 0, 0, 50.0))),
            create_test_crate("unknown", "4.0.0", None),
        ];
        let mode = ConsoleOutputMode {
            appraisal: true,
            reasons: false,
            metrics: false,
        };
        let mut output = String::new();

        generate_with_width(&crates, false, &mode, &mut output, || 120).unwrap();

        assert!(
            output.ends_with(
                "\nAnalyzed 4 packages:\n\
                 - High risk (2): repeat v1.0.0, repeat v2.0.0\n\
                 - Medium risk (1): middle\n\
                 - Low risk (0): none\n\
                 - Not appraised (1): unknown\n"
            ),
            "summary: {output}"
        );
    }

    #[test]
    fn appraisal_summary_uses_singular_package_header() {
        let crates = [create_test_crate(
            "single",
            "1.0.0",
            Some(Appraisal::new(Risk::Low, vec![], 0, 0, 100.0)),
        )];
        let mode = ConsoleOutputMode {
            appraisal: true,
            reasons: false,
            metrics: false,
        };
        let mut output = String::new();

        generate_with_width(&crates, false, &mode, &mut output, || 80).unwrap();

        assert!(
            output.ends_with(
                "\nAnalyzed 1 package:\n\
                 - High risk (0): none\n\
                 - Medium risk (0): none\n\
                 - Low risk (1): single\n"
            ),
            "summary: {output}"
        );
    }

    #[test]
    fn appraisal_summary_wraps_package_lists_at_the_plain_prefix_width() {
        let crates = vec![
            create_test_crate("medium-alpha", "1.0.0", Some(Appraisal::new(Risk::Medium, vec![], 0, 0, 50.0))),
            create_test_crate("medium-bravo", "1.0.0", Some(Appraisal::new(Risk::Medium, vec![], 0, 0, 50.0))),
        ];
        let mode = ConsoleOutputMode {
            appraisal: true,
            reasons: false,
            metrics: false,
        };
        let mut output = String::new();

        generate_with_width(&crates, false, &mode, &mut output, || 32).unwrap();

        assert!(
            output.ends_with(concat!(
                "- High risk (0): none\n",
                "- Medium risk (2): medium-alpha,\n",
                "                   medium-bravo\n",
                "- Low risk (0): none\n",
            )),
            "wrapped summary: {output}"
        );
    }

    #[test]
    fn appraisal_summary_is_omitted_when_appraisal_output_is_disabled() {
        let crates = [create_test_crate(
            "hidden",
            "1.0.0",
            Some(Appraisal::new(Risk::High, vec![], 0, 0, 0.0)),
        )];
        let mode = ConsoleOutputMode {
            appraisal: false,
            reasons: false,
            metrics: false,
        };
        let mut output = String::new();

        generate_with_width(&crates, false, &mode, &mut output, || 80).unwrap();

        assert_eq!(output, "");
    }

    #[test]
    fn appraisal_summary_styles_only_the_header_and_risk_labels_when_colored() {
        let crates = [create_test_crate(
            "styled",
            "1.0.0",
            Some(Appraisal::new(Risk::High, vec![], 0, 0, 0.0)),
        )];
        let mode = ConsoleOutputMode {
            appraisal: true,
            reasons: false,
            metrics: false,
        };
        let mut plain_output = String::new();
        let mut colored_output = String::new();

        generate_with_width(&crates, false, &mode, &mut plain_output, || 80).unwrap();
        generate_with_width(&crates, true, &mode, &mut colored_output, || 80).unwrap();

        assert!(!plain_output.contains("\x1b["), "plain output: {plain_output:?}");
        assert!(
            colored_output.contains("\x1b[1mAnalyzed 1 package:\x1b[0m"),
            "colored summary header: {colored_output:?}"
        );
        assert!(
            colored_output.contains("- \x1b[1m\x1b[31mHigh risk\x1b[39m\x1b[0m (1): styled"),
            "colored risk label: {colored_output:?}"
        );
        assert!(!colored_output.contains("\x1b[31mstyled"), "package names must remain plain");
    }

    #[test]
    fn metrics_section_is_skipped_when_not_requested() {
        let eval = Appraisal::new(Risk::Low, vec![], 0, 0, 100.0);
        let crates = vec![create_test_crate("test", "1.0.0", Some(eval))];
        let mode = ConsoleOutputMode {
            appraisal: true,
            reasons: false,
            metrics: false,
        };

        let mut output = String::new();
        generate(&crates, false, &mode, &mut output).unwrap();

        assert!(output.contains("appraised as"));
        assert!(!output.contains("name  "), "metrics must not be rendered: {output}");
    }

    #[test]
    fn reasons_only_output_still_separates_multiple_crates() {
        let crates = vec![
            create_test_crate("first", "1.0.0", Some(Appraisal::new(Risk::Low, vec![], 0, 0, 100.0))),
            create_test_crate("second", "1.0.0", Some(Appraisal::new(Risk::Low, vec![], 0, 0, 100.0))),
        ];
        let mode = ConsoleOutputMode {
            appraisal: false,
            reasons: true,
            metrics: false,
        };
        let mut output = String::new();

        generate(&crates, false, &mode, &mut output).unwrap();

        assert_eq!(output, "\n═══════════════════════════════════════\n\n");
    }

    #[test]
    fn long_metric_values_are_wrapped_onto_continuation_lines() {
        let long_value = "word ".repeat(60);
        let metrics = vec![Metric::with_value(&SUMMARY_DEF, MetricValue::String(long_value.into()))];
        let crates = vec![ReportableCrate::new(
            "test".into(),
            Arc::new("1.0.0".parse().unwrap()),
            metrics,
            None,
        )];

        let mut output = String::new();
        generate(&crates, false, &ConsoleOutputMode::full(), &mut output).unwrap();

        let continuation_lines = output.lines().filter(|line| line.starts_with("           ")).count();
        assert!(continuation_lines > 0, "expected wrapped continuation lines in:\n{output}");
    }

    #[test]
    fn generated_wrapped_metric_uses_exact_continuation_indent() {
        static EXACT_WIDTH_DEF: MetricDef = MetricDef {
            name: "abcde",
            description: "Five-character metric name",
            category: MetricCategory::Metadata,
            extractor: |_| None,
            default_value: || None,
        };
        let metrics = vec![Metric::with_value(
            &EXACT_WIDTH_DEF,
            MetricValue::String("word ".repeat(200).into()),
        )];
        let crates = vec![ReportableCrate::new(
            "test".into(),
            Arc::new("1.0.0".parse().unwrap()),
            metrics,
            None,
        )];
        let mode = ConsoleOutputMode {
            appraisal: false,
            reasons: false,
            metrics: true,
        };
        let mut output = String::new();

        generate(&crates, false, &mode, &mut output).unwrap();

        assert!(
            output.lines().any(|line| line.starts_with("          word")),
            "continuation indent is exactly 2 + metric name length + 3: {output}"
        );
        assert!(
            !output.lines().any(|line| line.starts_with("             word"))
                && !output.lines().any(|line| line.starts_with("                     word")),
            "continuation indent must not use multiplied terms: {output}"
        );
    }

    #[test]
    fn generated_wrapped_metric_emits_every_word_once_in_order() {
        let value = (0..80).map(|index| format!("token{index:02}")).collect::<Vec<_>>().join(" ");
        let metrics = vec![Metric::with_value(&SUMMARY_DEF, MetricValue::String(value.into()))];
        let crates = vec![ReportableCrate::new(
            "test".into(),
            Arc::new("1.0.0".parse().unwrap()),
            metrics,
            None,
        )];
        let mut output = String::new();

        generate(&crates, false, &ConsoleOutputMode::full(), &mut output).unwrap();

        let positions = (0..80)
            .map(|index| {
                let token = format!("token{index:02}");
                assert_eq!(output.matches(&token).count(), 1, "{token} must occur exactly once in {output}");
                output.find(&token).expect("checked above")
            })
            .collect::<Vec<_>>();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{output}");
    }

    #[test]
    fn wrap_text_wraps_at_width_boundary_and_keeps_continuation_words_together() {
        let lines = wrap_text("aaaaa aaaa bbbb", 14, 4);

        assert_eq!(lines, vec!["aaaaa aaaa".to_owned(), "    bbbb".to_owned()]);

        let continuation_lines = wrap_text("aaaaa aaaaa bbbb c", 14, 4);

        assert_eq!(
            continuation_lines,
            vec!["aaaaa".to_owned(), "    aaaaa bbbb".to_owned(), "    c".to_owned()]
        );
    }

    #[test]
    fn wrap_text_keeps_an_oversized_first_word_on_the_first_line() {
        assert_eq!(wrap_text("oversized tail", 5, 2), vec!["oversized".to_owned(), "  tail".to_owned()]);
    }

    #[test]
    fn test_wrap_text_when_indent_exceeds_width() {
        let lines = wrap_text("some text", 5, 10);
        assert_eq!(lines, vec!["some text".to_owned()]);
    }

    #[test]
    fn wrap_text_does_not_wrap_when_width_equals_indent() {
        assert_eq!(wrap_text("some text", 10, 10), vec!["some text".to_owned()]);
    }

    #[test]
    fn equal_width_and_indent_take_the_single_line_fast_path() {
        assert_eq!(wrap_text("alpha beta", 5, 5), vec!["alpha beta".to_owned()]);
    }

    #[test]
    fn reasons_are_omitted_when_not_requested() {
        let eval = Appraisal::new(
            Risk::High,
            vec![ExpressionOutcome::new(
                "hidden reason".into(),
                "hidden description".into(),
                ExpressionDisposition::False,
            )],
            1,
            0,
            0.0,
        );
        let mode = ConsoleOutputMode {
            appraisal: true,
            reasons: false,
            metrics: false,
        };
        let mut output = String::new();
        generate(&[create_test_crate("test", "1.0.0", Some(eval))], false, &mode, &mut output).unwrap();
        assert!(!output.contains("hidden reason"));
    }

    #[test]
    fn appraisal_only_output_does_not_separate_crates() {
        let crates = vec![
            create_test_crate("first", "1.0.0", None),
            create_test_crate("second", "1.0.0", None),
        ];
        let mode = ConsoleOutputMode {
            appraisal: true,
            reasons: false,
            metrics: false,
        };
        let mut output = String::new();

        generate(&crates, false, &mode, &mut output).unwrap();

        assert!(!output.contains('═'), "{output}");
    }

    #[test]
    fn missing_metric_values_are_rendered_as_na() {
        let metrics = vec![Metric::new(&DESCRIPTION_DEF)];
        let crates = vec![ReportableCrate::new(
            "missing".into(),
            Arc::new("1.0.0".parse().unwrap()),
            metrics,
            None,
        )];
        let mut output = String::new();

        generate(&crates, false, &ConsoleOutputMode::full(), &mut output).unwrap();

        assert!(output.contains(" : n/a"), "{output}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot call GetModuleFileNameW")]
    fn test_generate_without_the_appraisal_section() {
        let crates = vec![create_test_crate(
            "serde",
            "1.0.0",
            Some(Appraisal::new(Risk::Low, vec![], 1, 1, 100.0)),
        )];
        let mode = ConsoleOutputMode {
            appraisal: false,
            reasons: false,
            metrics: true,
        };
        let mut output = String::new();

        generate(&crates, false, &mode, &mut output).unwrap();

        assert!(!output.contains("appraised as"), "the appraisal section is off: {output}");
        assert!(output.contains("name"), "the metrics section is on: {output}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot call GetModuleFileNameW")]
    fn test_generate_wraps_long_metric_values_onto_continuation_lines() {
        let long_value = "word ".repeat(200);
        let metrics = vec![
            Metric::with_value(&NAME_DEF, MetricValue::String("serde".into())),
            Metric::with_value(&VERSION_DEF, MetricValue::String("1.0.0".into())),
            Metric::with_value(&DESCRIPTION_DEF, MetricValue::String(long_value.into())),
        ];
        let crates = vec![ReportableCrate::new(
            "serde".into(),
            Arc::new("1.0.0".parse().unwrap()),
            metrics,
            None,
        )];
        let mode = ConsoleOutputMode {
            appraisal: false,
            reasons: false,
            metrics: true,
        };
        let mut output = String::new();

        generate(&crates, false, &mode, &mut output).unwrap();

        let continuation_lines = output
            .lines()
            .filter(|line| line.starts_with("       ") && line.contains("word"))
            .count();
        assert!(continuation_lines > 0, "the long value must wrap: {output}");
    }

    /// A writer that accepts `budget` writes and then fails.
    struct FailAfter {
        budget: usize,
        writes: usize,
    }

    impl Write for FailAfter {
        fn write_str(&mut self, _s: &str) -> core::fmt::Result {
            if self.writes >= self.budget {
                return Err(core::fmt::Error);
            }
            self.writes += 1;
            Ok(())
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot call GetModuleFileNameW")]
    fn test_generate_propagates_writer_errors_from_every_write() {
        let long_value = "word ".repeat(200);
        let metrics = vec![
            Metric::with_value(&NAME_DEF, MetricValue::String("serde".into())),
            Metric::with_value(&DESCRIPTION_DEF, MetricValue::String(long_value.into())),
        ];
        let crates = vec![
            ReportableCrate::new("serde".into(), Arc::new("1.0.0".parse().unwrap()), metrics, None),
            create_test_crate(
                "scored",
                "1.0.0",
                Some(Appraisal::new(
                    Risk::Low,
                    vec![ExpressionOutcome::new(
                        "Check".into(),
                        "Passes.".into(),
                        ExpressionDisposition::True,
                    )],
                    1,
                    1,
                    100.0,
                )),
            ),
        ];
        let mode = ConsoleOutputMode {
            appraisal: true,
            reasons: true,
            metrics: true,
        };

        let mut counter = FailAfter {
            budget: usize::MAX,
            writes: 0,
        };
        generate(&crates, true, &mode, &mut counter).expect("a writer that never fails must succeed");
        let total = counter.writes;
        assert!(total > 0, "the generator must write something");

        for budget in 0..total {
            let mut writer = FailAfter { budget, writes: 0 };
            assert!(
                generate(&crates, true, &mode, &mut writer).is_err(),
                "the writer failed on write {budget} of {total}, so generation must fail too"
            );
        }
    }

    #[test]
    fn metrics_only_output_still_separates_multiple_crates() {
        let crates = vec![
            create_test_crate("first", "1.0.0", None),
            create_test_crate("second", "1.0.0", None),
        ];
        let mode = ConsoleOutputMode {
            appraisal: false,
            reasons: false,
            metrics: true,
        };
        let mut output = String::new();

        generate(&crates, false, &mode, &mut output).unwrap();

        assert_eq!(output.matches("═══════════════════════════════════════").count(), 1);
    }

    #[test]
    fn wrap_text_resets_display_width_when_starting_a_shorter_continuation() {
        assert_eq!(
            wrap_text("something a bb ccc dd eee", 12, 2),
            ["something", "  a bb ccc", "  dd eee"]
        );
    }

    #[test]
    fn wrap_text_indents_every_continuation_after_the_first_line() {
        assert_eq!(
            wrap_text("aaaaa bbbbb ccccc ddddd", 11, 2),
            vec!["aaaaa".to_owned(), "  bbbbb".to_owned(), "  ccccc".to_owned(), "  ddddd".to_owned()]
        );
    }

    #[test]
    fn category_heading_write_failure_is_returned() {
        struct FailOnCategory;

        impl Write for FailOnCategory {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                if s == "Metadata" { Err(core::fmt::Error) } else { Ok(()) }
            }
        }

        let crates = vec![create_test_crate("test", "1.0.0", None)];
        let mode = ConsoleOutputMode {
            appraisal: false,
            reasons: false,
            metrics: true,
        };
        assert!(generate(&crates, false, &mode, &mut FailOnCategory).is_err());
    }
}
