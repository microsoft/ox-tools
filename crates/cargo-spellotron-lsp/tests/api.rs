// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tests exercising the crate's public API.

mod analyzer {
    use camino::Utf8Path;
    use cargo_spellotron_lsp::{Analyzer, Issue, IssueKind, IssueSeverity};
    use cargo_spellotron_text::Span;

    /// An analyzer that flags one fixed word, for testing the server without a dictionary.
    struct Fixed;

    impl Analyzer for Fixed {
        fn analyze(&mut self, _path: &Utf8Path, source: &str, out: &mut Vec<Issue>) {
            if let Some(offset) = source.find("mispelled") {
                out.push(Issue {
                    word: String::from("mispelled"),
                    span: Span::new(offset, offset + "mispelled".len()),
                    kind: IssueKind::Spelling,
                    suggestions: vec![String::from("misspelled")],
                    expected: None,
                    note: None,
                    severity: IssueSeverity::Ordinary,
                });
            }
        }
    }

    #[test]
    fn an_analyzer_reports_what_it_finds() {
        let mut found = Vec::new();

        Fixed.analyze(Utf8Path::new("a.rs"), "// a mispelled word", &mut found);

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word, "mispelled");
        assert_eq!(found[0].suggestions, vec![String::from("misspelled")]);
    }

    #[test]
    fn issue_kinds_have_stable_names_display_and_fixability() {
        let cases = [
            (IssueKind::Spelling, "spelling"),
            (IssueKind::Capitalization, "capitalization"),
            (IssueKind::Replacement, "replace"),
            (IssueKind::Correction, "typo"),
            (IssueKind::Link, "link"),
            (IssueKind::Anchor, "anchor"),
            (IssueKind::Variant, "variant"),
        ];

        for (kind, name) in cases {
            assert_eq!(kind.name(), name);
            assert_eq!(kind.to_string(), name);
            assert_eq!(serde_json::to_string(&kind).expect("serialized kind"), format!("\"{name}\""));
        }
    }

    #[test]
    fn issue_severity_has_stable_serialized_forms() {
        let severity = IssueSeverity::Ordinary;

        assert_eq!(severity.name(), "ordinary");
        assert_eq!(severity.to_string(), "ordinary");
        assert_eq!(serde_json::to_string(&severity).expect("serialized severity"), "\"ordinary\"");
    }

    #[test]
    fn an_analyzer_that_cannot_remember_words_says_so_rather_than_failing_silently() {
        // The default is a refusal with a message, not a panic and not a quiet success that loses
        // the user's word.
        let error = Fixed.remember("spellotron").expect_err("the default declines");

        assert_eq!(error.word(), "spellotron");
        assert!(error.is_unsupported());
    }

    #[test]
    fn an_analyzer_that_cannot_remember_words_for_the_user_says_so_too() {
        let error = Fixed.remember_everywhere("spellotron").expect_err("the default declines");

        assert_eq!(error.word(), "spellotron");
        assert!(error.is_everywhere());
    }

    #[test]
    fn an_analyzer_with_no_trouble_to_report_hands_over_nothing_to_show_the_user() {
        // The default has to be silence: a server that showed a message for every analyzer that
        // did not override this would interrupt the user on every keystroke.
        assert_eq!(Fixed.take_notice(), None);
    }

    #[test]
    fn optional_analyzer_capabilities_default_to_unavailable() {
        assert!(!Fixed.supports_hover());
        assert_eq!(Fixed.ignore_directive(Utf8Path::new("a.rs"), "text", Some("word")), None);
        assert_eq!(Fixed.ignore_directive(Utf8Path::new("a.rs"), "text", None), None);
    }
}

mod documents {
    use core::iter;
    use core::str::FromStr as _;

    use cargo_spellotron_lsp::Documents;
    use lsp_types::Uri;

    fn uri(path: &str) -> Uri {
        Uri::from_str(&format!("file://{path}")).expect("a valid URI")
    }

    #[test]
    fn an_opened_document_can_be_read_back() {
        let mut documents = Documents::new();

        documents.open(uri("/src/lib.rs"), String::from("// text"));

        assert_eq!(documents.text(&uri("/src/lib.rs")), Some("// text"));
    }

