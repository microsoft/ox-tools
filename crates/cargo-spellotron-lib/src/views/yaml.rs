// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! A view extractor for YAML, driven by `saphyr-parser`'s event stream.
//!
//! Two facts shape this code. First, `saphyr` reports positions as **character** indices, not byte
//! offsets, so every marker is translated through a char→byte map built once per document that is
//! not ASCII; everything a view emits must be a byte span. Second, `saphyr`'s scalar *value* is decoded —
//! block scalars are folded and re-indented, quoted scalars are unescaped — and those decoded bytes
//! do not exist in the source, so a value is only ever emitted as the raw region between its
//! markers. A value is verbatim exactly when the decoded text equals that raw region, which the
//! block and escaped forms fail, and which then makes Markdown fall back to plain prose.

use cargo_spellotron_engine::{Segment, Span};
use saphyr_parser::{Event, Parser, ScalarStyle, Span as YamlSpan};

use super::{Crumb, Select, ViewError, ViewFormat, borrow_path, emit_tree, is_verbatim};

/// Selects values out of a YAML stream into `out`.
///
/// # Errors
///
/// Returns a [`ViewError`] naming the position when `source` is not valid YAML.
pub(super) fn extract(selects: &[Select], source: &str, out: &mut Vec<Segment>) -> Result<(), ViewError> {
    let mut bytes = Vec::new();
    // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "Every character of ASCII source is one byte, so the map built here is the identity plus the end offset and to_byte returns the same offsets; skipping it only avoids an allocation.")]
    if !source.is_ascii() {
        bytes.extend(source.char_indices().map(|(offset, _character)| offset));
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "Without the end entry, to_byte's fallback maps the one-past-the-end character index to the same source length.")]
        bytes.push(source.len());
    }

    let mut walk = Walk {
        selects,
        source,
        bytes: &bytes,
        out,
        stack: Vec::new(),
        path: Vec::new(),
        key_depth: 0,
    };

    for event in Parser::new_from_str(source) {
        let (event, span) = event.map_err(|error| {
            let marker = error.marker();
            ViewError::new(
                ViewFormat::Yaml,
                format!("{} at line {} column {}", error.info(), marker.line(), marker.col() + 1),
            )
        })?;

        walk.event(&event, span);
    }

    Ok(())
}

/// Whether a mapping is waiting for a key or for the value of the key it has.
#[derive(Debug, Clone, Copy)]
enum Expect {
    Key,
    Value,
}

/// Whether a node stands as a value in its parent, or as (part of) a mapping key.
#[derive(Debug, Clone, Copy)]
enum Role {
    Value,
    Key,
}

/// The container-specific state of one open collection.
#[derive(Debug)]
enum Collection {
    Sequence { index: usize },
    Mapping { expecting: Expect, key: Option<Box<str>> },
}

/// One open container on the walk stack.
#[derive(Debug)]
struct Frame {
    collection: Collection,
    role: Role,
    pushed_crumb: bool,
}

/// The mutable walk state over one YAML stream.
struct Walk<'a> {
    selects: &'a [Select],
    source: &'a str,
    /// The byte offset of each character index, or empty when the source is ASCII and every
    /// character index is already its byte offset.
    bytes: &'a [usize],
    out: &'a mut Vec<Segment>,
    stack: Vec<Frame>,
    path: Vec<Crumb>,
    key_depth: usize,
}

