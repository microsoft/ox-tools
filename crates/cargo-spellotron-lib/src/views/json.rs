// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! A span-tracking walker for JSON, and JSON with comments.
//!
//! JSON's grammar is small enough to own, and owning it is what guarantees the one property a
//! general-purpose parser would make us reconstruct: every selected string's span is the verbatim
//! range between its quotes, escapes and all. The walker never decodes a string — a `\u00e9` stays
//! four literal bytes the tokenizer later discards — so a fix splices into real source bytes.

use core::str::Chars;
use std::borrow::Cow;

use cargo_spellotron_engine::{Segment, Span};

use super::{PathStep, Select, ViewError, ViewFormat, emit_tree, line_col};

/// The deepest nesting the walker will descend, so a pathological document cannot overflow the
/// stack instead of being reported as the malformed input it is.
const MAX_DEPTH: usize = 256;

/// Selects values out of a JSON document into `out`.
///
/// # Errors
///
/// Returns a [`ViewError`] naming the position when `source` is not valid JSON.
pub(super) fn extract(selects: &[Select], source: &str, out: &mut Vec<Segment>) -> Result<(), ViewError> {
    let mut parser = Parser {
        source,
        bytes: source.as_bytes(),
        pos: 0,
        selects,
        out,
        path: Vec::new(),
    };

    parser.skip_trivia()?;
    parser.parse_value(0)?;
    parser.skip_trivia()?;

    if parser.pos != parser.bytes.len() {
        return Err(parser.error("unexpected trailing content"));
    }

    Ok(())
}

/// The mutable walk state over one document.
struct Parser<'a> {
    source: &'a str,
    bytes: &'a [u8],
    pos: usize,
    selects: &'a [Select],
    out: &'a mut Vec<Segment>,
    path: Vec<PathStep<'a>>,
}