    #[test]
    fn an_update_replaces_what_was_there() {
        let mut documents = Documents::new();
        documents.open(uri("/src/lib.rs"), String::from("// before"));

        documents.update(uri("/src/lib.rs"), String::from("// after"));

        assert_eq!(documents.text(&uri("/src/lib.rs")), Some("// after"));
        assert_eq!(documents.len(), 1, "an update must not add a second document");
    }

    #[test]
    fn a_closed_document_is_forgotten() {
        // Holding on to closed documents would make a long editing session grow without bound.
        let mut documents = Documents::new();
        documents.open(uri("/src/lib.rs"), String::from("// text"));

        documents.close(&uri("/src/lib.rs"));

        assert_eq!(documents.text(&uri("/src/lib.rs")), None);
        assert!(documents.is_empty());
    }

    #[test]
    fn closing_a_document_that_was_never_open_is_harmless() {
        let mut documents = Documents::new();

        documents.close(&uri("/src/lib.rs"));

        assert!(documents.is_empty());
    }

    #[test]
    fn documents_are_kept_apart_by_uri() {
        let mut documents = Documents::new();

        documents.open(uri("/src/one.rs"), String::from("// one"));
        documents.open(uri("/src/two.rs"), String::from("// two"));

        assert_eq!(documents.text(&uri("/src/one.rs")), Some("// one"));
        assert_eq!(documents.text(&uri("/src/two.rs")), Some("// two"));
        assert_eq!(documents.len(), 2);
    }

    #[test]
    fn every_open_document_can_be_visited() {
        // Needed when the configuration changes and everything has to be checked again.
        let mut documents = Documents::new();
        documents.open(uri("/src/one.rs"), String::from("// one"));
        documents.open(uri("/src/two.rs"), String::from("// two"));

        let mut seen: Vec<&str> = documents.iter().map(|(_, text)| text).collect();
        seen.sort_unstable();

        assert_eq!(seen, vec!["// one", "// two"]);
    }

    #[test]
    fn documents_collect_and_extend_from_owned_entries() {
        let one = uri("/src/one.rs");
        let two = uri("/src/two.rs");
        let mut documents: Documents = iter::once((one.clone(), String::from("// one"))).collect();

        documents.extend([(two.clone(), String::from("// two"))]);

        assert_eq!(documents.text(&one), Some("// one"));
        assert_eq!(documents.text(&two), Some("// two"));
    }

    #[test]
    fn owned_shared_and_mutable_iteration_are_exact_sized() {
        let mut documents: Documents = [
            (uri("/src/one.rs"), String::from("// one")),
            (uri("/src/two.rs"), String::from("// two")),
        ]
        .into_iter()
        .collect();

        assert_eq!((&documents).into_iter().size_hint(), (2, Some(2)));
        assert_eq!((&mut documents).into_iter().size_hint(), (2, Some(2)));

        for (_, text) in &mut documents {
            text.push_str(" changed");
        }

        let owned = documents.into_iter();
        assert_eq!(owned.size_hint(), (2, Some(2)));
        assert!(owned.map(|(_, text)| text).all(|text| text.ends_with(" changed")));
    }

    #[test]
    fn iter_mut_gives_direct_mutable_access_to_every_open_document() {
        let uri = uri("/a.rs");
        let mut documents = Documents::new();
        documents.open(uri.clone(), String::from("original"));

        for (_, text) in documents.iter_mut() {
            text.push_str(" edited");
        }

        assert_eq!(documents.text(&uri), Some("original edited"));
    }

    #[test]
    fn borrowed_and_owned_iterators_return_every_uri_text_pair_then_end() {
        let one = (uri("/one"), "first".to_owned());
        let two = (uri("/two"), "second".to_owned());
        let documents: Documents = [one.clone(), two.clone()].into_iter().collect();
        assert!(!documents.is_empty());
        let mut borrowed = (&documents).into_iter();
        let mut seen = Vec::new();
        for remaining in [1, 0] {
            let (uri, text) = borrowed.next().expect("another document");
            seen.push((uri.clone(), text.to_owned()));
            assert_eq!(borrowed.len(), remaining);
        }
        assert_eq!(borrowed.next(), None);
        seen.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(seen, [one.clone(), two.clone()]);
        let mut owned = documents.into_iter();
        let mut seen = Vec::new();
        for remaining in [1, 0] {
            seen.push(owned.next().expect("another document"));
            assert_eq!(owned.len(), remaining);
        }
        assert_eq!(owned.next(), None);
        seen.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(seen, [one, two]);
    }
}

mod errors {
    use core::error::Error;

