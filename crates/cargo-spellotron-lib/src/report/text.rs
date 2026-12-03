// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::iter;
use core::ops::Range;
use std::collections::BTreeMap;
use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::Span;
use owo_colors::{OwoColorize as _, Style};
use unicode_width::UnicodeWidthStr;

use crate::host::Host;
use crate::report::{FileFindings, Finding, FindingReason, Reporter, Summary, sanitize};

/// The presentation a person reads: the offending line, with the word underlined beneath it.
///
/// The shape is deliberately the one `rustc` uses. Someone running this tool has spent years
/// reading compiler output, and a report they can read without learning anything new is worth more
/// than one that is arguably tidier.
#[derive(Debug, Default)]
pub struct TextReporter {
    /// Whether anything has been printed, so that files can be separated without a leading blank.
    printed: bool,

    /// Spelling and typo findings, grouped for the end-of-run frequency table.
    misspellings: BTreeMap<String, MisspellingTally>,
}

#[derive(Debug)]
struct MisspellingTally {
    occurrences: usize,
    first_file: Utf8PathBuf,
}

impl TextReporter {
    /// A reporter that has not printed anything yet.
    // #[gamma::skip(fn_value.default, tag = "equivalent", reason = "The body is already Self::default(), so replacing it with Default::default() builds the same value.")]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn file_without_advice(&mut self, host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()> {
        self.write_file(host, file, false)
    }

    fn write_file(&mut self, host: &mut dyn Host, file: &FileFindings<'_>, show_advice: bool) -> io::Result<()> {
        if
        // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Without the empty-findings fast return, only palette/index/width bookkeeping executes and the findings loop is empty. printed, tallies, output and returned result are unchanged.")]
        file.findings.is_empty() {
            return Ok(());
        }

        let palette = Palette::for_host(host);
        let index = &file.line_index;
        let width = index.line_count().to_string().len();

        for finding in file.findings {
            if matches!(finding.reason(), FindingReason::Unknown | FindingReason::Correction) {
                let tally = self
                    .misspellings
                    .entry(finding.word().to_owned())
                    .or_insert_with(|| MisspellingTally {
                        occurrences: 0,
                        first_file: file.path.to_owned(),
                    });
                tally.occurrences += 1;
            }

            let span = finding.span();
            let location = index.locate(span.start);
            let separator = if self.printed { "\n" } else { "" };

            let suggestions: Vec<&str> = finding.suggestions().collect();

            let (heading, complaint, advice) = describe(finding, &suggestions);
            let advice = if show_advice { advice.as_str() } else { "" };

            writeln!(host.out(), "{separator}{}: {complaint}", heading.style(palette.heading))?;

            writeln!(
                host.out(),
                "{:width$}{} {}",
                "",
                "-->".style(palette.gutter),
                format_args!(
                    "{}:{}:{}",
                    sanitize::text(file.path.as_str(), false),
                    location.line,
                    location.column
                )
                .style(palette.location),
            )?;

            draw(
                host,
                &palette,
                &Underlined {
                    width,
                    line: location.line,
                    located: index.line_text(location.line).zip(index.line_range(location.line)),
                    source: file.source,
                    span,
                    advice,
                },
            )?;

            self.printed = true;
        }

        Ok(())
    }
}

/// The styles used, so that turning color off is one decision rather than one per write.
struct Palette {
    heading: Style,
    location: Style,
    underline: Style,
    suggestion: Style,
    gutter: Style,
}

impl Palette {
    /// The palette for a host, which is plain when color is off.
    fn for_host(host: &dyn Host) -> Self {
        if host.use_color() {
            Self {
                heading: Style::new().red().bold(),
                location: Style::new().cyan(),
                underline: Style::new().red().bold(),
                suggestion: Style::new().green(),
                gutter: Style::new().blue(),
            }
        } else {
            Self {
                heading: Style::new(),
                location: Style::new(),
                underline: Style::new(),
                suggestion: Style::new(),
                gutter: Style::new(),
            }
        }
    }
}