impl Parser<'_> {
    /// Parses one value at the current position, emitting for any string it or its members select.
    fn parse_value(&mut self, depth: usize) -> Result<(), ViewError> {
        if depth > MAX_DEPTH {
            return Err(self.error("the document nests too deeply"));
        }

        self.skip_trivia()?;

        match self.bytes.get(self.pos) {
            Some(b'{') => self.parse_object(depth),
            Some(b'[') => self.parse_array(depth),
            Some(b'"') => {
                let (span, verbatim) = self.scan_string()?;
                emit_tree(self.selects, &self.path, span, verbatim, self.source, self.out);
                Ok(())
            }
            Some(b't') => self.expect_literal("true"),
            Some(b'f') => self.expect_literal("false"),
            Some(b'n') => self.expect_literal("null"),
            Some(b'-' | b'0'..=b'9') => self.skip_number(),
            Some(_) => Err(self.error("an unexpected character starts a value")),
            None => Err(self.error("a value is expected but the document ends")),
        }
    }

    /// Parses an object, pushing each member's key onto the path around its value.
    fn parse_object(&mut self, depth: usize) -> Result<(), ViewError> {
        self.pos += 1;
        self.skip_trivia()?;
        if self.eat(b'}') {
            return Ok(());
        }

        loop {
            self.skip_trivia()?;
            if self.bytes.get(self.pos) != Some(&b'"') {
                return Err(self.error("an object member name must be a string"));
            }
            let (key_span, verbatim) = self.scan_string()?;
            let raw = self.source.get(key_span.start..key_span.end).unwrap_or(
                // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "scan_string returns key-span endpoints just after/before ASCII quote delimiters in the original UTF-8 source. Those endpoints are in bounds and UTF-8 boundaries, so source.get(key_span) is always Some, even with escapes or multibyte keys.")]
                "",
            );
            // A selector names a member as a JSON parser would read it, so an escaped name is
            // decoded before it is matched; the value's span is untouched either way.
            // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Decoding a name without escapes returns it unchanged; skipping the decode only avoids an allocation.")]
            let key = if verbatim {
                Cow::Borrowed(raw)
            } else {
                Cow::Owned(decode_key(raw))
            };

            self.skip_trivia()?;
            if !self.eat(b':') {
                return Err(self.error("an object member needs a `:`"));
            }

            self.path.push(PathStep::Key(key));
            let result = self.parse_value(depth + 1);
            let _popped = self.path.pop();
            result?;

            self.skip_trivia()?;
            if self.eat(b',') {
                continue;
            }
            if self.eat(b'}') {
                return Ok(());
            }
            return Err(self.error("an object member is not followed by `,` or `}`"));
        }
    }

    /// Parses an array, pushing each element's index onto the path around its value.
    fn parse_array(&mut self, depth: usize) -> Result<(), ViewError> {
        self.pos += 1;
        self.skip_trivia()?;
        if self.eat(b']') {
            return Ok(());
        }

        let mut index = 0usize;
        loop {
            self.path.push(PathStep::Index(index));
            let result = self.parse_value(depth + 1);
            let _popped = self.path.pop();
            result?;

            self.skip_trivia()?;
            if self.eat(b',') {
                index += 1;
                continue;
            }
            if self.eat(b']') {
                return Ok(());
            }
            return Err(self.error("an array element is not followed by `,` or `]`"));
        }
    }

    /// Scans a string starting at the opening quote, returning its inner span and whether it is
    /// verbatim (free of escapes). Advances past the closing quote.
    fn scan_string(&mut self) -> Result<(Span, bool), ViewError> {
        let open = self.pos;
        self.pos += 1;
        let inner_start = self.pos;
        let mut verbatim = true;

        loop {
            match self.bytes.get(self.pos) {
                None => return Err(self.error_at(open, "a string is not terminated")),
                Some(b'"') => {
                    let span = Span::new(inner_start, self.pos);
                    self.pos += 1;
                    return Ok((span, verbatim));
                }
                Some(b'\\') => {
                    verbatim =
                        // #[gamma::skip(assign_value.default, tag = "equivalent", reason = "bool::default() is false, identical to the replaced literal.")]
                        false;
                    let escape = self.pos;
                    // #[gamma::skip(assign.add_to_sub, tag = "timeout", reason = "Stepping back from the backslash lets the following increment land on that same backslash, so the scan revisits the escape forever.")]
                    self.pos += 1;
                    match self.bytes.get(self.pos) {
                        None => return Err(self.error_at(open, "a string ends inside an escape")),
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {}
                        // The four hex digits are ordinary bytes the loop then steps over.
                        Some(b'u')
                            if self
                                .bytes
                                .get(self.pos + 1..self.pos + 5)
                                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit)) => {}
                        Some(_) => {
                            return Err(self.error_at(
                                escape,
                                "a string has an escape JSON does not allow; use one of \\\" \\\\ \\/ \\b \\f \\n \\r \\t or \\u followed by four hex digits",
                            ));
                        }
                    }
                    // #[gamma::skip(assign.add_to_sub, tag = "timeout", reason = "Stepping back over the escape returns the scan to the backslash, so it revisits the same escape forever.")]
                    self.pos += 1;
                }
                Some(_) => {
                    // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not advancing, or advancing by zero, leaves the scan on the same ordinary byte, so the string loop never progresses.")]
                    self.pos += 1;
                }
            }
        }
    }

    /// Skips a number token, rejecting any shape JSON's number grammar does not allow.
    fn skip_number(&mut self) -> Result<(), ViewError> {
        let start = self.pos;
        let _negative = self.eat(b'-');
        let leading_zero = self.bytes.get(self.pos) == Some(&b'0');
        let integer = self.skip_digits();
        let fraction = !self.eat(b'.') || self.skip_digits() > 0;
        let exponent = !(self.eat(b'e') || self.eat(b'E')) || {
            let _sign = self.eat(b'+') || self.eat(b'-');
            self.skip_digits() > 0
        };

        if integer == 0 || (leading_zero && integer > 1) || !fraction || !exponent {
            return Err(self.error_at(
                start,
                "a number is malformed; JSON needs digits before and after any `.`, after any exponent, and no leading zeros",
            ));
        }

        Ok(())
    }

    /// Skips a run of ASCII digits, returning how many there were.
    fn skip_digits(&mut self) -> usize {
        let start = self.pos;
        while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
            // #[gamma::skip(stmt.delete_assign, literal.int_decrement, assign.add_to_sub, tag = "timeout", reason = "Not advancing past a digit leaves the scan on that digit, so the loop never ends.")]
            self.pos += 1;
        }
        self.pos - start
    }

    /// Consumes an expected keyword literal, or reports that the document is malformed.
    fn expect_literal(&mut self, literal: &str) -> Result<(), ViewError> {
        if self.source.get(self.pos..self.pos + literal.len()) == Some(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(self.error("an unexpected character starts a value"))
        }
    }

    /// Skips whitespace and JSONC line and block comments.
    fn skip_trivia(&mut self) -> Result<(), ViewError> {
        loop {
            match self.bytes.get(self.pos) {
                Some(b' ' | b'\t' | b'\r' | b'\n') => {
                    // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not advancing, or advancing by zero, leaves the scan on the same whitespace byte, so the trivia loop never ends.")]
                    self.pos += 1;
                }
                Some(b'/') => match self.bytes.get(self.pos + 1) {
                    Some(b'/') => self.skip_line_comment(),
                    Some(b'*') => self.skip_block_comment()?,
                    _ => return Ok(()),
                },
                _ => return Ok(()),
            }
        }
    }

    /// Skips a `//` comment to the end of its line.
    // #[gamma::skip(fn_value.unit, tag = "timeout", reason = "Leaving the comment unconsumed makes skip_trivia see the same `//` forever.")]
    fn skip_line_comment(&mut self) {
        // #[gamma::skip(stmt.delete_assign, literal.int_decrement, literal.int_to_zero, tag = "equivalent", reason = "Neither `/` of the opener is a newline, so scanning from the opener or its second slash stops at the same line end as scanning from after it.")]
        self.pos += 2;
        while let Some(&byte) = self.bytes.get(self.pos) {
            if byte == b'\n' {
                // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "Continuing without advancing re-reads the same newline forever.")]
                break;
            }
            // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not advancing leaves the scan on the same comment byte, so the loop never ends.")]
            self.pos += 1;
        }
    }

    /// Skips a `/* */` comment, rejecting one the document never closes.
    // #[gamma::skip(fn_value.ok, tag = "timeout", reason = "Leaving the comment unconsumed makes skip_trivia see the same `/*` forever.")]
    fn skip_block_comment(&mut self) -> Result<(), ViewError> {
        let start = self.pos;
        self.pos += 2;
        while let Some(&byte) = self.bytes.get(self.pos) {
            if byte == b'*' && self.bytes.get(self.pos + 1) == Some(&b'/') {
                self.pos += 2;
                return Ok(());
            }
            // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not advancing leaves the scan on the same comment byte, so the loop never ends.")]
            self.pos += 1;
        }
        Err(self.error_at(start, "a block comment is not terminated"))
    }

    /// Consumes `byte` if it is next, reporting whether it was.
    fn eat(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.pos) == Some(&byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// A parse failure at the current position.
    fn error(&self, message: &str) -> ViewError {
        self.error_at(self.pos, message)
    }

    /// A parse failure at `pos`, carrying its line and column.
    fn error_at(&self, pos: usize, message: &str) -> ViewError {
        let (line, column) = line_col(self.source, pos);
        ViewError::new(ViewFormat::Json, format!("{message} at line {line} column {column}"))
    }
}

