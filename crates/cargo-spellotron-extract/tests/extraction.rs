// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What the scanner finds, and — more importantly — what it refuses to find.
//!
//! Every test here is a false positive or a false negative that a spell checker for code will
//! otherwise produce. They are integration tests rather than unit tests because they are written
//! against the promise the crate makes to a caller, not against the scanner's internals: the
//! table-driven design exists so that the scanner can be rewritten without these changing.

use cargo_spellotron_extract::{Language, Segment, SegmentKind, extract};

/// The text of every segment found, in order.
fn texts(language: Language, source: &str) -> Vec<&str> {
    extract(language, source)
        .iter()
        .filter_map(|segment| segment.text(source))
        .collect()
}

/// The text of every segment of one kind.
fn texts_of(language: Language, source: &str, kind: SegmentKind) -> Vec<&str> {
    extract(language, source)
        .iter()
        .filter(|segment| segment.kind() == kind)
        .filter_map(|segment| segment.text(source))
        .collect()
}

/// The start and end of every segment of one kind.
fn spans_of(source: &str, language: Language, kind: SegmentKind) -> Vec<(usize, usize)> {
    extract(language, source)
        .iter()
        .filter(|segment| segment.kind() == kind)
        .map(|segment| (segment.span().start, segment.span().end))
        .collect()
}

/// The kind of every segment found, in order.
fn kinds(language: Language, source: &str) -> Vec<SegmentKind> {
    extract(language, source).iter().map(Segment::kind).collect()
}

#[test]
fn adjacent_scanner_constructs_preserve_raw_utf8_spans_and_resume_at_delimiters() {
    for (language, source, expected) in [
        (
            Language::Rust,
            "/**é*//*ß*///終\n\"x\\\"é\"/*q*/let _élan=0;",
            vec!["é", "ß", "終", "x\\\"é", "q", "_élan"],
        ),
        (
            Language::Rust,
            "/* outer /* nested *//* adjacent */ end *///last",
            vec!["outer /* nested *//* adjacent */ end", "last"],
        ),
        (Language::Rust, "/*é*/\"z\"//q", vec!["é", "z", "q"]),
        (Language::Rust, "/*word*////", vec!["word"]),
        (Language::Rust, "\"a\"\"b\"", vec!["a", "b"]),
        (Language::Rust, "\"first\" arbitrary_code \"second\"", vec!["first", "second"]),
        (Language::Lua, "x--[[block]]\"string\"--line", vec!["block", "string", "line"]),
        (Language::Haskell, "x-- | docs\n", vec!["docs"]),
        (
            Language::Rust,
            "éfn hidden;let _=0;let _1=0;let _word=0;let élan=0;",
            vec!["_word", "élan"],
        ),
        (Language::Rust, "let mut\u{2003}élan=0;", vec!["élan"]),
        (Language::C, "\"open\n//found", vec!["found"]),
        (Language::Rust, "r#\"alpha \"beta\"", vec!["beta"]),
        (Language::Rust, "arbitrary é code", vec![]),
        (Language::Rust, "", vec![]),
    ] {
        let segments = extract(language, source);
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.text(source).expect("scanner segments must be valid slices of their source"))
                .collect::<Vec<_>>(),
            expected,
            "{source:?}"
        );
        let mut previous_end = 0;
        for (segment, expected_text) in segments.iter().zip(expected) {
            let span = segment.span();
            let expected_start = previous_end
                + source[previous_end..]
                    .find(expected_text)
                    .expect("each expected segment is literal text present in the test source");
            assert_eq!(span.start, expected_start, "{source:?}");
            assert_eq!(span.end, expected_start + expected_text.len(), "{source:?}");
            previous_end = span.end;
        }
    }
}

#[test]
fn markdown_indentation_and_lists_keep_only_prose_across_state_transitions() {
    for (source, expected) in [
        (
            "    hidden\n\n    still hidden\nvisible\n    paragraph continuation\n",
            vec!["visible", "paragraph continuation"],
        ),
        (
            "- bullet\n\n    list continuation\n\n    more prose\n",
            vec!["- bullet", "list continuation", "more prose"],
        ),
        (
            "- bullet\n continuation\n\n    list prose\n",
            vec!["- bullet", "continuation", "list prose"],
        ),
        ("- bullet\nplain\n\n    hidden\n", vec!["- bullet", "plain"]),
        ("para\n one space\n\n    hidden\n", vec!["para", "one space"]),
        ("para\n    - continuation\n\n    hidden\n", vec!["para", "- continuation"]),
        ("para\n     - continuation\n\n    hidden\n", vec!["para", "- continuation"]),
        ("   three columns\n\n    four columns\n", vec!["three columns"]),
        (
            "- bullet\n    four spaces\n\n    continued list\n",
            vec!["- bullet", "four spaces", "continued list"],
        ),
        ("    hidden\n```\ncode\n```\n    prose after fence\n", vec!["prose after fence"]),
        ("\n~~~\ncode\n~~~\n    prose after fence\n", vec!["prose after fence"]),
        ("1. numbered\n\n    continuation\n", vec!["1. numbered", "continuation"]),
        ("1) numbered\n\n    continuation\n", vec!["1) numbered", "continuation"]),
        (". not a list\n\n    hidden\n", vec![". not a list"]),
        (") not a list\n\n    hidden\n", vec![") not a list"]),
        ("123not a list\n\n    hidden\n", vec!["123not a list"]),
        ("123\n\n    hidden\n", vec!["123"]),
        ("\tcode\nvisible\n", vec!["visible"]),
    ] {
        assert_eq!(texts(Language::Markdown, source), expected, "{source:?}");
    }
}

#[test]
fn markdown_fences_require_three_matching_delimiters_and_a_clean_closer() {
    for (source, expected) in [
        ("alpha\nhidden\nomega\n", vec!["alpha", "hidden", "omega"]),
        ("aaa\nvisible\n", vec!["aaa", "visible"]),
        ("~\nvisible\n~\n", vec!["~", "visible", "~"]),
        ("~~\nvisible\n~~\n", vec!["~~", "visible", "~~"]),
        ("~x~~\nvisible", vec!["~x~~", "visible"]),
        ("``\nvisible\n``\n", vec!["``", "visible", "``"]),
        ("````\nhidden\n``` not closed\n```\nstill hidden\n````\nvisible\n", vec!["visible"]),
        ("~~~\nhidden\n``` \nstill hidden\n~~~x~~~\nhidden\n~~~\nvisible", vec!["visible"]),
    ] {
        assert_eq!(texts(Language::Markdown, source), expected, "{source:?}");
    }
}

#[test]
fn a_quote_inside_a_character_literal_does_not_open_a_string() {
    for language in [Language::Rust, Language::C] {
        for literal in ["'\"'", "'\\\"'", "'\\''", "'\\\\'"] {
            let source = format!("let quote = {literal}; // a mispeled comment\nlet text = \"closing\";\n");
            assert_eq!(
                texts_of(language, &source, SegmentKind::Comment),
                ["a mispeled comment"],
                "{language:?}: {source:?}"
            );
            assert_eq!(
                texts_of(language, &source, SegmentKind::StringLiteral),
                ["closing"],
                "{language:?}: {source:?}"
            );
        }
    }
}

#[test]
fn rust_lifetimes_and_labels_are_not_character_literals() {
    let source = "fn f<'a, 'b>(x: &'a str) -> &'b str { 'outer: loop { break 'outer; } \"text\" } // tail '\"'\n";

    assert_eq!(texts_of(Language::Rust, source, SegmentKind::StringLiteral), ["text"]);
    assert_eq!(texts_of(Language::Rust, source, SegmentKind::Comment), ["tail '\"'"]);
}

