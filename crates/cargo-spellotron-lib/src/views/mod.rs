// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! View-driven extraction: selecting typed, checkable text out of structured data files.
//!
//! The lexical scanner in `cargo-spellotron-extract` answers "where is the prose in this source
//! file?" for two dozen programming languages by knowing where their comments and string literals
//! sit. It has no idea that a JSON document's `description` is prose while its `operationId` is an
//! identifier, or that a `.resx` file's `<value>` is a user-facing string. A *view* supplies that
//! knowledge declaratively: a glob picks the files, a small [selector](selector) picks the values,
//! and each selected value is assigned one of the checkable [`SegmentKind`]s.
//!
//! Everything downstream — tokenizing, policy, dictionaries, corrections, `[sic]`, suppressions,
//! and `spellotron fix` — is the ordinary pipeline, reached through
//! [`WordChecker::check_document_segments_into`](cargo_spellotron_engine::WordChecker::check_document_segments_into).
//! The one invariant this module must never break is that every emitted [`Segment`] span is a
//! verbatim byte range into the original source, never an offset into a decoded copy. That is what
//! lets a fix splice a correction into the file without corrupting the structure around it, and it
//! is enforced per format below.

mod json;
mod selector;
mod toml;
mod xml;
mod yaml;

use std::borrow::Cow;

use camino::Utf8Path;
use cargo_spellotron_engine::{Language, Segment, SegmentKind, Span};
use cargo_spellotron_extract::extract as scan_markdown;
use globset::{Glob, GlobSet, GlobSetBuilder};
pub(crate) use selector::PathStep;
use selector::Selector;

use crate::Error;
use crate::config::raw::{RawSelect, RawView};

/// An owned path crumb, for a walker that cannot borrow its keys from the document it consumes.
///
/// The JSON and TOML walkers borrow keys straight out of their source or parsed tree, but the YAML
/// event stream hands a key over as an owned value that outlives no borrow, so its path is built
/// from these and borrowed for matching only at the moment a value is emitted.
#[derive(Debug, Clone)]
pub(crate) enum Crumb {
    /// A map member reached by this key.
    Key(Box<str>),

    /// An array element reached by this index.
    Index(usize),
}

/// Borrows an owned path so it can be matched against a selector's `PathStep` slice.
fn borrow_path(path: &[Crumb]) -> Vec<PathStep<'_>> {
    path.iter()
        .map(|crumb| match crumb {
            Crumb::Key(key) => PathStep::Key(Cow::Borrowed(key)),
            Crumb::Index(index) => PathStep::Index(*index),
        })
        .collect()
}

/// The structured format a view reads a file as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewFormat {
    /// JSON, including JSON with comments.
    Json,

    /// YAML 1.2.
    Yaml,

    /// TOML.
    Toml,

    /// XML.
    Xml,
}

impl ViewFormat {
    /// The format named by a configuration string, if any.
    fn parse(name: &str) -> Option<Self> {
        match name {
            "json" => Some(Self::Json),
            "yaml" => Some(Self::Yaml),
            "toml" => Some(Self::Toml),
            "xml" => Some(Self::Xml),
            _ => None,
        }
    }

    /// The stable configuration name of this format.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Yaml => "yaml",
            Self::Toml => "toml",
            Self::Xml => "xml",
        }
    }

    /// The tree format a file's language implies, if it is one of the three tree formats.
    ///
    /// XML is deliberately excluded: an XML view uses the other selector grammar, so it must be
    /// requested with an explicit `format = "xml"` rather than inferred, which keeps the selectors
    /// a view was compiled with always matching the format it is read as.
    const fn tree_from_language(language: Language) -> Option<Self> {
        match language {
            Language::Json => Some(Self::Json),
            Language::Yaml => Some(Self::Yaml),
            Language::Toml => Some(Self::Toml),
            _ => None,
        }
    }
}

/// One assignment of a selector to a kind, optionally read as Markdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Select {
    selector: Selector,
    kind: SegmentKind,
    markdown: bool,
    path: String,
}

