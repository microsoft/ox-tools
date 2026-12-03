// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};

use crate::host::Host;
use crate::path;
use crate::profile::relative_to;
use crate::report::location::LineIndex;
use crate::report::spool::Spool;
use crate::report::{FileFindings, Finding, FindingReason, Reporter, Summary, sanitize};

/// The presentation a CI test-report viewer reads: one `JUnit` XML document describing the whole run.
///
/// Jenkins, GitLab, Azure DevOps, and most generic dashboards discover and retain `JUnit` XML without
/// a custom adapter, mapping each checked file to a test suite and each finding to a failed test
/// case. A file that could not be checked becomes an errored case rather than a failure, because it
/// is a fault in the run rather than a fact about the file, and a file with nothing wrong becomes a
/// single passing case so the suite is counted at all.
///
/// Suites are encoded into a bounded-memory spool as files arrive, then rendered into the one final
/// document in source order, so a run over a very large tree does not have to hold every suite in
/// memory at once.
#[derive(Debug)]
pub struct JUnitReporter {
    /// The directory the suite names are relative to.
    root: Utf8PathBuf,

    suites: Spool,

    /// The suite being assembled, kept until the next file so that the filename check and the
    /// content check of one path land in one suite rather than two.
    pending: Option<PendingSuite>,

    tests: usize,
    failures: usize,
    errors: usize,
}

/// A suite under construction, before it is committed to the spool.
#[derive(Debug)]
struct PendingSuite {
    path: Utf8PathBuf,
    name: String,
    cases: Vec<JUnitCase>,
}

impl JUnitReporter {
    /// A reporter that names suites relative to `root` and has gathered nothing yet.
    #[must_use]
    pub const fn new(root: Utf8PathBuf) -> Self {
        Self {
            root,
            suites: Spool::new(),
            pending: None,
            tests: 0,
            failures: 0,
            errors: 0,
        }
    }

    #[cfg(test)]
    const fn for_spool_failure(root: Utf8PathBuf, sync_before_read: bool) -> Self {
        Self {
            root,
            suites: Spool::for_failure_test(1, sync_before_read),
            pending: None,
            tests: 0,
            failures: 0,
            errors: 0,
        }
    }

    #[cfg(test)]
    const fn for_spill(root: Utf8PathBuf) -> Self {
        Self {
            root,
            suites: Spool::for_failure_test(1, false),
            pending: None,
            tests: 0,
            failures: 0,
            errors: 0,
        }
    }

    /// The suite name a path is reported under: repository-relative and portable.
    fn suite_name(&self, path: &Utf8Path) -> String {
        path::portable(&relative_to(&self.root, path))
    }

    /// Starts, or continues, the suite for `path`, committing any different suite first.
    fn suite_for(&mut self, path: &Utf8Path) -> io::Result<&mut PendingSuite> {
        if self.pending.as_ref().is_some_and(|pending| pending.path != path) {
            self.commit()?;
        }

        if self.pending.is_none() {
            let name = self.suite_name(path);
            self.pending = Some(PendingSuite {
                path: path.to_owned(),
                name,
                cases: Vec::new(),
            });
        }

        Ok(self.pending.as_mut().expect("the pending suite was just established"))
    }

    /// Commits the pending suite to the spool, if there is one.
    fn commit(&mut self) -> io::Result<()> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };

        let failures = pending.cases.iter().filter(|case| case.outcome == Outcome::Failure).count();
        let errors = pending.cases.iter().filter(|case| case.outcome == Outcome::Error).count();

        // A suite with nothing wrong is still a checked file, so it is reported as one passing case
        // rather than an empty suite a viewer would show as untested.
        let suite = if pending.cases.is_empty() {
            JUnitSuite {
                name: pending.name,
                tests: 1,
                failures: 0,
                errors: 0,
                cases: vec![JUnitCase::passing()],
            }
        } else {
            JUnitSuite {
                name: pending.name,
                tests: pending.cases.len(),
                failures,
                errors,
                cases: pending.cases,
            }
        };

        self.tests += suite.tests;
        self.failures += suite.failures;
        self.errors += suite.errors;

        self.suites.push(&suite)
    }
}