/// Decodes the escapes in a member name, so a selector compares it with the name a JSON parser
/// would read. `scan_string` has already rejected malformed escapes; an unpaired surrogate decodes
/// to the replacement character.
fn decode_key(raw: &str) -> String {
    let mut decoded = String::with_capacity(raw.len());
    let mut chars = raw.chars();

    while let Some(character) = chars.next() {
        if character != '\\' {
            decoded.push(character);
            continue;
        }

        let escaped = match chars.next() {
            Some('b') => '\u{8}',
            Some('f') => '\u{c}',
            Some('n') => '\n',
            Some('r') => '\r',
            Some('t') => '\t',
            Some('u') => decode_unicode(&mut chars),
            Some(other) => other,
            // #[gamma::skip(loop.break_to_continue, tag = "equivalent", reason = "None means the iterator is exhausted, and Chars is fused, so the loop condition's next call also returns None and the loop ends with the same output.")]
            None => break,
        };
        decoded.push(escaped);
    }

    decoded
}

/// Decodes the hex digits after a `\u`, joining a high surrogate with the `\u` low surrogate that
/// follows it.
fn decode_unicode(chars: &mut Chars<'_>) -> char {
    let unit = hex4(chars);

    if (0xD800..0xDC00).contains(&unit) {
        let mut lookahead = chars.clone();
        if lookahead.next() == Some('\\') && lookahead.next() == Some('u') {
            let low = hex4(&mut lookahead);
            if (0xDC00..0xE000).contains(&low) {
                *chars = lookahead;
                return char::from_u32(0x1_0000 + ((unit - 0xD800) << 10) + (low - 0xDC00)).unwrap_or(char::REPLACEMENT_CHARACTER);
            }
        }
    }

    char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER)
}

