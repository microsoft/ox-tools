// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tests exercising the crate's public API.

mod tokenizer {
    use cargo_spellotron_engine::{Span, Tokenizer, Word};

    fn words(text: &str) -> Vec<&str> {
        Tokenizer::new().tokenize(text, 0).iter().map(Word::text).collect()
    }

    fn unsplit(text: &str) -> Vec<&str> {
        Tokenizer::new()
            .with_split_identifiers(false)
            .tokenize(text, 0)
            .iter()
            .map(Word::text)
            .collect()
    }

    #[test]
    fn an_uppercase_hexadecimal_literal_is_dropped_like_a_lowercase_one() {
        // `0XDEADBEEF` is written by real code and tokenizes to `XDEADBEEF`, which no dictionary
        // knows and no suggestion can fix.
        assert_eq!(words("0xdeadbeef here"), ["here"]);
        assert_eq!(words("0XDEADBEEF here"), ["here"]);

        // A literal with a separator in it is where the check earns its place: without it the
        // chunk breaks apart and its halves are looked up as words.
        assert_eq!(words("0xdead-cafe here"), ["here"]);
        assert_eq!(words("0XDEAD-CAFE here"), ["here"]);
    }

    #[test]
    fn a_typographic_apostrophe_is_trimmed_like_a_typewriter_one() {
        // Word processors and most Markdown renderers produce U+2019, so a quoted word in prose
        // arrives as \u{2019}word\u{2019} far more often than as 'word'.
        assert_eq!(words("\u{2019}quoted\u{2019} here"), ["quoted", "here"]);
        assert_eq!(words("'quoted' here"), ["quoted", "here"]);
    }

    #[test]
    fn plain_prose_splits_on_whitespace_and_punctuation() {
        assert_eq!(words("the quick brown fox."), ["the", "quick", "brown", "fox"]);
    }

    #[test]
    fn camel_case_splits_into_components() {
        assert_eq!(words("getUserId"), ["get", "User", "Id"]);
    }

    #[test]
    fn pascal_case_splits_into_components() {
        assert_eq!(words("HttpServer"), ["Http", "Server"]);
    }

    #[test]
    fn an_acronym_run_keeps_its_capitals_together() {
        assert_eq!(words("HTTPServer"), ["HTTP", "Server"]);
    }

    #[test]
    fn a_trailing_acronym_is_not_split() {
        assert_eq!(words("parseHTTP"), ["parse", "HTTP"]);
    }

    #[test]
    fn snake_case_splits_on_underscores() {
        assert_eq!(words("parse_aff_file"), ["parse", "aff", "file"]);
    }

    #[test]
    fn screaming_snake_case_yields_whole_components() {
        assert_eq!(words("MAX_BUFFER_SIZE"), ["MAX", "BUFFER", "SIZE"]);
    }

    #[test]
    fn kebab_case_splits_on_hyphens() {
        assert_eq!(words("well-known-name"), ["well", "known", "name"]);
    }

    #[test]
    fn identifier_splitting_can_be_switched_off() {
        assert_eq!(unsplit("getUserId"), ["getUserId"]);
    }

    #[test]
    fn contractions_survive_tokenization() {
        assert_eq!(words("don't"), ["don't"]);
    }

    #[test]
    fn possessives_survive_tokenization() {
        assert_eq!(words("the parser's job"), ["the", "parser's", "job"]);
    }

    #[test]
    fn typographic_apostrophes_are_handled_like_ascii_ones() {
        assert_eq!(words("don\u{2019}t"), ["don\u{2019}t"]);
    }

    #[test]
    fn quoting_apostrophes_are_stripped() {
        assert_eq!(words("'quoted'"), ["quoted"]);
    }

    #[test]
    fn urls_are_dropped_whole() {
        assert_eq!(words("see https://example.com/thingy now"), ["see", "now"]);
    }

    #[test]
    fn email_addresses_are_dropped_whole() {
        assert_eq!(words("mail someone@example.com today"), ["mail", "today"]);
    }

    #[test]
    fn paths_are_dropped_whole() {
        assert_eq!(words("in src/parse/mod.rs there"), ["in", "there"]);
        assert_eq!(words("in src\\parse\\mod.rs there"), ["in", "there"]);
    }

    #[test]
    fn hex_literals_are_dropped_whole() {
        assert_eq!(words("value 0xdeadbeef here"), ["value", "here"]);
    }

    #[test]
    fn numbers_and_punctuation_yield_no_words() {
        assert_eq!(words("42 3.14 --- ..."), [] as [&str; 0]);
    }

    #[test]
    fn spans_point_at_the_original_text() {
        let text = "the quick fox";
        let found = Tokenizer::new().tokenize(text, 0);

        assert_eq!(found[1].text(), "quick");
        assert_eq!(found[1].span(), Span::new(4, 9));
        assert_eq!(found[1].span().slice(text), Some("quick"));
    }

    #[test]
    fn spans_within_a_split_identifier_point_at_the_component() {
        let text = "getUserId";
        let found = Tokenizer::new().tokenize(text, 0);

        assert_eq!(found[1].span(), Span::new(3, 7));
        assert_eq!(found[1].span().slice(text), Some("User"));
    }

    #[test]
    fn the_base_offset_is_added_to_every_span() {
        let found = Tokenizer::new().tokenize("quick", 100);

        assert_eq!(found[0].span(), Span::new(100, 105));
    }

    #[test]
    fn a_repeated_chunk_gets_distinct_spans() {
        // A chunk offset found by searching rather than by position would give both of these the
        // same span, and the second diagnostic would point at the first word.
        let found = Tokenizer::new().tokenize("word word", 0);

        assert_eq!(found[0].span(), Span::new(0, 4));
        assert_eq!(found[1].span(), Span::new(5, 9));
    }