impl Walk<'_> {
    /// Dispatches one parser event, keeping the path and the key/value alternation in step.
    fn event(&mut self, event: &Event<'_>, span: YamlSpan) {
        match event {
            Event::Scalar(value, style, _anchor, _tag) => self.scalar(value, *style, span),
            Event::MappingStart(..) => self.open(Collection::Mapping {
                expecting: Expect::Key,
                key: None,
            }),
            Event::SequenceStart(..) => self.open(Collection::Sequence { index: 0 }),
            Event::MappingEnd | Event::SequenceEnd => self.close(),
            Event::Alias(_) => self.leaf_consumed(),
            Event::Nothing | Event::StreamStart | Event::StreamEnd | Event::DocumentStart(_) | Event::DocumentEnd => {}
        }
    }

    /// Handles a scalar node: a mapping key sets the pending key, a value is emitted.
    fn scalar(&mut self, value: &str, style: ScalarStyle, span: YamlSpan) {
        if matches!(self.current_role(), Role::Key) {
            self.set_pending_key(Box::from(value));
            return;
        }

        if self.key_depth == 0 {
            let byte_span = self.narrow(span, style);
            let verbatim = is_verbatim(value, byte_span, self.source);
            let crumb = self.value_crumb();
            if let Some(crumb) = &crumb {
                self.path.push(crumb.clone());
            }
            let borrowed = borrow_path(&self.path);
            emit_tree(self.selects, &borrowed, byte_span, verbatim, self.source, self.out);
            // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "A scalar value has no crumb only at the root, where the path is empty and popping it changes nothing.")]
            if crumb.is_some() {
                let _popped = self.path.pop();
            }
        }

        self.leaf_consumed_value();
    }

    /// Opens a container, recording whether it is a value (with a path crumb) or part of a key.
    fn open(&mut self, collection: Collection) {
        let role = self.current_role();
        let crumb = match role {
            Role::Value => self.value_crumb(),
            Role::Key => None,
        };
        let pushed_crumb = crumb.is_some();
        if let Some(crumb) = crumb {
            self.path.push(crumb);
        }
        if matches!(role, Role::Key) {
            self.key_depth = self.key_depth.saturating_add(1);
        }

        self.stack.push(Frame {
            collection,
            role,
            pushed_crumb,
        });
    }

    /// Closes the innermost container and advances its parent's key/value alternation.
    fn close(&mut self) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        if frame.pushed_crumb {
            let _popped = self.path.pop();
        }
        match frame.role {
            Role::Value => self.advance_parent(),
            Role::Key => {
                self.key_depth = self.key_depth.saturating_sub(1);
                self.set_pending_key(Box::from(""));
            }
        }
    }

    /// Advances after a leaf node whose role is decided here (an alias may be a key or a value).
    fn leaf_consumed(&mut self) {
        if matches!(self.current_role(), Role::Key) {
            self.set_pending_key(Box::from(""));
        } else {
            self.leaf_consumed_value();
        }
    }

    /// Advances the parent after a value leaf.
    fn leaf_consumed_value(&mut self) {
        self.advance_parent();
    }

    /// The role the next node plays in the innermost container.
    fn current_role(&self) -> Role {
        match self.stack.last() {
            Some(Frame {
                collection: Collection::Mapping {
                    expecting: Expect::Key, ..
                },
                ..
            }) => Role::Key,
            _ => Role::Value,
        }
    }

    /// The path crumb of a value in the innermost container, if any (the root has none).
    fn value_crumb(&self) -> Option<Crumb> {
        match self.stack.last() {
            Some(Frame {
                collection: Collection::Sequence { index },
                ..
            }) => Some(Crumb::Index(*index)),
            Some(Frame {
                collection: Collection::Mapping { key: Some(key), .. },
                ..
            }) => Some(Crumb::Key(key.clone())),
            _ => None,
        }
    }

    /// Records a mapping's pending key and moves it to expecting a value.
    fn set_pending_key(&mut self, pending: Box<str>) {
        if let Some(Frame {
            collection: Collection::Mapping { expecting, key },
            ..
        }) = self.stack.last_mut()
        {
            *key = Some(pending);
            *expecting = Expect::Value;
        }
    }

    /// Advances the innermost container after one of its values completes.
    fn advance_parent(&mut self) {
        match self.stack.last_mut() {
            Some(Frame {
                collection: Collection::Sequence { index },
                ..
            }) => *index = index.saturating_add(1),
            Some(Frame {
                collection: Collection::Mapping { expecting, key },
                ..
            }) => {
                *expecting = Expect::Key;
                // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "The stale key is only read while the mapping expects a value, and set_pending_key overwrites it before the mapping expects one again.")]
                *key = None;
            }
            None => {}
        }
    }

    /// Translates a scalar's character span into a byte span, narrowing quoted forms past their
    /// delimiters so the emitted span is the value's own bytes.
    fn narrow(&self, span: YamlSpan, style: ScalarStyle) -> Span {
        let mut start = self.to_byte(span.start.index());
        let end = self.to_byte(span.end.index());

        // Parser spans include anchor/tag properties, which are not scalar text.
        while let Some(raw) = self.source.get(start..end) {
            let property_end = if raw.starts_with("!<") {
                raw.find('>').map(|offset| offset + 1)
            } else if raw.starts_with(
                // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "A character-array pattern tests set membership; reversing the array leaves the matched set unchanged.")]
                ['&', '!'],
            ) {
                raw.find(
                    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "A character-array pattern tests set membership; reversing the array leaves the matched set unchanged.")]
                    [' ', '\t', '\r', '\n'],
                )
            } else {
                // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "Continuing past a scalar with no property re-examines the same unchanged text forever.")]
                break;
            };
            let previous = start;
            // A property filling the parser span leaves no editable scalar bytes.
            start += property_end.unwrap_or(raw.len());
            assert!(
                start > previous,
                "a recognized YAML property must advance the cursor from byte {previous}, got {start}"
            );
            loop {
                let rest = &self.source[start..end];
                start += rest.len()
                    - rest
                        .trim_start_matches(
                            // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "A character-array pattern tests set membership; reversing the array leaves the matched set unchanged.")]
                            [' ', '\t', '\r', '\n'],
                        )
                        .len();
                // #[gamma::skip(cond.always_true, cond.negate, tag = "timeout", reason = "Treating text that does not start with `#` as a comment advances start to end, where the empty remainder is again treated as a comment and advanced by zero forever.")]
                if self.source[start..end].starts_with('#') {
                    // #[gamma::skip(stmt.delete_assign, fallback.unwrap_or_to_default, tag = "timeout", reason = "Not advancing past the comment leaves the text starting with #, so the comment loop never exits.")]
                    start += self.source[start..end].find('\n').unwrap_or(end - start);
                } else {
                    // #[gamma::skip(loop.break_to_continue, loop.delete_break, tag = "timeout", reason = "Once the text no longer starts with a comment nothing advances it, so the loop never exits.")]
                    break;
                }
            }
        }

        // #[gamma::skip(logical.and_remove_right, tag = "equivalent", reason = "A narrowed quoted span is either empty, where the inverted span start + 1..end - 1 is empty too, or still holds both quotes.")]
        if matches!(style, ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted)
            && end.saturating_sub(start)
                >= (
                    // #[gamma::skip(literal.int_decrement, literal.int_to_zero, tag = "equivalent", reason = "A narrowed quoted span is either empty, where the inverted span start + 1..end - 1 is empty too, or still holds both quotes.")]
                    2
                )
        {
            Span::new(start + 1, end - 1)
        } else {
            Span::new(start, end)
        }
    }

    /// The byte offset of a character index in the source.
    fn to_byte(&self, character: usize) -> usize {
        if self.bytes.is_empty() {
            return character;
        }

        self.bytes.get(character).copied().unwrap_or(
            // #[gamma::skip(expr.decrement, expr.increment, tag = "equivalent", reason = "bytes holds an offset for every character index up to and including the end, and parser markers never exceed it, so the fallback is unreachable.")]
            self.source.len(),
        )
    }
}

