// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Misspelling, SegmentKind, Span};
use proptest::collection;
use proptest::prelude::{Strategy, any, prop_assert, prop_assert_eq, proptest};
use proptest::sample::select;
use tempfile::TempDir;

use super::entry::{Entry, fingerprint, line_at};
use super::{Baseline, FILE_NAME, Recorder, exclude};
use crate::Error;
use crate::host::{BufferHost, Host as _};
use crate::report::{FileFindings, Finding, Reporter as _, Summary};

const SOURCE: &str = "// the first line\n// the wrold is round\n// the third line\n";

fn root() -> Utf8PathBuf {
    Utf8PathBuf::from("/project")
}

/// Where `word` sits in `source`.
fn offset_of(source: &str, word: &str) -> usize {
    source.find(word).expect("the fixture holds the word")
}

fn finding(source: &str, word: &str) -> Finding {
    let start = offset_of(source, word);

    finding_at(word, start)
}

fn finding_at(word: &str, start: usize) -> Finding {
    Finding::spelling(
        SegmentKind::Comment,
        Misspelling::new(word, Span::new(start, start + word.len()), &[]),
    )
}

/// A recorder that has seen one finding, in `path`.
fn recorded(path: &str, source: &str, word: &str) -> Recorder {
    let mut host = BufferHost::new();
    let mut recorder = Recorder::new(root());

    recorder
        .file(&mut host, &FileFindings::new(&root().join(path), source, &[finding(source, word)]))
        .expect("recording writes nothing");

    recorder
}

/// The baseline that freezing one finding produces, read back from its own text.
fn baseline_of(path: &str, source: &str, word: &str) -> Baseline {
    let text = recorded(path, source, word).render();

    Baseline::parse(&text, Utf8Path::new(FILE_NAME), root()).expect("what was just written parses")
}

#[test]
fn a_frozen_finding_is_withdrawn_and_a_new_one_is_not() {
    let baseline = baseline_of("src/lib.rs", SOURCE, "wrold");
    let path = root().join("src/lib.rs");

    assert!(!baseline.admits(&path, SOURCE, "wrold", offset_of(SOURCE, "wrold")));
    assert!(baseline.admits(&path, SOURCE, "round", offset_of(SOURCE, "round")));
}

#[test]
fn the_same_word_in_another_file_is_still_new() {
    let baseline = baseline_of("src/lib.rs", SOURCE, "wrold");

    assert!(baseline.admits(&root().join("src/other.rs"), SOURCE, "wrold", offset_of(SOURCE, "wrold")));
}

#[test]
fn moving_the_line_does_not_resurrect_the_finding() {
    // The whole reason the key is the line's text rather than its number: an unrelated edit
    // above a baselined finding must not make it fail the build.
    let baseline = baseline_of("src/lib.rs", SOURCE, "wrold");
    let moved = format!("// an added line\n{SOURCE}");

    assert!(!baseline.admits(&root().join("src/lib.rs"), &moved, "wrold", offset_of(&moved, "wrold")));
}

#[test]
fn another_identical_occurrence_is_new() {
    let source = "// the wrold\n// the wrold\n";
    let offsets: Vec<usize> = source.match_indices("wrold").map(|(at, _word)| at).collect();
    let findings = [finding_at("wrold", offsets[0]), finding_at("wrold", offsets[1])];
    let mut host = BufferHost::new();
    let mut recorder = Recorder::new(root());

    recorder
        .file(&mut host, &FileFindings::new(&root().join("src/lib.rs"), source, &findings))
        .expect("recorded");

    let baseline = Baseline::parse(&recorder.render(), Utf8Path::new(FILE_NAME), root()).expect("parsed");
    let added = format!("{source}// the wrold\n");
    let offsets: Vec<usize> = added.match_indices("wrold").map(|(at, _word)| at).collect();
    let path = root().join("src/lib.rs");

    assert!(!baseline.admits(&path, &added, "wrold", offsets[0]));
    assert!(!baseline.admits(&path, &added, "wrold", offsets[1]));
    assert!(baseline.admits(&path, &added, "wrold", offsets[2]));
}