impl Reporter for TextReporter {
    fn file(&mut self, host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()> {
        self.write_file(host, file, true)
    }

    fn failure(&mut self, host: &mut dyn Host, path: &Utf8Path, message: &str) -> io::Result<()> {
        let palette = Palette::for_host(host);

        writeln!(
            host.err(),
            "{}: {}: {}",
            "warning".style(palette.heading),
            sanitize::text(path.as_str(), false),
            sanitize::text(message, false)
        )
    }

    fn finish(&mut self, host: &mut dyn Host, summary: Summary) -> io::Result<()> {
        let palette = Palette::for_host(host);
        let files = plural(summary.files_checked, "file");

        if summary.is_clean() {
            if summary.files_failed > 0 {
                return writeln!(
                    host.out(),
                    "checked {} {files}, found no misspellings; {} could not be checked",
                    summary.files_checked,
                    summary.files_failed
                );
            }
            return writeln!(host.out(), "checked {} {files}, found no misspellings", summary.files_checked);
        }

        let found = plural(summary.findings, "misspelling");
        let affected = plural(summary.files_with_findings, "file");

        write!(
            host.out(),
            "\n{}: {} {found} in {} {affected} (checked {})",
            "summary".style(palette.heading),
            summary.findings,
            summary.files_with_findings,
            summary.files_checked
        )?;
        if summary.files_failed > 0 {
            write!(host.out(), "; {} could not be checked", summary.files_failed)?;
        }
        writeln!(host.out())?;
        self.frequent_misspellings(host, &palette)
    }
}

impl TextReporter {
    fn frequent_misspellings(&self, host: &mut dyn Host, palette: &Palette) -> io::Result<()> {
        let mut frequent: Vec<_> = self.misspellings.iter().filter(|(_word, tally)| tally.occurrences > 2).collect();
        frequent.sort_unstable_by(|(left_word, left), (right_word, right)| {
            right.occurrences.cmp(&left.occurrences).then_with(|| left_word.cmp(right_word))
        });

        if frequent.is_empty() {
            return Ok(());
        }

        let rows: Vec<_> = frequent
            .into_iter()
            .map(|(word, tally)| {
                (
                    format!("`{}`", sanitize::text(word, false)),
                    tally.occurrences.to_string(),
                    sanitize::text(tally.first_file.as_str(), false),
                )
            })
            .collect();
        let word_width = rows
            .iter()
            .map(|(word, _, _)| UnicodeWidthStr::width(word.as_str()))
            .max()
            .unwrap_or_default()
            .max("Word".len());
        let occurrences_width = rows
            .iter()
            .map(|(_, occurrences, _)| occurrences.len())
            .max()
            .unwrap_or_default()
            .max("Occurrences".len());
        let file_width = rows
            .iter()
            .map(|(_, _, file)| UnicodeWidthStr::width(file.as_str()))
            .max()
            .unwrap_or_default()
            .max("First file".len());

        writeln!(host.out(), "\n{}", "Frequent Misspellings".style(palette.heading))?;
        writeln!(host.out())?;
        writeln!(
            host.out(),
            "Word{} | Occurrences | First file",
            " ".repeat(word_width - "Word".len())
        )?;
        writeln!(
            host.out(),
            "{}-+-{}-+-{}",
            "-".repeat(word_width),
            "-".repeat(occurrences_width),
            "-".repeat(file_width)
        )?;
        for (word, occurrences, file) in rows {
            writeln!(
                host.out(),
                "{word}{} | {}{occurrences} | {file}",
                " ".repeat(word_width - UnicodeWidthStr::width(word.as_str())),
                " ".repeat(occurrences_width - occurrences.len())
            )?;
        }

        Ok(())
    }
}

/// The plural of `word` when there are `count` of them.
fn plural(count: usize, word: &str) -> String {
    if count == 1 { word.to_owned() } else { format!("{word}s") }
}

/// The heading, the complaint, and the advice a finding is drawn with.
///
/// The reasons a finding is reported for are as many different mistakes, and blurring them under
/// one message teaches the wrong fix: a configured replacement is not something the reader mistyped, and calling a
/// word the checker plainly knows "not in the dictionary" invites adding it to a word list, the one
/// fix that makes the problem permanent. Each reason is worded so the reader can tell a guess from a
/// fact and knows whose decision the finding reflects.
fn describe(finding: &Finding, suggestions: &[&str]) -> (&'static str, String, String) {
    let word = sanitize::text(finding.word(), false);
    let reason = finding.reason();

    let (complaint, advice) = match reason {
        FindingReason::Unknown => (format!("`{word}` is not in the dictionary"), guesses(suggestions)),
        FindingReason::Capitalization => {
            let expected = sanitize::text(finding.expected().unwrap_or_default(), false);
            (format!("`{word}` is written `{expected}`"), format!("write: {expected}"))
        }
        FindingReason::Replacement => {
            let expected = sanitize::text(finding.expected().unwrap_or_default(), false);
            (format!("use `{expected}` instead of `{word}`"), String::new())
        }
        FindingReason::Correction => finding.expected().map_or_else(
            || {
                (
                    format!("`{word}` is a known misspelling"),
                    format!("did you mean one of: {}", suggestions.join(", ")),
                )
            },
            |correction| {
                let correction = sanitize::text(correction, false);
                (
                    format!("`{word}` is a known misspelling of `{correction}`"),
                    format!("write: {correction}"),
                )
            },
        ),
        FindingReason::Forbidden => (
            format!("`{word}` is forbidden by this project"),
            String::from("this word may not be used; there is no automatic fix"),
        ),
        FindingReason::Variant => (
            format!("`{word}` is one of two spellings this project uses, and the one it uses less"),
            sanitize::text(finding.note().unwrap_or_default(), false),
        ),
        FindingReason::Link => (format!("`{word}` is a link to a file that does not exist"), guesses(suggestions)),
        FindingReason::Anchor => (
            format!("`{word}` is a link to an anchor that file does not have"),
            guesses(suggestions),
        ),
    };

    (reason.name(), complaint, advice)
}

/// The advice for a word with only guesses behind it: the near-misses, or an admission there are
/// none rather than an empty list a reader would take for a bug.
fn guesses(suggestions: &[&str]) -> String {
    if suggestions.is_empty() {
        String::from("no suggestions")
    } else {
        format!(
            "did you mean: {}",
            suggestions
                .iter()
                .map(|suggestion| sanitize::text(suggestion, false))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// A finding, as it is about to be drawn beneath its location.
struct Underlined<'a> {
    /// How wide the line-number column is.
    width: usize,

    /// The line the misspelled word is on.
    line: usize,

    /// That line's text and byte range, if the index can produce them.
    located: Option<(&'a str, Range<usize>)>,

    /// The whole file, which the underline is measured against.
    source: &'a str,

    /// Where the misspelled word is.
    span: Span,

    /// What to say about it.
    advice: &'a str,
}

/// Draws the offending line, with the word underlined and the advice beside it.
///
/// The line arrives as an argument rather than being looked up here, so that the case where the
/// index cannot produce one can be tested. An ordinary run does not reach it — the line number came
/// from the same index — but the answer matters: a finding still has to be reported, and reporting
/// it without the source line is better than reporting nothing.
fn draw(host: &mut dyn Host, palette: &Palette, finding: &Underlined<'_>) -> io::Result<()> {
    let width = finding.width;
    let advice = finding.advice;

    let Some((text, range)) = finding.located.clone() else {
        return writeln!(host.out(), "{:width$} = {advice}", "");
    };

    let bar = "|".style(palette.gutter);

    writeln!(host.out(), "{:width$} {bar}", "")?;
    let text = sanitize::text(text, true);
    writeln!(host.out(), "{:width$} {bar} {text}", finding.line)?;

    // The underline is measured in terminal cells. Tabs are echoed so the terminal applies its own
    // tab stops; combining marks take no cells and wide characters take two.
    let before = finding
        .source
        .get(range.start..finding.span.start.max(range.start).min(range.end))
        .unwrap_or_default();
    let before = sanitize::text(before, true);
    let mut lead = String::new();
    for chunk in before.split_inclusive('\t') {
        if let Some(text) = chunk.strip_suffix('\t') {
            lead.extend(iter::repeat_n(' ', UnicodeWidthStr::width(text)));
            lead.push('\t');
        } else {
            lead.extend(iter::repeat_n(' ', UnicodeWidthStr::width(chunk)));
        }
    }

    let caret_count = finding
        .span
        .slice(finding.source)
        .map_or(1, |word| UnicodeWidthStr::width(sanitize::text(word, true).as_str()).max(1));
    let carets = "^".repeat(caret_count);

    writeln!(
        host.out(),
        "{:width$} {bar} {lead}{} {}",
        "",
        carets.style(palette.underline),
        advice.style(palette.suggestion)
    )
}

#[cfg(test)]
mod tests {
    use core::slice::from_ref;
    use std::io::{self, ErrorKind};

    use camino::Utf8Path;
    use cargo_spellotron_engine::{Misspelling, SegmentKind, Span};

    use super::{Palette, TextReporter, Underlined, draw};
    use crate::host::{BrokenHost, BufferHost};
    use crate::links::LinkFinding;
    use crate::report::{FileFindings, Finding, Reporter as _, Summary};
    use crate::variants::VariantFinding;

    const SOURCE: &str = "fn main() {\n    // a mispelled word\n}\n";

    fn finding(word: &str, start: usize, suggestions: &[&str]) -> Finding {
        let suggestions: Vec<String> = suggestions.iter().map(|text| (*text).to_owned()).collect();

        Finding::spelling(
            SegmentKind::Comment,
            Misspelling::new(word, Span::new(start, start + word.len()), &suggestions),
        )
    }

    fn report(host: &mut BufferHost, source: &str, findings: &[Finding]) {
        let mut reporter = TextReporter::new();

        reporter
            .file(host, &FileFindings::new(Utf8Path::new("src/main.rs"), source, findings))
            .expect("written");
    }

    /// The whole report for `findings`, so that a test can say where it wants the output to break.
    fn rendered(source: &str, findings: &[Finding]) -> String {
        let mut host = BufferHost::new();

        report(&mut host, source, findings);

        host.output().to_owned()
    }

    /// Reports `findings` to a host that stops accepting output after `bytes`.
    fn report_to_broken(bytes: usize, source: &str, findings: &[Finding]) -> io::Error {
        let mut host = BrokenHost::after(bytes);
        let mut reporter = TextReporter::new();

        reporter
            .file(&mut host, &FileFindings::new(Utf8Path::new("src/main.rs"), source, findings))
            .expect_err("the stream is closed")
    }

    #[test]
    fn regression_findings_have_exactly_one_blank_separator_and_no_leading_blank() {
        let item = finding("bad", 0, &[]);
        let once = rendered("bad", from_ref(&item));
        let twice = rendered("bad", &[item.clone(), item]);
        assert_eq!(twice, format!("{once}\n{once}"));
        assert!(once.starts_with("spelling:"));
    }

    #[test]
    fn regression_summary_suffixes_and_newlines_propagate_every_output_failure() {
        for failed in [0, 2] {
            let summary = Summary {
                files_checked: 3,
                files_with_findings: 1,
                findings: 4,
                files_failed: failed,
            };
            let expected = if failed == 0 {
                "\nsummary: 4 misspellings in 1 file (checked 3)\n"
            } else {
                "\nsummary: 4 misspellings in 1 file (checked 3); 2 could not be checked\n"
            };
            let mut host = BufferHost::new();
            TextReporter::new().finish(&mut host, summary).expect("summary");
            assert_eq!(host.output(), expected);
            for cutoff in 0..expected.len() {
                let error = TextReporter::new()
                    .finish(&mut BrokenHost::after(cutoff), summary)
                    .expect_err("closed summary output");
                assert_eq!(error.kind(), ErrorKind::BrokenPipe, "cutoff {cutoff}");
            }
        }
    }

    #[test]
    fn regression_description_controls_are_inert_in_words_expected_forms_and_advice() {
        let span = Span::new(0, 3);
        for (misspelling, expected) in [
            (
                Misspelling::new("a\tb", span, &[]),
                ("spelling", "`a\\u{0009}b` is not in the dictionary", "no suggestions"),
            ),
            (
                Misspelling::miscapitalized("bad", span, "A\tB"),
                ("capitalization", "`bad` is written `A\\u{0009}B`", "write: A\\u{0009}B"),
            ),
            (
                Misspelling::flagged("bad", span, "A\tB"),
                ("replace", "use `A\\u{0009}B` instead of `bad`", ""),
            ),
            (
                Misspelling::corrected("bad", span, &[String::from("A\tB")]),
                ("typo", "`bad` is a known misspelling of `A\\u{0009}B`", "write: A\\u{0009}B"),
            ),
            (
                Misspelling::forbidden("bad", span),
                (
                    "forbidden",
                    "`bad` is forbidden by this project",
                    "this word may not be used; there is no automatic fix",
                ),
            ),
        ] {
            let finding = Finding::spelling(SegmentKind::Prose, misspelling);
            let (heading, complaint, advice) = super::describe(&finding, &[]);
            assert_eq!((heading, complaint.as_str(), advice.as_str()), expected);
        }
    }

    #[test]
    fn regression_frequency_rows_sort_by_count_then_word_and_align_escaped_display_widths() {
        let mut reporter = TextReporter::new();
        let mut host = BufferHost::new();
        for (word, count) in [("a\tb", 3), ("zlonger", 4), ("beta", 3)] {
            let findings: Vec<_> = (0..count).map(|_| finding(word, 0, &[])).collect();
            reporter
                .file(&mut host, &FileFindings::new(Utf8Path::new("source\tfile"), word, &findings))
                .expect("findings");
        }
        let mut table = BufferHost::new();
        reporter
            .frequent_misspellings(&mut table, &Palette::for_host(&host))
            .expect("table");
        let lines: Vec<_> = table.output().lines().filter(|line| line.starts_with('`')).collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("`zlonger`"));
        assert!(lines[1].starts_with("`a\\u{0009}b`"));
        assert!(lines[2].starts_with("`beta`"));
        let delimiters: Vec<_> = lines.iter().map(|line| line.find(" | ").expect("column delimiter")).collect();
        assert!(delimiters.iter().all(|position| *position == delimiters[0]), "{lines:?}");
        assert!(!table.output().contains('\t'));
        assert!(lines.iter().all(|line| line.ends_with("source\\u{0009}file")), "{lines:?}");
    }

    #[test]
    fn regression_tab_prefix_padding_is_preserved_and_snippet_write_errors_are_returned() {
        let source = "界x\tbad";
        let findings = [finding("bad", "界x\t".len(), &[])];
        let output = rendered(source, &findings);
        assert!(output.lines().any(|line| line == "  |    \t^^^ no suggestions"), "{output:?}");
        for cutoff in 0..output.len() {
            assert_eq!(
                report_to_broken(cutoff, source, &findings).kind(),
                ErrorKind::BrokenPipe,
                "cutoff {cutoff}"
            );
        }
    }

    #[test]
    fn output_that_stops_after_the_heading_is_reported_rather_than_swallowed() {
        // `spellotron check | head` closes the pipe partway through a finding every time it is
        // run. The write that fails has to be the one the run ends on, not one nobody looks at.
        let findings = [finding("mispelled", 21, &["misspelled"])];
        let full = rendered(SOURCE, &findings);
        let heading = full.find('\n').expect("the heading ends the first line") + 1;

        let error = report_to_broken(heading, SOURCE, &findings);

        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn output_that_stops_before_the_underline_is_reported_rather_than_swallowed() {
        let findings = [finding("mispelled", 21, &["misspelled"])];
        let full = rendered(SOURCE, &findings);
        let caret = full.find('^').expect("the underline is drawn");
        let start_of_underline = full.get(..caret).and_then(|before| before.rfind('\n')).map_or(0, |end| end + 1);

        let error = report_to_broken(start_of_underline, SOURCE, &findings);

        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_finding_names_the_word_the_file_and_the_position() {
        let mut host = BufferHost::new();

        report(&mut host, SOURCE, &[finding("mispelled", 21, &["misspelled"])]);

        assert_eq!(
            host.output(),
            "spelling: `mispelled` is not in the dictionary\n --> src/main.rs:2:10\n  |\n2 |     // a mispelled word\n  |          ^^^^^^^^^ did you mean: misspelled\n"
        );
    }

    #[test]
    fn a_capitalization_finding_says_so_rather_than_blaming_the_dictionary() {
        let source = "fn main() {\n    // the github page\n}\n";
        let mut host = BufferHost::new();

        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::miscapitalized("github", Span::new(23, 29), "GitHub"),
        );

        report(&mut host, source, &[finding]);

        let output = host.output();
        assert!(output.contains("capitalization: `github` is written `GitHub`"), "{output}");
        assert!(output.contains("write: GitHub"), "{output}");
        assert!(!output.contains("not in the dictionary"), "{output}");
        assert!(!output.contains("did you mean"), "{output}");
    }

    #[test]
    fn a_broken_link_is_reported_as_a_link_rather_than_as_a_word() {
        let source = "See [the manual](docs/MANUAL.md).\n";
        let mut host = BufferHost::new();

        let finding = Finding::link(LinkFinding::missing_target(
            "docs/MANUAL.md",
            Span::new(17, 31),
            vec![String::from("MANUAL.md")],
        ));

        report(&mut host, source, &[finding]);

        let output = host.output();
        assert!(
            output.contains("link: `docs/MANUAL.md` is a link to a file that does not exist"),
            "{output}"
        );
        assert!(output.contains("did you mean: MANUAL.md"), "{output}");
    }

    #[test]
    fn a_word_spelled_two_ways_says_which_spelling_the_project_uses_more() {
        let source = "The catalogue is rebuilt.\n";
        let mut host = BufferHost::new();

        let finding = Finding::variant(
            SegmentKind::Prose,
            VariantFinding::new(
                "catalogue",
                Span::new(4, 13),
                "catalog",
                String::from("the project writes `catalog` 37 times, first at src/lib.rs:4"),
            ),
        );

        report(&mut host, source, &[finding]);

        let output = host.output();
        assert!(
            output.contains("variant: `catalogue` is one of two spellings this project uses, and the one it uses less"),
            "{output}"
        );
        assert!(
            output.contains("the project writes `catalog` 37 times, first at src/lib.rs:4"),
            "{output}"
        );
    }

    #[test]
    fn a_dangling_anchor_says_the_file_is_there_and_the_anchor_is_not() {
        let source = "See [word lists](docs/CONFIG.md#word-list).\n";
        let mut host = BufferHost::new();

        let finding = Finding::link(LinkFinding::missing_anchor(
            "docs/CONFIG.md#word-list",
            Span::new(17, 41),
            Vec::new(),
        ));

        report(&mut host, source, &[finding]);

        let output = host.output();
        assert!(
            output.contains("anchor: `docs/CONFIG.md#word-list` is a link to an anchor that file does not have"),
            "{output}"
        );
        assert!(output.contains("no suggestions"), "{output}");
    }

    #[test]
    fn a_replacement_names_what_to_use_instead() {
        let source = "fn main() {\n    // the whitelist file\n}\n";
        let mut host = BufferHost::new();

        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::flagged("whitelist", Span::new(23, 32), "allowlist"),
        );

        report(&mut host, source, &[finding]);

        let output = host.output();
        assert!(output.contains("replace: use `allowlist` instead of `whitelist`"), "{output}");
        assert!(!output.contains("not in the dictionary"), "{output}");
        assert!(!output.contains("did you mean"), "{output}");
    }

    #[test]
    fn a_forbidden_term_says_it_is_forbidden_and_offers_no_fix() {
        let source = "fn main() {\n    // the master branch\n}\n";
        let mut host = BufferHost::new();

        let finding = Finding::spelling(SegmentKind::Comment, Misspelling::forbidden("master", Span::new(23, 29)));

        report(&mut host, source, &[finding]);

        let output = host.output();
        assert!(output.contains("forbidden: `master` is forbidden by this project"), "{output}");
        assert!(!output.contains("not in the dictionary"), "{output}");
        assert!(!output.contains("did you mean"), "{output}");
    }

    #[test]
    fn a_known_misspelling_names_the_correction_it_is_a_misspelling_of() {
        let source = "fn main() {\n    // recieve it\n}\n";
        let mut host = BufferHost::new();

        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::corrected("recieve", Span::new(19, 26), &[String::from("receive")]),
        );

        report(&mut host, source, &[finding]);

        let output = host.output();
        assert!(output.contains("typo: `recieve` is a known misspelling of `receive`"), "{output}");
        assert!(output.contains("write: receive"), "{output}");
        assert!(!output.contains("not in the dictionary"), "{output}");
    }

    #[test]
    fn a_known_misspelling_of_two_words_offers_both_and_chooses_neither() {
        let source = "fn main() {\n    // aache here\n}\n";
        let mut host = BufferHost::new();

        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::corrected("aache", Span::new(19, 24), &[String::from("ache"), String::from("cache")]),
        );

        report(&mut host, source, &[finding]);

        let output = host.output();
        assert!(output.contains("typo: `aache` is a known misspelling"), "{output}");
        assert!(output.contains("did you mean one of: ache, cache"), "{output}");
        assert!(!output.contains("known misspelling of"), "{output}");
    }

    #[test]
    fn a_finding_shows_the_offending_line() {
        let mut host = BufferHost::new();

        report(&mut host, SOURCE, &[finding("mispelled", 21, &["misspelled"])]);

        assert!(host.output().contains("// a mispelled word"), "{}", host.output());
    }

    #[test]
    fn the_underline_sits_under_the_word() {
        let mut host = BufferHost::new();

        report(&mut host, SOURCE, &[finding("mispelled", 21, &["misspelled"])]);

        let output = host.output();
        let snippet = output
            .lines()
            .find(|line| line.contains("// a mispelled"))
            .expect("the snippet is shown");
        let carets = output.lines().find(|line| line.contains('^')).expect("the underline is shown");

        let word_column = snippet.find("mispelled").expect("the word is in the snippet");
        let caret_column = carets.find('^').expect("a caret is in the underline");

        assert_eq!(caret_column, word_column, "\n{snippet}\n{carets}");
        assert_eq!(carets.matches('^').count(), "mispelled".len());
    }

    #[test]
    fn wide_and_combining_characters_use_their_terminal_display_width() {
        for prefix in ["界 ", "e\u{301} ", "👩‍💻 "] {
            let source = format!("{prefix}mispelled\n");
            let start = prefix.len();
            let output = rendered(&source, &[finding("mispelled", start, &[])]);
            let snippet = output
                .lines()
                .find(|line| line.contains(prefix) && line.contains("mispelled"))
                .expect("the snippet is shown");
            let carets = output.lines().find(|line| line.contains('^')).expect("the underline is shown");
            let snippet_prefix = snippet.split_once("mispelled").expect("word").0;
            let caret_prefix = carets.split_once('^').expect("caret").0;

            assert_eq!(
                unicode_width::UnicodeWidthStr::width(snippet_prefix),
                unicode_width::UnicodeWidthStr::width(caret_prefix),
                "\n{snippet}\n{carets}"
            );
        }
    }

    #[test]
    fn source_controls_are_visible_without_moving_a_tab_aligned_underline() {
        let prefix = "\t\u{001B}[31m\u{001B}]52;c;Zm9yZ2Vk\u{0007}\u{202E}";
        let source = format!("{prefix}mispelled\n");
        let output = rendered(&source, &[finding("mispelled", prefix.len(), &[])]);

        assert!(!output.contains('\u{0007}'), "{output:?}");
        assert!(!output.contains('\u{001B}'), "{output:?}");
        assert!(!output.contains('\u{202E}'), "{output:?}");
        assert!(output.contains("\\u{001B}[31m"), "{output}");
        assert!(output.contains("\\u{001B}]52;c;Zm9yZ2Vk\\u{0007}"), "{output}");
        assert!(output.contains("\\u{202E}mispelled"), "{output}");

        let snippet = output
            .lines()
            .find(|line| line.contains("\\u{202E}mispelled"))
            .expect("the sanitized snippet is shown");
        let carets = output.lines().find(|line| line.contains('^')).expect("the underline is shown");
        let snippet_prefix = snippet.split_once("mispelled").expect("word").0;
        let caret_prefix = carets.split_once('^').expect("caret").0;

        assert_eq!(
            unicode_width::UnicodeWidthStr::width(snippet_prefix),
            unicode_width::UnicodeWidthStr::width(caret_prefix),
            "\n{snippet}\n{carets}"
        );
    }

    #[test]
    fn suggestions_are_offered() {
        let mut host = BufferHost::new();

        report(&mut host, SOURCE, &[finding("mispelled", 21, &["misspelled", "dispelled"])]);

        assert!(host.output().contains("did you mean: misspelled, dispelled"), "{}", host.output());
    }

    #[test]
    fn a_word_with_no_suggestions_says_so_rather_than_showing_an_empty_list() {
        let mut host = BufferHost::new();

        report(&mut host, SOURCE, &[finding("mispelled", 21, &[])]);

        assert!(host.output().contains("no suggestions"), "{}", host.output());
    }

    #[test]
    fn a_file_with_nothing_wrong_prints_nothing() {
        let mut host = BufferHost::new();

        report(&mut host, SOURCE, &[]);

        assert_eq!(host.output(), "");
    }

    #[test]
    fn color_is_only_used_when_the_host_allows_it() {
        let mut plain = BufferHost::new();
        report(&mut plain, SOURCE, &[finding("mispelled", 21, &["misspelled"])]);
        assert!(!plain.output().contains('\u{1b}'), "a pipe must not receive escape sequences");

        let mut colored = BufferHost::new().with_color(true);
        report(&mut colored, SOURCE, &[finding("mispelled", 21, &["misspelled"])]);
        assert!(colored.output().contains('\u{1b}'), "a terminal should get color");
    }

    #[test]
    fn a_clean_run_says_what_it_looked_at() {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let summary = Summary {
            files_checked: 12,
            ..Summary::default()
        };

        reporter.finish(&mut host, summary).expect("written");

        assert_eq!(host.output(), "checked 12 files, found no misspellings\n");
    }

    #[test]
    fn incomplete_runs_include_failures_in_clean_and_finding_summaries() {
        let mut clean_host = BufferHost::new();
        TextReporter::new()
            .finish(
                &mut clean_host,
                Summary {
                    files_checked: 2,
                    files_failed: 1,
                    ..Summary::default()
                },
            )
            .expect("written");
        assert_eq!(
            clean_host.output(),
            "checked 2 files, found no misspellings; 1 could not be checked\n"
        );

        let mut findings_host = BufferHost::new();
        TextReporter::new()
            .finish(
                &mut findings_host,
                Summary {
                    files_checked: 2,
                    files_with_findings: 1,
                    findings: 1,
                    files_failed: 1,
                },
            )
            .expect("written");
        assert!(
            findings_host
                .output()
                .contains("1 misspelling in 1 file (checked 2); 1 could not be checked")
        );
    }

    #[test]
    fn a_run_with_findings_counts_them() {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let summary = Summary {
            files_checked: 12,
            files_with_findings: 3,
            findings: 7,
            ..Summary::default()
        };

        reporter.finish(&mut host, summary).expect("written");

        let output = host.output();
        assert!(output.contains("7 misspellings in 3 files (checked 12)"), "{output}");
    }

    #[test]
    fn an_output_failure_while_writing_the_finding_summary_is_propagated() {
        let mut host = BrokenHost::after(0);
        let mut reporter = TextReporter::new();

        let error = reporter
            .finish(
                &mut host,
                Summary {
                    files_checked: 1,
                    files_with_findings: 1,
                    findings: 1,
                    ..Summary::default()
                },
            )
            .expect_err("the summary exceeds the stream");

        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn repeated_spellings_and_typos_are_summarized_with_their_first_file() {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let typo = || {
            Finding::spelling(
                SegmentKind::Comment,
                Misspelling::corrected("recieve", Span::new(0, 7), &[String::from("receive")]),
            )
        };

        for (path, findings) in [
            ("src/first.rs", vec![finding("recieve", 0, &["receive"])]),
            ("src/second.rs", vec![typo(), typo()]),
        ] {
            reporter
                .file(&mut host, &FileFindings::new(Utf8Path::new(path), "recieve", &findings))
                .expect("written");
        }

        reporter
            .finish(
                &mut host,
                Summary {
                    files_checked: 2,
                    files_with_findings: 2,
                    findings: 3,
                    ..Summary::default()
                },
            )
            .expect("written");

        let output = host.output();
        assert!(output.contains("Frequent Misspellings"), "{output}");
        assert!(
            output.contains(
                "Word      | Occurrences | First file\n\
                 ----------+-------------+-------------\n\
                 `recieve` |           3 | src/first.rs"
            ),
            "{output}"
        );
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn frequency_columns_fit_short_words_and_long_counts() {
        let mut reporter = TextReporter::new();
        for (word, occurrences) in [("x", 3), ("y", 100_000_000_000)] {
            let _previous = reporter.misspellings.insert(
                String::from(word),
                super::MisspellingTally {
                    occurrences,
                    first_file: "a.rs".into(),
                },
            );
        }
        let mut host = BufferHost::new();
        reporter
            .frequent_misspellings(&mut host, &Palette::for_host(&BufferHost::new()))
            .expect("table");

        assert_eq!(
            host.output(),
            "\nFrequent Misspellings\n\n\
             Word | Occurrences | First file\n\
             -----+--------------+-----------\n\
             `y`  | 100000000000 | a.rs\n\
             `x`  |            3 | a.rs\n"
        );
    }

    #[test]
    fn a_finding_reported_without_advice_ends_at_its_underline() {
        let mut host = BufferHost::new();
        TextReporter::new()
            .file_without_advice(
                &mut host,
                &FileFindings::new(Utf8Path::new("src/main.rs"), SOURCE, &[finding("mispelled", 21, &["misspelled"])]),
            )
            .expect("written");

        let output = host.output();
        assert!(output.ends_with("^^^^^^^^^ \n"), "{output:?}");
        assert!(!output.contains("did you mean"), "{output}");
    }

    #[test]
    fn equally_frequent_misspellings_are_sorted_by_word() {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let findings = [
            finding("recieve", 0, &["receive"]),
            finding("acheive", 0, &["achieve"]),
            finding("recieve", 0, &["receive"]),
            finding("acheive", 0, &["achieve"]),
            finding("recieve", 0, &["receive"]),
            finding("acheive", 0, &["achieve"]),
        ];

        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("src/main.rs"), "recieve acheive", &findings),
            )
            .expect("written");
        reporter
            .finish(
                &mut host,
                Summary {
                    files_checked: 1,
                    files_with_findings: 1,
                    findings: findings.len(),
                    ..Summary::default()
                },
            )
            .expect("written");

        let output = host.output();
        let achieve = output.find("`acheive` |           3").expect("alphabetically first word");
        let receive = output.find("`recieve` |           3").expect("alphabetically second word");
        assert!(achieve < receive, "{output}");
    }

    #[test]
    fn a_spelling_reported_only_twice_is_not_summarized() {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let findings = [finding("recieve", 0, &["receive"]), finding("recieve", 0, &["receive"])];

        reporter
            .file(&mut host, &FileFindings::new(Utf8Path::new("src/main.rs"), "recieve", &findings))
            .expect("written");
        reporter
            .finish(
                &mut host,
                Summary {
                    files_checked: 1,
                    files_with_findings: 1,
                    findings: 2,
                    ..Summary::default()
                },
            )
            .expect("written");

        assert!(!host.output().contains("Frequent Misspellings"), "{}", host.output());
    }

    #[test]
    fn an_output_failure_while_writing_the_frequency_table_is_propagated() {
        let findings = [
            finding("recieve", 0, &["receive"]),
            finding("recieve", 0, &["receive"]),
            finding("recieve", 0, &["receive"]),
        ];
        let file = FileFindings::new(Utf8Path::new("src/main.rs"), "recieve", &findings);
        let summary = Summary {
            files_checked: 1,
            files_with_findings: 1,
            findings: 3,
            ..Summary::default()
        };

        let mut complete = BufferHost::new();
        let mut reporter = TextReporter::new();
        reporter.file(&mut complete, &file).expect("written");
        reporter.finish(&mut complete, summary).expect("written");
        let cutoff = complete.output().find("`recieve` |           3").expect("table row");

        let mut broken = BrokenHost::after(cutoff);
        let mut reporter = TextReporter::new();
        reporter.file(&mut broken, &file).expect("diagnostics fit");
        let error = reporter.finish(&mut broken, summary).expect_err("the table row exceeds the stream");

        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn replacements_do_not_count_as_misspellings() {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let findings = [
            Finding::spelling(
                SegmentKind::Comment,
                Misspelling::flagged("whitelist", Span::new(0, 9), "allowlist"),
            ),
            Finding::spelling(
                SegmentKind::Comment,
                Misspelling::flagged("whitelist", Span::new(0, 9), "allowlist"),
            ),
            Finding::spelling(
                SegmentKind::Comment,
                Misspelling::flagged("whitelist", Span::new(0, 9), "allowlist"),
            ),
        ];

        reporter
            .file(&mut host, &FileFindings::new(Utf8Path::new("src/main.rs"), "whitelist", &findings))
            .expect("written");
        reporter
            .finish(
                &mut host,
                Summary {
                    files_checked: 1,
                    files_with_findings: 1,
                    findings: 3,
                    ..Summary::default()
                },
            )
            .expect("written");

        assert!(!host.output().contains("Frequent Misspellings"), "{}", host.output());
    }

    #[test]
    fn one_of_something_is_not_pluralised() {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let summary = Summary {
            files_checked: 1,
            files_with_findings: 1,
            findings: 1,
            ..Summary::default()
        };

        reporter.finish(&mut host, summary).expect("written");

        assert!(host.output().contains("1 misspelling in 1 file"), "{}", host.output());
    }

    #[test]
    fn a_file_that_could_not_be_read_is_a_warning_on_the_error_stream() {
        // A run over a thousand files must not be abandoned because one of them is unreadable, and
        // the complaint must not land in the middle of results being piped somewhere.
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        reporter
            .failure(&mut host, Utf8Path::new("src/broken.rs"), "stream did not contain valid UTF-8")
            .expect("written");

        assert_eq!(host.output(), "");
        assert!(host.errors().contains("src/broken.rs"), "{}", host.errors());
    }

    #[test]
    fn a_position_beyond_the_file_still_reports_something_useful() {
        // Offsets come from the extractor, so this should not happen; if it ever does, the tool
        // must say what it found rather than panicking on a slice.
        let mut host = BufferHost::new();

        report(&mut host, "short\n", &[finding("nonsense", 9_000, &[])]);

        assert!(host.output().contains("`nonsense`"), "{}", host.output());
    }

    #[test]
    fn a_line_with_a_tab_keeps_the_underline_aligned() {
        // Tabs are echoed rather than replaced with a fixed number of spaces, so the underline
        // lands correctly whatever tab width the terminal uses.
        let source = "\t// mispelled\n";
        let mut host = BufferHost::new();

        report(&mut host, source, &[finding("mispelled", 4, &[])]);

        let output = host.output();
        let carets = output.lines().find(|line| line.contains('^')).expect("the underline is shown");

        assert!(carets.contains('\t'), "the leader must reproduce the tab: {carets:?}");
    }

    #[test]
    fn a_finding_whose_line_cannot_be_found_is_still_reported() {
        // The line number a report draws comes from the same index it then asks for the text, so a
        // run cannot reach this. What it decides is what happens if that ever stops being true:
        // the finding is still worth telling someone about, without the line it sits on.
        let mut host = BufferHost::new();
        let palette = Palette::for_host(&host);

        draw(
            &mut host,
            &palette,
            &Underlined {
                width: 2,
                line: 7,
                located: None,
                source: "the wrold\n",
                span: Span::new(4, 9),
                advice: "did you mean: world",
            },
        )
        .expect("a buffer accepts everything");

        assert_eq!(host.output(), "   = did you mean: world\n");
    }

    fn drawn(source: &str, span: Span) -> String {
        let mut host = BufferHost::new();
        let palette = Palette::for_host(&host);
        draw(
            &mut host,
            &palette,
            &Underlined {
                width: 1,
                line: 1,
                located: Some((source, 0..source.len())),
                source,
                span,
                advice: "x",
            },
        )
        .expect("a buffer accepts everything");
        host.output().to_owned()
    }

    #[test]
    fn the_underline_lead_and_caret_count_are_exact() {
        assert_eq!(drawn("ab bad", Span::new(3, 6)), "  |\n1 | ab bad\n  |    ^^^ x\n");
        assert_eq!(drawn("ab", Span::new(5, 9)), "  |\n1 | ab\n  |   ^ x\n");
        assert_eq!(drawn("a\u{301}", Span::new(1, 3)), "  |\n1 | a\u{301}\n  |  ^ x\n");
        assert_eq!(drawn("a\tb", Span::new(0, 3)), "  |\n1 | a\tb\n  | ^^^ x\n");
    }

    #[test]
    fn variant_advice_makes_tabs_visible() {
        let finding = Finding::variant(
            SegmentKind::Prose,
            VariantFinding::new("colour", Span::new(0, 6), "color", String::from("a\tb")),
        );
        let (_heading, _complaint, advice) = super::describe(&finding, &[]);
        assert_eq!(advice, r"a\u{0009}b");
    }

    #[test]
    fn the_frequency_table_is_as_wide_as_its_longest_first_file_and_reports_truncation() {
        let mut reporter = TextReporter::new();
        for (word, occurrences, first_file) in [("x", 4, "src/short.rs"), ("y", 3, "src/longer/x.rs")] {
            let _previous = reporter.misspellings.insert(
                String::from(word),
                super::MisspellingTally {
                    occurrences,
                    first_file: first_file.into(),
                },
            );
        }
        let palette = Palette::for_host(&BufferHost::new());
        let mut host = BufferHost::new();
        reporter.frequent_misspellings(&mut host, &palette).expect("table");

        let expected = "\nFrequent Misspellings\n\n\
                        Word | Occurrences | First file\n\
                        -----+-------------+----------------\n\
                        `x`  |           4 | src/short.rs\n\
                        `y`  |           3 | src/longer/x.rs\n";
        assert_eq!(host.output(), expected);

        for cutoff in 0..expected.len() {
            let error = reporter
                .frequent_misspellings(&mut BrokenHost::after(cutoff), &palette)
                .expect_err("a truncated table is a failure");
            assert_eq!(error.kind(), ErrorKind::BrokenPipe, "cutoff {cutoff}");
        }
    }
}