#[cfg(test)]
mod tests {
    use cargo_spellotron_engine::{Segment, SegmentKind, Span};
    use saphyr_parser::{Marker, ScalarStyle, Span as YamlSpan};

    use super::{Walk, extract};
    use crate::views::Select;

    fn run(source: &str, selects: &[Select]) -> Vec<Segment> {
        let mut out = Vec::new();
        extract(selects, source, &mut out).expect("valid yaml");
        out
    }

    fn texts(source: &str, selects: &[Select]) -> Vec<(SegmentKind, String)> {
        run(source, selects)
            .iter()
            .map(|segment| (segment.kind(), segment.text(source).expect("in bounds").to_owned()))
            .collect()
    }

    fn prose(source: &str, path: &str) -> Vec<String> {
        texts(source, &[Select::for_test(path, "prose", false, false)])
            .into_iter()
            .map(|(_kind, text)| text)
            .collect()
    }

    #[test]
    fn a_complex_key_is_skipped_and_its_value_has_an_empty_key() {
        let source = "? [first, second]\n: value\nother: text\n";
        assert_eq!(prose(source, "**"), ["value", "text"]);
        assert_eq!(prose(source, r#"[""]"#), ["value"]);
        assert_eq!(prose("? ? [a]\n  : b\n: c\n", "**"), ["c"]);
        assert_eq!(prose("outer:\n  ? [a]\n  : v\n  after: text\n", "outer.after"), ["text"]);
    }

    #[test]
    fn an_alias_is_never_emitted_but_keeps_the_key_value_alternation() {
        assert_eq!(prose("base: &k key\n*k : aliased value\n", r#"[""]"#), ["aliased value"]);
        assert_eq!(prose("a: &x v\nb: *x\nc: text\n", "**"), ["v", "text"]);
    }

    #[test]
    fn empty_anchored_scalars_do_not_expose_anchor_names_as_prose() {
        for anchor in ["wrold", "wrold\u{3000}", "wrold\u{a0}"] {
            for tag in ["", "!!str "] {
                let source = format!("key: {tag}&{anchor}\nother: *{anchor}\nafter: visible prose\n");
                assert_eq!(prose(&source, "**"), ["visible prose"], "{source}");
            }
        }
    }

    #[test]
    fn a_property_only_span_at_byte_zero_is_consumed_completely() {
        for source in ["&anchor", "!!str", "!<tag:example.org,2026:value>"] {
            let mut out = Vec::new();
            let walk = Walk {
                selects: &[],
                source,
                bytes: &[],
                out: &mut out,
                stack: Vec::new(),
                path: Vec::new(),
                key_depth: 0,
            };
            let span = YamlSpan::new(Marker::new(0, 1, 0), Marker::new(source.len(), 1, source.len()));
            assert_eq!(
                walk.narrow(span, ScalarStyle::Plain),
                Span::new(source.len(), source.len()),
                "{source}"
            );
        }
    }

    #[test]
    fn quoted_scalars_narrow_to_the_text_between_their_quotes() {
        assert_eq!(prose("a: ''\n", "**"), Vec::<String>::new());
        assert_eq!(prose("'wrold'", "**"), ["wrold"]);
    }

    #[test]
    fn a_comment_after_a_property_is_not_scalar_text() {
        assert_eq!(prose("&anchor # comment\ncafé", "**"), ["café"]);
        assert_eq!(prose("k: &a\u{3000}# c\n", "**"), ["c"]);
    }

    #[test]
    fn unicode_whitespace_inside_anchor_names_does_not_narrow_scalar_bytes() {
        assert_eq!(prose("&amp;\u{a0}\u{fffc} ''", "**"), Vec::<String>::new());
        for character in ['\u{85}', '\u{a0}', '\u{1680}', '\u{2003}', '\u{2028}', '\u{2029}', '\u{3000}'] {
            let source = format!("&anchor{character}name 'café'");
            let selected = run(&source, &[Select::for_test("**", "prose", false, false)]);
            assert_eq!(selected.len(), 1, "{source:?}");
            assert_eq!(selected[0].text(&source), Some("café"), "{source:?}");
            let start = source.find("café").unwrap();
            assert_eq!(selected[0].span(), cargo_spellotron_engine::Span::new(start, start + "café".len()));
        }
    }

    #[test]
    fn yaml_separators_end_properties_before_quoted_scalar_text() {
        for separator in [" ", "\t", "\r", "\n", "\r\n", "\n \t"] {
            let source = format!("&anchor{separator}'café'");
            let selected = run(&source, &[Select::for_test("**", "prose", false, false)]);
            assert_eq!(selected.len(), 1, "{source:?}");
            let start = source.find("café").unwrap();
            assert_eq!(
                selected[0].span(),
                cargo_spellotron_engine::Span::new(start, start + "café".len()),
                "{source:?}"
            );
            assert_eq!(selected[0].text(&source), Some("café"), "{source:?}");
        }
    }

    #[test]
    fn regression_sequence_zero_and_plain_unicode_scalar_spans_are_exact() {
        let source = "items:\n  - café\n  - second\n";
        for (index, expected) in [(0, "café"), (1, "second")] {
            let selects = [Select::for_test(&format!("items[{index}]"), "prose", false, false)];
            let selected = run(source, &selects);
            assert_eq!(selected.len(), 1);
            let start = source.find(expected).expect("literal value");
            assert_eq!(
                selected[0].span(),
                cargo_spellotron_engine::Span::new(start, start + expected.len())
            );
            assert_eq!(selected[0].text(source), Some(expected));
        }
        let source = "value: 界";
        let selected = run(source, &[Select::for_test("value", "prose", false, false)]);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].text(source), Some("界"));
        assert_eq!(selected[0].span().end, source.len());
    }

    #[test]
    fn regression_property_scanning_does_not_cross_eof_or_split_a_unicode_scalar() {
        for source in ["text: !!str café\n", "text: &anchor café", "text: !<tag:yaml.org,2002:str> café"] {
            let selected = run(source, &[Select::for_test("text", "prose", false, false)]);
            assert_eq!(selected.len(), 1);
            let start = source.find("café").expect("scalar literal");
            assert_eq!(selected[0].span(), cargo_spellotron_engine::Span::new(start, start + "café".len()));
            assert_eq!(selected[0].text(source), Some("café"));
        }
    }

    #[test]
    fn a_verbatim_tag_on_an_empty_scalar_is_not_selected_as_text() {
        let selects = [Select::for_test("text", "prose", false, false)];
        assert_eq!(texts("text: !<x>\n", &selects), Vec::new());
        assert_eq!(texts("[!<x>,b]\n", &[Select::for_test("[0]", "prose", false, false)]), Vec::new());
    }

    #[test]
    fn a_nested_mapping_path_is_selected() {
        let source = "paths:\n  /pets:\n    get:\n      description: list the wrold\n";
        let selects = vec![Select::for_test("paths.*.*.description", "prose", false, false)];
        assert_eq!(texts(source, &selects), vec![(SegmentKind::Prose, String::from("list the wrold"))]);
    }

    #[test]
    fn a_sequence_element_is_selected_by_index_shape() {
        let source = "messages:\n  - text: first wrold\n  - text: second\n";
        let selects = vec![Select::for_test("messages[].text", "string", false, false)];
        assert_eq!(
            texts(source, &selects),
            vec![
                (SegmentKind::StringLiteral, String::from("first wrold")),
                (SegmentKind::StringLiteral, String::from("second")),
            ]
        );
    }

    #[test]
    fn a_quoted_scalar_is_narrowed_past_its_quotes() {
        let source = "a: 'plain wrold'\nb: \"other wrold\"\n";
        let selects = vec![
            Select::for_test("a", "prose", false, false),
            Select::for_test("b", "prose", false, false),
        ];
        assert_eq!(
            texts(source, &selects),
            vec![
                (SegmentKind::Prose, String::from("plain wrold")),
                (SegmentKind::Prose, String::from("other wrold")),
            ]
        );
    }

    #[test]
    fn scalar_properties_are_excluded_without_decoding_the_value() {
        let selects = [Select::for_test("text", "prose", false, false)];
        for source in [
            "text: &anchor !!str 'wrold'\n",
            "text: !<tag:yaml.org,2002:str> &anchor \"wrold\"\n",
            "text: &anchor # property comment\n  !!str 'wrold'\n",
            "text: !!str \"caf\u{e9} \\\\wrold\"\n",
        ] {
            let segments = run(source, &selects);
            assert_eq!(segments.len(), 1, "{source}");
            let raw = segments[0].text(source).expect("extractor spans refer to the original source");
            assert!(matches!(raw, "wrold" | "caf\u{e9} \\\\wrold"), "{raw:?}");
        }
    }

    #[test]
    fn a_block_scalar_span_is_the_raw_region_of_the_source() {
        let source = "doc: |\n  first wrold\n  second line\n";
        let selects = vec![Select::for_test("doc", "prose", false, false)];
        let segments = run(source, &selects);
        assert_eq!(segments.len(), 1);
        let text = segments[0].span().slice(source).expect("in bounds");
        // The raw region carries the real bytes, indentation and newlines and all, so the offset of
        // the typo is a true source offset a fix can use.
        assert!(text.contains("first wrold"), "{text}");
        let at = source.find("wrold").expect("the typo is in the source");
        assert!(segments[0].span().start <= at && at < segments[0].span().end);
    }

    #[test]
    fn a_folded_block_scalar_is_also_the_raw_region() {
        let source = "doc: >\n  folded wrold\n  continues\n";
        let selects = vec![Select::for_test("doc", "prose", false, false)];
        let segments = run(source, &selects);
        assert_eq!(segments.len(), 1);
        assert!(segments[0].span().slice(source).expect("in bounds").contains("folded wrold"));
    }

    #[test]
    fn a_non_ascii_scalar_keeps_byte_accurate_offsets() {
        let source = "title: café wrold\n";
        let selects = vec![Select::for_test("title", "prose", false, false)];
        let segments = run(source, &selects);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].span().slice(source), Some("café wrold"));
    }

