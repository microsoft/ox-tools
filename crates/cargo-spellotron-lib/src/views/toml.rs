// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! A view extractor for TOML, driven by `toml_edit`'s span-carrying document model.
//!
//! `toml_edit` already parses TOML into a tree whose every value knows the byte range it was
//! written at, so the walk is small: descend the tables and arrays building a path, and at each
//! string narrow the value's span past its delimiters. The narrowing is the whole subtlety — a
//! value span includes its `"`, `'`, `"""`, or `'''` — and a value is verbatim exactly when its
//! decoded text equals the raw bytes between those delimiters, which is false for a basic string
//! with escapes or a multi-line string whose layout the parser trimmed.

use core::ops::Range;
use std::borrow::Cow;

use cargo_spellotron_engine::{Segment, Span};
use toml_edit::{Document, Item, Table, Value};

use super::{PathStep, Select, ViewError, ViewFormat, emit_tree, is_verbatim, line_col};

/// Selects values out of a TOML document into `out`.
///
/// # Errors
///
/// Returns a [`ViewError`] naming the position when `source` is not valid TOML.
pub(super) fn extract(selects: &[Select], source: &str, out: &mut Vec<Segment>) -> Result<(), ViewError> {
    let document = Document::parse(source).map_err(|error| {
        let detail = error.span().map_or_else(
            || error.message().to_owned(),
            |span| {
                let (line, column) = line_col(source, span.start);
                format!("{} at line {line} column {column}", error.message())
            },
        );
        ViewError::new(ViewFormat::Toml, detail)
    })?;

    let mut walk = Walk { selects, source, out };
    walk.table(document.as_table(), &mut Vec::new());

    Ok(())
}

/// The immutable context of one walk; the path is threaded separately so its keys can borrow the
/// document rather than this context.
struct Walk<'a> {
    selects: &'a [Select],
    source: &'a str,
    out: &'a mut Vec<Segment>,
}

impl Walk<'_> {
    /// Walks a table, pushing each member's key onto the path around its item.
    fn table<'doc>(&mut self, table: &'doc Table, path: &mut Vec<PathStep<'doc>>) {
        for (key, item) in table {
            path.push(PathStep::Key(Cow::Borrowed(key)));
            self.item(item, path);
            let _popped = path.pop();
        }
    }

    /// Walks one item: a value, a subtable, or an array of tables.
    fn item<'doc>(&mut self, item: &'doc Item, path: &mut Vec<PathStep<'doc>>) {
        match item {
            Item::Value(value) => self.value(value, path),
            Item::Table(table) => self.table(table, path),
            Item::ArrayOfTables(array) => {
                for (index, table) in array.iter().enumerate() {
                    path.push(PathStep::Index(index));
                    self.table(table, path);
                    let _popped = path.pop();
                }
            }
            Item::None => {}
        }
    }

    /// Walks one value, emitting for a string and descending into arrays and inline tables.
    fn value<'doc>(&mut self, value: &'doc Value, path: &mut Vec<PathStep<'doc>>) {
        match value {
            Value::String(_) => {
                if let (Some(decoded), Some(span)) = (value.as_str(), value.span()) {
                    let inner = inner_span(&span, self.source);
                    let verbatim = is_verbatim(decoded, inner, self.source);
                    emit_tree(self.selects, path, inner, verbatim, self.source, self.out);
                }
            }
            Value::Array(array) => {
                for (index, element) in array.iter().enumerate() {
                    path.push(PathStep::Index(index));
                    self.value(element, path);
                    let _popped = path.pop();
                }
            }
            Value::InlineTable(table) => {
                for (key, element) in table {
                    path.push(PathStep::Key(Cow::Borrowed(key)));
                    self.value(element, path);
                    let _popped = path.pop();
                }
            }
            Value::Integer(_) | Value::Float(_) | Value::Boolean(_) | Value::Datetime(_) => {}
        }
    }
}

/// Narrows a string value's span past its delimiters, whichever flavor it is.
fn inner_span(span: &Range<usize>, source: &str) -> Span {
    let raw = source.get(span.clone()).unwrap_or(
        // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "inner_span is called only with a string value span from Document::parse of this same source. toml_edit supplies in-bounds character-boundary spans for parsed values; programmatically detached values without spans never reach the helper.")]
        "",
    );
    // #[gamma::skip(string.starts_with_to_ends_with, collection.reverse_array, tag = "equivalent", reason = "A parsed string's raw text opens and closes with the same delimiter flavor, and a basic or literal string cannot end in a triple quote of either kind, so testing the end selects the same width as testing the start. The one-character test is set membership, which reversing the array leaves unchanged.")]
    let delimiter = if raw.starts_with("\"\"\"") || raw.starts_with("'''") {
        3
    } else {
        usize::from(raw.starts_with(['"', '\'']))
    };

    let start = span.start + delimiter;
    let end = span.end.saturating_sub(delimiter).max(start);

    Span::new(start, end)
}

#[cfg(test)]
mod tests {
    use cargo_spellotron_engine::SegmentKind;

    use super::extract;
    use crate::views::Select;

    fn texts(source: &str, selects: &[Select]) -> Vec<(SegmentKind, String)> {
        let mut out = Vec::new();
        extract(selects, source, &mut out).expect("valid toml");
        out.iter()
            .map(|segment| (segment.kind(), segment.text(source).expect("in bounds").to_owned()))
            .collect()
    }

    #[test]
    fn a_basic_string_span_excludes_the_quotes() {
        let source = "title = \"a wrold\"\n";
        let selects = vec![Select::for_test("title", "prose", false, false)];
        assert_eq!(texts(source, &selects), vec![(SegmentKind::Prose, String::from("a wrold"))]);
    }