#[test]
fn a_batch_counts_only_earlier_occurrences_on_identical_lines() {
    let source = "// wrold\n// x wrold\n// wrold\n";
    let offsets: Vec<usize> = source.match_indices("wrold").map(|(at, _word)| at).collect();
    let path = root().join("src/lib.rs");
    let mut host = BufferHost::new();
    let mut recorder = Recorder::new(root());

    recorder
        .file(
            &mut host,
            &FileFindings::new(&path, source, &[finding_at("wrold", offsets[1]), finding_at("wrold", offsets[2])]),
        )
        .expect("recording writes nothing");

    let baseline = Baseline::parse(&recorder.render(), Utf8Path::new(FILE_NAME), root()).expect("what was just written parses");
    let mut findings: Vec<Finding> = offsets.iter().map(|&at| finding_at("wrold", at)).collect();

    baseline.retain_admitted(&path, source, &mut findings);

    let kept: Vec<usize> = findings.iter().map(|finding| finding.span().start).collect();
    assert_eq!(kept, [offsets[0]]);
    assert!(
        baseline.unmatched(&[]).is_empty(),
        "both frozen findings were matched by this batch"
    );
}

#[test]
fn a_batch_withdraws_only_the_frozen_occurrence_whatever_order_its_findings_arrive_in() {
    let source = "// wrold\n// x wrold\n// wrold\n";
    let offsets: Vec<usize> = source.match_indices("wrold").map(|(at, _word)| at).collect();
    let path = root().join("src/lib.rs");
    let mut host = BufferHost::new();
    let mut recorder = Recorder::new(root());

    recorder
        .file(&mut host, &FileFindings::new(&path, source, &[finding_at("wrold", offsets[2])]))
        .expect("recording writes nothing");

    let baseline = Baseline::parse(&recorder.render(), Utf8Path::new(FILE_NAME), root()).expect("what was just written parses");

    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let mut findings: Vec<Finding> = order.iter().map(|&index| finding_at("wrold", offsets[index])).collect();

        baseline.retain_admitted(&path, source, &mut findings);

        let mut kept: Vec<usize> = findings.iter().map(|finding| finding.span().start).collect();
        kept.sort_unstable();
        assert_eq!(kept, [offsets[0], offsets[1]], "findings in the order {order:?}");
    }
}

#[test]
fn editing_the_line_does_resurrect_the_finding() {
    // The other half of the bargain. Touching the line is when the author is looking at it,
    // which is when they should be asked about what is on it.
    let baseline = baseline_of("src/lib.rs", SOURCE, "wrold");
    let edited = SOURCE.replace("is round", "is very round");

    assert!(baseline.admits(&root().join("src/lib.rs"), &edited, "wrold", offset_of(&edited, "wrold")));
}

#[test]
fn an_entry_nothing_matched_is_named_so_it_can_be_removed() {
    let baseline = baseline_of("src/lib.rs", SOURCE, "wrold");

    let checked = [root().join("src/lib.rs")];

    assert_eq!(baseline.unmatched(&checked), vec![String::from("`wrold` in src/lib.rs")]);

    assert!(!baseline.admits(&root().join("src/lib.rs"), SOURCE, "wrold", offset_of(SOURCE, "wrold")));
    assert!(baseline.unmatched(&checked).is_empty(), "the entry was matched by this run");
}

#[test]
fn only_entries_the_run_could_have_produced_are_named() {
    let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let text = "src/lib.rs wrold 00000000\nsrc/no_such_file.rs wrold 00000000\n";
    let baseline = Baseline::parse(text, Utf8Path::new(FILE_NAME), root.clone()).expect("the entries are well formed");

    assert_eq!(
        baseline.unmatched(&[]),
        vec![String::from("`wrold` in src/no_such_file.rs")],
        "an existing file the run did not check says nothing about its entry"
    );
    assert_eq!(
        baseline.unmatched(&[root.join("src/lib.rs")]),
        vec![
            String::from("`wrold` in src/lib.rs"),
            String::from("`wrold` in src/no_such_file.rs")
        ]
    );
}

#[test]
fn a_baseline_reports_how_much_it_is_carrying() {
    let empty = Baseline::empty(root());

    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert!(empty.admits(&root().join("src/lib.rs"), SOURCE, "wrold", 21), "nothing is frozen");

    let baseline = baseline_of("src/lib.rs", SOURCE, "wrold");

    assert!(!baseline.is_empty());
    assert_eq!(baseline.len(), 1);
}

#[test]
fn a_recorder_reports_how_much_it_recorded() {
    let empty = Recorder::new(root());

    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.failures().len(), 0);

    let recorder = recorded("src/lib.rs", SOURCE, "wrold");

    assert!(!recorder.is_empty());
    assert_eq!(recorder.len(), 1);
}