#[test]
fn markdown_inline_skips_preserve_surrounding_last_bytes_and_raw_unicode() {
    for (source, expected) in [
        ("é `code`ß", vec!["é", "ß"]),
        ("a `code`b `other`c", vec!["a", "b", "c"]),
        ("`a`é `b`終", vec!["é", "終"]),
        ("é [label](target)ß", vec!["é [label", "ß"]),
        ("a] b) c", vec!["a] b) c"]),
        ("a]`code`b", vec!["a]", "b"]),
        ("a ``code ` still code``b", vec!["a", "b"]),
        ("a `code `` still code`b", vec!["a", "b"]),
        ("unclosed `é", vec!["unclosed `é"]),
        ("[unfinished](target", vec!["[unfinished](target"]),
        ("[a](x/a(b) \"teh\")ß", vec!["[a", "ß"]),
        ("[a](x\\) \"teh\")ß", vec!["[a", "ß"]),
        ("[a](x(b) teh", vec!["[a](x(b) teh"]),
        ("[a](x \"Version (\") teh)", vec!["[a", "teh)"]),
        ("[a](x 'q(')ß", vec!["[a", "ß"]),
        ("[a](x (t))ß", vec!["[a", "ß"]),
        ("[a](<x y>)ß", vec!["[a", "ß"]),
        ("[a](x\\(y)ß", vec!["[a", "ß"]),
        ("[a]( )ß", vec!["[a", "ß"]),
        ("[a](<>(t))", vec!["[a](<>(t))"]),
        ("[a]( x)ß", vec!["[a", "ß"]),
        ("[a](x 't' )ß", vec!["[a", "ß"]),
        ("[a](<<>)ß", vec!["[a](<<>)ß"]),
        ("[a](<x", vec!["[a](<x"]),
        ("[a](x(y z)", vec!["[a](x(y z)"]),
        ("[a](x 't' y)", vec!["[a](x 't' y)"]),
        ("[a](x 't)", vec!["[a](x 't)"]),
        ("é\0x", vec!["é\0x"]),
        ("final字", vec!["final字"]),
    ] {
        assert_eq!(texts(Language::Markdown, source), expected, "{source:?}");
    }
}

#[test]
fn fenced_comment_runs_end_at_real_code_blank_lines_and_kind_changes() {
    for (language, source, expected) in [
        (Language::Rust, "// ```\n// hidden\n// ```\n// visible", vec!["visible"]),
        (Language::Rust, "// ```\n// hidden\n\n// visible", vec!["visible"]),
        (Language::Rust, "// ```\n//\n\n//\n// visible", vec!["visible"]),
        (Language::Rust, "// ```\n// hidden\nx// visible", vec!["visible"]),
        (Language::Rust, "// ```\n// hidden\n0// visible", vec!["visible"]),
        (Language::Rust, "// ```\n/// visible", vec!["visible"]),
        (Language::Rust, "// ```\n\"visible\"", vec!["visible"]),
        (Language::Rust, "/*```*//*hidden*//*```*//*visible*/", vec!["visible"]),
        (
            Language::Rust,
            "// ```\n/*multiline\nvisible*/\n// after",
            vec!["multiline\nvisible", "after"],
        ),
        (Language::Rust, "// ```\n\"multi\nline\"\n// after", vec!["multi\nline", "after"]),
        (Language::Lua, "--- ```\n-- hidden\n--- ```\n-- visible", vec!["visible"]),
        (
            Language::Rust,
            "// ```\n// hidden\n//\n// hidden too\n// ```\n// visible",
            vec!["visible"],
        ),
        (Language::PlainText, "```\nvisible prose\n```", vec!["```\nvisible prose\n```"]),
        (Language::PlainText, "```", vec!["```"]),
    ] {
        assert_eq!(texts(language, source), expected, "{language}: {source:?}");
    }
}

mod comments {
    use cargo_spellotron_extract::{Language, SegmentKind};

    use super::{kinds, texts, texts_of};

    #[test]
    fn a_line_comment_is_found_without_its_marker() {
        assert_eq!(texts(Language::Rust, "// hello there\n"), ["hello there"]);
    }

    #[test]
    fn a_doc_comment_is_distinguished_from_an_ordinary_one() {
        let source = "/// documented\n// ordinary\n";

        assert_eq!(kinds(Language::Rust, source), [SegmentKind::DocComment, SegmentKind::Comment]);
    }

    #[test]
    fn an_inner_doc_comment_is_documentation_too() {
        assert_eq!(kinds(Language::Rust, "//! crate level\n"), [SegmentKind::DocComment]);
    }

    #[test]
    fn a_comment_at_the_end_of_a_file_needs_no_newline() {
        assert_eq!(texts(Language::Rust, "// no trailing newline"), ["no trailing newline"]);
    }

    #[test]
    fn an_empty_comment_yields_no_segment() {
        assert_eq!(texts(Language::Rust, "//\n//   \n"), [] as [&str; 0]);
    }

    #[test]
    fn a_block_comment_is_found_without_its_delimiters() {
        assert_eq!(texts(Language::C, "/* hello there */"), ["hello there"]);
    }

    #[test]
    fn a_block_comment_may_span_lines() {
        assert_eq!(texts(Language::C, "/*\n  first\n  second\n*/"), ["first\n  second"]);
    }

    #[test]
    fn a_javadoc_block_is_documentation() {
        assert_eq!(kinds(Language::Java, "/** documented */"), [SegmentKind::DocComment]);
    }

    #[test]
    fn rust_block_comments_nest() {
        // Stopping at the first `*/` would end the comment early and then scan its tail as code.
        let source = "/* outer /* inner */ still outer */ fn f() {}";

        assert_eq!(
            texts_of(Language::Rust, source, SegmentKind::Comment),
            ["outer /* inner */ still outer"]
        );
    }

    #[test]
    fn c_block_comments_do_not_nest() {
        // C really does end at the first `*/`, and pretending otherwise would swallow real code.
        assert_eq!(texts(Language::C, "/* outer /* inner */"), ["outer /* inner"]);
    }

    #[test]
    fn an_unterminated_block_comment_runs_to_the_end_of_the_file() {
        // A file mid-edit does not compile, and that is exactly when its author is typing in it.
        assert_eq!(
            texts(Language::C, "/* forgot to close\nmore text\n"),
            ["forgot to close\nmore text"]
        );
    }

    #[test]
    fn hash_comments_are_found() {
        assert_eq!(texts(Language::Shell, "# a comment\necho hi\n"), ["a comment"]);
    }

    #[test]
    fn sql_comments_are_found() {
        assert_eq!(
            texts_of(Language::Sql, "-- a comment\nSELECT 1;\n", SegmentKind::Comment),
            ["a comment"]
        );
    }

    #[test]
    fn markup_comments_are_found() {
        assert_eq!(texts(Language::Html, "<p>body</p><!-- a comment -->"), ["a comment"]);
    }

    #[test]
    fn a_css_comment_is_found_and_a_url_is_not_read_as_one() {
        // Plain CSS has no `//`, so a protocol-relative URL must survive intact rather than being
        // read as a comment whose text is a domain name.
        assert_eq!(
            texts(Language::Css, "/* a comment */\n@import url(https://example.com/x.css);\n"),
            ["a comment"]
        );
    }

    #[test]
    fn an_scss_line_comment_is_found() {
        // The extension is accepted, so the comment form has to be too; otherwise the file is
        // walked, read, and reported clean whatever it says.
        assert_eq!(
            texts(Language::Scss, "// a comment\n$brand: red;\n/* another comment */\n"),
            ["a comment", "another comment"]
        );
    }

    #[test]
    fn a_php_hash_comment_is_found_alongside_the_c_shaped_ones() {
        assert_eq!(
            texts(Language::Php, "<?php\n# a comment\n// another comment\n/* a third comment */\n"),
            ["a comment", "another comment", "a third comment"]
        );
    }

    #[test]
    fn surrounding_whitespace_is_not_part_of_the_segment() {
        assert_eq!(texts(Language::Rust, "//    padded   \n"), ["padded"]);
    }
}

mod strings {
    use cargo_spellotron_extract::{Language, SegmentKind};

