// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io;

use camino::{Utf8Path, Utf8PathBuf};

use crate::host::Host;
use crate::path;
use crate::profile::relative_to;
use crate::report::{FileFindings, Finding, FindingReason, Reporter, Summary, sanitize};

/// The presentation GitHub Actions reads: one workflow command per finding.
///
/// Nothing but annotations. A summary line would be perfectly readable in the log and would also
/// be the one thing a step capturing this output has to filter out, so the format says exactly one
/// thing and says it in the shape the runner parses.
#[derive(Debug)]
pub struct GitHubReporter {
    /// The directory the annotated paths are relative to.
    root: Utf8PathBuf,
}

impl GitHubReporter {
    /// A reporter that names files relative to `root`.
    #[must_use]
    pub const fn new(root: Utf8PathBuf) -> Self {
        Self { root }
    }
}

impl Reporter for GitHubReporter {
    fn file(&mut self, host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()> {
        let path = relative_to(&self.root, file.path);
        let path = path::portable(&path);
        let index = &file.line_index;

        for finding in file.findings {
            let span = finding.span();
            let location = index.locate(span.start);
            let word = finding.word();
            let end = location.column + word.chars().count();

            let suggestions: Vec<&str> = finding.suggestions().collect();

            let (title, message) = describe(finding, &suggestions);
            writeln!(
                host.out(),
                "::warning file={},line={},col={},endColumn={},title={}::{}",
                property(&path),
                location.line,
                location.column,
                end,
                property(title),
                data(&message)
            )?;
        }

        Ok(())
    }

    fn failure(&mut self, host: &mut dyn Host, path: &Utf8Path, message: &str) -> io::Result<()> {
        // An unreadable file is not a misspelling, and annotating it as a warning beside the
        // findings would invite it to be scrolled past. It is a reason a file went unchecked,
        // which is a stronger claim than anything else in this output makes.
        let path = relative_to(&self.root, path);
        let path = path::portable(&path);

        writeln!(
            host.out(),
            "::error file={}::{}",
            property(&path),
            data(&format!("could not be checked: {message}"))
        )
    }

    // #[gamma::skip(parameter.default_shadow, tag = "equivalent", reason = "finish writes nothing and never reads the summary, so replacing it with a default summary changes no output.")]
    fn finish(&mut self, _host: &mut dyn Host, _summary: Summary) -> io::Result<()> {
        Ok(())
    }
}

/// The annotation's title and message for a finding.
///
/// The title is the reason's name, so a step reading the annotations can group by it, and the
/// message is worded for the reason: a configured replacement is a policy the project chose rather than a slip
/// the author made, and a known misspelling names the word it is a misspelling of rather than
/// blaming a dictionary that was never consulted.
fn describe(finding: &Finding, suggestions: &[&str]) -> (&'static str, String) {
    let word = finding.word();
    let reason = finding.reason();

    let message = match reason {
        FindingReason::Unknown => format!("`{word}` is not in the dictionary{}", advice(suggestions)),
        FindingReason::Capitalization => format!("`{word}` is written `{}`", finding.expected().unwrap_or_default()),
        FindingReason::Replacement => format!("use `{}` instead of `{word}`", finding.expected().unwrap_or_default()),
        FindingReason::Correction => finding.expected().map_or_else(
            || format!("`{word}` is a known misspelling; did you mean one of: {}", suggestions.join(", ")),
            |correction| format!("`{word}` is a known misspelling of `{correction}`"),
        ),
        FindingReason::Forbidden => format!("`{word}` is forbidden by this project"),
        FindingReason::Variant => format!(
            "`{word}` is the spelling this project uses less: {}",
            finding.note().unwrap_or_default()
        ),
        FindingReason::Link => format!("`{word}` is a link to a file that does not exist{}", advice(suggestions)),
        FindingReason::Anchor => format!("`{word}` is a link to an anchor that file does not have{}", advice(suggestions)),
    };

    (reason.name(), message)
}

/// The near-misses, appended to a message that has already said what is wrong.
///
/// Empty when there are none, rather than a trailing invitation with nothing behind it.
fn advice(suggestions: &[&str]) -> String {
    if suggestions.is_empty() {
        String::new()
    } else {
        format!(", did you mean: {}", suggestions.join(", "))
    }
}

/// Escapes a value that appears among a workflow command's properties.
///
/// A property value ends at the next comma or colon, so those have to be escaped as well as the
/// line endings every value must survive. The percent sign goes first, or it would escape the
/// escapes.
fn property(text: &str) -> String {
    data(text).replace(':', "%3A").replace(',', "%2C")
}

/// Escapes a value that appears as a workflow command's message.
///
/// The message runs to the end of the line, so a literal newline in one would silently truncate
/// the annotation and leave the rest of the message sitting in the log as prose.
fn data(text: &str) -> String {
    let mut escaped = String::new();

    for character in text.chars() {
        match character {
            '%' => escaped.push_str("%25"),
            '\r' => escaped.push_str("%0D"),
            '\n' => escaped.push_str("%0A"),
            _ => escaped.push(character),
        }
    }

    sanitize::text(&escaped, false)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Misspelling, SegmentKind, Span};