#[test]
fn a_file_that_could_not_be_read_is_named_rather_than_frozen() {
    // Freezing nothing for an unreadable file would be indistinguishable from freezing nothing
    // for a clean one, and the next run would fail on findings the baseline was meant to hold.
    let mut host = BufferHost::new();
    let mut recorder = Recorder::new(root());

    recorder
        .failure(&mut host, &root().join("src/binary.rs"), "stream did not contain valid UTF-8")
        .expect("recording writes nothing");
    recorder.finish(&mut host, Summary::default()).expect("recording writes nothing");

    assert_eq!(recorder.failures().len(), 1);
    assert!(recorder.failures()[0].starts_with("src/binary.rs: "), "{:?}", recorder.failures());
    assert!(host.out().flush().is_ok(), "a recorder writes nothing to the host");
}

#[test]
fn a_failure_naming_a_control_character_is_recorded_inert() {
    let mut host = BufferHost::new();
    let mut recorder = Recorder::new(root());

    recorder
        .failure(&mut host, &root().join("src/a\n::error::b.rs"), "bad\u{1b}[2J\there")
        .expect("recording writes nothing");

    assert_eq!(recorder.failures(), ["src/a\\u{000A}::error::b.rs: bad\\u{001B}[2J\\u{0009}here"]);
}

#[test]
fn the_file_is_sorted_and_deduplicated_so_that_it_diffs_cleanly() {
    let mut host = BufferHost::new();
    let mut recorder = Recorder::new(root());

    for path in ["src/z.rs", "src/a.rs", "src/a.rs"] {
        recorder
            .file(
                &mut host,
                &FileFindings::new(&root().join(path), SOURCE, &[finding(SOURCE, "wrold")]),
            )
            .expect("recording writes nothing");
    }

    let text = recorder.render();
    let lines: Vec<&str> = text.lines().filter(|line| !line.starts_with('#')).collect();

    assert_eq!(lines.len(), 2, "the duplicate is written once: {text}");
    assert!(lines[0].starts_with("src/a.rs"), "{text}");
    assert!(lines[1].starts_with("src/z.rs"), "{text}");
}

#[cfg(windows)]
#[test]
fn a_windows_path_is_written_the_same_way_a_unix_one_is() {
    // The file is committed, so a separator that differed by platform would resurrect every
    // finding for whichever half of the team is on the other one.
    let entry = Entry::of(&root(), &root().join("src\\win.rs"), SOURCE, "wrold", 21);

    assert_eq!(entry.path, "src/win.rs");
}

#[cfg(unix)]
#[test]
fn a_unix_path_with_literal_backslashes_keeps_them() {
    let entry = Entry::of(&root(), &root().join("src\\win.rs"), SOURCE, "wrold", 21);

    assert_eq!(entry.path, "src\\win.rs");
}

#[test]
fn a_path_with_a_space_in_it_survives_the_round_trip() {
    let baseline = baseline_of("src/my docs/a b.rs", SOURCE, "wrold");

    assert!(!baseline.admits(&root().join("src/my docs/a b.rs"), SOURCE, "wrold", offset_of(SOURCE, "wrold")));
}

#[test]
fn a_path_that_would_read_as_a_comment_is_quoted_and_still_withdraws_its_finding() {
    let text = recorded("#notes.md", SOURCE, "wrold").render();
    let baseline = Baseline::parse(&text, Utf8Path::new(FILE_NAME), root()).expect("what was just written parses");

    assert!(
        text.ends_with(&format!("\"#notes.md\" wrold {:08x} #0\n", fingerprint("// the wrold is round"))),
        "{text}"
    );
    assert!(!baseline.admits(&root().join("#notes.md"), SOURCE, "wrold", offset_of(SOURCE, "wrold")));
    assert!(baseline.unmatched(&[]).is_empty(), "{:?}", baseline.unmatched(&[]));
}

#[test]
fn a_path_written_before_quoting_existed_reads_as_it_always_did() {
    let entry = Entry::parse("\"unterminated.md wrold 0000abcd #0").expect("an unquoted legacy path");
    assert_eq!(entry.path, "\"unterminated.md");

    let plain = Entry::parse("src/a#b.rs wrold 0000abcd #0").expect("a plain path");
    assert_eq!(plain.path, "src/a#b.rs");
    assert_eq!(plain.written_path(), "src/a#b.rs");
}

#[test]
fn comments_and_blank_lines_are_ignored() {
    let text = "# a note\n\n   \nsrc/lib.rs wrold 0000abcd\n";
    let baseline = Baseline::parse(text, Utf8Path::new(FILE_NAME), root()).expect("parses");

    assert_eq!(baseline.len(), 1);
}

#[test]
fn the_same_entry_written_twice_is_carried_once() {
    let text = "src/lib.rs wrold 0000abcd\nsrc/lib.rs wrold 0000abcd\n";
    let baseline = Baseline::parse(text, Utf8Path::new(FILE_NAME), root()).expect("parses");

    assert_eq!(baseline.len(), 1, "a badly merged file says nothing twice");
}

