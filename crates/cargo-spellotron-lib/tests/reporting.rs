// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tests written against what the crate exposes.

mod report_diff {
    use cargo_spellotron_lib::report::diff::unified;

    #[test]
    fn two_identical_texts_produce_no_patch_at_all() {
        assert_eq!(unified("src/lib.rs", "one\ntwo\n", "one\ntwo\n"), "");
    }

    #[test]
    fn a_single_changed_line_is_shown_with_its_context() {
        let before = "a\nb\nc\nd\ne\nf\ng\nh\ni\n";
        let after = "a\nb\nc\nd\nE\nf\ng\nh\ni\n";

        assert_eq!(
            unified("src/lib.rs", before, after),
            "--- a/src/lib.rs\n\
             +++ b/src/lib.rs\n\
             @@ -2,7 +2,7 @@\n\
             \x20b\n c\n d\n-e\n+E\n f\n g\n h\n"
        );
    }

    #[test]
    fn a_change_at_the_start_of_a_file_has_no_leading_context_to_show() {
        let before = "a\nb\nc\nd\ne\n";
        let after = "A\nb\nc\nd\ne\n";

        assert_eq!(
            unified("x.md", before, after),
            "--- a/x.md\n+++ b/x.md\n@@ -1,4 +1,4 @@\n-a\n+A\n b\n c\n d\n"
        );
    }

    #[test]
    fn two_changes_far_apart_are_two_hunks() {
        let before = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\nm\n";
        let after = "A\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\nM\n";

        let patch = unified("x.md", before, after);

        assert_eq!(patch.matches("@@ ").count(), 2, "{patch}");
    }

    #[test]
    fn two_changes_whose_context_touches_are_one_hunk() {
        // Written as two, the shared context lines would appear twice and the patch would not
        // apply.
        let before = "a\nb\nc\nd\ne\nf\ng\n";
        let after = "A\nb\nc\nd\ne\nf\nG\n";

        let patch = unified("x.md", before, after);

        assert_eq!(patch.matches("@@ ").count(), 1, "{patch}");
        assert_eq!(patch.matches("\n d\n").count(), 1, "{patch}");
    }

    #[test]
    fn a_file_without_a_trailing_newline_says_so_on_both_sides() {
        let patch = unified("x.md", "a\nb", "a\nB");

        assert_eq!(
            patch,
            "--- a/x.md\n+++ b/x.md\n@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+B\n\\ No newline at end of file\n"
        );
    }

    #[test]
    fn a_one_line_file_gets_a_header_without_a_length() {
        assert_eq!(unified("x.md", "a\n", "b\n"), "--- a/x.md\n+++ b/x.md\n@@ -1 +1 @@\n-a\n+b\n");
    }

    #[test]
    fn texts_of_different_lengths_are_diffed_as_one_replacement_to_the_end() {
        // Not what a correction produces — a replacement stays inside its line — but a caller can
        // hand this anything, and a coarse patch that applies beats a fine one that does not.
        let patch = unified("x.md", "a\nb\nc\n", "a\nb\n");

        assert_eq!(patch, "--- a/x.md\n+++ b/x.md\n@@ -1,3 +1,2 @@\n a\n b\n-c\n");
    }

    #[test]
    fn a_text_that_only_gains_lines_is_diffed_as_an_addition_at_the_end() {
        let patch = unified("x.md", "a\n", "a\nb\n");

        assert_eq!(patch, "--- a/x.md\n+++ b/x.md\n@@ -1 +1,2 @@\n a\n+b\n");
    }

    #[test]
    fn an_empty_file_gaining_a_line_is_an_insertion_at_its_start() {
        let patch = unified("x.md", "", "a\n");

        assert_eq!(patch, "--- a/x.md\n+++ b/x.md\n@@ -0,0 +1 @@\n+a\n");
    }

    #[test]
    fn windows_line_endings_survive_the_round_trip_untouched() {
        let patch = unified("x.md", "a\r\nb\r\n", "a\r\nB\r\n");

        assert!(patch.contains("-b\r\n"), "{patch:?}");
        assert!(patch.contains("+B\r\n"), "{patch:?}");
    }
}