/// Reads four hex digits as one UTF-16 code unit.
fn hex4(chars: &mut Chars<'_>) -> u32 {
    chars.take(4).fold(0, |unit, digit| {
        unit * 16
            + digit
                .to_digit(
                    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "decode_key only sees names scan_string accepted, so every unicode escape is followed by four ASCII hex digits, which radix 17 reads as the same values as radix 16.")]
                    16,
                )
                .unwrap_or(
                    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "decode_key only sees names scan_string accepted, so every unicode escape is followed by four ASCII hex digits and this fallback is never taken.")]
                    0,
                )
    })
}

#[cfg(test)]
mod tests {
    use cargo_spellotron_engine::{Segment, SegmentKind};

    use super::extract;
    use crate::views::Select;

    fn run(source: &str, selects: &[Select]) -> Vec<Segment> {
        let mut out = Vec::new();
        extract(selects, source, &mut out).expect("valid json");
        out
    }

    fn texts(source: &str, selects: &[Select]) -> Vec<(SegmentKind, String)> {
        run(source, selects)
            .iter()
            .map(|segment| (segment.kind(), segment.text(source).expect("in bounds").to_owned()))
            .collect()
    }

    #[test]
    fn regression_empty_containers_literals_and_member_trivia_match_a_json_parser() {
        let source = "{ \n \"empty\" : { \t }, \"array\": [ \r\n ], \n \"values\" : [true, false, null, \"first\", \"second\"] }";
        let parsed: serde_json::Value = serde_json::from_str(source).expect("independent JSON parser");
        let selects = [Select::for_test("values[3]", "prose", false, false)];
        assert_eq!(
            texts(source, &selects),
            vec![(SegmentKind::Prose, parsed["values"][3].as_str().expect("string").to_owned())]
        );
        assert_eq!(run("{ /* empty */ }", &[]), Vec::<Segment>::new());
        assert_eq!(run("[ /* empty */ ]", &[]), Vec::<Segment>::new());
        let source = r#"["zero","one"]"#;
        assert_eq!(
            texts(source, &[Select::for_test("[0]", "string", false, false)]),
            vec![(SegmentKind::StringLiteral, String::from("zero"))]
        );
    }