impl Reporter for JUnitReporter {
    fn file(&mut self, _host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()> {
        let index = &file.line_index;
        let cases: Vec<JUnitCase> = file.findings.iter().map(|finding| JUnitCase::finding(finding, index)).collect();

        let suite = self.suite_for(file.path)?;
        suite.cases.extend(cases);

        Ok(())
    }

    fn failure(&mut self, _host: &mut dyn Host, path: &Utf8Path, message: &str) -> io::Result<()> {
        let case = JUnitCase::processing_error(message);
        let suite = self.suite_for(path)?;
        suite.cases.push(case);

        Ok(())
    }

    // #[gamma::skip(parameter.default_shadow, tag = "equivalent", reason = "The JUnit document carries no run summary; its totals come from the committed suites, so the summary parameter is never read.")]
    fn finish(&mut self, host: &mut dyn Host, _summary: Summary) -> io::Result<()> {
        self.commit()?;

        let out = host.out();
        writeln!(out, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
        writeln!(
            out,
            "<testsuites name=\"spellotron\" tests=\"{}\" failures=\"{}\" errors=\"{}\">",
            self.tests, self.failures, self.errors
        )?;

        self.suites.read_all(|entry| {
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Every spooled entry was produced by serializing a JUnitSuite in commit, and the spool replays entries byte-for-byte or fails with its own I/O error, so decoding cannot fail.")]
            let suite: JUnitSuite = serde_json::from_slice(entry).map_err(io::Error::other)?;
            suite.write(out)
        })?;

        writeln!(out, "</testsuites>")
    }
}

/// Whether a case that has something to say is a failure in the file or an error in the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Outcome {
    /// A finding: the file was checked and something in it is wrong.
    Failure,

    /// The file could not be checked at all.
    Error,

    /// The file was checked and nothing is wrong.
    Pass,
}

/// One suite, as it is held in the spool between arriving and being rendered.
#[derive(Debug, Serialize, Deserialize)]
struct JUnitSuite {
    name: String,
    tests: usize,
    failures: usize,
    errors: usize,
    cases: Vec<JUnitCase>,
}

impl JUnitSuite {
    fn write(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(
            out,
            "  <testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" errors=\"{}\" skipped=\"0\" time=\"0\">",
            escape(&self.name),
            self.tests,
            self.failures,
            self.errors
        )?;

        for case in &self.cases {
            case.write(out, &self.name)?;
        }

        writeln!(out, "  </testsuite>")
    }
}

/// One test case: a finding, a processing error, or the single passing case of a clean file.
///
/// The classname is the suite it belongs to rather than a field of its own, so it is supplied when
/// the case is written rather than duplicated into every case.
#[derive(Debug, Serialize, Deserialize)]
struct JUnitCase {
    name: String,
    outcome: Outcome,

    /// The `type` attribute of the nested `<failure>` or `<error>` element.
    #[serde(default, skip_serializing_if = "str::is_empty")]
    kind: String,

    /// The `message` attribute of the nested element.
    #[serde(default, skip_serializing_if = "str::is_empty")]
    message: String,
}

impl JUnitCase {
    fn passing() -> Self {
        Self {
            name: String::from("spelling"),
            outcome: Outcome::Pass,
            kind: String::new(),
            message: String::new(),
        }
    }

    fn finding(finding: &Finding, index: &LineIndex<'_>) -> Self {
        let location = index.locate(finding.span().start);
        let suggestions: Vec<&str> = finding.suggestions().collect();

        Self {
            name: format!("{} ({}:{})", finding.word(), location.line, location.column),
            outcome: Outcome::Failure,
            kind: finding.reason().name().to_owned(),
            message: describe(finding, &suggestions),
        }
    }

    fn processing_error(message: &str) -> Self {
        Self {
            name: String::from("check"),
            outcome: Outcome::Error,
            kind: String::from("processing"),
            message: format!("could not be checked: {message}"),
        }
    }