    use cargo_spellotron_lsp::{DocumentLoadError, InitializeError, RememberError, ServeError};

    const fn assert_canonical<E: Error + Send + Sync>() {}

    #[test]
    fn public_errors_are_canonical_thread_safe_types() {
        assert_canonical::<DocumentLoadError>();
        assert_canonical::<InitializeError>();
        assert_canonical::<RememberError>();
        assert_canonical::<ServeError>();
    }
}

mod position {
    use cargo_spellotron_lsp::TextIndex;
    use lsp_types::Position;
    use proptest::collection;
    use proptest::prelude::{Just, Strategy, any, prop_assert_eq, prop_oneof, proptest};

    const TEXT: &str = "first line\nsecond line\nthird line\n";

    const fn at(line: u32, character: u32) -> Position {
        Position { line, character }
    }

    #[test]
    fn the_protocol_counts_lines_from_zero() {
        // Unlike the text report, which counts from one because that is what people read.
        assert_eq!(TextIndex::new(TEXT).position(0), at(0, 0));
    }

    #[test]
    fn an_offset_within_a_line_gives_its_character() {
        assert_eq!(TextIndex::new(TEXT).position(6), at(0, 6));
    }

    #[test]
    fn the_byte_after_a_newline_starts_the_next_line() {
        assert_eq!(TextIndex::new(TEXT).position(11), at(1, 0));
    }

    #[test]
    fn characters_are_counted_in_utf16_code_units() {
        // An emoji is one character, two UTF-16 code units, and four bytes; getting this wrong
        // puts every squiggle after it in the wrong place.
        let text = "// \u{1f600} word\n";
        let index = TextIndex::new(text);

        let offset = text.find("word").expect("the word is there");

        assert_eq!(index.position(offset), at(0, 6));
    }

    #[test]
    fn an_accented_character_is_one_code_unit() {
        let text = "// café word\n";
        let index = TextIndex::new(text);

        let offset = text.find("word").expect("the word is there");

        assert_eq!(index.position(offset), at(0, 8));
    }

    #[test]
    fn positions_round_trip_back_to_offsets() {
        let index = TextIndex::new(TEXT);

        for offset in 0..TEXT.len() {
            assert_eq!(index.offset(index.position(offset)), offset, "offset {offset} did not survive");
        }
    }

    #[test]
    fn positions_round_trip_through_multi_byte_text() {
        let text = "// café \u{1f600} word\n// second\n";
        let index = TextIndex::new(text);

        for (offset, _) in text.char_indices() {
            assert_eq!(index.offset(index.position(offset)), offset, "offset {offset} did not survive");
        }
    }

    #[test]
    fn a_position_past_the_end_of_a_line_lands_at_its_end() {
        let index = TextIndex::new(TEXT);

        assert_eq!(index.offset(at(0, 500)), 10);
    }

    #[test]
    fn a_position_past_an_lf_line_stops_before_the_terminator() {
        let text = "first\nsecond";
        let index = TextIndex::new(text);

        assert_eq!(index.offset(at(0, 500)), text.find('\n').expect("an LF"));
    }

    #[test]
    fn a_position_past_a_crlf_line_stops_before_both_terminator_bytes() {
        let text = "first\r\nsecond";
        let index = TextIndex::new(text);

        assert_eq!(index.offset(at(0, 500)), text.find('\r').expect("a CRLF"));
    }

    #[test]
    fn a_bare_cr_starts_a_new_line_in_both_directions() {
        let text = "first\rsecond";
        let index = TextIndex::new(text);
        let second = text.find("second").expect("the second line");

        assert_eq!(index.position(second), at(1, 0));
        assert_eq!(index.offset(at(1, 0)), second);
        assert_eq!(index.offset(at(0, 500)), text.find('\r').expect("a CR"));
    }

    #[test]
    fn a_position_on_a_multibyte_line_clamps_before_its_crlf() {
        let text = "\u{1f600} café\r\nsecond";
        let index = TextIndex::new(text);
        let end = text.find('\r').expect("a CRLF");

        assert_eq!(index.offset(at(0, 7)), end);
        assert_eq!(index.offset(at(0, 500)), end);
    }

    #[test]
    fn a_position_past_the_end_of_the_document_lands_at_its_end() {
        let index = TextIndex::new(TEXT);

        assert_eq!(index.offset(at(500, 0)), TEXT.len());
    }

