// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! A view extractor for XML, driven by `xmlparser`'s pull tokenizer.
//!
//! `xmlparser` reports every token as a `StrSpan` that already carries its byte offsets into the
//! source, so text and attribute spans are used as-is — entities such as `&amp;` stay literal, which
//! is the raw-span rule the rest of the module keeps. The walk maintains the stack of enclosing
//! element **local** names (namespace prefixes are ignored, a documented simplification) so a
//! selector can address `root/data/value` or `//@alt`. Mixed content yields one segment per direct
//! text node: `<p>hi <b>x</b> bye</p>` checks `hi ` and ` bye`, never the `<b>` subtree as if it
//! were this element's own text.

use cargo_spellotron_engine::{Segment, Span};
use xmlparser::{ElementEnd, Token, Tokenizer};

use super::{Select, ViewError, ViewFormat, emit_xml_attribute, emit_xml_text};

/// Selects text and attribute values out of an XML document into `out`.
///
/// # Errors
///
/// Returns a [`ViewError`] naming the position when `source` is not well-formed enough to tokenize.
pub(super) fn extract(selects: &[Select], source: &str, out: &mut Vec<Segment>) -> Result<(), ViewError> {
    let mut elements: Vec<&str> = Vec::new();

    for token in Tokenizer::from(source) {
        let token = token.map_err(|error| ViewError::new(ViewFormat::Xml, error.to_string()))?;

        match token {
            Token::ElementStart { local, .. } => elements.push(local.as_str()),
            Token::Attribute { local, value, .. } => {
                emit_xml_attribute(
                    selects,
                    &elements,
                    local.as_str(),
                    value_span(&value),
                    true_when_free_of_entities(&value),
                    source,
                    out,
                );
            }
            Token::ElementEnd { end, .. } => {
                if matches!(end, ElementEnd::Empty | ElementEnd::Close(_, _)) {
                    let _popped = elements.pop();
                }
            }
            Token::Text { text } => {
                emit_xml_text(selects, &elements, text_span(&text), !text.as_str().contains('&'), source, out);
            }
            Token::Cdata { text, .. } => {
                emit_xml_text(selects, &elements, text_span(&text), true, source, out);
            }
            _ => {}
        }
    }

    Ok(())
}

/// The byte span of an attribute or text `StrSpan`, which `xmlparser` reports directly.
fn value_span(value: &xmlparser::StrSpan<'_>) -> Span {
    Span::new(value.start(), value.end())
}

/// The byte span of a text `StrSpan`.
fn text_span(text: &xmlparser::StrSpan<'_>) -> Span {
    Span::new(text.start(), text.end())
}

/// Whether an attribute value carries no entity references, so its raw span is verbatim.
fn true_when_free_of_entities(value: &xmlparser::StrSpan<'_>) -> bool {
    !value.as_str().contains('&')
}

#[cfg(test)]
mod tests {
    use cargo_spellotron_engine::{Language, SegmentKind, Span};

    use super::extract;
    use crate::views::Select;

    fn texts(source: &str, selects: &[Select]) -> Vec<(SegmentKind, String)> {
        let mut out = Vec::new();
        extract(selects, source, &mut out).expect("valid xml");
        out.iter()
            .map(|segment| (segment.kind(), segment.text(source).expect("in bounds").to_owned()))
            .collect()
    }

    #[test]
    fn element_text_is_selected_by_its_path() {
        let source = "<root><data><value>hello wrold</value></data></root>";
        let selects = vec![Select::for_test("root/data/value", "string", true, false)];
        assert_eq!(
            texts(source, &selects),
            vec![(SegmentKind::StringLiteral, String::from("hello wrold"))]
        );
    }

    #[test]
    fn mixed_content_yields_one_segment_per_direct_text_node() {
        let source = "<p>hi wrold <b>x</b> bye teh</p>";
        let selects = vec![Select::for_test("p", "prose", true, false)];
        assert_eq!(
            texts(source, &selects),
            vec![
                (SegmentKind::Prose, String::from("hi wrold ")),
                (SegmentKind::Prose, String::from(" bye teh")),
            ]
        );
    }

    #[test]
    fn an_attribute_value_is_selected_by_an_at_target() {
        let source = "<img alt=\"a wrold\" src=\"x.png\"/>";
        let selects = vec![Select::for_test("//@alt", "prose", true, false)];
        assert_eq!(texts(source, &selects), vec![(SegmentKind::Prose, String::from("a wrold"))]);
    }

    #[test]
    fn a_recursive_selector_reaches_any_depth() {
        let source = "<a><b><value>deep wrold</value></b></a>";
        let selects = vec![Select::for_test("//value", "string", true, false)];
        assert_eq!(
            texts(source, &selects),
            vec![(SegmentKind::StringLiteral, String::from("deep wrold"))]
        );
    }