    fn write(&self, out: &mut dyn io::Write, classname: &str) -> io::Result<()> {
        let element = match self.outcome {
            Outcome::Failure => "failure",
            Outcome::Error => "error",
            Outcome::Pass => {
                return writeln!(
                    out,
                    "    <testcase name=\"{}\" classname=\"{}\" time=\"0\"/>",
                    escape(&self.name),
                    escape(classname)
                );
            }
        };

        writeln!(
            out,
            "    <testcase name=\"{}\" classname=\"{}\" time=\"0\">",
            escape(&self.name),
            escape(classname)
        )?;
        writeln!(
            out,
            "      <{element} message=\"{}\" type=\"{}\">{}</{element}>",
            escape(&self.message),
            escape(&self.kind),
            escape(&self.message)
        )?;
        writeln!(out, "    </testcase>")
    }
}

/// The message a finding is reported with, worded for its reason.
///
/// The same distinctions the console and annotation formats draw: a configured replacement is a
/// policy the project chose, a forbidden term names no substitute, and a known misspelling names
/// the word it is a misspelling of.
fn describe(finding: &Finding, suggestions: &[&str]) -> String {
    let word = finding.word();

    match finding.reason() {
        FindingReason::Unknown => format!("`{word}` is not in the dictionary{}", advice(suggestions)),
        FindingReason::Capitalization => format!("`{word}` is written `{}`", finding.expected().unwrap_or_default()),
        FindingReason::Replacement => format!("use `{}` instead of `{word}`", finding.expected().unwrap_or_default()),
        FindingReason::Forbidden => format!("`{word}` is forbidden by this project"),
        FindingReason::Correction => finding.expected().map_or_else(
            || format!("`{word}` is a known misspelling; did you mean one of: {}", suggestions.join(", ")),
            |correction| format!("`{word}` is a known misspelling of `{correction}`"),
        ),
        FindingReason::Variant => format!(
            "`{word}` is the spelling this project uses less: {}",
            finding.note().unwrap_or_default()
        ),
        FindingReason::Link => format!("`{word}` is a link to a file that does not exist{}", advice(suggestions)),
        FindingReason::Anchor => format!("`{word}` is a link to an anchor that file does not have{}", advice(suggestions)),
    }
}

/// The near-misses, appended to a message that has already said what is wrong.
fn advice(suggestions: &[&str]) -> String {
    if suggestions.is_empty() {
        String::new()
    } else {
        format!(", did you mean: {}", suggestions.join(", "))
    }
}

/// Makes repository-controlled text safe to place in XML text or a double-quoted attribute.
///
/// Terminal and bidirectional controls are first rendered as visible escapes, the same way the
/// console and annotation formats do, so no raw C0/C1 control that XML 1.0 forbids can reach the
/// document; the five predefined entities are then substituted so the text cannot open or close an
/// element or terminate an attribute.
fn escape(value: &str) -> String {
    let inert = sanitize::text(value, false);
    let mut escaped = String::with_capacity(inert.len());

    for character in inert.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => {
                escaped.push(character);
            }
        }
    }

    escaped
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::ErrorKind;

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Misspelling, SegmentKind, Span};
    use tempfile::TempDir;

    use super::{JUnitReporter, escape};
    use crate::host::{BrokenHost, BufferHost};
    use crate::report::spool::{Operation, with_failure};
    use crate::report::{FileFindings, Finding, Reporter as _, Summary};

    const SOURCE: &str = "fn main() {\n    // a mispelled word\n}\n";

    fn root() -> Utf8PathBuf {
        Utf8PathBuf::from("/work/app")
    }

    fn finding() -> Finding {
        Finding::spelling(
            SegmentKind::Comment,
            Misspelling::new("mispelled", Span::new(21, 30), &[String::from("misspelled")]),
        )
    }

    fn report_findings(files: &[(&str, &str, &[Finding])]) -> String {
        let mut host = BufferHost::new();
        let mut reporter = JUnitReporter::new(root());
        let mut summary = Summary::default();

        for (path, source, findings) in files {
            reporter
                .file(&mut host, &FileFindings::new(Utf8Path::new(path), source, findings))
                .expect("written");
            summary.record(findings.len());
        }

        reporter.finish(&mut host, summary).expect("written");
        host.output().to_owned()
    }

    #[test]
    fn a_finding_becomes_a_failed_case_in_a_suite_named_for_its_file() {
        let output = report_findings(&[("/work/app/src/main.rs", SOURCE, &[finding()])]);

        assert!(output.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"), "{output}");
        assert!(
            output.contains("<testsuites name=\"spellotron\" tests=\"1\" failures=\"1\" errors=\"0\">"),
            "{output}"
        );
        assert!(
            output.contains("<testsuite name=\"src/main.rs\" tests=\"1\" failures=\"1\" errors=\"0\""),
            "{output}"
        );
        assert!(
            output.contains("<testcase name=\"mispelled (2:10)\" classname=\"src/main.rs\""),
            "{output}"
        );
        assert!(
            output.contains("<failure message=\"`mispelled` is not in the dictionary, did you mean: misspelled\" type=\"spelling\">"),
            "{output}"
        );
        assert!(output.trim_end().ends_with("</testsuites>"), "{output}");
    }

    #[test]
    fn a_clean_file_is_one_passing_case() {
        let output = report_findings(&[("/work/app/src/ok.rs", SOURCE, &[])]);

        assert!(
            output.contains("<testsuites name=\"spellotron\" tests=\"1\" failures=\"0\" errors=\"0\">"),
            "{output}"
        );
        assert!(
            output.contains("<testcase name=\"spelling\" classname=\"src/ok.rs\" time=\"0\"/>"),
            "{output}"
        );
    }

    #[test]
    fn the_filename_and_content_checks_of_one_path_share_one_suite() {
        let mut host = BufferHost::new();
        let mut reporter = JUnitReporter::new(root());
        let path = Utf8Path::new("/work/app/src/main.rs");

        reporter
            .file(
                &mut host,
                &FileFindings::new(
                    path,
                    "mispelled",
                    &[Finding::spelling(
                        SegmentKind::FileName,
                        Misspelling::new("mispelled", Span::new(0, 9), &[]),
                    )],
                ),
            )
            .expect("written");
        reporter
            .file(&mut host, &FileFindings::new(path, SOURCE, &[finding()]))
            .expect("written");
        reporter.finish(&mut host, Summary::default()).expect("written");

        let output = host.output();
        assert_eq!(output.matches("<testsuite ").count(), 1, "{output}");
        assert!(output.contains("tests=\"2\" failures=\"2\""), "{output}");
    }

    #[test]
    fn a_file_that_could_not_be_checked_is_an_error_case() {
        let mut host = BufferHost::new();
        let mut reporter = JUnitReporter::new(root());

        reporter
            .failure(&mut host, Utf8Path::new("/work/app/src/broken.rs"), "not valid UTF-8")
            .expect("written");
        reporter.finish(&mut host, Summary::default()).expect("written");

        let output = host.output();
        assert!(
            output.contains("<testsuites name=\"spellotron\" tests=\"1\" failures=\"0\" errors=\"1\">"),
            "{output}"
        );
        assert!(
            output.contains("<error message=\"could not be checked: not valid UTF-8\" type=\"processing\">"),
            "{output}"
        );
    }

    #[test]
    fn the_document_parses_as_xml_and_escapes_markup_and_controls() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::miscapitalized("x", Span::new(21, 22), "a<b>&\"c\u{001B}"),
        );
        let output = report_findings(&[("/work/app/a&b<c>.rs", SOURCE, &[finding])]);

        assert!(!output.contains("a<b>&\"c"), "raw markup leaked: {output}");
        assert!(output.contains("a&lt;b&gt;&amp;&quot;c\\u{001B}"), "{output}");
        assert!(output.contains("name=\"a&amp;b&lt;c&gt;.rs\""), "{output}");

        // A tolerant well-formedness check: every opened tag is closed and entities are used.
        assert_eq!(output.matches("<testsuite ").count(), output.matches("</testsuite>").count());
        assert_eq!(
            output.matches("<testcase ").count(),
            output.matches("</testcase>").count() + output.matches("/>").count()
        );
    }

    #[test]
    fn suites_survive_spilling_to_disk() {
        let mut host = BufferHost::new();
        let mut reporter = JUnitReporter::for_spill(root());

        for index in 0..3 {
            let path = format!("/work/app/src/file{index}.rs");
            reporter
                .file(&mut host, &FileFindings::new(Utf8Path::new(&path), SOURCE, &[finding()]))
                .expect("written");
        }
        reporter.finish(&mut host, Summary::default()).expect("written");

        let output = host.output();
        assert_eq!(output.matches("<testsuite ").count(), 3, "{output}");
        assert!(output.contains("<testsuite name=\"src/file0.rs\""), "{output}");
        assert!(output.contains("<testsuite name=\"src/file2.rs\""), "{output}");
        assert!(output.contains("tests=\"3\" failures=\"3\""), "{output}");
    }

    #[test]
    fn escaping_covers_every_predefined_entity() {
        assert_eq!(escape("a&b<c>d\"e'f"), "a&amp;b&lt;c&gt;d&quot;e&apos;f");
    }

    #[test]
    fn a_document_that_cannot_be_written_says_so() {
        let mut host = BrokenHost::new();
        let mut reporter = JUnitReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/work/app/src/main.rs"), SOURCE, &[finding()]),
            )
            .expect("findings are buffered rather than written");

        let error = reporter
            .finish(&mut host, Summary::default())
            .expect_err("a closed pipe is a failure");
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_spool_failure_prevents_a_falsely_complete_document() {
        for operation in [
            Operation::CreateDirectory,
            Operation::CreateTemp,
            Operation::Write,
            Operation::Flush,
            Operation::Sync,
            Operation::Seek,
            Operation::Read,
        ] {
            let guard = TempDir::new().expect("temporary directory");
            let directory = Utf8PathBuf::from_path_buf(guard.path().join("spool")).expect("UTF-8 path");

            with_failure(directory.clone(), operation, || {
                let mut host = BufferHost::new();
                let mut reporter = JUnitReporter::for_spool_failure(root(), operation == Operation::Sync);
                let found = finding();
                let result = reporter.file(
                    &mut host,
                    &FileFindings::new(Utf8Path::new("/work/app/src/main.rs"), SOURCE, &[found]),
                );

                // A single suite is only committed to the spool at finish, so the injected failure
                // surfaces there for every operation except the ones the first push performs.
                let error = match operation {
                    Operation::CreateDirectory | Operation::CreateTemp | Operation::Write => {
                        result.expect("buffered");
                        reporter.finish(&mut host, Summary::default()).expect_err("the commit push fails")
                    }
                    _ => {
                        result.expect("buffered");
                        reporter.finish(&mut host, Summary::default()).expect_err("the spool replay fails")
                    }
                };

                assert_eq!(error.kind(), ErrorKind::StorageFull);
                assert_eq!(error.to_string(), format!("injected {operation:?} failure"));
            });

            let entries = fs::read_dir(&directory)
                .map(|entries| entries.flatten().count())
                .unwrap_or_default();
            assert_eq!(entries, 0, "{operation:?} left a named spill file");
        }
    }

    #[test]
    fn the_whole_document_is_exact_and_every_truncation_is_reported() {
        let mut reporter = JUnitReporter::new(root());
        let mut host = BufferHost::new();
        let found = Finding::spelling(SegmentKind::Comment, Misspelling::new("mispelled", Span::new(21, 30), &[]));
        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/work/app/src/main.rs"), SOURCE, &[found]),
            )
            .expect("buffered");
        reporter
            .failure(&mut host, Utf8Path::new("/work/app/src/broken.rs"), "not valid UTF-8")
            .expect("buffered");
        reporter.finish(&mut host, Summary::default()).expect("written");

        let expected = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites name=\"spellotron\" tests=\"2\" failures=\"1\" errors=\"1\">\n",
            "  <testsuite name=\"src/main.rs\" tests=\"1\" failures=\"1\" errors=\"0\" skipped=\"0\" time=\"0\">\n",
            "    <testcase name=\"mispelled (2:10)\" classname=\"src/main.rs\" time=\"0\">\n",
            "      <failure message=\"`mispelled` is not in the dictionary\" type=\"spelling\">`mispelled` is not in the dictionary</failure>\n",
            "    </testcase>\n",
            "  </testsuite>\n",
            "  <testsuite name=\"src/broken.rs\" tests=\"1\" failures=\"0\" errors=\"1\" skipped=\"0\" time=\"0\">\n",
            "    <testcase name=\"check\" classname=\"src/broken.rs\" time=\"0\">\n",
            "      <error message=\"could not be checked: not valid UTF-8\" type=\"processing\">could not be checked: not valid UTF-8</error>\n",
            "    </testcase>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        );
        assert_eq!(host.output(), expected);

        for cutoff in 0..expected.len() {
            let error = reporter
                .finish(&mut BrokenHost::after(cutoff), Summary::default())
                .expect_err("a truncated document is a failure");
            assert_eq!(error.kind(), ErrorKind::BrokenPipe, "cutoff {cutoff}");
        }
    }

    #[test]
    fn a_failed_commit_of_the_previous_suite_is_reported() {
        for fails_on_failure in [false, true] {
            let guard = TempDir::new().expect("temporary directory");
            let directory = Utf8PathBuf::from_path_buf(guard.path().join("spool")).expect("UTF-8 path");
            let error = with_failure(directory, Operation::CreateDirectory, || {
                let mut host = BufferHost::new();
                let mut reporter = JUnitReporter::for_spill(root());
                reporter
                    .file(
                        &mut host,
                        &FileFindings::new(Utf8Path::new("/work/app/src/a.rs"), SOURCE, &[finding()]),
                    )
                    .expect("buffered");
                let next = Utf8Path::new("/work/app/src/b.rs");
                if fails_on_failure {
                    reporter.failure(&mut host, next, "unreadable").expect_err("the commit fails")
                } else {
                    reporter
                        .file(&mut host, &FileFindings::new(next, SOURCE, &[finding()]))
                        .expect_err("the commit fails")
                }
            });
            assert_eq!(error.kind(), ErrorKind::StorageFull);
            assert_eq!(error.to_string(), "injected CreateDirectory failure");
        }
    }

    #[test]
    fn escaping_makes_tabs_visible() {
        assert_eq!(escape("a\tb"), r"a\u{0009}b");
    }
}