mod report_format {
    use cargo_spellotron_lib::report::Format;

    #[test]
    fn text_is_the_format_used_when_none_was_asked_for() {
        assert_eq!(Format::default(), Format::Text);
    }
}

mod report_json {
    use camino::Utf8Path;
    use cargo_spellotron_engine::{Misspelling, SegmentKind, Span};
    use cargo_spellotron_lib::host::BufferHost;
    use cargo_spellotron_lib::report::{FileFindings, Finding, JsonReporter, Reporter as _, Summary};
    use serde_json::Value;

    const SOURCE: &str = "fn main() {\n    // a mispelled word\n}\n";

    fn finding() -> Finding {
        Finding::spelling(
            SegmentKind::Comment,
            Misspelling::new("mispelled", Span::new(21, 30), &[String::from("misspelled")]),
        )
    }

    /// Runs a report and parses what came out, which is the only assertion worth making about
    /// machine-readable output: that a machine can read it.
    fn report(findings: &[Finding], summary: Summary) -> Value {
        let mut host = BufferHost::new();
        let mut reporter = JsonReporter::new();

        reporter
            .file(&mut host, &FileFindings::new(Utf8Path::new("src/main.rs"), SOURCE, findings))
            .expect("written");

        reporter.finish(&mut host, summary).expect("written");

        serde_json::from_str(host.output()).expect("the output must be valid JSON")
    }

    fn first_finding(report: &Value) -> &Value {
        &report["files"][0]["findings"][0]
    }