impl Select {
    /// Compiles a raw select, choosing the XML selector grammar when `xml` is set.
    fn compile(raw: &RawSelect, xml: bool) -> Result<Self, Error> {
        let kind = view_kind(&raw.kind)?;
        let selector =
            Selector::compile(&raw.path, xml).map_err(|detail| setting("views.select.path", format!("`{}`: {detail}", raw.path)))?;

        Ok(Self {
            selector,
            kind,
            markdown: raw.markdown,
            path: raw.path.clone(),
        })
    }

    /// Builds a select directly, for the per-format extractor tests.
    #[cfg(test)]
    pub(crate) fn for_test(path: &str, kind: &str, xml: bool, markdown: bool) -> Self {
        Self::compile(
            &RawSelect {
                path: path.to_owned(),
                kind: kind.to_owned(),
                markdown,
            },
            xml,
        )
        .expect("a valid test select")
    }

    /// The selector text as it was written, for fingerprinting and explanation.
    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    /// The stable name of the kind this select assigns.
    pub(crate) const fn kind_name(&self) -> &'static str {
        self.kind.name()
    }

    /// Whether this select interprets its value as Markdown.
    pub(crate) const fn markdown(&self) -> bool {
        self.markdown
    }
}

/// A resolved view: the files it applies to, the format to read them as, and the selects.
#[derive(Debug, Clone)]
pub struct ViewRule {
    patterns: Vec<String>,
    matcher: GlobSet,
    format: Option<ViewFormat>,
    selects: Vec<Select>,
}

// A compiled `GlobSet` has no equality, but it is a pure function of `patterns`, which does; two
// rules built from the same configuration are the same rule. Comparing the source of the matcher
// rather than the matcher keeps `Config` comparable without teaching `globset` to be.
impl PartialEq for ViewRule {
    fn eq(&self, other: &Self) -> bool {
        self.patterns == other.patterns && self.format == other.format && self.selects == other.selects
    }
}

impl Eq for ViewRule {}

impl ViewRule {
    /// Compiles a raw view block, reporting the first configuration error it finds.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Setting`] for an unknown format or kind, an invalid glob, or a selector
    /// that does not compile, so a mistake in a view is reported before any file is checked.
    pub(crate) fn compile(raw: &RawView) -> Result<Self, Error> {
        let format = raw
            .format
            .as_deref()
            .map(|name| {
                ViewFormat::parse(name).ok_or_else(|| {
                    setting(
                        "views.format",
                        format!("`{name}` is not a view format; expected one of json, yaml, toml, xml"),
                    )
                })
            })
            .transpose()?;

        if raw.paths.is_empty() {
            return Err(setting(
                "views.paths",
                String::from("a view selects no files; `paths` must list at least one glob"),
            ));
        }

        let mut builder = GlobSetBuilder::new();
        for pattern in &raw.paths {
            let glob = Glob::new(pattern).map_err(|error| setting("views.paths", format!("`{pattern}` is not a valid glob: {error}")))?;
            let _ = builder.add(glob);
        }
        let matcher = builder.build().map_err(|error| setting("views.paths", error.to_string()))?;

        let xml = format == Some(ViewFormat::Xml);
        let selects = raw
            .select
            .iter()
            .map(|raw_select| Select::compile(raw_select, xml))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            patterns: raw.paths.clone(),
            matcher,
            format,
            selects,
        })
    }

    /// The globs this view matches files with, as written.
    pub(crate) fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// The explicit format of this view, if one was given.
    pub(crate) const fn format(&self) -> Option<ViewFormat> {
        self.format
    }

    /// The selects this view applies, in order.
    pub(crate) fn selects(&self) -> &[Select] {
        &self.selects
    }

    /// The format to read `language` as under this view, or `None` when the view does not apply.
    fn effective_format(&self, language: Language) -> Option<ViewFormat> {
        self.format.or_else(|| ViewFormat::tree_from_language(language))
    }
}

/// The first view that applies to `path` at `language`, with the format to read it as.
///
/// First match wins, deterministically, so a project can order broad and narrow views and know
/// which takes effect. A view whose format cannot be settled — an omitted format on a file whose
/// language is not a tree format — does not apply, and the file falls back to the lexical scanner.
pub(crate) fn view_for<'a>(views: &'a [ViewRule], path: &Utf8Path, language: Language) -> Option<(&'a ViewRule, ViewFormat)> {
    views.iter().find_map(|rule| {
        if !rule.matcher.is_match(path.as_std_path()) {
            return None;
        }
        rule.effective_format(language).map(|format| (rule, format))
    })
}