    #[test]
    fn an_offset_past_the_end_of_the_document_lands_at_its_end() {
        let index = TextIndex::new("abc");

        assert_eq!(index.position(9_999), at(0, 3));
    }

    #[test]
    fn an_empty_document_has_one_position() {
        let index = TextIndex::new("");

        assert_eq!(index.position(0), at(0, 0));
        assert_eq!(index.offset(at(0, 0)), 0);
    }

    #[test]
    fn mixed_and_consecutive_line_breaks_have_exact_positions() {
        let text = "\r\nA\r\r\n\n😀é";
        let index = TextIndex::new(text);
        for (byte, line, column) in [
            (0, 0, 0),
            (2, 1, 0),
            (3, 1, 1),
            (4, 2, 0),
            (6, 3, 0),
            (7, 4, 0),
            (11, 4, 2),
            (13, 4, 3),
        ] {
            assert_eq!(index.position(byte), at(line, column), "byte {byte}");
        }
        for (line, start, end) in [(0, 0, 0), (1, 2, 3), (2, 4, 4), (3, 6, 6), (4, 7, 13)] {
            assert_eq!(index.offset(at(line, 0)), start);
            assert_eq!(index.offset(at(line, 99)), end);
        }
        assert_eq!(index.offset(at(4, 1)), 11, "a split surrogate clamps after its scalar");
        assert_eq!(index.position(8), at(4, 0), "an interior UTF-8 byte has no valid prefix");
        assert_eq!(TextIndex::new("\r\n").position(2), at(1, 0));
        assert_eq!(TextIndex::new("\rX").position(1), at(1, 0));
        assert_eq!(TextIndex::new("\n\r").offset(at(1, 9)), 1);
        assert_eq!(TextIndex::new("\r\r").offset(at(1, 9)), 1);
    }

    /// Text mixing every UTF-8 width, astral characters, and every kind of line break, long
    /// enough for one line to span several of the index's checkpoints.
    fn text() -> impl Strategy<Value = String> {
        let character = prop_oneof![
            Just('a'),
            Just('\u{e9}'),
            Just('\u{20ac}'),
            Just('\u{1f600}'),
            Just('\r'),
            Just('\n'),
            any::<char>(),
        ];
        collection::vec(character, 0..700).prop_map(String::from_iter)
    }

    /// Where each line of `text` starts, reading `\r\n`, `\r`, and `\n` as one break each.
    fn line_starts(text: &str) -> Vec<usize> {
        let mut starts = vec![0];
        let mut characters = text.char_indices().peekable();

        while let Some((offset, character)) = characters.next() {
            match character {
                '\r' if characters.next_if(|&(_, next)| next == '\n').is_some() => starts.push(offset + 2),
                '\r' | '\n' => starts.push(offset + 1),
                _ => {}
            }
        }

        starts
    }

    proptest! {
        #[test]
        fn every_character_boundary_maps_to_its_line_and_utf16_column_and_back(text in text()) {
            let index = TextIndex::new(&text);
            let starts = line_starts(&text);
            let boundaries = text.char_indices().map(|(offset, _)| offset).chain([text.len()]);

            for offset in boundaries {
                let line = starts.partition_point(|&start| start <= offset) - 1;
                let column = text[starts[line]..offset].encode_utf16().count();
                let position = at(u32::try_from(line).expect("a generated text has few lines"), u32::try_from(column).expect("a generated line is short"));
                prop_assert_eq!(index.position(offset), position, "offset {}", offset);

                // The protocol cannot address the inside of a CRLF, so the position of its LF
                // clamps back to the end of the line's content.
                let inside_crlf = text[..offset].ends_with('\r') && text[offset..].starts_with('\n');
                let expected = if inside_crlf { offset - 1 } else { offset };
                prop_assert_eq!(index.offset(position), expected, "offset {}", offset);
            }

            prop_assert_eq!(index.position(text.len() + 1), index.position(text.len()));
            let lines = u32::try_from(starts.len()).expect("a generated text has few lines");
            prop_assert_eq!(index.offset(at(lines, 0)), text.len());
            for (line, &start) in starts.iter().enumerate() {
                let content = text[start..].split(['\r', '\n']).next().unwrap_or_default();
                let line = u32::try_from(line).expect("a generated text has few lines");
                prop_assert_eq!(index.offset(at(line, u32::MAX)), start + content.len(), "line {}", line);
            }
        }
    }
}