    #[test]
    fn a_literal_string_is_selected_without_its_delimiters() {
        let source = "path = 'C:\\a wrold'\n";
        let selects = vec![Select::for_test("path", "string", false, false)];
        assert_eq!(
            texts(source, &selects),
            vec![(SegmentKind::StringLiteral, String::from("C:\\a wrold"))]
        );
    }

    #[test]
    fn a_multiline_string_narrows_past_the_triple_quotes() {
        let source = "doc = '''\nfirst wrold\nsecond\n'''\n";
        let selects = vec![Select::for_test("doc", "doc-comment", false, false)];
        let found = texts(source, &selects);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, SegmentKind::DocComment);
        assert!(found[0].1.contains("first wrold"), "{}", found[0].1);
        assert!(!found[0].1.contains("'''"), "the delimiters are narrowed away: {}", found[0].1);
    }

    #[test]
    fn a_table_path_and_an_array_of_tables_are_reachable() {
        let source = "[info]\ntitle = \"the wrold\"\n\n[[servers]]\nurl = \"a\"\n[[servers]]\nurl = \"b\"\n";
        let selects = vec![
            Select::for_test("info.title", "prose", false, false),
            Select::for_test("servers[].url", "string", false, false),
        ];
        assert_eq!(
            texts(source, &selects),
            vec![
                (SegmentKind::Prose, String::from("the wrold")),
                (SegmentKind::StringLiteral, String::from("a")),
                (SegmentKind::StringLiteral, String::from("b")),
            ]
        );
    }

    #[test]
    fn every_string_flavor_arrays_and_inline_tables_narrow_to_exact_content() {
        let source = "a = \"basic\"\nb = 'literal'\nc = \"\"\"multi basic\"\"\"\nd = '''multi literal'''\ne = [\"first\", \"second\"]\nf = { g = \"inline\" }\n";
        let selects = ["a", "b", "c", "d", "e[1]", "f.g"].map(|path| Select::for_test(path, "string", false, false));
        assert_eq!(
            texts(source, &selects),
            ["basic", "literal", "multi basic", "multi literal", "second", "inline"]
                .map(|text| (SegmentKind::StringLiteral, String::from(text)))
                .to_vec()
        );
    }

    #[test]
    fn an_escaped_string_is_not_read_as_markdown() {
        let source = "doc = \"see `code` \\t here\"\n";
        let selects = [Select::for_test("doc", "prose", false, true)];
        assert_eq!(
            texts(source, &selects),
            vec![(SegmentKind::Prose, String::from("see `code` \\t here"))]
        );
    }

    #[test]
    fn a_non_string_value_is_ignored() {
        let source = "port = 8080\nname = \"widget\"\n";
        let selects = vec![
            Select::for_test("port", "string", false, false),
            Select::for_test("name", "string", false, false),
        ];
        assert_eq!(texts(source, &selects), vec![(SegmentKind::StringLiteral, String::from("widget"))]);
    }

    #[test]
    fn a_malformed_document_is_a_visible_failure() {
        let mut out = Vec::new();
        let error = extract(&[Select::for_test("a", "prose", false, false)], "a = = 1\n", &mut out).expect_err("malformed toml fails");
        assert_eq!(out.len(), 0);
        assert!(error.into_message().contains("toml"));
    }

    // --- T9: span invariants for TOML ---

    fn assert_span_invariants(source: &str, selects: &[Select]) {
        let mut out = Vec::new();
        let _ = extract(selects, source, &mut out);

        let mut previous_end = 0usize;
        for segment in &out {
            let span = segment.span();
            assert!(span.start <= span.end, "TOML: {span:?} runs backwards in: {source:?}");
            assert!(
                span.end <= source.len(),
                "TOML: {span:?} exceeds input length {} in: {source:?}",
                source.len()
            );
            assert!(
                source.is_char_boundary(span.start) && source.is_char_boundary(span.end),
                "TOML: {span:?} splits a character boundary in: {source:?}"
            );
            assert!(
                span.start >= previous_end,
                "TOML: {span:?} overlaps previous end {previous_end} in: {source:?}"
            );
            previous_end = span.end;
            assert!(
                segment.text(source).is_some(),
                "TOML: {span:?} does not slice the source in: {source:?}"
            );
        }
    }

    #[test]
    fn span_invariants_hold_for_multibyte_basic_string() {
        let source = "title = \"café résumé\"\n";
        let selects = vec![Select::for_test("title", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_multibyte_literal_string() {
        let source = "title = 'naïve über'\n";
        let selects = vec![Select::for_test("title", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_multiline_basic_string_with_multibyte() {
        let source = "doc = \"\"\"\ncafé\nrésumé\n\"\"\"\n";
        let selects = vec![Select::for_test("doc", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_multiline_literal_string_with_multibyte() {
        let source = "doc = '''\nnaïve\nüber\n'''\n";
        let selects = vec![Select::for_test("doc", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_escaped_basic_string() {
        let source = "title = \"hello\\nwrold\"\n";
        let selects = vec![Select::for_test("title", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_multiple_values_with_multibyte() {
        let source = "[section]\ntitle = \"café\"\ndesc = \"résumé über\"\n";
        let selects = vec![
            Select::for_test("section.title", "prose", false, false),
            Select::for_test("section.desc", "prose", false, false),
        ];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_array_of_multibyte_strings() {
        let source = "words = [\"café\", \"naïve\", \"über\"]\n";
        let selects = vec![Select::for_test("words[]", "string", false, false)];
        assert_span_invariants(source, &selects);
    }
}