    #[test]
    fn a_capitalization_finding_carries_the_form_it_expects() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::miscapitalized("github", Span::new(21, 27), "GitHub"),
        );

        let value = report(&[finding], Summary::default());
        let found = first_finding(&value);

        assert_eq!(found["reason"], "capitalization");
        assert_eq!(found["expected"], "GitHub");
        assert_eq!(found["suggestions"][0], "GitHub");
    }

    #[test]
    fn a_replacement_says_so_in_its_reason() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::flagged("whitelist", Span::new(21, 30), "allowlist"),
        );

        let value = report(&[finding], Summary::default());
        let found = first_finding(&value);

        assert_eq!(found["reason"], "replace");
        assert_eq!(found["expected"], "allowlist");
    }

    #[test]
    fn json_carries_the_stable_ordinary_severity() {
        let ordinary = finding();

        let ordinary_value = report(&[ordinary], Summary::default());

        assert_eq!(first_finding(&ordinary_value)["severity"], "ordinary");
    }

    #[test]
    fn a_known_misspelling_says_so_and_carries_its_one_correction() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::corrected("recieve", Span::new(21, 28), &[String::from("receive")]),
        );

        let value = report(&[finding], Summary::default());
        let found = first_finding(&value);

        assert_eq!(found["reason"], "typo");
        assert_eq!(found["expected"], "receive");
    }

    #[test]
    fn a_known_misspelling_of_two_words_carries_both_and_expects_neither() {
        let finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::corrected("aache", Span::new(21, 26), &[String::from("ache"), String::from("cache")]),
        );

        let value = report(&[finding], Summary::default());
        let found = first_finding(&value);

        assert_eq!(found["reason"], "typo");
        assert!(found.get("expected").is_none());
        assert_eq!(found["suggestions"][0], "ache");
        assert_eq!(found["suggestions"][1], "cache");
    }

    #[test]
    fn an_ordinary_finding_says_its_reason_is_spelling() {
        let value = report(&[finding()], Summary::default());

        assert_eq!(first_finding(&value)["reason"], "spelling");
    }

    #[test]
    fn an_ordinary_finding_carries_no_expected_form_at_all() {
        // Absent rather than null, so a consumer testing for the key gets a straight answer.
        let value = report(&[finding()], Summary::default());

        assert!(first_finding(&value).get("expected").is_none());
    }

    #[test]
    fn the_document_carries_a_version() {
        let value = report(&[finding()], Summary::default());

        assert_eq!(value["version"], 1);
    }

    #[test]
    fn a_finding_carries_its_word_position_and_suggestions() {
        let value = report(&[finding()], Summary::default());

        let found = first_finding(&value);

        assert_eq!(found["word"], "mispelled");
        assert_eq!(found["kind"], "comment");
        assert_eq!(found["line"], 2);
        assert_eq!(found["column"], 10);
        assert_eq!(found["start"], 21);
        assert_eq!(found["end"], 30);
        assert_eq!(found["suggestions"][0], "misspelled");
    }

    #[test]
    fn a_finding_carries_the_file_it_came_from() {
        let value = report(&[finding()], Summary::default());

        assert_eq!(value["files"][0]["path"], "src/main.rs");
    }

    #[test]
    fn the_summary_is_included() {
        let summary = Summary {
            files_checked: 4,
            files_with_findings: 1,
            findings: 1,
            ..Summary::default()
        };

        let value = report(&[finding()], summary);

        assert_eq!(value["summary"]["files_checked"], 4);
        assert_eq!(value["summary"]["files_with_findings"], 1);
        assert_eq!(value["summary"]["findings"], 1);
    }

    #[test]
    fn a_file_with_nothing_wrong_is_not_listed() {
        // Listing every clean file would make the document proportional to the repository rather
        // than to the problem.
        let value = report(&[], Summary::default());

        assert_eq!(value["files"].as_array().expect("an array").len(), 0);
    }

    #[test]
    fn a_run_that_found_nothing_still_produces_a_document() {
        // A consumer must not have to distinguish "no output" from "the tool crashed".
        let value = report(&[], Summary::default());

        assert!(value["summary"].is_object());
        assert!(value["files"].is_array());
        assert!(value["failures"].is_array());
    }

    #[test]
    fn a_file_that_could_not_be_read_appears_in_the_document() {
        // The text format writes failures to the error stream, which a program capturing stdout
        // would never see; here they have to be part of the document.
        let mut host = BufferHost::new();
        let mut reporter = JsonReporter::new();

        reporter
            .failure(&mut host, Utf8Path::new("src/broken.rs"), "not valid UTF-8")
            .expect("written");
        reporter.finish(&mut host, Summary::default()).expect("written");

        let value: Value = serde_json::from_str(host.output()).expect("valid JSON");

        assert_eq!(value["failures"][0]["path"], "src/broken.rs");
        assert_eq!(value["failures"][0]["message"], "not valid UTF-8");
    }

    #[test]
    fn nothing_is_written_until_the_report_is_finished() {
        // The document has to be one JSON value, so a partial write would be unparseable.
        let mut host = BufferHost::new();
        let mut reporter = JsonReporter::new();

        reporter
            .file(&mut host, &FileFindings::new(Utf8Path::new("src/main.rs"), SOURCE, &[finding()]))
            .expect("written");

        assert_eq!(host.output(), "");
    }
}

mod report_location {
    use cargo_spellotron_lib::report::{LineIndex, Location};

    const SOURCE: &str = "first line\nsecond line\nthird line\n";

    const fn at(line: usize, column: usize) -> Location {
        Location { line, column }
    }

    #[test]
    fn the_first_byte_is_line_one_column_one() {
        // Editors count from one, so the tool counts from one; a tool whose positions have to be
        // adjusted before they can be used is a tool nobody integrates with.
        assert_eq!(LineIndex::new(SOURCE).locate(0), at(1, 1));
    }

    #[test]
    fn an_offset_within_a_line_gives_its_column() {
        assert_eq!(LineIndex::new(SOURCE).locate(6), at(1, 7));
    }

    #[test]
    fn the_byte_after_a_newline_starts_the_next_line() {
        assert_eq!(LineIndex::new(SOURCE).locate(11), at(2, 1));
    }

    #[test]
    fn a_newline_belongs_to_the_line_it_ends() {
        assert_eq!(LineIndex::new(SOURCE).locate(10), at(1, 11));
    }