    #[test]
    fn entities_stay_literal_in_the_raw_span() {
        let source = "<v>caf&#233; &amp; wrold</v>";
        let selects = vec![Select::for_test("v", "prose", true, false)];
        assert_eq!(
            texts(source, &selects),
            vec![(SegmentKind::Prose, String::from("caf&#233; &amp; wrold"))]
        );
    }

    #[test]
    fn cdata_text_is_selected_raw() {
        let source = "<v><![CDATA[hello wrold]]></v>";
        let selects = vec![Select::for_test("v", "string", true, false)];
        assert_eq!(
            texts(source, &selects),
            vec![(SegmentKind::StringLiteral, String::from("hello wrold"))]
        );
    }

    #[test]
    fn an_element_is_matched_by_its_local_name_ignoring_namespaces() {
        let source = "<a:root xmlns:a=\"u\"><a:value>text wrold</a:value></a:root>";
        let selects = vec![Select::for_test("root/value", "string", true, false)];
        assert_eq!(
            texts(source, &selects),
            vec![(SegmentKind::StringLiteral, String::from("text wrold"))]
        );
    }

    #[test]
    fn a_malformed_document_is_a_visible_failure() {
        // The tokenizer streams, so a text node before the malformed tag is emitted before the
        // error; discarding those partial segments is `extract_view`'s job, tested there.
        let mut out = Vec::new();
        let error = extract(&[Select::for_test("v", "prose", true, false)], "<v>text</v", &mut out).expect_err("malformed xml fails");
        assert!(error.into_message().contains("xml"));
    }

    #[test]
    fn markdown_reads_only_verbatim_text_cdata_and_attributes() {
        let selects = [
            Select::for_test("v", "prose", true, true),
            Select::for_test("v/@alt", "prose", true, true),
        ];
        let spans = |source: &str| {
            let mut out = Vec::new();
            extract(&selects, source, &mut out).expect("valid xml");
            out.iter().map(|segment| (segment.kind(), segment.span())).collect::<Vec<_>>()
        };

        let prose = "see `code` here";
        for source in [
            format!("<v>{prose}</v>"),
            format!("<v><![CDATA[{prose}]]></v>"),
            format!("<v alt=\"{prose}\"/>"),
        ] {
            let base = source.find(prose).expect("the value is in the source");
            let expected: Vec<_> = cargo_spellotron_extract::extract(Language::Markdown, prose)
                .iter()
                .map(|segment| (SegmentKind::Prose, segment.span().shifted(base)))
                .collect();
            assert_eq!(spans(&source), expected, "{source}");
        }

        let escaped = "see `code` &amp; more";
        for source in [format!("<v>{escaped}</v>"), format!("<v alt=\"{escaped}\"/>")] {
            let base = source.find(escaped).expect("the value is in the source");
            assert_eq!(
                spans(&source),
                vec![(SegmentKind::Prose, Span::new(base, base + escaped.len()))],
                "{source}"
            );
        }
    }

    // --- T9: span invariants for XML ---

    fn assert_span_invariants(source: &str, selects: &[Select]) {
        let mut out = Vec::new();
        let _ = extract(selects, source, &mut out);

        let mut previous_end = 0usize;
        for segment in &out {
            let span = segment.span();
            assert!(span.start <= span.end, "XML: {span:?} runs backwards in: {source:?}");
            assert!(
                span.end <= source.len(),
                "XML: {span:?} exceeds input length {} in: {source:?}",
                source.len()
            );
            assert!(
                source.is_char_boundary(span.start) && source.is_char_boundary(span.end),
                "XML: {span:?} splits a character boundary in: {source:?}"
            );
            assert!(
                span.start >= previous_end,
                "XML: {span:?} overlaps previous end {previous_end} in: {source:?}"
            );
            previous_end = span.end;
            assert!(
                segment.text(source).is_some(),
                "XML: {span:?} does not slice the source in: {source:?}"
            );
        }
    }

    #[test]
    fn span_invariants_hold_for_multibyte_text() {
        let source = "<root><v>café résumé</v></root>";
        let selects = vec![Select::for_test("root/v", "prose", true, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_multibyte_attributes() {
        let source = "<img alt=\"naïve über\" src=\"x.png\"/>";
        let selects = vec![Select::for_test("//@alt", "prose", true, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_mixed_content_with_multibyte() {
        let source = "<p>café <b>x</b> résumé</p>";
        let selects = vec![Select::for_test("p", "prose", true, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_cdata_with_multibyte() {
        let source = "<v><![CDATA[über naïve café]]></v>";
        let selects = vec![Select::for_test("v", "string", true, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_emoji_content() {
        let source = "<msg>hello 🌍 world 🎉</msg>";
        let selects = vec![Select::for_test("msg", "prose", true, false)];
        assert_span_invariants(source, &selects);
    }
}