    use super::{texts, texts_of};

    #[test]
    fn a_string_literal_is_found_without_its_quotes() {
        assert_eq!(
            texts_of(Language::Rust, "let s = \"hello there\";", SegmentKind::StringLiteral),
            ["hello there"]
        );
    }

    #[test]
    fn a_raw_literal_keeps_the_quotes_inside_it() {
        // The case the design document cites: without a table entry the literal ends at the inner
        // quote, and the code after it is read as prose.
        let source = "let s = r#\"say \"hi\" now\"#; // real comment\n";

        // The name the `let` declares is found too, and is listed where it sits in the file.
        assert_eq!(texts(Language::Rust, source), ["s", "say \"hi\" now", "real comment"]);
    }

    #[test]
    fn a_raw_literal_takes_as_many_hashes_as_it_was_opened_with() {
        let source = "let s = r##\"a \"# inside\"##;\n";

        assert_eq!(texts_of(Language::Rust, source, SegmentKind::StringLiteral), ["a \"# inside"]);
    }

    #[test]
    fn a_backslash_in_a_raw_literal_is_a_backslash() {
        // Nothing escapes in a raw literal, so a trailing backslash does not swallow the closing
        // quote the way it would in an ordinary one.
        let source = "let s = r\"a path\\\";\n";

        assert_eq!(texts_of(Language::Rust, source, SegmentKind::StringLiteral), ["a path\\"]);
    }

    #[test]
    fn a_byte_literal_is_found_the_same_way() {
        assert_eq!(
            texts_of(Language::Rust, "let s = b\"bytes here\";", SegmentKind::StringLiteral),
            ["bytes here"]
        );
    }