    #[test]
    fn columns_are_counted_in_characters_not_bytes() {
        // A comment holding an accented word or an emoji must not push every column after it out
        // of step with what the editor shows.
        let index = LineIndex::new("// café taste\n");

        assert_eq!(index.locate(8), at(1, 8));
    }

    #[test]
    fn an_offset_past_the_end_lands_at_the_end() {
        let index = LineIndex::new("abc");

        assert_eq!(index.locate(9_999), at(1, 4));
    }

    #[test]
    fn an_empty_file_has_one_position() {
        let index = LineIndex::new("");

        assert_eq!(index.locate(0), at(1, 1));
        assert_eq!(index.line_count(), 1);
    }

    #[test]
    fn a_trailing_newline_does_not_invent_a_line() {
        assert_eq!(LineIndex::new(SOURCE).line_count(), 3);
        assert_eq!(LineIndex::new("one\ntwo").line_count(), 2);
    }

    #[test]
    fn line_text_omits_the_line_ending() {
        let index = LineIndex::new(SOURCE);

        assert_eq!(index.line_text(1), Some("first line"));
        assert_eq!(index.line_text(2), Some("second line"));
        assert_eq!(index.line_text(3), Some("third line"));
    }

    #[test]
    fn line_text_omits_a_carriage_return_as_well() {
        // A file with Windows line endings must not show a stray carriage return in the snippet,
        // and must not have its underline pushed one column wide.
        let index = LineIndex::new("first\r\nsecond\r\n");

        assert_eq!(index.line_text(1), Some("first"));
    }

    #[test]
    fn a_bare_carriage_return_is_content_under_the_unified_diff_line_model() {
        let index = LineIndex::new("first\rsecond");

        assert_eq!(index.locate(6), at(1, 7));
        assert_eq!(index.line_count(), 1);
        assert_eq!(index.line_text(1), Some("first\rsecond"));
        assert_eq!(index.line_text(2), None);

        let terminal = LineIndex::new("first\r");
        assert_eq!(terminal.line_count(), 1);
        assert_eq!(terminal.line_text(1), Some("first\r"));
    }

    #[test]
    fn asking_for_a_line_that_is_not_there_gives_nothing() {
        let index = LineIndex::new(SOURCE);

        assert_eq!(index.line_text(0), None);
        assert_eq!(index.line_text(99), None);
    }

    #[test]
    fn a_line_range_covers_exactly_the_text_of_that_line() {
        let index = LineIndex::new(SOURCE);

        let range = index.line_range(2).expect("line two exists");

        assert_eq!(SOURCE.get(range), Some("second line"));
    }

    #[test]
    fn every_offset_round_trips_through_its_line() {
        // The relationship the renderer depends on: the line reported for an offset is the line
        // whose range contains it.
        let index = LineIndex::new(SOURCE);

        for offset in 0..SOURCE.len() {
            let location = index.locate(offset);
            let range = index.line_range(location.line).expect("a located line exists");

            assert!(
                range.start <= offset && offset <= range.end,
                "offset {offset} was placed on line {} whose range is {range:?}",
                location.line
            );
        }
    }
}

mod report_summary {
    use cargo_spellotron_lib::report::Summary;

    #[test]
    fn a_run_with_nothing_found_is_clean() {
        let mut summary = Summary::default();

        summary.record(0);
        summary.record(0);

        assert!(summary.is_clean());
        assert_eq!(summary.files_checked, 2);
        assert_eq!(summary.files_with_findings, 0);
    }

    #[test]
    fn a_run_with_findings_is_not_clean() {
        let mut summary = Summary::default();

        summary.record(0);
        summary.record(3);

        assert!(!summary.is_clean());
        assert_eq!(summary.findings, 3);
        assert_eq!(summary.files_with_findings, 1);
    }

    #[test]
    fn findings_accumulate_across_files() {
        let mut summary = Summary::default();

        summary.record(2);
        summary.record(5);

        assert_eq!(summary.files_checked, 2);
        assert_eq!(summary.files_with_findings, 2);
        assert_eq!(summary.findings, 7);
    }
}