    #[test]
    fn regression_string_failures_report_the_opening_quote_and_member_name_errors() {
        for (source, detail) in [
            ("\"unterminated", "a string is not terminated at line 1 column 1"),
            ("{\n  \"unfinished", "a string is not terminated at line 2 column 3"),
            ("{\n  true: 1}", "an object member name must be a string at line 2 column 3"),
            ("{\"key\":\"unfinished", "a string is not terminated at line 1 column 8"),
            ("{} /*", "a block comment is not terminated at line 1 column 4"),
            ("[\n /* open \"a\"]", "a block comment is not terminated at line 2 column 2"),
        ] {
            let error = extract(&[], source, &mut Vec::new()).expect_err("malformed string or key");
            assert_eq!(error.into_message(), format!("could not read it as json: {detail}"));
        }
    }

    #[test]
    fn regression_unescaped_markdown_uses_the_lexical_scanner_but_escapes_remain_raw() {
        let selects = [Select::for_test("text", "prose", false, true)];
        let prose = "hello `code` [reader](destination.md)";
        let source = serde_json::json!({"text": prose}).to_string();
        let selected = run(&source, &selects);
        let expected = cargo_spellotron_extract::extract(cargo_spellotron_engine::Language::Markdown, prose);
        let base = source.find(prose).expect("JSON encoding leaves this text verbatim");
        assert_eq!(
            selected.iter().map(Segment::span).collect::<Vec<_>>(),
            expected.iter().map(|segment| segment.span().shifted(base)).collect::<Vec<_>>()
        );
        assert!(selected.iter().all(|segment| segment.text(&source).expect("source span") != prose));
        let escaped = r#"{"text":"hello\n`code`"}"#;
        assert_eq!(texts(escaped, &selects), vec![(SegmentKind::Prose, String::from(r"hello\n`code`"))]);
    }

    #[test]
    fn regression_object_nesting_obeys_the_same_depth_boundary_as_arrays() {
        let source = format!("{}\"leaf\"{}", "{\"value\":".repeat(super::MAX_DEPTH), "}".repeat(super::MAX_DEPTH));
        extract(&[], &source, &mut Vec::new()).expect("object depth at the supported boundary");
        let too_deep = format!(
            "{}\"leaf\"{}",
            "{\"value\":".repeat(super::MAX_DEPTH + 1),
            "}".repeat(super::MAX_DEPTH + 1)
        );
        assert!(
            extract(&[], &too_deep, &mut Vec::new())
                .expect_err("one object beyond the supported depth")
                .into_message()
                .contains("nests too deeply")
        );
    }

    #[test]
    fn malformed_members_and_elements_name_the_missing_delimiter() {
        for (source, detail) in [
            ("{\"a\" 1}", "an object member needs a `:` at line 1 column 6"),
            ("[1 2]", "an array element is not followed by `,` or `]` at line 1 column 4"),
            (
                "{\"a\":\"b\" \"c\"}",
                "an object member is not followed by `,` or `}` at line 1 column 10",
            ),
            ("\"a\" x", "unexpected trailing content at line 1 column 5"),
            ("[@]", "an unexpected character starts a value at line 1 column 2"),
            ("[nulx]", "an unexpected character starts a value at line 1 column 2"),
            ("[", "a value is expected but the document ends at line 1 column 2"),
            ("\n  \"a\\", "a string ends inside an escape at line 2 column 3"),
        ] {
            let error = extract(&[], source, &mut Vec::new()).expect_err("malformed document");
            assert_eq!(error.into_message(), format!("could not read it as json: {detail}"), "{source:?}");
        }
    }

    #[test]
    fn trailing_trivia_after_the_document_is_accepted() {
        let source = "\"value\" \n// done\n";
        assert_eq!(
            texts(source, &[Select::for_test("**", "string", false, false)]),
            vec![(SegmentKind::StringLiteral, String::from("value"))]
        );
    }