#[test]
fn a_line_that_is_not_an_entry_is_refused_by_name() {
    for text in [
        "nonsense\n",
        "src/lib.rs wrold\n",
        "src/lib.rs wrold zzzz\n",
        "src/lib.rs  0000abcd\n",
        " wrold 0000abcd\n",
    ] {
        let error = Baseline::parse(text, Utf8Path::new("some-baseline.txt"), root()).expect_err("refused");

        assert!(matches!(error, Error::Config { .. }), "{error}");
        assert!(error.to_string().contains("some-baseline.txt"), "{error}");
        assert!(error.to_string().contains("line 1"), "{error}");
    }
}

#[test]
fn an_entry_with_nothing_where_a_path_or_a_word_should_be_is_not_an_entry() {
    // Not reachable through `parse`, which trims each line first, but `Entry::parse` is what
    // decides what an entry is and it must not accept a nameless one.
    assert!(Entry::parse("  wrold 0000abcd").is_none());
}

#[test]
fn a_baseline_that_is_not_there_is_not_an_error() {
    let guard = TempDir::new().expect("a temporary directory");
    let dir = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

    assert!(
        Baseline::load(&dir.join(FILE_NAME), dir.clone())
            .expect("no file is no baseline")
            .is_none()
    );

    // A directory where the file should be is also not a baseline, and must not be read as one.
    fs::create_dir(dir.join(FILE_NAME)).expect("created");

    assert!(
        Baseline::load(&dir.join(FILE_NAME), dir.clone())
            .expect("still no baseline")
            .is_none()
    );
}

#[test]
fn a_baseline_that_is_there_is_read() {
    let guard = TempDir::new().expect("a temporary directory");
    let dir = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
    fs::write(dir.join(FILE_NAME), "src/lib.rs wrold 0000abcd\n").expect("written");

    let baseline = Baseline::load(&dir.join(FILE_NAME), dir.clone())
        .expect("readable")
        .expect("a file is a baseline");

    assert_eq!(baseline.len(), 1);
}

#[test]
fn a_baseline_that_cannot_be_read_is_reported() {
    let guard = TempDir::new().expect("a temporary directory");
    let dir = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
    let path = dir.join("missing").join(FILE_NAME);

    // `is_file` says no for a path whose parent does not exist, so the unreadable case has to
    // be made with a file that is there and cannot be opened.
    fs::write(dir.join(FILE_NAME), [0xff, 0xfe, 0x00]).expect("written");

    let error = Baseline::load(&dir.join(FILE_NAME), dir.clone()).expect_err("not UTF-8, so not a baseline");

    assert!(matches!(error, Error::Io { .. }), "{error}");
    assert!(Baseline::load(&path, dir).expect("a missing parent is a missing file").is_none());
}

#[test]
fn baseline_files_are_excluded_without_removing_source_files() {
    let guard = TempDir::new().expect("a temporary directory");
    let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
    let baseline = root.join(FILE_NAME);
    let source = root.join("src/lib.rs");
    fs::create_dir_all(source.parent().expect("parent")).expect("created");
    fs::write(&baseline, "# baseline\n").expect("written");
    fs::write(&source, "// source\n").expect("written");
    let mut files = vec![source.clone(), root.join(".").join(FILE_NAME)];

    exclude(&mut files, &[baseline]);

    assert_eq!(files, [source]);
}

#[test]
fn the_line_a_word_is_on_is_found_wherever_it_sits() {
    assert_eq!(line_at(SOURCE, 0), "// the first line");
    assert_eq!(line_at(SOURCE, 21), "// the wrold is round");
    assert_eq!(line_at(SOURCE, SOURCE.len()), "");
    assert_eq!(line_at("one line, no newline", 4), "one line, no newline");

    // Neither of these can arise from a real finding, and answering rather than panicking is
    // what keeps a bad span a wrong report instead of a crash.
    assert_eq!(line_at(SOURCE, SOURCE.len() * 2), "");
    assert_eq!(line_at("héllo wrold", 1), "héllo wrold", "an offset inside a character");
}

#[test]
fn the_fingerprint_is_the_value_it_has_always_been() {
    // Pinned literally, because this number is committed to other people's repositories: if it
    // ever changed, every baseline in the world would silently stop matching.
    assert_eq!(fingerprint(""), 0x811c_9dc5);
    assert_eq!(fingerprint("a"), 0xe40c_292c);
    assert_eq!(fingerprint("// the wrold is round"), 0x6383_91ea);
}