    use super::{GitHubReporter, data, property};
    use crate::host::{BrokenHost, BufferHost};
    use crate::links::LinkFinding;
    use crate::report::{FileFindings, Finding, Reporter as _, Summary};
    use crate::variants::VariantFinding;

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

    /// Runs a report over one file and returns everything it wrote.
    fn report(findings: &[Finding]) -> String {
        let mut host = BufferHost::new();
        let mut reporter = GitHubReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/work/app/src/main.rs"), SOURCE, findings),
            )
            .expect("written");

        reporter.finish(&mut host, Summary::default()).expect("written");

        host.output().to_owned()
    }

    #[test]
    fn a_finding_becomes_one_annotation_naming_the_file_line_and_columns() {
        let output = report(&[finding()]);

        assert_eq!(
            output,
            "::warning file=src/main.rs,line=2,col=10,endColumn=19,title=spelling::\
             `mispelled` is not in the dictionary, did you mean: misspelled\n"
        );
    }

    #[test]
    fn a_capitalization_finding_is_titled_as_one() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::miscapitalized("github", Span::new(21, 27), "GitHub"),
        );

        let output = report(&[finding]);

        assert!(output.contains("title=capitalization::"), "{output}");
        assert!(output.contains("`github` is written `GitHub`"), "{output}");
    }

    #[test]
    fn a_word_spelled_two_ways_is_annotated_as_a_variant() {
        let finding = Finding::variant(
            SegmentKind::Prose,
            VariantFinding::new(
                "catalogue",
                Span::new(4, 13),
                "catalog",
                String::from("the project writes `catalog` 37 times, first at src/lib.rs:4"),
            ),
        );

        let output = report(&[finding]);

        assert!(output.contains("title=variant::"), "{output}");
        assert!(output.contains("first at src/lib.rs:4"), "{output}");
        assert!(output.contains("`catalogue` is the spelling this project uses less"), "{output}");
    }

    #[test]
    fn a_broken_link_and_a_dangling_anchor_are_titled_as_themselves() {
        let broken = Finding::link(LinkFinding::missing_target(
            "docs/MANUAL.md",
            Span::new(21, 30),
            vec![String::from("MANUAL.md")],
        ));

        let output = report(&[broken]);

        assert!(output.contains("title=link::"), "{output}");
        assert!(
            output.contains("`docs/MANUAL.md` is a link to a file that does not exist, did you mean: MANUAL.md"),
            "{output}"
        );

        let dangling = Finding::link(LinkFinding::missing_anchor("a.md#gone", Span::new(21, 30), Vec::new()));

        let output = report(&[dangling]);

        assert!(output.contains("title=anchor::"), "{output}");
        assert!(
            output.ends_with("`a.md#gone` is a link to an anchor that file does not have\n"),
            "{output}"
        );
    }

    #[test]
    fn a_replacement_is_titled_and_names_what_to_use_instead() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::flagged("whitelist", Span::new(21, 30), "allowlist"),
        );

        let output = report(&[finding]);

        assert!(output.contains("title=replace::"), "{output}");
        assert!(output.contains("use `allowlist` instead of `whitelist`"), "{output}");
        assert!(!output.contains("dictionary"), "{output}");
    }

    #[test]
    fn a_forbidden_term_is_titled_as_one_and_offers_nothing() {
        let finding = Finding::spelling(SegmentKind::Comment, Misspelling::forbidden("master", Span::new(21, 27)));

        let output = report(&[finding]);

        assert!(output.contains("title=forbidden::"), "{output}");
        assert!(output.contains("`master` is forbidden by this project"), "{output}");
        assert!(!output.contains("did you mean"), "{output}");
    }

    #[test]
    fn a_known_misspelling_is_titled_as_a_typo_and_names_its_correction() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::corrected("recieve", Span::new(21, 28), &[String::from("receive")]),
        );

        let output = report(&[finding]);

        assert!(output.contains("title=typo::"), "{output}");
        assert!(output.contains("`recieve` is a known misspelling of `receive`"), "{output}");
    }

    #[test]
    fn a_known_misspelling_of_two_words_offers_both_and_chooses_neither() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::corrected("aache", Span::new(21, 26), &[String::from("ache"), String::from("cache")]),
        );

        let output = report(&[finding]);

        assert!(output.contains("title=typo::"), "{output}");
        assert!(
            output.contains("`aache` is a known misspelling; did you mean one of: ache, cache"),
            "{output}"
        );
    }

    #[test]
    fn a_finding_with_nothing_to_suggest_says_only_what_is_wrong() {
        let finding = Finding::spelling(SegmentKind::Comment, Misspelling::new("mispelled", Span::new(21, 30), &[]));

        let output = report(&[finding]);

        assert!(output.ends_with("::`mispelled` is not in the dictionary\n"), "{output}");
    }

    #[test]
    fn a_file_with_nothing_wrong_produces_nothing_at_all() {
        assert_eq!(report(&[]), "");
    }

    #[test]
    fn every_annotation_is_exactly_one_line() {
        // A message with a newline in it truncates the annotation and spills the rest into the
        // log, so the escaping is the whole correctness of this format.
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::miscapitalized("x", Span::new(21, 22), "a\nb\rc%d"),
        );

        let output = report(&[finding]);

        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(output.contains("`a%0Ab%0Dc%25d`"), "{output}");
    }

    #[test]
    fn annotation_fields_escape_terminal_and_bidirectional_controls() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::miscapitalized(
                "mispelled",
                Span::new(21, 30),
                "\u{001B}[31m\u{001B}]52;c;Zm9yZ2Vk\u{0007}\u{202E}misspelled",
            ),
        );

        let output = report(&[finding]);

        assert!(!output.contains('\u{0007}'), "{output:?}");
        assert!(!output.contains('\u{001B}'), "{output:?}");
        assert!(!output.contains('\u{202E}'), "{output:?}");
        assert!(output.contains("\\u{001B}[31m"), "{output}");
        assert!(output.contains("\\u{001B}]52;c;Zm9yZ2Vk\\u{0007}"), "{output}");
        assert!(output.contains("\\u{202E}misspelled"), "{output}");
    }

    #[test]
    fn a_comma_or_colon_in_a_path_does_not_end_the_property_early() {
        let mut host = BufferHost::new();
        let mut reporter = GitHubReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/work/app/od,d:name.md"), SOURCE, &[finding()]),
            )
            .expect("written");

        assert!(host.output().contains("file=od%2Cd%3Aname.md,line=2"), "{}", host.output());
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_path_uses_repository_separators() {
        let mut host = BufferHost::new();
        let mut reporter = GitHubReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new(r"/work/app/src\nested\main.rs"), SOURCE, &[finding()]),
            )
            .expect("written");

        assert!(host.output().contains("file=src/nested/main.rs,"), "{}", host.output());
    }

    #[cfg(unix)]
    #[test]
    fn a_unix_filename_with_backslashes_is_not_rewritten() {
        let mut host = BufferHost::new();
        let mut reporter = GitHubReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new(r"/work/app/src/name\with\slashes.rs"), SOURCE, &[finding()]),
            )
            .expect("written");

        assert!(host.output().contains(r"file=src/name\with\slashes.rs,"), "{}", host.output());
    }

    #[test]
    fn a_file_outside_the_repository_keeps_the_path_it_was_named_by() {
        let mut host = BufferHost::new();
        let mut reporter = GitHubReporter::new(root());

        reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/elsewhere/notes.md"), SOURCE, &[finding()]),
            )
            .expect("written");

        assert!(host.output().contains("file=/elsewhere/notes.md,"), "{}", host.output());
    }

    #[test]
    fn a_file_that_could_not_be_read_is_annotated_as_an_error_rather_than_a_warning() {
        let mut host = BufferHost::new();
        let mut reporter = GitHubReporter::new(root());

        reporter
            .failure(&mut host, Utf8Path::new("/work/app/src/broken.rs"), "not valid UTF-8")
            .expect("written");
        reporter.finish(&mut host, Summary::default()).expect("written");

        assert_eq!(host.output(), "::error file=src/broken.rs::could not be checked: not valid UTF-8\n");
    }

    #[test]
    fn the_percent_sign_is_escaped_before_anything_that_uses_it() {
        // Escaping in the other order would turn `%` into `%25` after a newline had already
        // become `%0A`, giving `%250A` and a literal `%0A` in the annotation.
        assert_eq!(data("100%\n"), "100%25%0A");
        assert_eq!(property("a:b,c%"), "a%3Ab%2Cc%25");
    }

    #[test]
    fn literal_control_escape_text_is_not_mistaken_for_a_line_break() {
        assert_eq!(data(r"literal \u{000A} and \u{000D}"), r"literal \u{000A} and \u{000D}");
    }

    #[test]
    fn a_tab_in_an_annotation_message_is_made_visible() {
        assert_eq!(data("a\tb"), r"a\u{0009}b");
    }

    #[test]
    fn an_annotation_that_cannot_be_written_says_so() {
        let mut host = BrokenHost::new();
        let mut reporter = GitHubReporter::new(root());

        let error = reporter
            .file(
                &mut host,
                &FileFindings::new(Utf8Path::new("/work/app/src/main.rs"), SOURCE, &[finding()]),
            )
            .expect_err("a closed pipe is a failure");

        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_failure_that_cannot_be_written_says_so() {
        let mut host = BrokenHost::new();
        let mut reporter = GitHubReporter::new(root());

        let error = reporter
            .failure(&mut host, Utf8Path::new("/work/app/src/broken.rs"), "not valid UTF-8")
            .expect_err("a closed pipe is a failure");

        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }
}