    #[test]
    fn non_latin_scripts_are_tokenized_rather_than_dropped() {
        assert_eq!(words("Привет мир"), ["Привет", "мир"]);
    }

    #[test]
    fn multibyte_text_yields_spans_on_character_boundaries() {
        let text = "naïve café";
        let found = Tokenizer::new().tokenize(text, 0);

        assert_eq!(found[0].span().slice(text), Some("naïve"));
        assert_eq!(found[1].span().slice(text), Some("café"));
    }

    #[test]
    fn empty_text_yields_no_words() {
        assert_eq!(words(""), [] as [&str; 0]);
        assert_eq!(words("   \n\t  "), [] as [&str; 0]);
    }

    #[test]
    fn a_dotted_name_is_not_a_word() {
        assert!(words("see build.rs for details").iter().all(|word| *word != "build.rs"));
        assert_eq!(words("see build.rs for details"), ["see", "for", "details"]);
    }

    #[test]
    fn a_sentence_ending_in_a_full_stop_still_yields_its_last_word() {
        assert_eq!(words("that is all."), ["that", "is", "all"]);
    }

    #[test]
    fn an_abbreviation_is_left_alone_rather_than_reported() {
        assert_eq!(words("some words, e.g. these"), ["some", "words", "these"]);
    }

    #[test]
    fn text_between_backticks_is_skipped() {
        assert_eq!(words("a `serde_json` name"), ["a", "name"]);
    }

    #[test]
    fn a_word_after_a_code_span_keeps_its_position() {
        let text = "a `code` wrod";
        let found = Tokenizer::new().tokenize(text, 0);

        assert_eq!(found.len(), 2);
        assert_eq!(found[1].text(), "wrod");
        assert_eq!(found[1].span(), Span::new(9, 13));
        assert_eq!(text.get(9..13), Some("wrod"));
    }

    #[test]
    fn a_fenced_block_is_skipped_whole() {
        assert_eq!(words("before ``` let mispeled = 1; ``` after"), ["before", "after"]);
    }

    #[test]
    fn a_run_of_backticks_only_closes_on_a_run_of_the_same_length() {
        // The inner single backtick is content, not a delimiter.
        assert_eq!(words("x ``a `b` c`` y"), ["x", "y"]);
    }

    #[test]
    fn an_unmatched_backtick_does_not_swallow_the_rest_of_the_text() {
        assert_eq!(words("a `unclosed wrod here"), ["a", "unclosed", "wrod", "here"]);
    }

    #[test]
    fn code_spans_can_be_checked_when_asked_for() {
        let found = Tokenizer::new().with_skip_code_spans(false).tokenize("a `wrod` here", 0);

        assert_eq!(found.iter().map(Word::text).collect::<Vec<_>>(), ["a", "wrod", "here"]);
    }

    #[test]
    fn the_buffer_form_appends_rather_than_replacing() {
        let tokenizer = Tokenizer::new();
        let mut buffer = Vec::new();

        tokenizer.tokenize_into("one", 0, &mut buffer);
        tokenizer.tokenize_into("two", 10, &mut buffer);

        assert_eq!(buffer.len(), 2);
        assert_eq!(buffer[1].span(), Span::new(10, 13));
    }

    #[test]
    fn the_default_tokenizer_is_the_one_new_makes() {
        // A default that quietly differed from `new` would give a caller who wrote `..default()`
        // a tokenizer with identifier splitting off, and silently unchecked identifiers is the
        // failure a spell checker cannot show anyone.
        let text = "getUserId `code` here";

        assert_eq!(Tokenizer::default(), Tokenizer::new());
        assert_eq!(
            Tokenizer::default().tokenize(text, 0).iter().map(Word::text).collect::<Vec<_>>(),
            words(text)
        );
    }

    #[test]
    fn a_bare_host_name_is_not_prose() {
        // A host name written without a scheme has no slash to give it away, so `www.` is the
        // only thing marking it as an address rather than a sentence.
        assert_eq!(words("see www.example.com today"), ["see", "today"]);
    }

    #[test]
    fn an_identifier_component_that_starts_with_a_digit_is_not_a_word() {
        assert_eq!(words("value_2nd_pass"), ["value", "pass"]);
    }
}

mod word {
    use cargo_spellotron_engine::{Span, Word};

    #[test]
    fn a_word_remembers_its_text_and_span() {
        let word = Word::new("hello", Span::new(4, 9));

        assert_eq!(word.text(), "hello");
        assert_eq!(word.span(), Span::new(4, 9));
    }

    #[test]
    fn all_caps_detects_acronyms() {
        assert!(Word::new("HTTP", Span::new(0, 4)).is_all_caps());
        assert!(!Word::new("Http", Span::new(0, 4)).is_all_caps());
        assert!(!Word::new("http", Span::new(0, 4)).is_all_caps());
    }

    #[test]
    fn all_caps_requires_a_cased_character() {
        // Otherwise "123" and "" would both read as acronyms and be skipped for the wrong reason.
        assert!(!Word::new("123", Span::new(0, 3)).is_all_caps());
        assert!(!Word::new("", Span::new(0, 0)).is_all_caps());
    }

    #[test]
    fn all_caps_tolerates_uncased_characters_among_capitals() {
        assert!(Word::new("HTTP2", Span::new(0, 5)).is_all_caps());
    }

    #[test]
    fn digits_are_detected() {
        assert!(Word::new("sha256", Span::new(0, 6)).has_digit());
        assert!(!Word::new("sha", Span::new(0, 3)).has_digit());
    }

    #[test]
    fn length_is_counted_in_characters_not_bytes() {
        let word = Word::new("naïve", Span::new(0, 6));

        assert_eq!(word.char_len(), 5);
        assert_eq!(word.span().len(), 6);
    }
}