#[test]
fn an_entry_keys_the_line_and_occurrence_the_word_starts_on() {
    let path = root().join("src/lib.rs");

    let at_line_start = Entry::of(&root(), &path, "x\nab", "ab", 2);
    assert_eq!(at_line_start.fingerprint, fingerprint("ab"));

    let multibyte = Entry::of(&root(), &path, "x\n\u{e9}b", "\u{e9}b", 2);
    assert_eq!(multibyte.fingerprint, fingerprint("\u{e9}b"));

    let first = Entry::of(&root(), &path, "aa", "a", 0);
    assert_eq!(first.occurrence, 0);
    let second = Entry::of(&root(), &path, "aa", "a", 1);
    assert_eq!(second.occurrence, 1);
}

#[test]
fn an_entry_line_is_split_into_its_fields() {
    let current = Entry::parse("src/a.rs wrold 0000abcd  #3").expect("an entry with spaces before the occurrence");
    assert_eq!(
        current,
        Entry {
            path: String::from("src/a.rs"),
            word: String::from("wrold"),
            fingerprint: 0xabcd,
            occurrence: 3,
        }
    );

    let legacy = Entry::parse("src/a.rs wrold 0000abcd").expect("an entry without an occurrence");
    assert_eq!(legacy.occurrence, 0);

    assert_eq!(Entry::parse("wrold #1"), None);
    assert_eq!(Entry::parse("src/a.rs wrold 0000abcd #x"), None);
}

#[test]
fn the_rendered_file_starts_with_its_explanation() {
    let text = recorded("src/lib.rs", SOURCE, "wrold").render();

    assert!(
        text.starts_with("# Findings this project has agreed to carry, written by `spellotron baseline`.\n#\n# Each line is a path"),
        "{text}"
    );
    assert!(
        text.ends_with(&format!("src/lib.rs wrold {:08x} #0\n", fingerprint("// the wrold is round"))),
        "{text}"
    );
}

/// A path a project file could have, relative to the root, that a baseline can name.
fn relative_path() -> impl Strategy<Value = String> {
    collection::vec(
        select(
            &[
                "src",
                "my file.rs",
                "日本",
                "a#b",
                "x  y.md",
                "lib.rs",
                "#notes.md",
                " lead",
                "trail ",
                "\"quoted\"",
                "tab\there",
                "line\nbreak",
            ][..],
        ),
        1..4,
    )
    .prop_map(|parts| parts.join("/"))
}

proptest! {
    #[test]
    fn a_written_entry_reads_back_as_itself(
        path in relative_path(),
        word in "[^\\s]{1,12}",
        fingerprint in any::<u32>(),
        occurrence in any::<u32>(),
    ) {
        let entry = Entry { path, word, fingerprint, occurrence };
        let line = format!("{} {} {:08x} #{}", entry.written_path(), entry.word, entry.fingerprint, entry.occurrence);

        prop_assert_eq!(Entry::parse(&line), Some(entry));
    }

    #[test]
    fn a_baseline_withdraws_exactly_the_occurrences_it_recorded(
        path in relative_path(),
        lines in collection::vec(select(&["// wrold", "// x wrold", "wrold wrold", "café wrold", "plain"][..]), 1..10),
        frozen in collection::vec(any::<bool>(), 20),
    ) {
        let source = lines.join("\n");
        let path = root().join(path);
        let offsets: Vec<usize> = source.match_indices("wrold").map(|(at, _word)| at).collect();
        let recorded: Vec<Finding> = offsets.iter().zip(&frozen).filter(|&(_at, &frozen)| frozen).map(|(&at, _frozen)| finding_at("wrold", at)).collect();
        let mut recorder = Recorder::new(root());
        recorder.file(&mut BufferHost::new(), &FileFindings::new(&path, &source, &recorded)).expect("recording writes nothing");
        let baseline = Baseline::parse(&recorder.render(), Utf8Path::new(FILE_NAME), root()).expect("what was just written parses");

        let mut findings: Vec<Finding> = offsets.iter().map(|&at| finding_at("wrold", at)).collect();
        baseline.retain_admitted(&path, &source, &mut findings);

        let kept: Vec<usize> = findings.iter().map(|finding| finding.span().start).collect();
        let expected: Vec<usize> = offsets.iter().zip(&frozen).filter(|&(_at, &frozen)| !frozen).map(|(&at, _frozen)| at).collect();
        prop_assert_eq!(kept, expected, "{:?}", source);
        prop_assert!(baseline.unmatched(&[]).is_empty(), "{:?}", baseline.unmatched(&[]));
    }
}