    #[test]
    fn an_escape_never_ends_a_string_early() {
        let source = r#"["a\"b", "c\\"]"#;
        assert_eq!(
            texts(source, &[Select::for_test("[]", "string", false, false)]),
            vec![
                (SegmentKind::StringLiteral, String::from(r#"a\"b"#)),
                (SegmentKind::StringLiteral, String::from(r"c\\")),
            ]
        );
    }

    #[test]
    fn comments_end_exactly_at_their_closing_delimiters() {
        let selects = [Select::for_test("[]", "string", false, false)];
        for source in [
            "[0,//\n\"a\"]",
            "/* c */ [\"a\"]",
            "[/*/ \"x\" */ \"a\"]",
            "[/**/\"a\"]",
            "[/* x/y */ \"a\"]",
            "[/* x*y */ \"a\"]",
        ] {
            assert_eq!(
                texts(source, &selects),
                vec![(SegmentKind::StringLiteral, String::from("a"))],
                "{source:?}"
            );
        }
    }

    #[test]
    fn trivia_before_an_array_delimiter_is_skipped() {
        let source = "[ \"zero\" /* c */ , \"one\" \n ]";
        assert_eq!(
            texts(source, &[Select::for_test("[1]", "string", false, false)]),
            vec![(SegmentKind::StringLiteral, String::from("one"))]
        );
    }

    #[test]
    fn a_nested_wildcard_path_selects_every_operation_description() {
        let source = r#"{"paths":{"/pets":{"get":{"description":"list the pets"},"post":{"description":"add a pet"}}}}"#;
        let selects = vec![Select::for_test("paths.*.*.description", "prose", false, false)];

        assert_eq!(
            texts(source, &selects),
            vec![
                (SegmentKind::Prose, String::from("list the pets")),
                (SegmentKind::Prose, String::from("add a pet")),
            ]
        );
    }

    #[test]
    fn a_repeated_array_path_selects_each_element() {
        let source = r#"{"messages":[{"text":"first"},{"text":"second"}]}"#;
        let selects = vec![Select::for_test("messages[].text", "string", false, false)];

        assert_eq!(
            texts(source, &selects),
            vec![
                (SegmentKind::StringLiteral, String::from("first")),
                (SegmentKind::StringLiteral, String::from("second")),
            ]
        );
    }

    #[test]
    fn an_escaped_string_keeps_its_raw_span_so_a_fix_lands_in_the_source() {
        let source = r#"{"d":"caf\u00e9 wrold"}"#;
        let selects = vec![Select::for_test("d", "prose", false, false)];

        let segments = run(source, &selects);
        assert_eq!(segments.len(), 1);
        let span = segments[0].span();
        // The span is the verbatim bytes between the quotes, escapes and all.
        assert_eq!(span.slice(source), Some(r"caf\u00e9 wrold"));
        // `wrold` sits at its true source offset, ready for a byte-accurate fix.
        let at = source.find("wrold").expect("the typo is in the source");
        assert!(span.start <= at && at < span.end);
    }

    #[test]
    fn a_non_string_scalar_is_ignored() {
        let source = r#"{"count":42,"name":"widget"}"#;
        let selects = vec![
            Select::for_test("count", "string", false, false),
            Select::for_test("name", "string", false, false),
        ];

        assert_eq!(texts(source, &selects), vec![(SegmentKind::StringLiteral, String::from("widget"))]);
    }

    #[test]
    fn jsonc_comments_are_skipped() {
        let source = "{\n  // the name\n  \"name\": \"widget\" /* trailing */\n}";
        let selects = vec![Select::for_test("name", "string", false, false)];

        assert_eq!(texts(source, &selects), vec![(SegmentKind::StringLiteral, String::from("widget"))]);
    }

    #[test]
    fn only_values_are_selected_never_keys() {
        let source = r#"{"description":"a value"}"#;
        // A selector naming the key text still matches the value under it, never the key.
        let selects = vec![Select::for_test("description", "prose", false, false)];

        assert_eq!(texts(source, &selects), vec![(SegmentKind::Prose, String::from("a value"))]);
    }

    #[test]
    fn a_malformed_document_is_a_visible_failure() {
        let mut out = Vec::new();
        let error = extract(&[Select::for_test("a", "prose", false, false)], r#"{"a": }"#, &mut out).expect_err("malformed json fails");
        assert!(out.is_empty(), "no segments survive a failure");
        assert!(error.clone().into_message().contains("json"), "{}", error.into_message());
    }

    // --- T5: JSON production depth bound ---

    #[test]
    fn nesting_at_max_depth_is_accepted() {
        let depth = super::MAX_DEPTH;
        let open: String = (0..depth).map(|_| '[').collect();
        let value = "\"ok\"";
        let close: String = (0..depth).map(|_| ']').collect();
        let source = format!("{open}{value}{close}");
        let mut out = Vec::new();
        extract(&[], &source, &mut out).expect("MAX_DEPTH should be accepted");
    }

    #[test]
    fn nesting_beyond_max_depth_is_rejected() {
        let depth = super::MAX_DEPTH + 1;
        let open: String = (0..depth).map(|_| '[').collect();
        let value = "\"too deep\"";
        let close: String = (0..depth).map(|_| ']').collect();
        let source = format!("{open}{value}{close}");
        let mut out = Vec::new();
        let error = extract(&[], &source, &mut out).expect_err("MAX_DEPTH+1 must be rejected");
        assert!(error.into_message().contains("nests too deeply"), "expected depth error");
    }

    // --- T9: span invariants for JSON ---

    fn assert_span_invariants(source: &str, selects: &[Select]) {
        let mut out = Vec::new();
        let _ = extract(selects, source, &mut out);

        let mut previous_end = 0usize;
        for segment in &out {
            let span = segment.span();
            assert!(span.start <= span.end, "JSON: {span:?} runs backwards in: {source:?}");
            assert!(
                span.end <= source.len(),
                "JSON: {span:?} exceeds input length {} in: {source:?}",
                source.len()
            );
            assert!(
                source.is_char_boundary(span.start) && source.is_char_boundary(span.end),
                "JSON: {span:?} splits a character boundary in: {source:?}"
            );
            assert!(
                span.start >= previous_end,
                "JSON: {span:?} overlaps previous end {previous_end} in: {source:?}"
            );
            previous_end = span.end;
            assert!(
                segment.text(source).is_some(),
                "JSON: {span:?} does not slice the source in: {source:?}"
            );
        }
    }

    #[test]
    fn span_invariants_hold_for_multibyte_string_values() {
        let source = r#"{"title":"café résumé","desc":"naïve über"}"#;
        let selects = vec![
            Select::for_test("title", "prose", false, false),
            Select::for_test("desc", "prose", false, false),
        ];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_escaped_unicode_with_multibyte() {
        let source = r#"{"d":"caf\u00e9 wrold"}"#;
        let selects = vec![Select::for_test("d", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_nested_multibyte_arrays() {
        let source = r#"{"items":[{"text":"über"},{"text":"naïve café"}]}"#;
        let selects = vec![Select::for_test("items[].text", "string", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_emoji_content() {
        let source = r#"{"msg":"hello 🌍 world 🎉"}"#;
        let selects = vec![Select::for_test("msg", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn numbers_follow_the_json_grammar() {
        for valid in [
            "0", "-0", "7", "120", "-12", "1.5", "-0.25", "1e5", "1E5", "1e+5", "1e-5", "10.0e10",
        ] {
            let source = format!(r#"{{"count":{valid}}}"#);
            assert!(extract(&[], &source, &mut Vec::new()).is_ok(), "{source}");
        }

        for invalid in ["-", "-x", "01", "-01", "1.", "1.e5", "1e", "1E", "1e+", "1e-"] {
            let source = format!(r#"{{"count":{invalid}}}"#);
            let error = extract(&[], &source, &mut Vec::new()).expect_err(&source);
            assert_eq!(
                error.into_message(),
                "could not read it as json: a number is malformed; JSON needs digits before and after any `.`, after any exponent, and no leading zeros at line 1 column 10",
                "{source}"
            );
        }
    }

    #[test]
    fn string_escapes_follow_the_json_grammar() {
        for valid in [r#""\" \\ \/ \b \f \n \r \t""#, r#""\u00e9 \uABCD \u0041""#] {
            assert!(extract(&[], valid, &mut Vec::new()).is_ok(), "{valid}");
        }

        for invalid in [r#""a\x""#, r#""a\u00g1""#, r#""a\ug041""#, r#""a\u004""#, r#""a\u""#] {
            let error = extract(&[], invalid, &mut Vec::new()).expect_err(invalid);
            assert!(error.into_message().ends_with("four hex digits at line 1 column 3"), "{invalid}");
        }
    }

    #[test]
    fn escaped_member_names_match_their_decoded_selector() {
        let source = r#"{"\u0074itle":"wrold","caf\u00e9":"teh"}"#;
        let selects = [
            Select::for_test("title", "prose", false, false),
            Select::for_test("café", "prose", false, false),
        ];
        assert_eq!(
            texts(source, &selects),
            vec![
                (SegmentKind::Prose, String::from("wrold")),
                (SegmentKind::Prose, String::from("teh"))
            ]
        );
    }

    #[test]
    fn member_names_decode_every_escape() {
        assert_eq!(super::decode_key(r#"a\"b\\c\/d\be\ff\ng\rh\ti"#), "a\"b\\c/d\u{8}e\u{c}f\ng\rh\ti");
        assert_eq!(super::decode_key(r"\u0041\u00e9\ud83d\ude00"), "Aé😀");
        assert_eq!(super::decode_key(r"\ud83d"), "\u{fffd}", "a high surrogate at the end");
        assert_eq!(super::decode_key(r"\ud83dx"), "\u{fffd}x", "a high surrogate before text");
        assert_eq!(
            super::decode_key(r"\ud83d\u0041"),
            "\u{fffd}A",
            "a high surrogate before a non-surrogate"
        );
        assert_eq!(
            super::decode_key(r"\ud83d\n"),
            "\u{fffd}\n",
            "a high surrogate before another escape"
        );
        assert_eq!(super::decode_key(r"\ude00"), "\u{fffd}", "a lone low surrogate");
        assert_eq!(super::decode_key(r"\udbff\udfff"), "\u{10ffff}", "the last pair");
        assert_eq!(super::decode_key(r"\ud800\udc00"), "\u{10000}", "the first pair");
        assert_eq!(
            super::decode_key(r"\u0041\udc00"),
            "A\u{fffd}",
            "a non-surrogate before a low surrogate"
        );
        assert_eq!(
            super::decode_key(r"\ud7ff\udc00"),
            "\u{d7ff}\u{fffd}",
            "the code unit below the high surrogates"
        );
        assert_eq!(
            super::decode_key(r"\udc00\udc00"),
            "\u{fffd}\u{fffd}",
            "a low surrogate does not start a pair"
        );
        assert_eq!(
            super::decode_key(r"\ud800\udbff"),
            "\u{fffd}\u{fffd}",
            "a high surrogate does not end a pair"
        );
        assert_eq!(
            super::decode_key(r"\ud800\ue000"),
            "\u{fffd}\u{e000}",
            "the code unit above the low surrogates"
        );
    }

    #[test]
    fn an_unterminated_block_comment_fails_wherever_trivia_is_allowed() {
        for source in [
            "/* open",
            "[1, /* open",
            "{ /* open",
            r#"{"a":1, /* open"#,
            r#"{"a" /* open"#,
            r#"{"a":1 /* open"#,
            "[1 /* open",
        ] {
            let error = extract(&[], source, &mut Vec::new()).expect_err(source);
            assert!(error.into_message().contains("a block comment is not terminated"), "{source}");
        }
    }
}