    #[test]
    fn an_alias_is_not_checked_a_second_time() {
        let source = "a: &anchor shared wrold\nb: *anchor\n";
        let selects = vec![
            Select::for_test("a", "prose", false, false),
            Select::for_test("b", "prose", false, false),
        ];
        // Only the anchored definition under `a` is a scalar; the alias under `b` has no prose.
        assert_eq!(texts(source, &selects), vec![(SegmentKind::Prose, String::from("shared wrold"))]);
    }

    #[test]
    fn a_non_scalar_value_yields_nothing_directly() {
        let source = "a:\n  nested: value wrold\n";
        let selects = vec![Select::for_test("a", "prose", false, false)];
        assert_eq!(texts(source, &selects).len(), 0);
    }

    #[test]
    fn a_malformed_document_is_a_visible_failure() {
        let mut out = Vec::new();
        let error = extract(&[Select::for_test("a", "prose", false, false)], "a: [unclosed\n", &mut out).expect_err("malformed yaml fails");
        assert_eq!(out.len(), 0);
        assert!(error.into_message().contains("yaml"));
    }

    // --- T9: span invariants for YAML ---

    fn assert_span_invariants(source: &str, selects: &[Select]) {
        let mut out = Vec::new();
        let _ = extract(selects, source, &mut out);

        let mut previous_end = 0usize;
        for segment in &out {
            let span = segment.span();
            assert!(span.start <= span.end, "YAML: {span:?} runs backwards in: {source:?}");
            assert!(
                span.end <= source.len(),
                "YAML: {span:?} exceeds input length {} in: {source:?}",
                source.len()
            );
            assert!(
                source.is_char_boundary(span.start) && source.is_char_boundary(span.end),
                "YAML: {span:?} splits a character boundary in: {source:?}"
            );
            assert!(
                span.start >= previous_end,
                "YAML: {span:?} overlaps previous end {previous_end} in: {source:?}"
            );
            previous_end = span.end;
            assert!(
                segment.text(source).is_some(),
                "YAML: {span:?} does not slice the source in: {source:?}"
            );
        }
    }

    #[test]
    fn span_invariants_hold_for_multibyte_plain_scalar() {
        let source = "title: café résumé\n";
        let selects = vec![Select::for_test("title", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_multibyte_quoted_scalar() {
        let source = "a: 'naïve über'\nb: \"café résumé\"\n";
        let selects = vec![
            Select::for_test("a", "prose", false, false),
            Select::for_test("b", "prose", false, false),
        ];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_block_scalar_with_multibyte() {
        let source = "doc: |\n  café résumé\n  naïve über\n";
        let selects = vec![Select::for_test("doc", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_folded_scalar_with_multibyte() {
        let source = "doc: >\n  café résumé\n  naïve über\n";
        let selects = vec![Select::for_test("doc", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_sequence_with_multibyte() {
        let source = "items:\n  - café\n  - über\n  - naïve\n";
        let selects = vec![Select::for_test("items[]", "string", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_emoji_content() {
        let source = "msg: hello 🌍 world 🎉\n";
        let selects = vec![Select::for_test("msg", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }
}