/// A document a view could not read, carried so the run can report it and move on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewError {
    message: String,
}

impl ViewError {
    /// Builds a parse failure message that names the format and, where known, the position.
    fn new(format: ViewFormat, detail: impl Into<String>) -> Self {
        Self {
            message: format!("could not read it as {}: {}", format.name(), detail.into()),
        }
    }

    /// The human-readable reason, suitable for a run failure.
    pub(crate) fn into_message(self) -> String {
        self.message
    }
}

/// Extracts the segments a view selects from `source`, appending them to `out`.
///
/// On a parse failure nothing is appended — the caller turns the error into a visible run failure,
/// so a malformed selected file is never mistaken for a clean one — and any segments produced
/// before the failure was reached are discarded.
///
/// # Errors
///
/// Returns a [`ViewError`] when the document is not valid in its format.
pub(crate) fn extract_view(rule: &ViewRule, format: ViewFormat, source: &str, out: &mut Vec<Segment>) -> Result<(), ViewError> {
    let start = out.len();

    let result = match format {
        ViewFormat::Json => json::extract(&rule.selects, source, out),
        ViewFormat::Toml => toml::extract(&rule.selects, source, out),
        ViewFormat::Yaml => yaml::extract(&rule.selects, source, out),
        ViewFormat::Xml => xml::extract(&rule.selects, source, out),
    };

    if result.is_err() {
        out.truncate(start);
    }

    result
}

/// Renders the resolved views as a compact TOML array, for `config explain`.
pub(crate) fn render(views: &[ViewRule]) -> String {
    use toml_edit::{Array, InlineTable, Value};

    let mut array = Array::new();
    for view in views {
        let mut table = InlineTable::new();

        let mut paths = Array::new();
        for pattern in &view.patterns {
            paths.push(pattern.as_str());
        }
        let _previous = table.insert("paths", Value::Array(paths));

        if let Some(format) = view.format {
            let _previous = table.insert("format", format.name().into());
        }

        let mut selects = Array::new();
        for select in &view.selects {
            let mut entry = InlineTable::new();
            let _previous = entry.insert("path", select.path.as_str().into());
            let _previous = entry.insert("kind", select.kind.name().into());
            if select.markdown {
                let _previous = entry.insert("markdown", true.into());
            }
            selects.push(Value::InlineTable(entry));
        }
        let _previous = table.insert("select", Value::Array(selects));

        array.push(Value::InlineTable(table));
    }

    Value::Array(array).to_string()
}

/// The segment kind a view select names, restricted to the four kinds a view may assign.
///
/// `comment` is left out because comments stay each format's own business, and `filename` because a
/// file's name never describes its contents. Rejecting them here, at configuration load, is the
/// same courtesy [`segment_kind`](crate::config::config::segment_kind) pays for the check scope.
fn view_kind(name: &str) -> Result<SegmentKind, Error> {
    const KINDS: [SegmentKind; 4] = [
        SegmentKind::Prose,
        SegmentKind::StringLiteral,
        SegmentKind::Identifier,
        SegmentKind::DocComment,
    ];

    KINDS.into_iter().find(|kind| kind.name() == name).ok_or_else(|| {
        let known = KINDS.map(SegmentKind::name).join(", ");
        setting("views.select.kind", format!("`{name}` is not a view kind; expected one of {known}"))
    })
}