    #[test]
    fn an_escaped_quote_does_not_end_the_literal() {
        assert_eq!(texts(Language::C, r#"char *s = "say \"hi\" now";"#), [r#"say \"hi\" now"#]);
    }

    #[test]
    fn a_comment_marker_inside_a_literal_is_not_a_comment() {
        // The classic failure of a checker built out of regular expressions.
        assert_eq!(
            texts(Language::C, r#"char *url = "http://x"; // real comment"#),
            ["http://x", "real comment"]
        );
    }

    #[test]
    fn a_quote_inside_a_comment_does_not_open_a_literal() {
        assert_eq!(texts(Language::C, "// it's fine\nint x;\n"), ["it's fine"]);
    }

    #[test]
    fn an_unterminated_literal_costs_one_literal_not_the_file() {
        // An apostrophe in shell text is the common case, and swallowing the rest of the file
        // because of it would silently stop checking everything below.
        let source = "echo 'unterminated\n# a real comment\n";

        assert_eq!(texts_of(Language::Shell, source, SegmentKind::Comment), ["a real comment"]);
    }

    #[test]
    fn a_quoted_literal_does_not_span_lines() {
        let source = "int a = 1; // \"open\nint b = 2; // and \"another\n";

        assert_eq!(texts_of(Language::C, source, SegmentKind::Comment), ["\"open", "and \"another"]);
    }

    #[test]
    fn a_javascript_template_literal_may_span_lines() {
        assert_eq!(
            texts_of(Language::JavaScript, "const s = `first\nsecond`;", SegmentKind::StringLiteral),
            ["first\nsecond"]
        );
    }

    #[test]
    fn a_go_raw_string_keeps_comment_markers_across_lines() {
        let source = "package main\nvar text = `first // not a comment\nsecond /* not a block */\nthird`\n// real comment\n";

        assert_eq!(
            texts_of(Language::Go, source, SegmentKind::StringLiteral),
            ["first // not a comment\nsecond /* not a block */\nthird"]
        );
        assert_eq!(texts_of(Language::Go, source, SegmentKind::Comment), ["real comment"]);
    }

    #[test]
    fn a_python_docstring_is_documentation_rather_than_a_literal() {
        let source = "def f():\n    \"\"\"Does the thing.\"\"\"\n    return 1\n";

        assert_eq!(texts_of(Language::Python, source, SegmentKind::DocComment), ["Does the thing."]);
    }

    #[test]
    fn a_triple_quote_is_not_read_as_an_empty_literal_and_a_quote() {
        // Trying `"` before `"""` would produce an empty literal, then treat the docstring body
        // as code, then find a literal that starts at the closing quotes.
        assert_eq!(texts(Language::Python, "\"\"\"one\ntwo\"\"\"\n"), ["one\ntwo"]);
    }

    #[test]
    fn languages_with_no_literals_worth_checking_report_none() {
        assert_eq!(texts_of(Language::Html, "<p>body</p>", SegmentKind::StringLiteral), [] as [&str; 0]);
    }
}

mod markdown {
    use cargo_spellotron_extract::{Language, extract, markdown_outline};

    use super::texts;

    #[test]
    fn prose_is_found() {
        assert_eq!(texts(Language::Markdown, "Some prose here.\n"), ["Some prose here."]);
    }

    #[test]
    fn fenced_code_is_skipped() {
        let source = "before\n\n```rust\nlet asdf = 1;\n```\n\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["before", "after"]);
    }

    #[test]
    fn an_indented_code_block_is_skipped_beside_the_fenced_form() {
        let source = "before\n\n    let asdf = 1;\n    let qwer = 2;\n\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["before", "after"]);
    }

    #[test]
    fn a_blank_line_inside_an_indented_block_does_not_end_it() {
        let source = "before\n\n    let asdf = 1;\n\n    let qwer = 2;\n\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["before", "after"]);
    }

    #[test]
    fn a_document_may_open_with_an_indented_block() {
        assert_eq!(texts(Language::Markdown, "    let asdf = 1;\n\nafter\n"), ["after"]);
    }

    #[test]
    fn an_indented_continuation_of_a_paragraph_is_still_prose() {
        // No blank line before it, so the indent is a wrapped sentence rather than code — which is
        // exactly how most hand-wrapped Markdown is written.
        let source = "a sentence that goes on\n    and finishes here\n";

        assert_eq!(texts(Language::Markdown, source), ["a sentence that goes on", "and finishes here"]);
    }

    #[test]
    fn an_indented_paragraph_under_a_bullet_is_still_prose() {
        let source = "- a bullet\n\n    its second paragraph\n\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["- a bullet", "its second paragraph", "after"]);
    }

    #[test]
    fn a_list_closes_at_the_next_unindented_paragraph() {
        let source = "- a bullet\n\nplain again\n\n    let asdf = 1;\n\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["- a bullet", "plain again", "after"]);
    }

    #[test]
    fn a_numbered_list_holds_its_indented_paragraph_too() {
        let source = "1. a step\n\n    its detail\n\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["1. a step", "its detail", "after"]);
    }

    #[test]
    fn a_tab_indent_opens_a_code_block_the_same_way() {
        let source = "before\n\n\tlet asdf = 1;\n\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["before", "after"]);
    }

    #[test]
    fn tilde_fences_are_skipped_too() {
        let source = "before\n~~~\nasdf qwer\n~~~\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["before", "after"]);
    }

    #[test]
    fn a_different_delimiter_does_not_close_a_fence() {
        let source = "before\n```\ninside\n~~~\nstill inside\n```\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["before", "after"]);
    }

    #[test]
    fn a_shorter_run_does_not_close_a_longer_fence() {
        let source = "before\n````\ninside\n```\nstill inside\n````\nafter\n";

        assert_eq!(texts(Language::Markdown, source), ["before", "after"]);
    }

    #[test]
    fn inline_code_spans_are_skipped() {
        assert_eq!(texts(Language::Markdown, "the `qwerasdf` function\n"), ["the", "function"]);
    }

    #[test]
    fn an_inline_code_span_closes_on_the_same_backtick_run() {
        let source = "before ``code with ` one backtick`` after\n";

        assert_eq!(texts(Language::Markdown, source), ["before", "after"]);
    }

    #[test]
    fn link_destinations_are_skipped_but_link_text_is_not() {
        let source = "see [the docs](https://example.com/qwerasdf) now\n";

        assert_eq!(texts(Language::Markdown, source), ["see [the docs", "now"]);
    }

    #[test]
    fn html_tags_are_markup_but_the_text_between_them_is_prose() {
        let source = "Some <img src=\"./logo.svg\" alt=\"Qwer Logo\" width=96/> prose, <b>bold</b> and <a\thref='x'>this</a >.\n";

        assert_eq!(texts(Language::Markdown, source), ["Some", "prose,", "bold", "and", "this", "."]);
    }

    #[test]
    fn every_attribute_form_stays_inside_its_tag() {
        let source = "<a _x=1 :y=\"2\" href = 'z' title= \"\" v=q disabled>text</a>\n";

        assert_eq!(texts(Language::Markdown, source), ["text"]);
    }

    #[test]
    fn a_self_closing_tag_ends_at_its_closing_bracket() {
        assert_eq!(texts(Language::Markdown, "x <hr/>wrod\n"), ["x", "wrod"]);
    }

    #[test]
    fn a_backslash_escaped_angle_bracket_opens_no_tag() {
        assert_eq!(texts(Language::Markdown, "a \\<qiuck> b"), ["a \\<qiuck> b"]);
        assert_eq!(texts(Language::Markdown, "a \\\\<b>c"), ["a \\\\", "c"]);
        assert_eq!(texts(Language::Markdown, "a \\\\\\<b>c"), ["a \\\\\\<b>c"]);
    }

    #[test]
    fn an_html_block_keeps_the_prose_inside_it() {
        let source = "<div align=\"center\">\n  <sub>\n\nInside the block.\n\n  </sub>\n<hr/>\n</div>\n";

        assert_eq!(texts(Language::Markdown, source), ["Inside the block."]);
    }

    #[test]
    fn an_angle_bracket_that_opens_no_tag_is_prose() {
        for source in [
            "a < b and c > d",
            "<!-- a comment -->",
            "<1st>",
            "</a b>",
            "<a b=>",
            "<a b=\"unclosed>",
            "<a b='x'c>",
            "<img src",
            "</p/>",
            "<br/x>",
            "<b 1x>",
        ] {
            assert_eq!(texts(Language::Markdown, source), [source], "{source:?}");
        }
    }

    #[test]
    fn link_reference_definitions_are_skipped_whole() {
        let source = concat!(
            "before\n\n",
            "[__cargo_doc2readme_dependencies_info]: ggGmYW0CYXZlMC43LjNhdIQblRYhli3L8qob_NSi_WYo69wbWnMVqZw3jJwb3u56HnT6RDphYvRhcoQb\n",
            "  [lab\\]el]: <qwer asdf.md> \"Qwer title\"\n",
            "[other]: qwer 'asdf'\n",
            "[paren]: qwer (asdf)\n",
            "   [spaceless]:qwer\n",
            "[a^]: qwer \"a \\\"quoted\\\" title\"\n",
            "[paren]: a(b(c)d)\n",
            "[escaped]: a\\(b\n",
            "[empty]: qwer \"\"\n",
            "[x]: <>\n",
            "\n",
            "after\n",
            "\n",
            "[last]: <qwer.md>",
        );

        assert_eq!(texts(Language::Markdown, source), ["before", "after"]);
        assert_eq!(texts(Language::Markdown, "[last]: qwer"), [] as [&str; 0]);
    }

    #[test]
    fn a_definition_cannot_interrupt_a_paragraph() {
        assert_eq!(
            texts(Language::Markdown, "A sentence\n    [Note]: qiuck\n"),
            ["A sentence", "[Note]: qiuck"]
        );
        assert_eq!(
            texts(Language::Markdown, "A sentence\n[Note]: qiuck\n"),
            ["A sentence", "[Note]: qiuck"]
        );

        for opener in [
            "####### Seven",
            "#hashtag",
            "*-*",
            "-x-",
            "**",
            "__",
            "==",
            "_a_b_",
            "qqq",
            "x -->",
            "<!-- open",
        ] {
            let source = format!("{opener}\n[a]: qwer\n");
            assert_eq!(texts(Language::Markdown, &source), [opener, "[a]: qwer"], "{source:?}");
        }

        assert_eq!(texts(Language::Markdown, "Title\n= =\n[a]: qwer\n"), ["Title", "= =", "[a]: qwer"]);
        assert_eq!(texts(Language::Markdown, "Title\nqqq\n[a]: qwer\n"), ["Title", "qqq", "[a]: qwer"]);
        assert_eq!(
            texts(Language::Markdown, "Text\n    ***\n[a]: qwer\n"),
            ["Text", "***", "[a]: qwer"]
        );
        assert_eq!(
            texts(Language::Markdown, "Text\n    ===\n[a]: qwer\n"),
            ["Text", "===", "[a]: qwer"]
        );
    }

    #[test]
    fn a_definition_may_open_the_document_or_follow_a_heading_or_a_break() {
        assert_eq!(texts(Language::Markdown, "[a]: qwer\n"), [] as [&str; 0]);

        for opener in [
            "Title\n===",
            "Title\n-",
            "# Heading",
            "###### Six",
            "#",
            "***",
            "- - -",
            "___",
            "*\t*\t*",
            "> # Quoted",
            ">\t# Quoted",
            "> Title\n> ===",
            ">\tTitle\n>\t===",
            "<!-- Links -->",
            "> Quoted\n>",
        ] {
            let source = format!("{opener}\n[a]: qwer\n");
            let definition = source.len() - "[a]: qwer\n".len();
            let segments = extract(Language::Markdown, &source);

            assert!(
                segments.iter().all(|segment| segment.span().end <= definition),
                "{source:?} gave {segments:?}"
            );
        }
        for (source, heading) in [("Title\n===\n[a]: qwer\n", "Title"), ("> # Quoted\n[a]: qwer\n", "Quoted")] {
            assert!(
                texts(Language::Markdown, source).iter().any(|text| text.contains(heading)),
                "{source:?}"
            );
        }
        assert_eq!(texts(Language::Markdown, "<!-- Links -->\n"), ["<!-- Links -->"]);
    }

    #[test]
    fn a_definition_label_may_hold_at_most_999_characters() {
        let longest = format!("[{}]: qwer\n", "a".repeat(999));
        let overlong = format!("[{}]: qwer\n", "a".repeat(1000));

        assert_eq!(texts(Language::Markdown, &longest), [] as [&str; 0]);
        assert_eq!(texts(Language::Markdown, &overlong), [overlong.trim_end()]);
    }

    #[test]
    fn the_outline_holds_the_prose_block_starts_and_link_destinations() {
        let source = concat!(
            "See [it](<a b.md> \"t\")\n",
            "and more.\n",
            "\n",
            "[label]: docs.md \"title [x](no.md)\"\n",
            "# Heading\n",
            "`[code](no.md)`\n",
        );
        let outline = markdown_outline(source);

        assert_eq!(outline.prose, extract(Language::Markdown, source));
        assert_eq!(
            outline.blocks,
            [0, source.find("# Heading").expect("heading"), source.find('`').expect("code")]
        );
        assert_eq!(
            outline
                .links
                .iter()
                .map(|link| (link.label.and_then(|label| label.slice(source)), link.destination.slice(source)))
                .collect::<Vec<_>>(),
            [(None, Some("a b.md")), (Some("label"), Some("docs.md"))]
        );
        assert_eq!(markdown_outline("Text\n# Heading\n").blocks, [0, "Text\n".len()]);
    }

    #[test]
    fn bracketed_prose_that_only_looks_like_a_definition_is_still_prose() {
        for source in [
            "[^1]: qwer",
            "[Note]: this is prose.",
            "[ ]: qwer",
            "[]: qwer",
            "[a[b]: qwer",
            "[unclosed: label",
            "[label] : spaced",
            "[later]:",
            "[label]: <unclosed",
            "[label]: <a<1>",
            "[label]: <a.md>qiuck",
            "[label]: <wrold\\> \"qiuck\"",
            "[label]: <docs.md>\"qiuck\"",
            "[label]: qwer \"unclosed",
            "[label]: qwer \"",
            "[label]: qwer \"a",
            "[label]: qwer \"a\\\"",
            "[label]: qwer \"title\" teh \"more\"",
            "[label]: qwer (a(b))",
            "[label]: qwer (a(b)",
            "[label]: qwer ((",
            "[label]: wrold(",
            "[label]: wrold)",
            "[label]: wr)o(ld",
        ] {
            assert_eq!(texts(Language::Markdown, source), [source], "{source:?}");
        }
    }

    #[test]
    fn an_unterminated_code_span_does_not_swallow_the_line() {
        assert_eq!(texts(Language::Markdown, "a ` stray backtick\n"), ["a ` stray backtick"]);
    }

    #[test]
    fn an_unmatched_backtick_run_is_literal_text_and_does_not_pair_with_shorter_runs() {
        assert_eq!(texts(Language::Markdown, "``x `code` y\n"), ["``x", "y"]);
        assert_eq!(texts(Language::Markdown, "a ``` b `` c ` d ` e\n"), ["a ``` b `` c", "e"]);
    }

    #[test]
    fn many_backtick_runs_without_closers_stay_prose() {
        let single = format!("x {}", "`".repeat(100_000));
        assert_eq!(texts(Language::Markdown, &single), [single.as_str()]);

        let distinct = (1..=300).map(|length| "`".repeat(length)).collect::<Vec<_>>().join(" x ");
        assert_eq!(texts(Language::Markdown, &distinct), [distinct.as_str()]);
    }

    #[test]
    fn plain_text_is_prose_from_end_to_end() {
        let source = "Just text.\n```not a fence```\n";

        assert_eq!(texts(Language::PlainText, source), ["Just text.\n```not a fence```"]);
    }
}

mod robustness {
    use cargo_spellotron_extract::{Language, SegmentKind, extract};

    use super::{kinds, texts};

    #[test]
    fn an_empty_file_yields_nothing() {
        for &(language, _) in Language::ALL {
            assert!(texts(language, "").is_empty(), "{language} found something in an empty file");
        }
    }

    #[test]
    fn a_file_of_whitespace_yields_nothing() {
        for &(language, _) in Language::ALL {
            assert!(
                texts(language, "\n\n   \t\n").is_empty(),
                "{language} found something in blank text"
            );
        }
    }

    #[test]
    fn every_language_terminates_on_adversarial_input() {
        // The scanner advances by at least one character per iteration no matter what matched.
        // This is the test that the property holds for every table in the crate.
        let nasty = "/* /* // \"\" ''' ` <!-- -- ]] ``` \\ \u{2028} \u{1f600} 'x\n\"y\n/*";

        for &(language, _) in Language::ALL {
            let _ = texts(language, nasty);
        }
    }

    #[test]
    fn spans_always_land_on_character_boundaries() {
        let source = "// naïve café — em dash 😀 done\n/* ünicode blöck */\n";

        for segment in extract(Language::Rust, source) {
            assert!(segment.text(source).is_some(), "{:?} does not lie on a boundary", segment.span());
        }
    }

    #[test]
    fn multibyte_text_is_reported_intact() {
        assert_eq!(texts(Language::Rust, "// naïve café 😀\n"), ["naïve café 😀"]);
    }

    #[test]
    fn segments_come_back_in_source_order() {
        let source = "// first\nlet s = \"second\";\n/* third */\n";

        let spans: Vec<_> = extract(Language::Rust, source).iter().map(|segment| segment.span().start).collect();

        assert!(
            spans.windows(2).all(|pair| matches!(pair, [first, second] if first < second)),
            "out of order: {spans:?}"
        );
        assert_eq!(texts(Language::Rust, source), ["first", "s", "second", "third"]);
    }

    #[test]
    fn spans_point_at_the_original_file_not_at_a_copy() {
        let source = "fn f() {}\n// the comment\n";
        let segment = extract(Language::Rust, source)
            .into_iter()
            .find(|segment| segment.kind() == SegmentKind::Comment)
            .expect("one comment");

        assert_eq!(segment.span().start, 13);
        assert_eq!(segment.text(source), Some("the comment"));
    }

    #[test]
    fn a_realistic_rust_file_yields_what_a_reader_would_expect() {
        let source = concat!(
            "//! Crate documentation.\n",
            "\n",
            "use std::io;\n",
            "\n",
            "/// Opens the file at `path`.\n",
            "///\n",
            "/// # Errors\n",
            "pub fn open(path: &str) -> io::Result<()> {\n",
            "    // not a doc comment\n",
            "    let message = \"could not open\";\n",
            "    let _ = message;\n",
            "    Ok(())\n",
            "}\n",
        );

        assert_eq!(
            texts(Language::Rust, source),
            [
                "Crate documentation.",
                "Opens the file at `path`.",
                "# Errors",
                "open",
                "not a doc comment",
                "message",
                "could not open",
            ]
        );

        assert_eq!(
            kinds(Language::Rust, source),
            [
                SegmentKind::DocComment,
                SegmentKind::DocComment,
                SegmentKind::DocComment,
                SegmentKind::Identifier,
                SegmentKind::Comment,
                SegmentKind::Identifier,
                SegmentKind::StringLiteral,
            ]
        );
    }
}

mod fenced_examples {
    use cargo_spellotron_extract::{Language, SegmentKind};

    use super::{texts, texts_of};

    #[test]
    fn a_fenced_example_in_a_doc_comment_is_skipped() {
        let source = "/// Explains it.\n/// ```\n/// let mispeled = 1;\n/// ```\n/// And again.\nfn f() {}\n";

        assert_eq!(
            texts_of(Language::Rust, source, SegmentKind::DocComment),
            ["Explains it.", "And again."]
        );
    }

    #[test]
    fn a_tilde_fence_is_treated_the_same_way() {
        let source = "/// Explains it.\n/// ~~~\n/// let mispeled = 1;\n/// ~~~\n";

        assert_eq!(texts(Language::Rust, source), ["Explains it."]);
    }

    #[test]
    fn a_comment_fence_closes_only_on_the_same_delimiter_and_minimum_length() {
        let source = "/// Before.\n/// ````\n/// inside\n/// ~~~~\n/// still inside\n/// ```\n/// still inside too\n/// ````\n/// After.\n";

        assert_eq!(texts(Language::Rust, source), ["Before.", "After."]);
    }

    #[test]
    fn an_attribute_on_the_fence_does_not_stop_it_being_one() {
        let source = "/// Explains it.\n/// ```no_run\n/// let mispeled = 1;\n/// ```\n";

        assert_eq!(texts(Language::Rust, source), ["Explains it."]);
    }

    #[test]
    fn an_unterminated_fence_stops_at_the_end_of_its_comment_block() {
        let source = "/// ```\n/// let mispeled = 1;\n\n// a separate comment survives\n";

        assert_eq!(texts(Language::Rust, source), ["a separate comment survives"]);
    }

    #[test]
    fn a_fence_does_not_reach_across_a_change_of_comment_kind() {
        let source = "/// ```\n// an ordinary comment survives\n";

        assert_eq!(texts(Language::Rust, source), ["an ordinary comment survives"]);
    }

    #[test]
    fn a_fence_does_not_reach_across_a_line_of_code() {
        let source = "// ```\nfn f() {}\n// a later comment survives\n";

        assert_eq!(texts_of(Language::Rust, source, SegmentKind::Comment), ["a later comment survives"]);
    }

    #[test]
    fn the_same_rule_applies_to_other_languages_line_comments() {
        let source = "# Explains it.\n# ```\n# mispeled = 1\n# ```\n# And again.\n";

        assert_eq!(texts(Language::Python, source), ["Explains it.", "And again."]);
    }

    #[test]
    fn a_long_mixed_kind_fence_keeps_only_its_surrounding_comments() {
        let mut source = String::from("--- Before.\n--- ```lua\n");

        for _ in 0..16_384 {
            source.push_str("-- local mispeled = 1\n");
        }

        source.push_str("-- ```\n-- After.\n");

        assert_eq!(texts(Language::Lua, &source), ["Before.", "After."]);
    }

    #[test]
    fn a_long_unterminated_fence_still_ends_at_the_first_adjacency_break() {
        let mut source = String::from("/// Before.\n/// ```rust\n");

        for _ in 0..16_384 {
            source.push_str("/// let mispeled = 1;\n");
        }

        source.push_str("\n// a separate comment survives\n");

        assert_eq!(texts(Language::Rust, &source), ["Before.", "a separate comment survives"]);
    }
}

mod fence_continuity {
    use cargo_spellotron_extract::Language;

    use super::texts;

    #[test]
    fn a_blank_documentation_line_does_not_end_a_fence() {
        let source = "//! ```\n//!\n//! let mispeled = 1;\n//!\n//! ```\n//! After.\n";

        assert_eq!(texts(Language::Rust, source), ["After."]);
    }

    #[test]
    fn a_truly_blank_line_ends_the_comment_and_the_fence_with_it() {
        let source = "/// ```\n\n/// a new comment survives\n";

        assert_eq!(texts(Language::Rust, source), ["a new comment survives"]);
    }

    #[test]
    fn a_fence_spans_two_documentation_markers_of_the_same_kind() {
        // Rust writes a module comment with `//!` and an item comment with `///`, and a file that
        // mixes them across one fence is unusual but legal. Both are documentation, so the run
        // continues and the example inside it is not prose.
        let source = "//! ```\n/// let mispeled = 1;\n//! ```\n/// After.\n";

        assert_eq!(texts(Language::Rust, source), ["After."]);
    }

    #[test]
    fn a_fence_spans_a_documentation_marker_and_the_plain_one_where_the_language_mixes_them() {
        // `LDoc` opens with `---` and continues with `--`, so the change of marker is a change of
        // segment kind that is nevertheless one comment. Rust's rule is the opposite, and
        // `a_fence_does_not_reach_across_a_change_of_comment_kind` holds it there.
        let source = "--- ```\n-- local mispeled = 1\n-- ```\n-- After.\n";

        assert_eq!(texts(Language::Lua, source), ["After."]);
    }

    #[test]
    fn mixing_the_markers_does_not_let_a_fence_outlive_its_comment() {
        // The permissive rule is about the marker, not about the blank line: an unterminated fence
        // in an `LDoc` comment still stops where the comment does.
        let source = "--- ```\n-- local mispeled = 1\n\n-- a separate comment survives\n";

        assert_eq!(texts(Language::Lua, source), ["a separate comment survives"]);
    }
}

mod marker_precedence {
    use cargo_spellotron_extract::{Language, SegmentKind};

    use super::texts_of;

    #[test]
    fn a_block_opener_beats_the_line_marker_that_is_a_prefix_of_it() {
        // Lua opens a block comment with `--[[` and a line comment with `--`. Taking the line form
        // first left the whole block unchecked, and scanned its later lines as code — where an
        // apostrophe opens a string literal that runs to the end of the line.
        let source = "--[[\nprose worth checking\nand more of it\n]]\nlocal x = 1\n";

        assert_eq!(
            texts_of(Language::Lua, source, SegmentKind::Comment),
            ["prose worth checking\nand more of it"]
        );
    }

    #[test]
    fn a_lua_line_comment_still_works_beside_the_block_form() {
        let source = "-- an ordinary comment\nlocal x = 1\n";

        assert_eq!(texts_of(Language::Lua, source, SegmentKind::Comment), ["an ordinary comment"]);
    }

    #[test]
    fn a_documentation_marker_still_beats_the_block_opener_it_does_not_prefix() {
        // The rule is longest match, not blocks first: `---` is not a prefix of `--[[`, so a
        // documentation line is still a documentation line.
        let source = "--- a documentation comment\nlocal x = 1\n";

        assert_eq!(
            texts_of(Language::Lua, source, SegmentKind::DocComment),
            ["a documentation comment"]
        );
    }
}

/// One test per language table field that no other test exercised.
///
/// These were found by mutation testing rather than by reading: deleting a field from a `Syntax`
/// table left the whole suite green, which is a precise statement that the field is undefended.
/// A table is a promise about a language, and an undefended field is a promise nobody checks —
/// exactly the shape of the bug where a language is added, its table is copied from a neighbor,
/// and one line of it is wrong for years.
mod language_tables {
    use cargo_spellotron_extract::{Language, SegmentKind};

    use super::{texts, texts_of};

    #[test]
    fn rust_block_documentation_is_documentation() {
        let found = texts_of(Language::Rust, "/** the docs */\n", SegmentKind::DocComment);

        assert_eq!(found, ["the docs"]);
    }

    #[test]
    fn a_c_like_line_documentation_comment_is_documentation() {
        let found = texts_of(Language::C, "/// the docs\n", SegmentKind::DocComment);

        assert_eq!(found, ["the docs"]);
    }

    #[test]
    fn a_c_like_block_documentation_comment_is_documentation() {
        let found = texts_of(Language::Java, "/** the docs */\n", SegmentKind::DocComment);

        assert_eq!(found, ["the docs"]);
    }

    #[test]
    fn php_recognizes_both_of_its_line_comment_markers() {
        assert_eq!(texts(Language::Php, "// slashes\n# hash\n"), ["slashes", "hash"]);
    }

    #[test]
    fn php_documentation_and_block_comments_are_told_apart() {
        let source = "/// line docs\n/** block docs */\n/* plain */\n";

        assert_eq!(
            texts_of(Language::Php, source, SegmentKind::DocComment),
            ["line docs", "block docs"]
        );
        assert_eq!(texts_of(Language::Php, source, SegmentKind::Comment), ["plain"]);
    }

    #[test]
    fn php_finds_both_of_its_string_forms() {
        let source = "$a = \"double quoted\"; $b = 'single quoted';\n";

        assert_eq!(
            texts_of(Language::Php, source, SegmentKind::StringLiteral),
            ["double quoted", "single quoted"]
        );
    }

    #[test]
    fn javascript_tells_its_four_comment_forms_apart() {
        let source = "/// line docs\n// plain line\n/** block docs */\n/* plain block */\n";

        assert_eq!(
            texts_of(Language::JavaScript, source, SegmentKind::DocComment),
            ["line docs", "block docs"]
        );
        assert_eq!(
            texts_of(Language::JavaScript, source, SegmentKind::Comment),
            ["plain line", "plain block"]
        );
    }

    #[test]
    fn a_javascript_template_literal_is_a_string() {
        let source = "const a = `a template literal`;\n";

        assert_eq!(
            texts_of(Language::JavaScript, source, SegmentKind::StringLiteral),
            ["a template literal"]
        );
    }

    #[test]
    fn a_shell_style_language_finds_both_of_its_string_forms() {
        let source = "a=\"double quoted\"\nb='single quoted'\n";

        assert_eq!(
            texts_of(Language::Shell, source, SegmentKind::StringLiteral),
            ["double quoted", "single quoted"]
        );
    }

    #[test]
    fn sql_has_a_block_comment_as_well_as_a_line_comment() {
        let source = "-- a line comment\n/* a block comment */\nSELECT 1;\n";

        assert_eq!(
            texts_of(Language::Sql, source, SegmentKind::Comment),
            ["a line comment", "a block comment"]
        );
    }

    #[test]
    fn a_sql_string_is_single_quoted_and_a_double_quoted_name_is_not_a_string() {
        // Double quotes delimit an identifier in standard SQL, not a string, so reading them as
        // one would check every quoted column name in the schema.
        let source = "SELECT \"a column\" FROM t WHERE x = 'a string value';\n";

        assert_eq!(texts_of(Language::Sql, source, SegmentKind::StringLiteral), ["a string value"]);
    }

    #[test]
    fn lua_finds_both_of_its_string_forms() {
        let source = "local a = \"double quoted\"\nlocal b = 'single quoted'\n";

        assert_eq!(
            texts_of(Language::Lua, source, SegmentKind::StringLiteral),
            ["double quoted", "single quoted"]
        );
    }

    #[test]
    fn scss_has_a_documentation_comment_that_css_does_not() {
        let source = "/// the docs\n// plain\n/* block */\n";

        assert_eq!(texts_of(Language::Scss, source, SegmentKind::DocComment), ["the docs"]);
        assert_eq!(texts_of(Language::Scss, source, SegmentKind::Comment), ["plain", "block"]);
    }
}

/// The languages added because a repository is never written in one language.
///
/// Each is one table, and each test here is the false positive or false negative that table exists
/// to prevent. A table that merely compiles proves nothing: the failure it causes is a file read,
/// walked, and reported clean.
mod newer_languages {
    use cargo_spellotron_extract::{Language, SegmentKind};

    use super::{texts, texts_of};

    #[test]
    fn zig_tells_its_documentation_comments_from_its_ordinary_ones() {
        let source = "//! the module docs\n/// the item docs\n// an ordinary one\n";

        assert_eq!(
            texts_of(Language::Zig, source, SegmentKind::DocComment),
            ["the module docs", "the item docs"]
        );
        assert_eq!(texts_of(Language::Zig, source, SegmentKind::Comment), ["an ordinary one"]);
    }

    #[test]
    fn zig_has_no_block_comment_to_run_away_with() {
        // Zig deliberately has no block comment. Listing one would have this swallow the rest of
        // the file looking for a `*/` that never comes.
        let source = "// a comment mentioning /* a C comment\n// another comment\n";

        assert_eq!(
            texts(Language::Zig, source),
            ["a comment mentioning /* a C comment", "another comment"]
        );
    }

    #[test]
    fn nix_finds_both_of_its_comment_forms() {
        assert_eq!(texts(Language::Nix, "# a line\n/* a block */\n"), ["a line", "a block"]);
    }

    #[test]
    fn a_nix_indented_string_spans_lines_and_takes_no_escapes() {
        let source = "x = ''\n  prose worth checking\n  and more of it\n'';\n";

        assert_eq!(
            texts_of(Language::Nix, source, SegmentKind::StringLiteral),
            ["prose worth checking\n  and more of it"]
        );
    }

    #[test]
    fn dart_block_comments_nest() {
        let source = "/* outer /* inner */ still the comment */\nvar x = 1;\n";

        assert_eq!(
            texts_of(Language::Dart, source, SegmentKind::Comment),
            ["outer /* inner */ still the comment"]
        );
    }

    #[test]
    fn a_dart_triple_quoted_string_spans_lines() {
        let source = "var x = \"\"\"\nprose worth checking\n\"\"\";\n";

        assert_eq!(
            texts_of(Language::Dart, source, SegmentKind::StringLiteral),
            ["prose worth checking"]
        );
    }

    #[test]
    fn scala_block_comments_nest() {
        let source = "/* outer /* inner */ still the comment */\nval x = 1\n";

        assert_eq!(
            texts_of(Language::Scala, source, SegmentKind::Comment),
            ["outer /* inner */ still the comment"]
        );
    }

    #[test]
    fn scaladoc_is_documentation() {
        let found = texts_of(Language::Scala, "/** the docs */\n", SegmentKind::DocComment);

        assert_eq!(found, ["the docs"]);
    }

    #[test]
    fn haskell_tells_haddock_from_an_ordinary_comment() {
        let source = "-- | the docs\n-- an ordinary one\n";

        assert_eq!(texts_of(Language::Haskell, source, SegmentKind::DocComment), ["the docs"]);
        assert_eq!(texts_of(Language::Haskell, source, SegmentKind::Comment), ["an ordinary one"]);
    }

    #[test]
    fn haskell_block_comments_nest() {
        let source = "{- outer {- inner -} still the comment -}\nmain = pure ()\n";

        assert_eq!(texts(Language::Haskell, source), ["outer {- inner -} still the comment"]);
    }

    #[test]
    fn an_elixir_heredoc_is_documentation() {
        let source = "@doc \"\"\"\nthe docs\n\"\"\"\ndef f, do: :ok\n";

        assert_eq!(texts_of(Language::Elixir, source, SegmentKind::DocComment), ["the docs"]);
    }

    #[test]
    fn elixir_finds_its_line_comments() {
        assert_eq!(texts_of(Language::Elixir, "# a comment\n", SegmentKind::Comment), ["a comment"]);
    }

    #[test]
    fn perl_pod_runs_from_its_command_to_the_cut() {
        let source = "=head1 NAME\n\nprose worth checking\n\n=cut\n\nmy $x = 1;\n";

        assert_eq!(
            texts_of(Language::Perl, source, SegmentKind::DocComment),
            ["NAME\n\nprose worth checking"]
        );
    }

    #[test]
    fn perl_pod_ends_at_the_first_cut_even_after_a_repeated_command() {
        let source = "=head1 A\n\n=head1 B\n\n=cut\n\nmy $x = 1;\n\n=cut\n";

        assert_eq!(texts_of(Language::Perl, source, SegmentKind::DocComment), ["A\n\n=head1 B"]);
    }

    #[test]
    fn perl_still_has_ordinary_line_comments() {
        assert_eq!(texts_of(Language::Perl, "# a comment\n", SegmentKind::Comment), ["a comment"]);
    }

    #[test]
    fn r_tells_roxygen_from_an_ordinary_comment() {
        let source = "#' the docs\n# an ordinary one\n";

        assert_eq!(texts_of(Language::R, source, SegmentKind::DocComment), ["the docs"]);
        assert_eq!(texts_of(Language::R, source, SegmentKind::Comment), ["an ordinary one"]);
    }

    #[test]
    fn a_vim_script_comment_is_introduced_by_a_double_quote() {
        assert_eq!(
            texts_of(Language::Vim, "\" a comment\nset number\n", SegmentKind::Comment),
            ["a comment"]
        );
    }

    #[test]
    fn vim_script_does_not_read_an_autoload_name_as_a_comment() {
        // `#` is Vim9's comment marker and also separates the parts of an autoload name. Listing
        // it would have `bar()` reported as prose in every legacy script.
        assert_eq!(texts(Language::Vim, "call foo#bar()\n"), [] as [&str; 0]);
    }

    #[test]
    fn a_graphql_description_is_documentation() {
        let source = "\"\"\"\nThe thing this type is for.\n\"\"\"\ntype Thing { id: ID }\n";

        assert_eq!(
            texts_of(Language::GraphQL, source, SegmentKind::DocComment),
            ["The thing this type is for."]
        );
    }

    #[test]
    fn graphql_still_has_hash_comments() {
        assert_eq!(texts_of(Language::GraphQL, "# a comment\n", SegmentKind::Comment), ["a comment"]);
    }

    #[test]
    fn a_dockerfile_comment_is_found() {
        assert_eq!(
            texts_of(Language::Dockerfile, "# install the thing\nRUN true\n", SegmentKind::Comment),
            ["install the thing"]
        );
    }

    #[test]
    fn a_makefile_comment_is_found() {
        assert_eq!(
            texts_of(Language::Makefile, "# build the thing\nall:\n", SegmentKind::Comment),
            ["build the thing"]
        );
    }

    #[test]
    fn a_protobuf_comment_is_found() {
        let source = "// the identifier of a thing\nint32 id = 1;\n";

        assert_eq!(
            texts_of(Language::Protobuf, source, SegmentKind::Comment),
            ["the identifier of a thing"]
        );
    }
}

/// The names a file declares, which are the typos that outlive every review they pass.
///
/// A name is taken where a declaration keyword introduces it and nowhere else, so each test here
/// is either a declaration that must be found or a keyword-shaped piece of text that must declare
/// nothing.
mod identifiers {
    use cargo_spellotron_extract::{Language, SegmentKind};

    use super::{spans_of, texts_of};

    #[test]
    fn a_rust_function_declares_its_name() {
        assert_eq!(
            texts_of(Language::Rust, "fn get_user_idd() {}\n", SegmentKind::Identifier),
            ["get_user_idd"]
        );
    }

    #[test]
    fn the_span_covers_the_name_and_nothing_around_it() {
        // The span is what `fix` rewrites and what an editor underlines, so it has to be the name
        // to the byte: one character wider and a fix eats the keyword or the parenthesis.
        let source = "pub fn read_fiel(path: &str) {}\n";

        assert_eq!(spans_of(source, Language::Rust, SegmentKind::Identifier), [(7, 16)]);
        assert_eq!(source.get(7..16), Some("read_fiel"));
    }

    #[test]
    fn every_kind_of_rust_declaration_is_taken() {
        let source = concat!(
            "struct Confguration;\n",
            "enum Colour {}\n",
            "trait Reader {}\n",
            "mod inner {}\n",
            "type Alias = u8;\n",
            "const LIMIT: u8 = 1;\n",
            "static TABLE: u8 = 1;\n",
            "union Bits {}\n",
            "macro_rules! shout {}\n",
        );

        assert_eq!(
            texts_of(Language::Rust, source, SegmentKind::Identifier),
            [
                "Confguration",
                "Colour",
                "Reader",
                "inner",
                "Alias",
                "LIMIT",
                "TABLE",
                "Bits",
                "shout"
            ]
        );
    }

    #[test]
    fn a_modifier_between_the_keyword_and_the_name_is_not_the_name() {
        assert_eq!(
            texts_of(Language::Rust, "let mut counter = 0;\n", SegmentKind::Identifier),
            ["counter"]
        );
    }

    #[test]
    fn a_modifier_declares_nothing_where_no_keyword_introduced_it() {
        // `&mut buffer` is a use of a name, and taking it would report every borrow in the file.
        assert_eq!(
            texts_of(Language::Rust, "call(&mut buffer);\n", SegmentKind::Identifier),
            [] as [&str; 0]
        );
    }

    #[test]
    fn two_keywords_in_a_row_still_reach_the_name() {
        assert_eq!(
            texts_of(Language::Rust, "const fn widht() -> u8 { 1 }\n", SegmentKind::Identifier),
            ["widht"]
        );
    }

    #[test]
    fn a_keyword_inside_a_comment_does_not_declare_anything() {
        let source = "// fn commented_out() {}\n/// let documented = 1;\n";

        assert_eq!(texts_of(Language::Rust, source, SegmentKind::Identifier), [] as [&str; 0]);
    }

    #[test]
    fn a_keyword_inside_a_string_does_not_declare_anything() {
        assert_eq!(
            texts_of(Language::Rust, "print(\"fn nothing()\");\n", SegmentKind::Identifier),
            [] as [&str; 0]
        );
    }

    #[test]
    fn a_keyword_that_is_only_the_start_of_a_longer_word_declares_nothing() {
        let source = "fnord(1);\ndeferred(2);\nletter(3);\nconstant(4);\n";

        assert_eq!(texts_of(Language::Rust, source, SegmentKind::Identifier), [] as [&str; 0]);
    }

    #[test]
    fn a_keyword_that_ends_a_longer_word_declares_nothing() {
        // The scanner stands inside every word it walks past, so a keyword sitting at the end of
        // one — `unsafe_fn` — must not be read as the start of a declaration.
        assert_eq!(
            texts_of(Language::Rust, "wrapper_fn value;\n", SegmentKind::Identifier),
            [] as [&str; 0]
        );
    }

    #[test]
    fn a_keyword_with_no_name_after_it_declares_nothing() {
        // A function type mentions `fn` and names nothing, and a file mid-edit trails off.
        let source = "let handler: fn(u8) -> u8 = double;\nstruct\n";

        assert_eq!(texts_of(Language::Rust, source, SegmentKind::Identifier), ["handler"]);
    }

    #[test]
    fn a_placeholder_name_is_not_a_name() {
        assert_eq!(
            texts_of(Language::Rust, "let _ = value;\n", SegmentKind::Identifier),
            [] as [&str; 0]
        );
    }

    #[test]
    fn an_identifier_arrives_whole_for_the_checker_to_split() {
        // The words inside a name are the checker's business, so what leaves here is the name as
        // it was written, underscores and capitals intact.
        assert_eq!(
            texts_of(Language::Rust, "struct HttpConfguration;\n", SegmentKind::Identifier),
            ["HttpConfguration"]
        );
    }

    #[test]
    fn a_name_outside_ascii_is_measured_in_bytes_like_everything_else() {
        let source = "fn café_reader() {}\n";

        assert_eq!(spans_of(source, Language::Rust, SegmentKind::Identifier), [(3, 15)]);
        assert_eq!(source.get(3..15), Some("café_reader"));
    }

    #[test]
    fn python_declares_by_def_and_class() {
        let source = "class Confguration:\n    def procss_batch(self):\n        pass\n";

        assert_eq!(
            texts_of(Language::Python, source, SegmentKind::Identifier),
            ["Confguration", "procss_batch"]
        );
    }

    #[test]
    fn go_declares_by_its_own_keywords() {
        let source = "package storeage\n\nfunc Retreive() {}\n\ntype Recrod struct{}\n\nvar counter int\n";

        assert_eq!(
            texts_of(Language::Go, source, SegmentKind::Identifier),
            ["storeage", "Retreive", "Recrod", "counter"]
        );
    }

    #[test]
    fn languages_of_every_family_declare_something() {
        // One per table, because a table entry that merely compiles proves nothing: the failure it
        // causes is a declaration that is never checked.
        let cases = [
            (Language::JavaScript, "function retreive() {}\n", "retreive"),
            (Language::Php, "function retreive() {}\n", "retreive"),
            (Language::Ruby, "def retreive\nend\n", "retreive"),
            (Language::Lua, "function retreive()\nend\n", "retreive"),
            (Language::Zig, "fn retreive() void {}\n", "retreive"),
            (Language::Kotlin, "fun retreive() {}\n", "retreive"),
            (Language::Swift, "func retreive() {}\n", "retreive"),
            (Language::Scala, "def retreive() = 1\n", "retreive"),
            (Language::Dart, "class Retreive {}\n", "Retreive"),
            (Language::Haskell, "data Retreive = Retreive\n", "Retreive"),
            (Language::Elixir, "defmodule Retreive do\nend\n", "Retreive"),
            (Language::Perl, "sub retreive {\n}\n", "retreive"),
            (Language::Protobuf, "message Retreive {}\n", "Retreive"),
            (Language::GraphQL, "type Retreive { id: ID }\n", "Retreive"),
            (Language::Java, "class Retreive {}\n", "Retreive"),
        ];

        for (language, source, expected) in cases {
            assert_eq!(
                texts_of(language, source, SegmentKind::Identifier),
                [expected],
                "{language} declared nothing"
            );
        }
    }

    #[test]
    fn a_language_with_no_declaration_keywords_declares_nothing() {
        // Markdown, YAML and CSS have no such keyword, and inventing one for them would report
        // every word that happened to follow it.
        assert_eq!(
            texts_of(Language::Yaml, "class: not a declaration\n", SegmentKind::Identifier),
            [] as [&str; 0]
        );
        assert_eq!(
            texts_of(Language::Css, "div { color: red }\n", SegmentKind::Identifier),
            [] as [&str; 0]
        );
        assert_eq!(
            texts_of(Language::Markdown, "A class of problem.\n", SegmentKind::Identifier),
            [] as [&str; 0]
        );
    }
}