/// Emits the segments for a tree scalar reached by `path`, for every select that names it.
///
/// `verbatim` says whether the raw span equals the value's logical text; it gates Markdown
/// interpretation, which can only map its structure back to the source when the two are the same.
fn emit_tree(selects: &[Select], path: &[PathStep<'_>], span: Span, verbatim: bool, source: &str, out: &mut Vec<Segment>) {
    for select in selects.iter().filter(|select| select.selector.matches_tree(path)) {
        emit_value(select, span, verbatim, source, out);
    }
}

/// Emits the segments for an XML element's direct text, for every select that names it.
fn emit_xml_text(selects: &[Select], elements: &[&str], span: Span, verbatim: bool, source: &str, out: &mut Vec<Segment>) {
    for select in selects.iter().filter(|select| select.selector.matches_xml_text(elements)) {
        emit_value(select, span, verbatim, source, out);
    }
}

/// Emits the segments for an XML attribute value, for every select that names it.
fn emit_xml_attribute(
    selects: &[Select],
    elements: &[&str],
    attribute: &str,
    span: Span,
    verbatim: bool,
    source: &str,
    out: &mut Vec<Segment>,
) {
    for select in selects
        .iter()
        .filter(|select| select.selector.matches_xml_attribute(elements, attribute))
    {
        emit_value(select, span, verbatim, source, out);
    }
}

/// Records one selected value: as Markdown prose when asked and possible, else as one raw segment.
fn emit_value(select: &Select, span: Span, verbatim: bool, source: &str, out: &mut Vec<Segment>) {
    if span.is_empty() {
        return;
    }

    if select.markdown && verbatim {
        emit_markdown(span, select.kind, source, out);
    } else {
        out.push(Segment::new(select.kind, span));
    }
}

/// Runs the Markdown scanner over one value's source slice, re-tagging its prose with `kind`.
///
/// The scanner already skips code spans, fenced blocks, and link destinations, and it reports
/// spans relative to the slice, which shift back to absolute file offsets by the value's start.
/// Only a verbatim value reaches here, so those offsets land on real source bytes.
fn emit_markdown(span: Span, kind: SegmentKind, source: &str, out: &mut Vec<Segment>) {
    let Some(slice) = span.slice(source) else {
        return;
    };

    for segment in scan_markdown(Language::Markdown, slice) {
        out.push(Segment::new(kind, segment.span().shifted(span.start)));
    }
}

/// Whether the raw source of a value equals its decoded text, so it carries no escaping.
fn is_verbatim(decoded: &str, span: Span, source: &str) -> bool {
    span.slice(source) == Some(decoded)
}

/// The 1-based line and column of a byte offset, for a parse-failure message.
fn line_col(source: &str, byte: usize) -> (usize, usize) {
    let before = source.get(..byte).unwrap_or(source);
    let line = before.bytes().filter(|&character| character == b'\n').count() + 1;
    let column = before.len() - before.rfind('\n').map_or(0, |at| at + 1) + 1;
    (line, column)
}

/// Builds an [`Error::Setting`] naming `key` and describing `detail`.
fn setting(key: &str, detail: String) -> Error {
    Error::Setting {
        key: String::from(key),
        detail,
    }
}

#[cfg(test)]
mod tests {
    use core::fmt::Write as _;
    use std::collections::BTreeMap;

    use camino::Utf8Path;
    use cargo_spellotron_engine::{Language, Segment, SegmentKind};
    use proptest::collection;
    use proptest::prelude::{Strategy, any, prop_assert, prop_assert_eq, prop_assume, prop_oneof, proptest};
    use proptest::sample::select as pick;

    use super::{ViewFormat, ViewRule, extract_view, view_for, view_kind};
    use crate::config::raw::{RawSelect, RawView};

    /// A document tree whose leaves are strings that need no escaping in any of the formats.
    #[derive(Debug, Clone)]
    enum Tree {
        Leaf(String),
        Map(BTreeMap<String, Self>),
        List(Vec<Self>),
    }

    /// An XML element: optional attribute `a`, then children, each optionally followed by text.
    #[derive(Debug, Clone)]
    struct Element {
        name: String,
        attribute: Option<String>,
        text: Option<String>,
        children: Vec<(Self, Option<String>)>,
    }

    const VALUE: &str = "[a-zé日][a-zé日 ]{0,6}";
    const NAME: &str = "[a-z]{1,4}";

    fn tree() -> impl Strategy<Value = Tree> {
        VALUE.prop_map(Tree::Leaf).prop_recursive(4, 24, 4, |inner| {
            prop_oneof![
                collection::btree_map(NAME, inner.clone(), 0..4).prop_map(Tree::Map),
                collection::vec(inner, 0..4).prop_map(Tree::List),
            ]
        })
    }

    fn element() -> impl Strategy<Value = Element> {
        let leaf = (NAME, proptest::option::of(VALUE), proptest::option::of(VALUE)).prop_map(|(name, attribute, text)| Element {
            name,
            attribute,
            text,
            children: Vec::new(),
        });
        leaf.prop_recursive(4, 24, 4, |inner| {
            (
                NAME,
                proptest::option::of(VALUE),
                proptest::option::of(VALUE),
                collection::vec((inner, proptest::option::of(VALUE)), 0..4),
            )
                .prop_map(|(name, attribute, text, children)| Element {
                    name,
                    attribute,
                    text,
                    children,
                })
        })
    }

    fn json(tree: &Tree) -> String {
        match tree {
            Tree::Leaf(value) => format!("\"{value}\""),
            Tree::Map(members) => {
                let members: Vec<String> = members.iter().map(|(key, value)| format!("\"{key}\": {}", json(value))).collect();
                format!("{{{}}}", members.join(", "))
            }
            Tree::List(items) => format!("[{}]", items.iter().map(json).collect::<Vec<_>>().join(", ")),
        }
    }

    fn toml_value(tree: &Tree) -> toml::Value {
        match tree {
            Tree::Leaf(value) => toml::Value::String(value.clone()),
            Tree::Map(members) => toml::Value::Table(members.iter().map(|(key, value)| (key.clone(), toml_value(value))).collect()),
            Tree::List(items) => toml::Value::Array(items.iter().map(toml_value).collect()),
        }
    }

    fn leaves<'a>(tree: &'a Tree, out: &mut Vec<&'a str>) {
        match tree {
            Tree::Leaf(value) => out.push(value),
            Tree::Map(members) => members.values().for_each(|value| leaves(value, out)),
            Tree::List(items) => items.iter().for_each(|item| leaves(item, out)),
        }
    }

    /// Writes `element` as XML, collecting its direct text runs and its attribute values.
    fn xml(element: &Element, out: &mut String, texts: &mut Vec<String>, attributes: &mut Vec<String>) {
        write!(out, "<{}", element.name).expect("writing to a String cannot fail");
        if let Some(value) = &element.attribute {
            write!(out, " a=\"{value}\"").expect("writing to a String cannot fail");
            attributes.push(value.clone());
        }
        out.push('>');
        for text in element
            .text
            .iter()
            .chain(element.children.iter().filter_map(|(_child, text)| text.as_ref()))
        {
            texts.push(text.clone());
        }
        if let Some(text) = &element.text {
            out.push_str(text);
        }
        for (child, text) in &element.children {
            xml(child, out, texts, attributes);
            if let Some(text) = text {
                out.push_str(text);
            }
        }
        write!(out, "</{}>", element.name).expect("writing to a String cannot fail");
    }

    fn every_value(format: &str) -> ViewRule {
        let selects = if format == "xml" {
            vec![select("**", "prose", false), select("//@a", "string", false)]
        } else {
            vec![select("**", "prose", false)]
        };
        ViewRule::compile(&view(&["**/*"], Some(format), selects)).expect("the selectors are valid")
    }

    /// The sorted texts of the segments of `kind`, after checking every span lies on `source`.
    fn texts(source: &str, segments: &[Segment], kind: SegmentKind) -> Vec<String> {
        let mut texts: Vec<String> = segments
            .iter()
            .filter(|segment| segment.kind() == kind)
            .map(|segment| {
                segment
                    .text(source)
                    .expect("a segment lies on character boundaries in the source")
                    .to_owned()
            })
            .collect();
        texts.sort();
        texts
    }

    fn sorted(mut values: Vec<String>) -> Vec<String> {
        values.sort();
        values
    }

    proptest! {
        #[test]
        fn a_tree_view_selects_exactly_the_documents_values(tree in tree()) {
            let mut expected = Vec::new();
            leaves(&tree, &mut expected);
            let expected = sorted(expected.into_iter().map(str::to_owned).collect());

            let source = json(&tree);
            for format in [ViewFormat::Json, ViewFormat::Yaml] {
                let mut out = Vec::new();
                let result = extract_view(&every_value(format.name()), format, &source, &mut out);
                prop_assert!(result.is_ok(), "{} refused {:?}", format.name(), source);
                prop_assert_eq!(texts(&source, &out, SegmentKind::Prose), expected.clone(), "{} of {:?}", format.name(), source);
            }
        }

        #[test]
        fn a_toml_view_selects_exactly_the_documents_values(members in collection::btree_map(NAME, tree(), 0..4)) {
            let tree = Tree::Map(members);
            let mut expected = Vec::new();
            leaves(&tree, &mut expected);
            let expected = sorted(expected.into_iter().map(str::to_owned).collect());
            let source = toml::to_string(&toml_value(&tree));
            prop_assume!(source.is_ok(), "the serializer cannot write every tree");
            let source = source.expect("assumed above");

            let mut out = Vec::new();
            let result = extract_view(&every_value("toml"), ViewFormat::Toml, &source, &mut out);
            prop_assert!(result.is_ok(), "refused {:?}", source);
            prop_assert_eq!(texts(&source, &out, SegmentKind::Prose), expected, "{:?}", source);
        }

        #[test]
        fn an_xml_view_selects_exactly_the_documents_text_and_attributes(root in element()) {
            let (mut source, mut text, mut attributes) = (String::new(), Vec::new(), Vec::new());
            xml(&root, &mut source, &mut text, &mut attributes);

            let mut out = Vec::new();
            let result = extract_view(&every_value("xml"), ViewFormat::Xml, &source, &mut out);
            prop_assert!(result.is_ok(), "refused {:?}", source);
            prop_assert_eq!(texts(&source, &out, SegmentKind::Prose), sorted(text), "{:?}", source);
            prop_assert_eq!(texts(&source, &out, SegmentKind::StringLiteral), sorted(attributes), "{:?}", source);
        }

        #[test]
        fn any_text_either_fails_cleanly_or_yields_spans_on_the_source(
            pieces in collection::vec(prop_oneof![
                pick(&["{", "}", "[", "]", "\"", "'", ":", ",", "=", "\n", " ", "- ", "#", "<a>", "</a>", "<", "/>", "a=\"x\"", "\\u00e9", "é", "日", "&amp;", "<![CDATA[", "]]>", "\"\"\""][..]).prop_map(str::to_owned),
                any::<String>(),
            ], 0..24),
        ) {
            let source = pieces.concat();
            for format in [ViewFormat::Json, ViewFormat::Yaml, ViewFormat::Toml, ViewFormat::Xml] {
                let mut out = Vec::new();
                if extract_view(&every_value(format.name()), format, &source, &mut out).is_ok() {
                    for segment in &out {
                        prop_assert!(segment.text(&source).is_some(), "{} segment {:?} off {:?}", format.name(), segment.span(), source);
                    }
                } else {
                    prop_assert!(out.is_empty(), "{} kept segments of a refused {:?}", format.name(), source);
                }
            }
        }
    }

    fn view(paths: &[&str], format: Option<&str>, selects: Vec<RawSelect>) -> RawView {
        RawView {
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            format: format.map(str::to_owned),
            select: selects,
        }
    }

    fn select(path: &str, kind: &str, markdown: bool) -> RawSelect {
        RawSelect {
            path: path.to_owned(),
            kind: kind.to_owned(),
            markdown,
        }
    }

    #[test]
    fn regression_rendered_views_round_trip_through_an_independent_toml_parser() {
        let patterns = ["**/*.json", "quoted\"name.json"];
        let rule = ViewRule::compile(&view(&patterns, Some("json"), vec![select("items[].text", "prose", true)])).expect("valid view");
        assert_eq!(rule.patterns(), patterns);
        let source = format!("views = {}", super::render(&[rule]));
        let parsed: toml::Value = toml::from_str(&source).expect("rendered view is TOML");
        assert_eq!(parsed["views"][0]["paths"].as_array().expect("paths").len(), 2);
        assert_eq!(parsed["views"][0]["paths"][0].as_str(), Some(patterns[0]));
        assert_eq!(parsed["views"][0]["paths"][1].as_str(), Some(patterns[1]));
        assert_eq!(parsed["views"][0]["format"].as_str(), Some("json"));
        assert_eq!(parsed["views"][0]["select"][0]["markdown"].as_bool(), Some(true));
        assert_eq!(parsed["views"][0]["select"][0]["path"].as_str(), Some("items[].text"));
    }

    #[test]
    fn regression_view_positions_are_one_based_byte_columns_with_lf_boundaries() {
        let source = "café\r\n界x";
        for (offset, expected) in [(0, (1, 1)), (3, (1, 4)), (7, (2, 1)), (10, (2, 4)), (11, (2, 5))] {
            assert_eq!(super::line_col(source, offset), expected, "offset {offset}");
        }
    }

    #[test]
    fn view_kinds_are_the_four_content_kinds() {
        assert_eq!(view_kind("prose").expect("known"), SegmentKind::Prose);
        assert_eq!(view_kind("string").expect("known"), SegmentKind::StringLiteral);
        assert_eq!(view_kind("identifier").expect("known"), SegmentKind::Identifier);
        assert_eq!(view_kind("doc-comment").expect("known"), SegmentKind::DocComment);
    }

    #[test]
    fn comment_and_filename_are_not_view_kinds() {
        for rejected in ["comment", "filename", "nonsense"] {
            let error = view_kind(rejected).expect_err("rejected kind");
            assert!(error.to_string().contains(rejected), "{error}");
        }
    }

    #[test]
    fn an_unknown_format_is_refused_at_compile() {
        let error = ViewRule::compile(&view(&["*.data"], Some("ini"), Vec::new())).expect_err("unknown format");
        assert!(error.to_string().contains("ini"), "{error}");
    }

    #[test]
    fn a_bad_selector_is_refused_at_compile() {
        let error = ViewRule::compile(&view(&["*.json"], Some("json"), vec![select("a..b", "prose", false)])).expect_err("bad selector");
        assert!(error.to_string().contains("a..b"), "{error}");
    }

    #[test]
    fn an_omitted_format_infers_a_tree_format_but_never_xml() {
        let rule = ViewRule::compile(&view(&["**/*"], None, vec![select("a.b", "prose", false)])).expect("valid");

        let (_rule, format) = view_for(core::slice::from_ref(&rule), Utf8Path::new("data.yaml"), Language::Yaml).expect("a yaml view");
        assert_eq!(format, ViewFormat::Yaml);

        assert!(
            view_for(core::slice::from_ref(&rule), Utf8Path::new("data.xml"), Language::Xml).is_none(),
            "an omitted format must not turn an XML file into a tree view"
        );
    }

    #[test]
    fn an_explicit_format_applies_regardless_of_language() {
        let rule = ViewRule::compile(&view(&["**/*.resx"], Some("xml"), vec![select("root/data/value", "string", false)])).expect("valid");

        let (_rule, format) =
            view_for(core::slice::from_ref(&rule), Utf8Path::new("strings.resx"), Language::PlainText).expect("an xml view");
        assert_eq!(format, ViewFormat::Xml);
    }

    #[test]
    fn the_first_matching_view_wins() {
        let first = ViewRule::compile(&view(&["**/*.yaml"], Some("yaml"), vec![select("a", "prose", false)])).expect("valid");
        let second = ViewRule::compile(&view(&["**/*.yaml"], Some("yaml"), vec![select("b", "string", false)])).expect("valid");
        let views = vec![first, second];

        let (rule, _format) = view_for(&views, Utf8Path::new("x.yaml"), Language::Yaml).expect("a view");
        assert_eq!(rule.selects()[0].path(), "a");
    }

    #[test]
    fn extract_view_discards_partial_output_on_a_malformed_document() {
        // XML tokenizes incrementally and emits the leading text node before it reaches the
        // malformed close tag; the public entry must still surface zero segments and a failure.
        let rule = ViewRule::compile(&view(&["**/*.xml"], Some("xml"), vec![select("v", "prose", false)])).expect("valid");
        let mut out = Vec::new();
        let error = super::extract_view(&rule, ViewFormat::Xml, "<v>text wrold</v", &mut out).expect_err("malformed xml fails");

        assert!(out.is_empty(), "no segments survive a failed document");
        assert!(error.into_message().contains("xml"));
    }

    #[test]
    fn a_markdown_value_strips_code_and_reports_prose_at_source_offsets() {
        // A verbatim value read as Markdown drops the code span and keeps the prose, with spans
        // that index straight back into the original source.
        let rule = ViewRule::compile(&view(&["**/*.toml"], Some("toml"), vec![markdown_select("doc", "prose")])).expect("valid");
        let source = "doc = 'see `wibble` for the wrold'\n";
        let mut out = Vec::new();
        super::extract_view(&rule, ViewFormat::Toml, source, &mut out).expect("valid toml");

        let words: Vec<&str> = out.iter().filter_map(|segment| segment.text(source)).collect();
        assert!(words.iter().any(|text| text.contains("wrold")), "prose is kept: {words:?}");
        assert!(
            words.iter().all(|text| !text.contains("wibble")),
            "the code span is stripped: {words:?}"
        );
    }

    fn markdown_select(path: &str, kind: &str) -> RawSelect {
        RawSelect {
            path: path.to_owned(),
            kind: kind.to_owned(),
            markdown: true,
        }
    }

    fn setting_parts(error: crate::Error) -> (String, String) {
        match error {
            crate::Error::Setting { key, detail } => (key, detail),
            other => panic!("expected a setting error, got {other}"),
        }
    }

    #[test]
    fn view_configuration_errors_name_the_setting_and_the_problem() {
        let bad_glob = "a[";
        let glob_error = globset::Glob::new(bad_glob).expect_err("an unclosed class is not a glob");
        let nested = format!("{}b{}", "{a,".repeat(300), "}".repeat(300));
        let mut builder = globset::GlobSetBuilder::new();
        let _ = builder.add(globset::Glob::new(&nested).expect("nested alternates parse as a glob"));
        let build_error = builder.build().expect_err("the alternates nest beyond the regex nesting limit");

        for (raw, key, detail) in [
            (
                view(&["*.data"], Some("ini"), Vec::new()),
                "views.format",
                String::from("`ini` is not a view format; expected one of json, yaml, toml, xml"),
            ),
            (
                view(&[], Some("json"), Vec::new()),
                "views.paths",
                String::from("a view selects no files; `paths` must list at least one glob"),
            ),
            (
                view(&[bad_glob], Some("json"), Vec::new()),
                "views.paths",
                format!("`{bad_glob}` is not a valid glob: {glob_error}"),
            ),
            (
                view(&[nested.as_str()], Some("json"), Vec::new()),
                "views.paths",
                build_error.to_string(),
            ),
            (
                view(&["*.json"], Some("json"), vec![select("a..b", "prose", false)]),
                "views.select.path",
                String::from("`a..b`: the selector has an empty step"),
            ),
        ] {
            let error = ViewRule::compile(&raw).expect_err("invalid view");
            assert_eq!(setting_parts(error), (String::from(key), detail));
        }

        assert_eq!(
            setting_parts(view_kind("comment").expect_err("comment is not a view kind")),
            (
                String::from("views.select.kind"),
                String::from("`comment` is not a view kind; expected one of prose, string, identifier, doc-comment")
            )
        );
    }

    #[test]
    fn view_rules_are_equal_exactly_when_patterns_format_and_selects_agree() {
        let rule = |paths: &[&str], format: &str, path: &str| {
            ViewRule::compile(&view(paths, Some(format), vec![select(path, "prose", false)])).expect("valid view")
        };
        let base = rule(&["*.json"], "json", "a");

        assert_eq!(base, rule(&["*.json"], "json", "a"));
        assert_ne!(base, rule(&["*.yaml"], "json", "a"));
        assert_ne!(base, rule(&["*.json"], "yaml", "a"));
        assert_ne!(base, rule(&["*.json"], "json", "b"));
    }

    #[test]
    fn a_view_never_applies_to_a_path_its_globs_do_not_match() {
        let rule = ViewRule::compile(&view(&["**/*.json"], Some("json"), vec![select("a", "prose", false)])).expect("valid");
        assert!(view_for(core::slice::from_ref(&rule), Utf8Path::new("data.yaml"), Language::Yaml).is_none());
    }

    #[test]
    fn rendered_selects_carry_their_kind_and_omit_a_false_markdown_flag() {
        let rule = ViewRule::compile(&view(&["*.json"], None, vec![select("a", "string", false)])).expect("valid view");
        let rendered: toml::Value = toml::from_str(&format!("views = {}", super::render(&[rule]))).expect("rendered view is TOML");
        let expected: toml::Value =
            toml::from_str("views = [{ paths = [\"*.json\"], select = [{ path = \"a\", kind = \"string\" }] }]").expect("expected TOML");
        assert_eq!(rendered, expected);
    }
}
