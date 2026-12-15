// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Managed-region parser and writer.
//!
//! A managed region is a section of a user-composed file that
//! `cargo-anvil` owns the contents of. It is delimited by sentinel
//! comments:
//!
//! ```text
//! # >>> anvil-managed: <id>
//! …content owned by anvil…
//! # <<< anvil-managed: <id>
//! ```
//! XML hosts use complete XML comment lines instead:
//! `<!-- >>> anvil-managed: <id> -->`.
//!
//! The user's content outside the sentinels is preserved byte-for-byte, with
//! a single exception: introducing a region into a TOML host removes a
//! hand-written table whose configuration the region body already covers,
//! because TOML rejects a duplicate table header outright. See
//! [`adopt_unmanaged_toml_tables`].
//! The `id` is globally unique within the catalog (e.g. `anvil-imports`,
//! `anvil-workspace-rust-lints`).
//!
//! Empty bodies are regenerated; nonempty edits require reconciliation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::iter;

use ohno::{AppError, app_err, bail};
use toml_edit::{Item, Key, RawString, Table};
use xmlparser::{ElementEnd, Token, Tokenizer};

/// Comment syntax used by the host file.
///
/// Markers always occupy a complete comment line in the host syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentSyntax {
    /// `#`-prefixed line comments — Justfile, TOML, YAML.
    Hash,
    /// `//`-prefixed line comments — JSON5 and friends.
    SlashSlash,
    /// `<!-- ... -->` comments — XML and `MSBuild` project files.
    ///
    /// The region ID must not contain `--`, CR, LF, or characters forbidden
    /// by XML 1.0. [`crate::catalog::CatalogBuilder::build`] validates this
    /// syntax-specific requirement.
    Xml,
}

/// Lexical ownership boundaries shared by every region in a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostScanner {
    /// Only actual TOML comment tokens can carry sentinels.
    Toml,
    /// Only actual JSONC line-comment tokens can carry sentinels.
    Json,
    /// Full lines are interpreted using the region's comment syntax.
    Lines,
}

impl HostScanner {
    pub(crate) fn for_path(host: &str) -> Self {
        if host.to_ascii_lowercase().ends_with(".toml") {
            Self::Toml
        } else {
            Self::Lines
        }
    }

    pub(crate) fn find<'a>(self, text: &'a str, id: &str, syntax: CommentSyntax) -> Result<Option<Region<'a>>, AppError> {
        match self {
            Self::Toml => find_toml_region(text, id, syntax),
            Self::Json => {
                validate_json_comment_scan(text)?;
                find_region_in_lines(text, id, syntax, json_comment_lines(text))
            }
            Self::Lines => find_region(text, id, syntax),
        }
    }

    pub(crate) fn validate_marker_scan(self, text: &str) -> Result<(), AppError> {
        match self {
            Self::Json => validate_json_comment_scan(text),
            Self::Toml | Self::Lines => Ok(()),
        }
    }

    pub(crate) fn repair(self, text: &str, id: &str, syntax: CommentSyntax) -> MarkerRepair {
        match self {
            Self::Toml => repair_toml_markers(text, id, syntax),
            Self::Json => repair_markers_in_lines(text, id, syntax, json_comment_lines(text)),
            Self::Lines => repair_markers(text, id, syntax),
        }
    }

    pub(crate) fn remove(self, text: &str, id: &str, syntax: CommentSyntax) -> Result<String, AppError> {
        match self {
            Self::Toml => remove_toml_region(text, id, syntax),
            Self::Json => {
                validate_json_comment_scan(text)?;
                crate::emit::json_array_region::remove_json_region(text, id, syntax)
            }
            Self::Lines => remove_region(text, id, syntax),
        }
    }

    pub(crate) fn insert_after(self, text: &str, id: &str, extra: &str, syntax: CommentSyntax) -> Result<String, AppError> {
        match self {
            Self::Toml => insert_after_located_region(text, id, extra, || self.find(text, id, syntax)),
            Self::Json => insert_after_located_region(text, id, extra, || self.find(text, id, syntax)),
            Self::Lines => insert_after_region(text, id, extra, syntax),
        }
    }

    pub(crate) fn ids(self, text: &str, syntax: CommentSyntax) -> Vec<String> {
        match self {
            Self::Toml => toml_region_ids(text, syntax),
            Self::Json => json_region_ids(text, syntax),
            Self::Lines => managed_region_ids(text, syntax),
        }
    }
}

/// Where a newly rendered managed region is placed in its host file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionPlacement {
    /// Place the region after leading header comments, before user settings.
    Start,
    /// Place the region after user content.
    End,
    /// Insert a *new* region at this byte offset. An existing region is still
    /// updated where it is found, so this only decides where an absent one
    /// lands.
    ///
    /// Needed by hosts whose region order is semantic: appending a newly added
    /// region at end-of-file would put it after regions it must precede, which
    /// for a Dockerfile means `FROM` below the layers that depend on it. The
    /// caller knows the declared order, so it computes the offset.
    At(usize),
}

impl CommentSyntax {
    fn marker(self, id: &str, opens: bool) -> String {
        let direction = if opens { ">>>" } else { "<<<" };
        match self {
            Self::Hash => format!("# {direction} anvil-managed: {id}"),
            Self::SlashSlash => format!("// {direction} anvil-managed: {id}"),
            Self::Xml => format!("<!-- {direction} anvil-managed: {id} -->"),
        }
    }

    fn marker_id(self, line: &str, opens: bool) -> Option<&str> {
        match self {
            Self::Hash if opens => line.strip_prefix("# >>> anvil-managed:").map(str::trim),
            Self::Hash => line.strip_prefix("# <<< anvil-managed:").map(str::trim),
            Self::SlashSlash if opens => line.strip_prefix("// >>> anvil-managed:").map(str::trim),
            Self::SlashSlash => line.strip_prefix("// <<< anvil-managed:").map(str::trim),
            Self::Xml if opens => line
                .strip_prefix("<!-- >>> anvil-managed:")
                .and_then(|rest| rest.strip_suffix("-->"))
                .map(str::trim),
            Self::Xml => line
                .strip_prefix("<!-- <<< anvil-managed:")
                .and_then(|rest| rest.strip_suffix("-->"))
                .map(str::trim),
        }
    }

    fn is_header_comment(self, line: &str) -> bool {
        match self {
            Self::Hash => line
                .strip_prefix('#')
                .map(str::trim_start)
                .is_some_and(|comment| !comment.starts_with(">>> anvil-managed:") && !comment.starts_with("<<< anvil-managed:")),
            Self::SlashSlash => line
                .strip_prefix("//")
                .map(str::trim_start)
                .is_some_and(|comment| !comment.starts_with(">>> anvil-managed:") && !comment.starts_with("<<< anvil-managed:")),
            Self::Xml => line
                .strip_prefix("<!--")
                .and_then(|comment| comment.strip_suffix("-->"))
                .map(str::trim)
                .is_some_and(|comment| !comment.starts_with(">>> anvil-managed:") && !comment.starts_with("<<< anvil-managed:")),
        }
    }
}

/// One managed region located inside a host file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region<'a> {
    /// The region's stable id (e.g. `anvil-imports`).
    pub id: String,
    /// Byte range of the opening sentinel line, including the trailing
    /// newline (if any).
    pub start_line: ByteRange,
    /// Byte range of the closing sentinel line, including the trailing
    /// newline (if any).
    pub end_line: ByteRange,
    /// Byte range of the region body — everything between the two
    /// sentinels' line spans.
    pub body: ByteRange,
    /// The full host text (borrowed). Used to extract body content.
    text: &'a str,
}

/// Half-open byte range `[start, end)` into the host text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// Inclusive start byte.
    pub start: usize,
    /// Exclusive end byte.
    pub end: usize,
}

impl<'a> Region<'a> {
    /// The current body content, as a string slice into the host text.
    #[must_use]
    pub fn body_str(&self) -> &'a str {
        &self.text[self.body.start..self.body.end]
    }

    /// Whether this region is empty. An empty region is one
    /// whose body, after trimming line terminators and whitespace,
    /// contains no non-whitespace characters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.body_str().trim().is_empty()
    }
}

/// What repairing one id's marker lines produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerRepair {
    /// The markers are usable: absent, or a complete pair. Any redundant
    /// markers around that pair have been removed from the returned text,
    /// which is otherwise the input.
    Repaired(String),
    /// Markers for this id exist but none of them form a pair, so the
    /// boundary of whatever anvil last generated cannot be proven.
    Unpaired,
}

fn is_line_ending(character: char) -> bool {
    matches!(character, '\n' | '\r')
}

fn is_horizontal_whitespace(character: char) -> bool {
    matches!(character, ' ' | '\t')
}

/// Remove only redundant marker lines for one id, around a complete pair.
///
/// The first opener and first subsequent closer define ownership. Extra
/// openers inside that pair and closers outside it are discarded.
///
/// With markers but no complete pair, nothing is touched and
/// [`MarkerRepair::Unpaired`] is returned. Discarding them instead would be
/// the corrupting answer: a generated region that has lost its closing marker
/// still holds a generated body, and dropping the surviving opener turns that
/// body into ordinary text no one owns. `find_region` then reports no region,
/// the writer appends the template afresh, and the file ends up with two
/// copies of the same recipes or imports — the older of which nothing tracks.
/// The host is left exactly as found and the caller refuses the region.
#[must_use]
pub fn repair_markers(text: &str, id: &str, syntax: CommentSyntax) -> MarkerRepair {
    if syntax == CommentSyntax::Xml {
        repair_markers_in_lines(text, id, syntax, xml_comment_lines(text).into_iter())
    } else {
        repair_markers_in_lines(text, id, syntax, iterate_lines(text))
    }
}

pub(crate) fn repair_toml_markers(text: &str, id: &str, syntax: CommentSyntax) -> MarkerRepair {
    repair_markers_in_lines(text, id, syntax, toml_comment_lines(text))
}

fn repair_markers_in_lines(text: &str, id: &str, syntax: CommentSyntax, lines: impl Iterator<Item = ByteRange>) -> MarkerRepair {
    let opener = syntax.marker(id, true);
    let closer = syntax.marker(id, false);
    let markers: Vec<(ByteRange, bool)> = lines
        .filter_map(|line| {
            let value = text[line.start..line.end].trim();
            if value == opener {
                Some((line, true))
            } else if value == closer {
                Some((line, false))
            } else {
                None
            }
        })
        .collect();
    if markers.is_empty() {
        return MarkerRepair::Repaired(text.to_owned());
    }
    let start = markers.iter().position(|(_, opens)| *opens);
    let end = start.and_then(|start| {
        let mut candidates = markers.iter().enumerate().skip(start);
        candidates.find(|(_, (_, opens))| !opens).map(|(index, _)| index)
    });
    let (Some(start), Some(end)) = (start, end) else {
        return MarkerRepair::Unpaired;
    };
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (index, (line, _)) in markers.iter().enumerate() {
        if index == start || index == end {
            continue;
        }
        out.push_str(&text[cursor..line.start]);
        cursor = line.end;
    }
    out.push_str(&text[cursor..]);
    MarkerRepair::Repaired(out)
}

/// Locate the named region in `text`. Returns `Ok(None)` if absent.
///
/// # Errors
///
/// Returns an error if the region is malformed: multiple opening
/// sentinels for the same id, an opening sentinel with no matching close,
/// or a close before its open.
pub fn find_region<'a>(text: &'a str, id: &str, syntax: CommentSyntax) -> Result<Option<Region<'a>>, AppError> {
    if syntax == CommentSyntax::Xml {
        find_region_in_lines(text, id, syntax, xml_comment_lines(text).into_iter())
    } else {
        find_region_in_lines(text, id, syntax, iterate_lines(text))
    }
}

/// Complete physical lines occupied by actual XML comment tokens.
///
/// This is marker evidence only. Tokenizer failures end discovery early, so an
/// empty result does not prove that a malformed document contains no later
/// marker-shaped text; callers that need proof of absence must separately
/// validate the complete XML document.
fn xml_comment_lines(text: &str) -> Vec<ByteRange> {
    let comments: BTreeSet<_> = xml_comment_ranges(text)
        .into_iter()
        .map(|comment| (comment.start, comment.end))
        .collect();
    iterate_lines(text)
        .filter(|line| {
            let content = &text[line.start..line.end];
            let without_ending = content.trim_end_matches(is_line_ending);
            let leading = without_ending.len() - without_ending.trim_start_matches(is_horizontal_whitespace).len();
            let trimmed = without_ending.trim_end_matches(is_horizontal_whitespace);
            let end = line.start + trimmed.len();
            comments.contains(&(line.start + leading, end))
        })
        .collect()
}

/// Byte ranges for XML comment tokens observed before any tokenizer failure.
///
/// Errors are intentionally discarded here because marker discovery is also
/// used on non-XML hosts while inferring legacy syntax. The result is therefore
/// evidence of comments that were seen, not proof that no later comments
/// exist. Retirement combines it with [`xml_comment_scan_failed`] and raw
/// marker-line evidence before concluding that a tracked XML region is absent.
fn xml_comment_ranges(text: &str) -> Vec<ByteRange> {
    Tokenizer::from(text)
        .filter_map(|token| match token {
            Ok(Token::Comment { span, .. }) => {
                let range = span.range();
                Some(ByteRange {
                    start: range.start,
                    end: range.end,
                })
            }
            _ => None,
        })
        .collect()
}

pub(crate) fn xml_comment_scan_failed(text: &str) -> bool {
    Tokenizer::from(text).any(|token| token.is_err())
}

pub(crate) fn raw_marker_line_present(text: &str, id: &str, syntax: CommentSyntax) -> bool {
    let opener = syntax.marker(id, true);
    let closer = syntax.marker(id, false);
    iterate_lines(text).any(|line| {
        let value = text[line.start..line.end].trim();
        value == opener || value == closer
    })
}

/// Parsed document-root byte bounds used to validate ownership and placement.
///
/// `opening_end` and `closing_start` bound content inside the root element.
/// `closing_line_start` is present only when the closing tag occupies a whole
/// trimmed physical line and can therefore anchor an absent managed region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct XmlRootBounds {
    pub opening_end: usize,
    pub closing_start: usize,
    pub closing_line_start: Option<usize>,
}

fn complete_line_start(text: &str, range: std::ops::Range<usize>) -> Option<usize> {
    let line_start = text[
    // #[gamma::skip(range.exclusive_to_inclusive, reason = "An XML token starts with <, not LF; including that byte cannot move the preceding newline.", tag = "equivalent")]
    ..range.start]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let line_end = text[range.end..].find('\n').map_or(text.len(), |newline| range.end + newline);
    let line = text[line_start..line_end].trim_end_matches('\r');
    (line.trim() == &text[range]).then_some(line_start)
}

fn qualified_xml_name(prefix: &str, local: &str) -> String {
    if prefix.is_empty() {
        local.to_owned()
    } else {
        format!("{prefix}:{local}")
    }
}

fn close_xml_element(stack: &mut Vec<(&str, &str)>, prefix: &str, local: &str) -> Result<(), String> {
    let Some(opened) = stack.pop() else {
        return Err(format!(
            "the XML host closes `{}` without a matching opening element",
            qualified_xml_name(prefix, local)
        ));
    };
    if opened.0 != prefix || opened.1 != local {
        return Err(format!(
            "the XML host closes `{}` while `{}` is still open",
            qualified_xml_name(prefix, local),
            qualified_xml_name(opened.0, opened.1),
        ));
    }
    Ok(())
}

fn finish_xml_root(
    root_is_empty: bool,
    root_opening_end: Option<usize>,
    root_close: Option<(usize, Option<usize>)>,
) -> Result<Option<XmlRootBounds>, String> {
    if root_is_empty {
        return Ok(None);
    }
    match (root_opening_end, root_close) {
        (Some(opening_end), Some((closing_start, closing_line_start))) => Ok(Some(XmlRootBounds {
            opening_end,
            closing_start,
            closing_line_start,
        })),
        (None, None) => Err("the XML host has no document element".to_owned()),
        _ => Err("the XML host has an incomplete document element".to_owned()),
    }
}

/// Validate the complete XML token stream and return document-root bounds.
///
/// `Ok(None)` means the document element is self-closing. Missing, malformed,
/// mismatched, incomplete, or trailing document content returns an error.
pub(crate) fn xml_document_root(text: &str) -> Result<Option<XmlRootBounds>, String> {
    let mut pending = None;
    let mut stack: Vec<(&str, &str)> = Vec::new();
    let mut root_opening_end = None;
    let mut root_close = None;
    let mut root_is_empty = false;
    for token in Tokenizer::from(text) {
        match token.map_err(|error| format!("the XML host is malformed: {error}"))? {
            Token::ElementStart { prefix, local, .. } => {
                pending = Some((prefix.as_str(), local.as_str()));
            }
            Token::ElementEnd {
                end: ElementEnd::Open,
                span,
            } => {
                if stack.is_empty() {
                    root_opening_end = Some(span.end());
                }
                stack.push(
                    pending
                        .take()
                        .expect("the XML tokenizer emits ElementStart before ElementEnd::Open"),
                );
            }
            Token::ElementEnd {
                end: ElementEnd::Empty, ..
            } => {
                let is_root = stack.is_empty();

                // #[gamma::skip(stmt.delete_assign, reason = "The next opening delimiter is preceded by ElementStart, which overwrites this pending value.", tag = "equivalent")]
                pending = None;
                if is_root {
                    root_is_empty = true;
                }
            }
            Token::ElementEnd {
                end: ElementEnd::Close(prefix, local),
                span,
            } => {
                close_xml_element(&mut stack, prefix.as_str(), local.as_str())?;
                if
                // #[gamma::skip(cond.always_true, reason = "Nested closes only add interim values; the final root close overwrites them before the result is returned.", tag = "equivalent")]
                stack.is_empty() {
                    let range = span.range();
                    root_close = Some((range.start, complete_line_start(text, range)));
                }
            }
            _ => {}
        }
    }
    if let Some((prefix, local)) = stack.last() {
        return Err(format!(
            "the XML host has no closing element for `{}`",
            qualified_xml_name(prefix, local)
        ));
    }
    finish_xml_root(root_is_empty, root_opening_end, root_close)
}

/// Locate ownership only at TOML comment tokens, including in a duplicate-table intermediate.
pub(crate) fn find_toml_region<'a>(text: &'a str, id: &str, syntax: CommentSyntax) -> Result<Option<Region<'a>>, AppError> {
    find_region_in_lines(text, id, syntax, toml_comment_lines(text))
}

/// Full comment lines retain original byte bounds; quoted keys and string data never qualify.
pub(crate) fn toml_comment_lines(text: &str) -> impl Iterator<Item = ByteRange> + '_ {
    let comments: BTreeSet<_> = toml_parser::Source::new(text)
        .lex()
        .filter(|token| token.kind() == toml_parser::lexer::TokenKind::Comment)
        .map(|token| token.span().start())
        .collect();
    iterate_lines(text).filter(move |line| {
        let content = &text[line.start..line.end];
        let leading = content.len() - content.trim_start_matches(is_horizontal_whitespace).len();
        comments.contains(&(line.start + leading))
    })
}

/// Full JSONC line comments retain original byte bounds; string contents and
/// block comments never qualify as ownership sentinels.
pub(crate) fn json_comment_lines(text: &str) -> impl Iterator<Item = ByteRange> + '_ {
    iterate_lines(text)
        .scan((None, false, false), move |(string, escaped, block_comment), line| {
            let content = &text[line.start..line.end];
            let leading = content.len() - content.trim_start_matches(is_horizontal_whitespace).len();
            let bytes = content.as_bytes();
            let full_line_comment =
                string.is_none() && !*block_comment && bytes.get(leading) == Some(&b'/') && bytes.get(leading + 1) == Some(&b'/');
            let mut index = 0;
            while index < bytes.len() {
                let byte = bytes[index];
                if let Some(quote) = *string {
                    if *escaped {
                        *escaped = false;
                    } else if byte == b'\\' {
                        *escaped = true;
                    } else if byte == quote {
                        *string = None;
                    }
                } else if *block_comment {
                    if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                        *block_comment = false;
                        index += 1;
                    }
                } else if matches!(byte, b'"' | b'\'') {
                    *string = Some(byte);
                } else if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
                    // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "Continuing at a line-comment delimiter bypasses the index increment and revisits that delimiter forever.")]
                    break;
                } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                    *block_comment = true;
                    index += 1;
                }
                // #[gamma::skip(literal.int_decrement, stmt.delete_assign, tag = "timeout", reason = "Removing the scan increment or reducing it to zero leaves an ordinary byte at the same index forever.")]
                index += 1;
            }
            Some(full_line_comment.then_some(line))
        })
        .flatten()
}

fn validate_json_comment_scan(text: &str) -> Result<(), AppError> {
    let bytes = text.as_bytes();
    let mut quote = None;
    let mut escaped = false;
    let mut block_comment = false;
    let mut line_comment = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if line_comment {
            if matches!(byte, b'\r' | b'\n') {
                line_comment =
                // #[gamma::skip(assign_value.default, reason = "bool Default is false, identical to the assigned value")]
                false;
            }
        } else if let Some(active_quote) = quote {
            if escaped {
                escaped =
                // #[gamma::skip(assign_value.default, reason = "bool Default is false, identical to this assigned value")]
                false;
                if byte == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
            } else if byte == b'\\' {
                escaped = true;
            } else if matches!(byte, b'\r' | b'\n') {
                bail!("JSON-like host contains an unescaped line ending inside a quoted string; escape it or close the string");
            } else if byte == active_quote {
                quote = None;
            }
        } else if block_comment {
            if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                block_comment =
                // #[gamma::skip(assign_value.default, reason = "bool Default is false, identical to the assigned value")]
                false;
                index += 1;
            }
        } else if matches!(byte, b'"' | b'\'') {
            quote = Some(byte);
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            line_comment = true;
            // #[gamma::skip(stmt.delete_assign, literal.int_decrement, reason = "rescanning the second opening slash while already in a line comment does not affect its newline boundary")]
            index += 1;
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            block_comment = true;
            index += 1;
        }
        // #[gamma::skip(literal.int_decrement, stmt.delete_assign, tag = "timeout", reason = "Removing the scan increment or reducing it to zero leaves an ordinary byte at the same index forever.")]
        index += 1;
    }
    if block_comment {
        bail!("JSON-like host contains an unterminated block comment; close it before managing regions");
    }
    if quote.is_some() {
        bail!("JSON-like host contains an unterminated quoted string; close it before managing regions");
    }
    Ok(())
}

pub(crate) fn find_region_in_lines<'a>(
    text: &'a str,
    id: &str,
    syntax: CommentSyntax,
    lines: impl Iterator<Item = ByteRange>,
) -> Result<Option<Region<'a>>, AppError> {
    let opener = syntax.marker(id, true);
    let closer = syntax.marker(id, false);

    let mut start_line: Option<ByteRange> = None;
    let mut end_line: Option<ByteRange> = None;
    for line in lines {
        let body = text[line.start..line.end].trim_end_matches(is_line_ending);
        let trimmed = body.trim();
        if trimmed == opener {
            if start_line.is_some() {
                bail!("duplicate opening sentinel for region '{id}'");
            }
            start_line = Some(line);
            // #[gamma::skip(loop.delete_continue, reason = "an opener cannot equal the distinct closer spelling; falling through only performs a false closer comparison")]
            continue;
        }
        if trimmed == closer {
            if start_line.is_none() {
                bail!("closing sentinel for region '{id}' before its opener");
            }
            if end_line.is_some() {
                bail!("duplicate closing sentinel for region '{id}'");
            }
            end_line = Some(line);
        }
    }

    let Some(start) = start_line else {
        // No opening sentinel. Any stray closing sentinel was already
        // rejected in the scan loop above (it bails before reaching
        // here), so there is simply no region to report.
        return Ok(None);
    };
    let Some(end) = end_line else {
        return Err(app_err!("region '{id}' has an opening sentinel but no closing sentinel"));
    };
    // The scan loop only records `end` after `start` is set, and lines
    // are visited in order, so the closing sentinel can never precede
    // the opening one.
    debug_assert!(end.start >= start.end, "closing sentinel recorded before its opener");
    let body = ByteRange {
        start: start.end,
        end: end.start,
    };
    Ok(Some(Region {
        id: id.to_owned(),
        start_line: start,
        end_line: end,
        body,
        text,
    }))
}

/// Replace the body of region `id` in `text`, or append a new region if
/// none exists.
///
/// Generated content and separators use the host's first line ending, or LF
/// when it has none. Other body bytes are preserved. An unterminated body
/// receives a newline before the closing sentinel.
///
/// # Errors
///
/// Returns an error if an existing region is malformed.
pub fn upsert_region(text: &str, id: &str, new_body: &str, syntax: CommentSyntax) -> Result<String, AppError> {
    upsert_region_with_placement(text, id, new_body, syntax, RegionPlacement::End)
}

/// Replace or insert a managed region at the requested host-file position.
///
/// Existing start-placed regions are moved to the beginning as part of an
/// update. This is required for TOML root keys, which cannot be appended after
/// a table header without becoming members of that table.
///
/// # Errors
///
/// Returns an error if an existing region is malformed.
pub fn upsert_region_with_placement(
    text: &str,
    id: &str,
    new_body: &str,
    syntax: CommentSyntax,
    placement: RegionPlacement,
) -> Result<String, AppError> {
    upsert_region_with_newline(text, id, new_body, syntax, placement, text_newline(text))
}

/// Use the original host's line ending even when adoption removed all its text.
pub(crate) fn upsert_region_with_newline(
    text: &str,
    id: &str,
    new_body: &str,
    syntax: CommentSyntax,
    placement: RegionPlacement,
    newline: &str,
) -> Result<String, AppError> {
    Ok(upsert_located_region_with_newline(
        text,
        id,
        new_body,
        syntax,
        placement,
        newline,
        find_region(text, id, syntax)?,
    ))
}

/// Splice only the ownership boundary already established by the host's scanner.
pub(crate) fn upsert_located_region_with_newline(
    text: &str,
    id: &str,
    new_body: &str,
    syntax: CommentSyntax,
    placement: RegionPlacement,
    newline: &str,
    region: Option<Region<'_>>,
) -> String {
    let rendered = render_region(id, new_body, syntax, newline);

    if let Some(region) = region {
        if placement == RegionPlacement::Start {
            let without_region = remove_located_region(text, Some(region));
            return prepend_region(&without_region, &rendered, syntax, newline);
        }
        // #[gamma::skip(arith.add_to_mul, reason = "the allocation estimate changes capacity only; all three region slices are still appended")]
        let mut out = String::with_capacity(text.len() + rendered.len());
        out.push_str(&text[..region.start_line.start]);
        out.push_str(&rendered);
        out.push_str(&text[region.end_line.end..]);
        return out;
    }

    if placement == RegionPlacement::Start {
        return prepend_region(text, &rendered, syntax, newline);
    }

    if let RegionPlacement::At(offset) = placement {
        // Snap to a line boundary only when the offset is not already on one.
        // Callers point at the start of the line the region should displace
        // (typically a preceding region's `end_line.end`); advancing
        // unconditionally would skip that line, landing the region after the
        // first line of the repository's gap content and splitting it. An
        // offset that does fall mid-line is rounded forward, because splitting
        // a line around the sentinels turns one valid instruction into two
        // invalid halves.
        //
        // Everything below indexes the bytes rather than the `str`, because a
        // caller's offset need not fall on a character boundary and slicing a
        // `str` at one panics. A `'\n'` byte never occurs inside a multi-byte
        // character, so rounding forward to just past one always lands on a
        // character boundary as well as a line boundary, and a mid-character
        // offset is mid-line by definition and therefore always rounded.
        let offset = offset.min(text.len());
        let bytes = text.as_bytes();
        let on_line_boundary = offset == 0 || bytes[offset - 1] == b'\n';
        let offset = if on_line_boundary {
            offset
        } else {
            bytes[offset..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(text.len(), |index| offset + index + 1)
        };
        let (before, after) = text.split_at(offset);
        let mut out = before.to_owned();

        // #[gamma::skip(stmt.delete_call, reason = "This reserves String capacity only; automatic growth preserves every appended byte.", tag = "perf")]
        out.reserve(rendered.len());
        separate_region(&mut out, newline);
        out.push_str(&rendered);
        if !after.is_empty() && leading_newline_len(after) == 0 {
            out.push_str(newline);
        }
        out.push_str(after);
        return out;
    }

    // No region present — append at the end with one blank line of separation
    // if the file is non-empty and doesn't end in two newlines.
    let mut out = text.to_owned();

    // #[gamma::skip(stmt.delete_call, reason = "This reserves String capacity only; automatic growth preserves every appended byte.", tag = "perf")]
    out.reserve(rendered.len());
    separate_region(&mut out, newline);
    out.push_str(&rendered);
    out
}

/// The first non-header line, stopping before any managed sentinel or setting.
pub(crate) fn start_region_offset(text: &str, syntax: CommentSyntax) -> usize {
    let offset = text
        .split_inclusive('\n')
        .take_while(|line| {
            let line = line.trim();
            line.is_empty() || syntax.is_header_comment(line)
        })
        .map(str::len)
        .sum();
    if text[..offset].trim().is_empty() { 0 } else { offset }
}

fn prepend_region(text: &str, rendered: &str, syntax: CommentSyntax, newline: &str) -> String {
    let (header, text) = text.split_at(start_region_offset(text, syntax));
    // #[gamma::skip(arith.add_to_sub, literal.int_increment, tag = "timeout", reason = "mutates only the allocation estimate; adoption output is unchanged and the mutant exhausts the campaign budget")]
    // #[gamma::skip(arith.add_to_mul, literal.int_decrement, reason = "changing this nonnegative capacity estimate leaves every appended header, sentinel and host byte unchanged")]
    let mut out = String::with_capacity(header.len() + text.len() + rendered.len() + 1);
    out.push_str(header);
    separate_region(&mut out, newline);
    out.push_str(rendered);
    if !text.is_empty() && leading_newline_len(text) == 0 {
        out.push_str(newline);
    }
    out.push_str(text);
    out
}

fn separate_region(out: &mut String, newline: &str) {
    if !out.is_empty() {
        if !out.ends_with(
            // #[gamma::skip(collection.reverse_array, reason = "ends_with treats this character array as a set; its order is immaterial")]
            ['\r', '\n'],
        ) {
            out.push_str(newline);
        }
        if trailing_blank_line_len(out) == 0 {
            out.push_str(newline);
        }
    }
}

fn leading_newline_len(text: &str) -> usize {
    if text.starts_with("\r\n") {
        2
    } else if text.starts_with('\r') {
        1
    } else {
        usize::from(text.starts_with('\n'))
    }
}

fn trailing_blank_line_len(text: &str) -> usize {
    let last = trailing_newline_len(text);
    if trailing_newline_len(&text[..text.len() - last]) > 0 {
        last
    } else {
        0
    }
}

fn trailing_newline_len(text: &str) -> usize {
    if text.ends_with("\r\n") {
        2
    } else {
        usize::from(text.ends_with(
            // #[gamma::skip(collection.reverse_array, reason = "ends_with treats the character array as an unordered set")]
            ['\r', '\n'],
        ))
    }
}

fn render_region(id: &str, body: &str, syntax: CommentSyntax, newline: &str) -> String {
    // #[gamma::skip(arith.add_to_mul, literal.int_decrement, literal.int_increment, literal.int_to_one, literal.int_to_zero, reason = "these nonnegative allocation estimates change capacity only; the writer still appends both sentinels and every body line")]
    let mut out = String::with_capacity(body.len() + 80);
    out.push_str(&syntax.marker(id, true));
    out.push_str(newline);
    out.push_str(&render_body_with_newline(body, newline));
    out.push_str(&syntax.marker(id, false));
    out.push_str(newline);
    out
}

pub(crate) fn render_body_with_newline(body: &str, newline: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(at) = rest.as_bytes().iter().position(|byte| matches!(byte, b'\r' | b'\n')) {
        out.push_str(&rest[..at]);
        out.push_str(newline);
        let ending_len = if rest.as_bytes()[at] == b'\r' && rest.as_bytes().get(at + 1) == Some(&b'\n') {
            // #[gamma::skip(literal.int_to_zero, tag = "outofmem", reason = "A zero ending length retains the CRLF at the start of rest, appending the same newline without consuming input until allocation fails.")]
            2
        } else {
            // #[gamma::skip(literal.int_decrement, tag = "timeout", reason = "Reducing the single-byte ending length to zero retains the same newline and prevents the loop from consuming input.")]
            1
        };
        // #[gamma::skip(arith.add_to_mul, tag = "timeout", reason = "With a newline at offset zero, multiplication selects rest[0..], retaining the same newline forever.")]
        // #[gamma::skip(stmt.delete_assign, tag = "outofmem", reason = "Removing the input advance repeatedly appends the same line and newline until allocation fails.")]
        // #[gamma::skip(arith.add_to_sub, tag = "timeout", reason = "Subtracting the ending width can leave the same newline in rest instead of consuming it, so the loop never finishes.")]
        rest = &rest[at + ending_len..];
    }
    if !rest.is_empty() {
        out.push_str(rest);
        out.push_str(newline);
    }
    out
}

/// Splice the named region out of `text`, returning the host content
/// with the markers + body excised entirely.
///
/// To avoid leaving an asymmetric blank-line gap, one adjacent blank
/// line is consumed: the trailing blank if present, else the leading
/// blank if the region sits at end-of-file.
///
/// If the region is not present the input is returned unchanged.
///
/// # Errors
///
/// Returns an error if the host file contains a malformed region with
/// the requested id (mismatched/missing sentinels).
pub fn remove_region(text: &str, id: &str, syntax: CommentSyntax) -> Result<String, AppError> {
    Ok(remove_located_region(text, find_region(text, id, syntax)?))
}

pub(crate) fn remove_toml_region(text: &str, id: &str, syntax: CommentSyntax) -> Result<String, AppError> {
    fn inside_array(item: &Item, offset: usize) -> bool {
        item.as_array()
            .and_then(toml_edit::Array::span)
            .is_some_and(|span| span.contains(&offset))
            || item
                .as_table()
                .is_some_and(|table| table.iter().any(|(_, child)| inside_array(child, offset)))
    }
    let region = find_toml_region(text, id, syntax)?;
    if let Some(region) = &region
        && toml_edit::Document::parse(text).is_ok_and(|document| inside_array(document.as_item(), region.start_line.start))
    {
        // Array insertion adds no separator blank line: all adjacent whitespace is repository-owned.
        return Ok(format!("{}{}", &text[..region.start_line.start], &text[region.end_line.end..]));
    }
    Ok(remove_located_region(text, region))
}

pub(crate) fn remove_located_region(text: &str, region: Option<Region<'_>>) -> String {
    let Some(region) = region else {
        return text.to_owned();
    };

    let mut cut_start = region.start_line.start;
    let mut cut_end = region.end_line.end;

    // Prefer to eat the trailing blank line — that mirrors upsert's
    // "add one blank line of separation" when the region was first
    // inserted, and it preserves a single blank between user content
    // when the region sits in the middle of the file.
    let trailing_blank = leading_newline_len(&text[cut_end..]);
    if trailing_blank > 0 {
        cut_end += trailing_blank;
    } else {
        // Region sits at end-of-file: there's no trailing blank to
        // eat. Pull back the leading blank instead so the file doesn't
        // end with an orphan blank line where the region used to be.
        let prefix = &text[..cut_start];
        cut_start -= trailing_blank_line_len(prefix);
    }

    let removed_len = cut_end - cut_start;
    // #[gamma::skip(arith.sub_to_add, arith.sub_to_div, reason = "removed_len includes nonempty sentinel lines, so division is defined; either replacement changes capacity only and retained slices are still appended unchanged")]
    let mut out = String::with_capacity(text.len() - removed_len);
    out.push_str(&text[..cut_start]);
    out.push_str(&text[cut_end..]);
    out
}

fn iterate_lines(text: &str) -> LineIter<'_> {
    LineIter { text, pos: 0 }
}

/// Insert `extra` directly after region `id`'s closing sentinel.
///
/// Used to re-emit the hand-written configuration that adoption kept (see
/// [`TomlAdoption::Adopted`]). The position matters: TOML attributes a key to
/// whichever table header precedes it, so text placed here belongs to the table
/// the region just opened, which is exactly the table it was written under.
///
/// # Errors
///
/// Returns an error if the region is missing or malformed.
pub fn insert_after_region(text: &str, id: &str, extra: &str, syntax: CommentSyntax) -> Result<String, AppError> {
    insert_after_located_region(text, id, extra, || find_region(text, id, syntax))
}

pub(crate) fn insert_after_located_region<'a>(
    text: &'a str,
    id: &str,
    extra: &str,
    locate: impl FnOnce() -> Result<Option<Region<'a>>, AppError>,
) -> Result<String, AppError> {
    if extra.is_empty() {
        return Ok(text.to_owned());
    }
    let Some(region) = locate()? else {
        return Err(app_err!("region '{id}' is missing from the host it was just spliced into"));
    };
    let at = region.end_line.end;
    let newline = text_newline(text);

    let rest = &text[at..];
    // The gap that followed the region is preserved, but a residue block that
    // already ends in a newline must not be run straight into the next line of
    // the file: that would attach the following header's comment to it.
    Ok([
        &text[..at],
        if text[..at].ends_with('\n') { "" } else { newline },
        extra,
        if extra.ends_with('\n') { "" } else { newline },
        if !rest.is_empty() && leading_newline_len(rest) == 0 {
            newline
        } else {
            ""
        },
        rest,
    ]
    .concat())
}

/// Adopt an outside-region copy of a TOML table whose configuration the region
/// body already covers, so introducing the region takes over a hand-written
/// table instead of appending a duplicate that TOML will not parse.
///
/// A managed region body such as `[lints]\nworkspace = true` is a whole table,
/// and TOML rejects a duplicate table header outright — so appending it beside
/// a hand-written `[lints]` does not produce redundant text, it produces a
/// manifest that will not parse and takes the workspace with it.
///
/// Each hand-written entry is classified against the managed table:
///
/// * declared by both, with the same value — **covered**, and dropped, since
///   the region re-emits it verbatim.
/// * declared only by hand — **residue**, which is kept: it is returned
///   separately so the caller can re-emit it after the region's closing
///   sentinel, where it continues the **last** table the region body opens.
///   That is what lets a `deny.toml` whose `[advisories]` carries the
///   repository's own `ignore` list be adopted at all, rather than declining and
///   leaving a duplicate header behind.
/// * declared only by hand, in a table the body opens but does not open **last**
///   — a [`TomlAdoption::Unrelocatable`]. There is nowhere after the region that
///   TOML still reads as that table, so relocating the entry would silently make
///   it a setting of another table; this reports instead.
/// * declared by both with **different** values — a [`TomlAdoption::Conflict`].
///   Keeping both would repeat one key inside one table, and dropping either
///   would lose configuration somebody chose, so this reports rather than
///   guesses.
///
/// Both sides are compared through the TOML parser rather than as source text,
/// so formatting that TOML itself ignores — the spacing in `workspace=true`,
/// the order two entries appear in — cannot defeat the comparison. Residue is
/// carried across as its original source slice, so a user's comments and
/// spacing survive byte-for-byte.
///
/// An array-of-tables (`[[bin]]`) is never adopted: TOML lets those repeat, so
/// a second one is not a duplicate and dropping it would delete a genuine array
/// element. Text inside an existing managed region is never examined, so a
/// region that legitimately owns the same table elsewhere in the file is
/// untouched.
///
/// A host that does not parse is returned untouched: a table this cannot read
/// is one it must not delete.
#[must_use]
pub fn adopt_unmanaged_toml_tables(text: &str, body: &str, syntax: CommentSyntax) -> TomlAdoption {
    adopt_unmanaged_toml_tables_with_deletions(text, body, syntax).0
}

pub(crate) fn adopt_unmanaged_toml_tables_with_deletions(text: &str, body: &str, syntax: CommentSyntax) -> (TomlAdoption, Vec<ByteRange>) {
    let mut deletions = Vec::new();
    let adoption = adopt_unmanaged_toml_tables_impl(text, body, syntax, &mut deletions);
    (adoption, deletions)
}

fn adopt_unmanaged_toml_tables_impl(text: &str, body: &str, syntax: CommentSyntax, adopted_deletions: &mut Vec<ByteRange>) -> TomlAdoption {
    let Some(managed) = headed_tables(body) else {
        return TomlAdoption::Unchanged;
    };
    if managed.is_empty() {
        return adopt_unmanaged_root_settings(text, body, syntax, adopted_deletions);
    }

    // Parse the host with its managed regions blanked out. Two things fall out
    // of that. The region's own tables are invisible, so a region that
    // legitimately owns the same table elsewhere in the file is never a
    // candidate; and a host that already carries both a region copy and a
    // hand-written copy still parses, even though as written it is the very
    // duplicate-header file TOML rejects — which is exactly the file adoption
    // exists to repair. Masking preserves length, so every span still indexes
    // the original text.
    let masked = mask_managed_regions(text, syntax);
    let Some(candidates) = headed_tables(&masked) else {
        return TomlAdoption::Unchanged;
    };

    let protected = toml_region_ranges(text, syntax);
    // Residue is re-emitted directly after the region's closing sentinel, so
    // TOML attributes it to the LAST table the body opens. Only that table's
    // hand-written extras can be relocated without changing what they
    // configure.
    let tail = managed.last().map(|table| table.path.clone()).unwrap_or_default();
    // Every header in the document, in order, bounds the table above it: a
    // table's content runs until the next one starts. A managed region's
    // opening sentinel bounds it too, so an adopted table can never swallow the
    // sentinel of the region that follows it.
    let boundaries = adoption_boundaries(&candidates, &protected);

    for (legacy_id, parent) in [
        ("anvil-workspace-lints", ["workspace", "lints"].as_slice()),
        ("anvil-lints", ["lints"].as_slice()),
    ] {
        if matches!(find_toml_region(text, legacy_id, syntax), Ok(Some(region)) if region.is_empty())
            && candidates.iter().any(|table| table.path == parent)
        {
            return TomlAdoption::Unrelocatable {
                table: parent.join("."),
                // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "timeout", reason = "changes only refusal text for malformed legacy input and exhausts the campaign budget before a distinct verdict")]
                tail_table: tail.join("."),
            };
        }
    }
    if let Some(adoption) =
        adopt_dotted_child_assignments_with_deletions(text, &managed, &candidates, &boundaries, &protected, adopted_deletions)
    {
        return adoption;
    }
    let legacy_masked = mask_legacy_lint_region_to_header(text, syntax);
    if legacy_masked != masked
        && let Some(legacy_candidates) = headed_tables(&legacy_masked)
    {
        let mut legacy_boundaries: Vec<usize> = legacy_candidates.iter().map(|table| table.header.start).collect();
        // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "removing protected boundaries drives legacy adoption through an intentionally exhaustive malformed-input path that exceeds the campaign budget")]
        legacy_boundaries.extend(protected.iter().map(|range| range.start));
        sort_boundaries(&mut legacy_boundaries);
        if let Some(adoption) = adopt_dotted_child_assignments_with_deletions(
            text,
            &managed,
            &legacy_candidates,
            &legacy_boundaries,
            &protected,
            adopted_deletions,
        ) {
            return adoption;
        }
    }

    let mut deletions: Vec<ByteRange> = Vec::new();
    let mut residue = String::new();

    for candidate in &candidates {
        if candidate.array_of_tables {
            continue;
        }

        let Some(managed_values) = managed
            .iter()
            // #[gamma::skip(logical.and_remove_left, tag = "timeout", reason = "accepting array tables here sends malformed legacy adoption through an exhaustive search that exceeds the campaign budget")]
            .find(|table| !table.array_of_tables && table.path == candidate.path)
            .map(|table| &table.values)
        else {
            continue;
        };
        // #[gamma::skip(expr.increment, tag = "timeout", reason = "advancing this boundary past the next table makes malformed adoption scan an unbounded synthetic tail until the campaign timeout")]
        let end = boundary_after(&boundaries, candidate.header.start, text.len());

        let mut kept = String::new();
        for entry in &candidate.entries {
            match managed_values.get(&entry.path) {
                Some(managed_value) if *managed_value == entry.value => {}
                Some(managed_value) => {
                    return TomlAdoption::Conflict {
                        table: candidate.path.join("."),
                        key: entry.path.join("."),
                        managed: managed_value.clone(),
                        hand_written: entry.value.clone(),
                    };
                }
                None => kept.push_str(&text[entry.span.start..entry.span.end.min(end)]),
            }
        }

        deletions.push(ByteRange {
            start: candidate.header.start,
            end,
        });
        if !kept.trim().is_empty() && candidate.path != tail {
            return TomlAdoption::Unrelocatable {
                // #[gamma::skip(literal.str_to_xyzzy, tag = "timeout", reason = "changes only refusal text for an unrelocatable table and exhausts the campaign budget before a distinct verdict")]
                table: candidate.path.join("."),
                tail_table: tail.join("."),
            };
        }
        residue.push_str(&kept);
    }

    if deletions.is_empty() {
        return TomlAdoption::Unchanged;
    }

    // The output is the gaps between the deletions, copied in order. There is
    // no streaming state to get wrong: the ranges are non-overlapping by
    // construction, because each one ends where the next header or sentinel
    // begins.
    // #[gamma::skip(iter.remove_sort, reason = "candidates comes from headed_tables in ascending header order, and each deletion is pushed once in that same traversal order")]
    deletions.sort_unstable_by_key(|range| range.start);
    let out = remove_adopted_ranges(text, &deletions);
    *adopted_deletions = deletions;

    TomlAdoption::Adopted {
        text: out,
        residue: tidy_residue(&residue, text_newline(text)),
    }
}

fn adoption_boundaries(candidates: &[HeadedTable], protected: &[ByteRange]) -> Vec<usize> {
    let mut boundaries: Vec<_> = candidates.iter().map(|table| table.header.start).collect();
    boundaries.extend(protected.iter().map(|range| range.start));
    boundaries.sort_unstable();
    boundaries
}

fn remove_adopted_ranges(text: &str, deletions: &[ByteRange]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for range in deletions {
        debug_assert!(range.start >= cursor, "adoption deletion ranges must not overlap");
        out.push_str(&text[cursor..range.start]);
        cursor = range.end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn mask_legacy_lint_region_to_header(text: &str, syntax: CommentSyntax) -> String {
    // The parser view exposes only the legacy parent header so dotted
    // assignments keep their table context while generated assignments remain
    // hidden. An empty retiring region has no original header to restore, so
    // synthesize it there; malformed non-empty bodies stay masked.
    let mut masked = mask_managed_regions(text, syntax).into_bytes();
    restore_legacy_lint_header(&mut masked, text, "anvil-workspace-lints", "[workspace.lints]", syntax);
    restore_legacy_lint_header(&mut masked, text, "anvil-lints", "[lints]", syntax);
    String::from_utf8(masked).expect("masking preserves UTF-8 and only restores original UTF-8 slices")
}

fn restore_legacy_lint_header(masked: &mut [u8], text: &str, id: &str, header: &str, syntax: CommentSyntax) {
    let Ok(Some(region)) = find_toml_region(text, id, syntax) else {
        return;
    };
    let start = if let Some(relative) = region.body_str().find(header) {
        region.body.start + relative
    } else if region.is_empty() {
        region.body.start
    } else {
        return;
    };
    let end = start + header.len();
    masked[start..end].copy_from_slice(&text.as_bytes()[start..end]);
    if
    // #[gamma::skip(cond.always_true, reason = "For a nonempty body this copies the exact header bytes already found at the selected span.", tag = "equivalent")]
    region.is_empty() {
        masked[start..end].copy_from_slice(header.as_bytes());
    }
}

pub(crate) fn legacy_lint_region_id(region_id: &str) -> Option<&'static str> {
    match region_id {
        "anvil-workspace-rust-lints" | "anvil-workspace-rustdoc-lints" | "anvil-workspace-clippy-lints" => Some("anvil-workspace-lints"),
        "anvil-rust-lints" | "anvil-rustdoc-lints" | "anvil-clippy-lints" => Some("anvil-lints"),
        _ => None,
    }
}

pub(crate) fn lint_region_placement(region_id: &str, current: Option<&str>) -> Option<RegionPlacement> {
    const WORKSPACE: &[&str] = &[
        "anvil-workspace-rust-lints",
        "anvil-workspace-rustdoc-lints",
        "anvil-workspace-clippy-lints",
    ];
    const SINGLE_CRATE: &[&str] = &["anvil-rust-lints", "anvil-rustdoc-lints", "anvil-clippy-lints"];
    let order = if WORKSPACE.contains(&region_id) {
        WORKSPACE
    } else if SINGLE_CRATE.contains(&region_id) {
        SINGLE_CRATE
    } else {
        return None;
    };
    let Some(text) = current else {
        return Some(RegionPlacement::End);
    };
    if matches!(find_toml_region(text, region_id, CommentSyntax::Hash), Ok(Some(_))) {
        return Some(RegionPlacement::End);
    }
    let position = order
        .iter()
        .position(|candidate| *candidate == region_id)
        .expect("guarded by the WORKSPACE and SINGLE_CRATE membership checks above");
    let (_, from_requested) = order.split_at(position);
    let (_, successors) = from_requested
        .split_first()
        .expect("position identifies a member of the selected lint-region order");
    for successor in successors {
        if let Ok(Some(region)) = find_toml_region(text, successor, CommentSyntax::Hash) {
            return Some(RegionPlacement::At(region.start_line.start));
        }
    }

    // #[gamma::skip(collection.reverse_array, reason = "BTreeSet sorts these distinct owned strings; reversing their insertion order produces the identical set")]
    let retiring = BTreeSet::from(["anvil-workspace-lints".to_owned(), "anvil-lints".to_owned()]);
    let parseable = mask_retiring_toml_regions(text, CommentSyntax::Hash, &retiring);
    let before_profiles = headed_tables(&parseable).and_then(|tables| {
        tables
            .into_iter()
            // #[gamma::skip(literal.str_to_empty, tag = "timeout", reason = "broadens the table-root filter into an exhaustive legacy scan that exceeds the campaign budget")]
            .filter(|table| table.path.first().is_some_and(|root| root == "patch" || root == "profile"))
            .map(|table| table.header.start)
            .min()
    });
    let before_legacy = retiring
        .iter()
        .filter_map(|id| find_toml_region(text, id, CommentSyntax::Hash).ok().flatten())
        .map(|region| region.start_line.start)
        .min();
    Some(RegionPlacement::At(
        before_profiles.into_iter().chain(before_legacy).min().unwrap_or(text.len()),
    ))
}

/// Where an absent Spellotron metadata region lands in its manifest.
///
/// `cargo sort --grouped` requires every table under one root (`[workspace.*]`
/// or `[package.*]`) to stay together, so appending the region at end-of-file,
/// after `[dependencies]` or `[profile.*]`, fails that check. The region goes
/// after the last table of its root instead, ahead of any comment lines that
/// belong to the table that follows.
pub(crate) fn metadata_region_placement(region_id: &str, current: Option<&str>) -> Option<RegionPlacement> {
    let root = match region_id {
        "anvil-workspace-spellotron" => "workspace",
        "anvil-spellotron" => "package",
        _ => return None,
    };
    let Some(text) = current else {
        return Some(RegionPlacement::End);
    };
    if matches!(find_toml_region(text, region_id, CommentSyntax::Hash), Ok(Some(_))) {
        return Some(RegionPlacement::End);
    }
    // A root-package workspace's `anvil-lints` is the live `[lints]` stub that bounds the
    // workspace tables, so retiring regions are masked only when they keep the manifest from
    // parsing.
    // #[gamma::skip(collection.reverse_array, reason = "BTreeSet sorts these distinct owned strings; reversing their insertion order produces the identical set")]
    let retiring = BTreeSet::from(["anvil-workspace-lints".to_owned(), "anvil-lints".to_owned()]);
    let following = headed_tables(text)
        .or_else(|| headed_tables(&mask_retiring_toml_regions(text, CommentSyntax::Hash, &retiring)))
        .and_then(|tables| {
            let last = tables
                .iter()
                .rposition(|table| table.path.first().is_some_and(|first| first == root))?;
            tables.get(last + 1).map(|table| table.header.start)
        });
    Some(
        following
            .and_then(|header| attached_comment_start(text, header))
            .map_or(RegionPlacement::End, RegionPlacement::At),
    )
}

/// The start of the comment lines directly above the line containing `offset`.
///
/// A line inside a managed region resolves to the region's opening marker
/// first, so the result never lands inside a region. That is `None` when the
/// region holds assignments ahead of the line: they belong to the table before
/// the region, and a table inserted at its opener would capture them. Only real
/// TOML comment lines are walked, never multi-line string contents, and a blank
/// line or a managed region's closing marker ends the walk.
fn attached_comment_start(text: &str, offset: usize) -> Option<usize> {
    let line_start = text[..offset].trim_end_matches(is_horizontal_whitespace).len();
    let header_start = match toml_region_ranges(text, CommentSyntax::Hash)
        .into_iter()
        .find(|region| (region.start..region.end).contains(&line_start))
    {
        Some(region) => {
            let leading_content = text[region.start..line_start].lines().any(|line| {
                let line = line.trim();
                !line.is_empty() && !line.starts_with('#')
            });
            if leading_content {
                return None;
            }
            region.start
        }
        None => line_start,
    };
    let comment_starts_by_end: BTreeMap<usize, usize> = toml_comment_lines(text)
        .filter(|line| CommentSyntax::Hash.marker_id(text[line.start..line.end].trim(), false).is_none())
        .map(|line| (line.end, line.start))
        .collect();
    iter::successors(Some(header_start), |start| comment_starts_by_end.get(start).copied()).last()
}

/// Move dotted assignments from a headed parent table into a managed child
/// table. For example, introducing `[workspace.lints.rust]` must turn an
/// existing `rust.missing_docs = "warn"` under `[workspace.lints]` into the
/// bare `missing_docs = "warn"` residue that follows the new region.
#[cfg(test)]
fn adopt_dotted_child_assignments(
    text: &str,
    managed: &[HeadedTable],
    candidates: &[HeadedTable],
    boundaries: &[usize],
    protected: &[ByteRange],
) -> Option<TomlAdoption> {
    adopt_dotted_child_assignments_with_deletions(text, managed, candidates, boundaries, protected, &mut Vec::new())
}

fn adopt_dotted_child_assignments_with_deletions(
    text: &str,
    managed: &[HeadedTable],
    candidates: &[HeadedTable],
    boundaries: &[usize],
    protected: &[ByteRange],
    adopted_deletions: &mut Vec<ByteRange>,
) -> Option<TomlAdoption> {
    let [managed] = managed else {
        return None;
    };
    let (namespace, parent_path) = managed.path.split_last()?;
    let candidate = candidates
        .iter()
        // #[gamma::skip(logical.and_remove_left, tag = "timeout", reason = "accepting array tables as parents drives malformed dotted adoption through a search that exceeds the campaign budget")]
        .find(|table| !table.array_of_tables && table.path == parent_path)?;
    let fallback_end = text.len();
    let end = boundary_after(boundaries, candidate.header.start, fallback_end);
    let mut deletions = Vec::new();
    let mut residue = String::new();
    let mut parent_residue = String::new();
    let is_final_lint_namespace = namespace == "clippy" && parent_path.last().is_some_and(|segment| segment == "lints");

    for entry in &candidate.entries {
        let start = protected
            .iter()
            .filter(|range| range.start <= entry.span.start)
            .fold(entry.span.start, |start, range| start.max(range.end));
        if entry.path.first().is_none_or(|segment| segment != namespace) {
            if is_final_lint_namespace {
                parent_residue.push_str(&text[start..entry.span.end.min(end)]);
                deletions.push(ByteRange {
                    start,
                    end: entry.span.end.min(end),
                });
            }
            continue;
        }
        if entry.path.len() == 1 {
            return Some(TomlAdoption::Unrelocatable {
                table: parent_path.iter().chain(entry.path.iter()).cloned().collect::<Vec<_>>().join("."),
                tail_table: managed.path.join("."),
            });
        }
        let relative_path = &entry.path[1..];
        match managed.values.get(relative_path) {
            Some(managed_value) if *managed_value == entry.value => {}
            Some(managed_value) => {
                return Some(TomlAdoption::Conflict {
                    table: candidate.path.join("."),
                    key: candidate
                        .path
                        .iter()
                        .chain(entry.path.iter())
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("."),
                    managed: managed_value.clone(),
                    hand_written: entry.value.clone(),
                });
            }
            None => {
                let source = &text[start..entry.span.end.min(end)];
                let bare = strip_dotted_namespace(source, namespace)
                    .expect("the parsed entry starts with the namespace selected by the filter above");
                residue.push_str(&bare);
            }
        }
        deletions.push(ByteRange {
            start,
            end: entry.span.end.min(end),
        });
    }
    if !parent_residue.trim().is_empty() {
        writeln!(residue, "[{}]", parent_path.join(".")).expect("writing to a String cannot fail");
        residue.push_str(&parent_residue);
    }

    if deletions.is_empty() {
        return None;
    }

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for range in &deletions {
        out.push_str(&text[cursor..range.start]);
        cursor = range.end;
    }
    out.push_str(&text[cursor..]);
    *adopted_deletions = deletions;
    Some(TomlAdoption::Adopted {
        text: out,
        residue: tidy_residue(&residue, text_newline(text)),
    })
}

fn strip_dotted_namespace(source: &str, namespace: &str) -> Option<String> {
    // #[gamma::skip(collection.reverse_array, reason = "the bare, double-quoted and single-quoted namespace prefixes are mutually exclusive; reversing the search order finds the same prefix")]
    let prefixes = [format!("{namespace}."), format!("\"{namespace}\"."), format!("'{namespace}'.")];
    let (offset, prefix_len) = source
        .split_inclusive('\n')
        .scan(0, |offset, line| {
            let start = *offset;
            *offset += line.len();
            Some((start, line))
        })
        .find_map(|(start, line)| {
            let indentation = line.len() - line.trim_start().len();
            prefixes
                .iter()
                .find(|prefix| line[indentation..].starts_with(prefix.as_str()))
                .map(|prefix| (start + indentation, prefix.len()))
        })?;

    // #[gamma::skip(arith.sub_to_add, arith.sub_to_div, reason = "a matched prefix contains at least its dot, so division is defined; changing capacity leaves the two appended source slices unchanged")]
    let mut out = String::with_capacity(source.len() - prefix_len);
    out.push_str(&source[..offset]);
    out.push_str(&source[offset + prefix_len..]);
    Some(out)
}

/// Trim the blank lines that bounded the residue inside the table it came
/// from, leaving exactly one trailing newline when anything is left.
///
/// Only the edges are touched: a blank line the user put *between* two of their
/// own keys is theirs, and survives. The terminator restored is the one the
/// residue itself was written with, so relocating a block out of a CRLF host
/// does not leave it ending in a lone `\n`. A residue with no line break uses
/// the original host's line ending.
///
/// The trailing edge is trimmed of all whitespace, not just line breaks, so a
/// last line that ended in spaces or tabs loses them rather than being
/// re-emitted with trailing whitespace before the terminator this restores.
fn tidy_residue(residue: &str, host_newline: &str) -> String {
    let newline = if residue.contains('\n') {
        text_newline(residue)
    } else {
        host_newline
    };
    let trimmed = trim_leading_blank_lines(residue).trim_end();
    if trimmed.is_empty() {
        String::new()
    } else {
        // #[gamma::skip(arith.add_to_mul, reason = "multiplication changes a nonnegative capacity estimate only; the trimmed residue and newline are still appended unchanged")]
        let mut out = String::with_capacity(trimmed.len() + newline.len());
        out.push_str(trimmed);
        out.push_str(newline);
        out
    }
}

/// The first line ending in `text`, or LF when there is no line break.
pub(crate) fn text_newline(text: &str) -> &'static str {
    match text.as_bytes().iter().position(|byte| matches!(byte, b'\r' | b'\n')) {
        Some(at) if text.as_bytes()[at] == b'\r' && text.as_bytes().get(at + 1) == Some(&b'\n') => "\r\n",
        Some(at) if text.as_bytes()[at] == b'\r' => "\r",
        _ => "\n",
    }
}

/// What examining a TOML host for hand-written copies of a region's tables
/// found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TomlAdoption {
    /// The host declares none of the body's tables outside a managed region —
    /// or could not be parsed, and so must not be edited.
    Unchanged,
    /// `text` is the host with the adopted tables removed. `residue` is the
    /// hand-written configuration the managed body does not declare, to be
    /// re-emitted directly after the region's closing sentinel so that it stays
    /// inside the last table the region opens.
    Adopted { text: String, residue: String },
    /// A hand-written entry and a managed entry declare the same key with
    /// different values. There is no output that keeps both — TOML forbids the
    /// repeated key — and no way to choose between them, so the caller must
    /// refuse rather than write.
    Conflict {
        /// Dotted path of the table both declare.
        table: String,
        /// Dotted path of the key they disagree on.
        key: String,
        /// The value the managed region body declares.
        managed: String,
        /// The value the host declares by hand.
        hand_written: String,
    },
    /// A hand-written table carries configuration the managed body does not
    /// declare, but it is not the last table the body opens — and residue is
    /// re-emitted after the closing sentinel, where TOML would attribute it to
    /// that last table instead. Relocating it would silently move the setting
    /// into a different table, so the caller must refuse rather than write.
    Unrelocatable {
        /// Dotted path of the hand-written table whose extra entries have
        /// nowhere to go.
        table: String,
        /// Dotted path of the last table the managed body opens, which is where
        /// re-emitted residue lands.
        tail_table: String,
    },
}

/// One explicitly headed TOML table, with the byte range of its header and the
/// configuration it declares.
struct HeadedTable {
    path: Vec<String>,
    header: ByteRange,
    array_of_tables: bool,
    values: TableValues,
    entries: Vec<TableEntry>,
}

/// One key/value entry of a headed table, with the source slice that carries
/// it — including any comment lines attached above it and its trailing comment.
struct TableEntry {
    path: Vec<String>,
    value: String,
    span: ByteRange,
}

/// The configuration a TOML table declares, as canonical path/value pairs.
type TableValues = BTreeMap<Vec<String>, String>;

/// Every explicitly headed table in `text`, in document order.
///
/// Returns `None` when `text` is not valid TOML. Parsing the document rather
/// than scanning for lines that look like headers is what lets a host
/// containing a multi-line string be adopted: a bracketed line inside a `"""`
/// value is a value to the parser, and cannot be mistaken for a header.
///
/// The document is parsed immutably, because [`toml_edit::DocumentMut`]
/// discards the source spans this needs.
fn headed_tables(text: &str) -> Option<Vec<HeadedTable>> {
    let document = toml_edit::Document::parse(text).ok()?;
    let mut tables = Vec::new();
    collect_headed_tables(document.as_table(), &mut Vec::new(), text, &mut tables);
    tables.sort_by_key(|table| table.header.start);
    Some(tables)
}

/// Walk a table's children, recording every explicitly headed table and
/// recursing through the implicit ones a nested header creates.
fn collect_headed_tables(table: &Table, path: &mut Vec<String>, text: &str, out: &mut Vec<HeadedTable>) {
    for (key, item) in table {
        path.push(key.to_owned());
        match item {
            Item::Table(child) => {
                // An implicit table was never written as a header of its own —
                // `[a.b]` creates one for `a` — so it is not a candidate, but
                // its children still are.
                if !child.is_implicit()
                    && let Some(header) = child.span()
                {
                    out.push(HeadedTable {
                        path: path.clone(),
                        header: ByteRange {
                            start: header.start,
                            end: header.end,
                        },
                        array_of_tables: false,
                        values: table_values(child),
                        entries: table_entries(child, text),
                    });
                }
                collect_headed_tables(child, path, text, out);
            }
            Item::ArrayOfTables(array) => {
                for child in array {
                    let header = child
                        .span()
                        .expect("array-of-tables entries in an immutable parsed document retain their spans");
                    out.push(HeadedTable {
                        path: path.clone(),
                        header: ByteRange {
                            start: header.start,
                            end: header.end,
                        },
                        array_of_tables: true,
                        values: TableValues::new(),
                        entries: Vec::new(),
                    });
                }
            }
            Item::Value(_) | Item::None => {}
        }
        path.pop();
    }
}

/// The configuration a table declares, as canonical path/value pairs.
///
/// Descends through dotted keys so `rust.unsafe_op_in_unsafe_fn` is one entry
/// rather than a nested table, and stops at a nested *headed* table, which is
/// a candidate in its own right rather than part of this one.
fn table_values(table: &Table) -> TableValues {
    let mut values = TableValues::new();
    collect_values(table, &mut Vec::new(), &mut values);
    values
}

pub(crate) fn canonical_value(value: &toml_edit::Value) -> String {
    use toml_edit::Value;
    match value {
        Value::String(value) => format!("{:?}", value.value()),
        Value::Integer(value) => value.value().to_string(),
        Value::Float(value) => format!("{:?}", value.value()),
        Value::Boolean(value) => value.value().to_string(),
        Value::Datetime(value) => value.value().to_string(),
        Value::Array(values) => format!("[{}]", values.iter().map(canonical_value).collect::<Vec<_>>().join(", ")),
        Value::InlineTable(table) => {
            // #[gamma::skip(call_result.default, tag = "timeout", reason = "discarding canonical inline-table entries defeats ordered traversal and the mutation campaign cannot complete within its budget")]
            let sorted: BTreeMap<_, _> = table.iter().map(|(key, value)| (key, canonical_value(value))).collect();
            format!("{sorted:?}")
        }
    }
}

fn adopt_unmanaged_root_settings(text: &str, body: &str, syntax: CommentSyntax, adopted_deletions: &mut Vec<ByteRange>) -> TomlAdoption {
    let header_end = start_region_offset(text, syntax);
    let masked = mask_managed_regions(text, syntax);
    let (Ok(managed), Ok(document), Some(tables)) = (
        toml_edit::Document::parse(body),
        toml_edit::Document::parse(&masked),
        headed_tables(&masked),
    ) else {
        return TomlAdoption::Unchanged;
    };
    let values = table_values(managed.as_table());
    let mut boundaries: Vec<_> = tables.iter().map(|table| table.header.start).collect();
    // #[gamma::skip(call_result.default, tag = "timeout", reason = "discarding table boundaries makes adoption rescan the remaining document and exceed the campaign budget")]
    boundaries.extend(toml_region_ranges(text, syntax).iter().map(|range| range.start));
    boundaries.sort_unstable();
    let mut out = String::new();
    let mut cursor = 0;
    let mut adopted = false;
    let mut deletions = Vec::new();
    let fallback_end = text.len();
    for entry in table_entries(document.as_table(), &masked) {
        let Some(value) = values.get(&entry.path) else { continue };
        if *value != entry.value {
            return TomlAdoption::Conflict {
                table: "<root>".to_owned(),
                key: entry.path.join("."),
                managed: value.clone(),
                hand_written: entry.value,
            };
        }
        // The parser attaches the file header to the first assignment, but
        // adopting that assignment must not discard the header.
        let start = entry.span.start.max(header_end);
        out.push_str(&text[cursor..start]);
        cursor = entry.span.end.min(boundary_after(&boundaries, entry.span.start, fallback_end));
        deletions.push(ByteRange { start, end: cursor });
        adopted = true;
    }
    if !adopted {
        return TomlAdoption::Unchanged;
    }
    out.push_str(&text[cursor..]);
    *adopted_deletions = deletions;
    TomlAdoption::Adopted {
        text: out,
        residue: String::new(),
    }
}

fn collect_values(table: &Table, path: &mut Vec<String>, values: &mut TableValues) {
    for (key, item) in table {
        path.push(key.to_owned());
        match item {
            Item::Value(value) => {
                values.insert(path.clone(), canonical_value(value));
            }
            Item::Table(child) if child.is_dotted() => {
                collect_values(child, path, values);
            }
            _ => {}
        }
        path.pop();
    }
}

/// The top-level entries of a table, each with the source slice that carries
/// it.
///
/// An entry's slice runs from the start of its own leading trivia — the blank
/// lines and comments the parser attached to its key — to the start of the next
/// entry's, so relocating it carries its comments along and leaves nothing of
/// the next entry behind. The last entry runs to the end of the table, which
/// the caller clamps to the next header.
fn table_entries(table: &Table, text: &str) -> Vec<TableEntry> {
    let mut starts: Vec<(Vec<String>, String, usize)> = Vec::new();
    collect_entry_starts(table, text, &mut Vec::new(), &mut starts);
    starts.sort_by_key(|(_, _, start)| *start);

    let mut entries = Vec::with_capacity(starts.len());
    for index in 0..starts.len() {
        let (path, value, start) = &starts[index];
        let end = starts.get(index + 1).map_or(text.len(), |(_, _, next)| *next);
        entries.push(TableEntry {
            path: path.clone(),
            value: value.clone(),
            span: ByteRange { start: *start, end },
        });
    }
    entries
}

/// Record every assignment the table declares with the position of the
/// assignment that carries it.
///
/// Dotted assignments sharing a prefix are one dotted sub-table to the parser,
/// so descending into it is what gives each leaf its own position. Reading the
/// prefix key's position instead made every leaf beneath it start at the same
/// byte, which left all but the last of them with an empty slice — and an entry
/// whose slice is empty is deleted with its table and re-emitted as nothing.
fn collect_entry_starts(table: &Table, text: &str, path: &mut Vec<String>, out: &mut Vec<(Vec<String>, String, usize)>) {
    for (key, item) in table {
        // Iteration hands back the key as a `&str`, dropping the `Key` that
        // carries the decor and span this needs. Looking it straight back up is
        // infallible — the key came from this very table — and skipping an
        // entry that failed the lookup would silently drop the user's
        // configuration, which is the whole failure this module exists to stop.
        let (key, _) = table.get_key_value(key).expect("a key yielded by a table is present in it");
        path.push(key.get().to_owned());
        match item {
            Item::Value(value) => out.push((path.clone(), canonical_value(value), entry_start(key, text))),
            Item::Table(child) if child.is_dotted() => {
                collect_entry_starts(child, text, path, out);
            }
            _ => {}
        }
        path.pop();
    }
}

/// Where the assignment that carries `key` begins in `text`.
///
/// The parser attaches an entry's leading trivia — its blank lines and comments
/// — to the key it precedes, so that prefix is the start whenever there is one.
/// Without one the entry starts at the beginning of its own line, which for a
/// dotted assignment is several segments left of the leaf: `rust.a = 1` hands
/// back only `a`, and a slice starting there would relocate the setting without
/// the `rust.` prefix that decides which table it lands in.
fn entry_start(key: &Key, text: &str) -> usize {
    if let Some(prefix) = key.leaf_decor().prefix().and_then(RawString::span) {
        return prefix.start;
    }
    let at = key.span().map_or(0, |span| span.start);
    text[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

fn sort_boundaries(boundaries: &mut [usize]) {
    boundaries.sort_unstable();
}

/// The first boundary strictly after `start`, or `fallback` when none follows.
fn boundary_after(boundaries: &[usize], start: usize, fallback: usize) -> usize {
    boundaries.iter().copied().find(|boundary| *boundary > start).unwrap_or(fallback)
}

/// Replace every managed region's bytes with spaces, keeping the newlines and
/// therefore every byte offset in the file.
///
/// The masked copy is what the adoption parser reads. Blanking rather than
/// deleting is what keeps the spans it reports usable against the original
/// text.
fn mask_managed_regions(text: &str, syntax: CommentSyntax) -> String {
    mask_regions(text, &toml_region_ranges(text, syntax))
}

/// Blank the managed regions named in `retiring`, so what remains is the file
/// as this pass will leave it.
///
/// This is the view a TOML validity check has to take. Two managed regions can
/// legitimately declare the same key while a migration is in flight — the old
/// combined region is removed in the same pass that writes the sections
/// replacing it — so the regions this pass removes are blanked and everything
/// else is judged as written. Masking *every* other region instead would hide a
/// sibling that is staying, and two regions of the catalog declaring one table
/// would compose into a duplicate header that neither could see.
#[must_use]
#[cfg(test)]
pub fn mask_retiring_managed_regions(text: &str, syntax: CommentSyntax, retiring: &BTreeSet<String>) -> String {
    mask_retiring_ranges(text, retiring, || managed_region_ranges_with_ids(text, syntax))
}

pub(crate) fn mask_retiring_toml_regions(text: &str, syntax: CommentSyntax, retiring: &BTreeSet<String>) -> String {
    mask_retiring_ranges(text, retiring, || toml_region_ranges_with_ids(text, syntax))
}

fn mask_retiring_ranges(text: &str, retiring: &BTreeSet<String>, regions: impl FnOnce() -> Vec<(String, ByteRange)>) -> String {
    // #[gamma::skip(cond.always_false, reason = "an empty retiring set yields no ranges; mask_regions then returns the same owned input text")]
    if retiring.is_empty() {
        return text.to_owned();
    }
    let ranges: Vec<ByteRange> = regions()
        .into_iter()
        .filter_map(|(id, range)| retiring.contains(&id).then_some(range))
        .collect();
    mask_regions(text, &ranges)
}

/// The ids of the managed regions in `text`, in document order.
#[must_use]
pub fn managed_region_ids(text: &str, syntax: CommentSyntax) -> Vec<String> {
    managed_region_ranges_with_ids(text, syntax).into_iter().map(|(id, _)| id).collect()
}

pub(crate) fn toml_region_ids(text: &str, syntax: CommentSyntax) -> Vec<String> {
    toml_region_ranges_with_ids(text, syntax).into_iter().map(|(id, _)| id).collect()
}

pub(crate) fn json_region_ids(text: &str, syntax: CommentSyntax) -> Vec<String> {
    region_ranges_in_lines(text, syntax, json_comment_lines(text))
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn mask_regions(text: &str, ranges: &[ByteRange]) -> String {
    // #[gamma::skip(cond.always_false, reason = "with no ranges the loop does nothing and the final append copies the complete input text")]
    if ranges.is_empty() {
        return text.to_owned();
    }
    // Copied through as text rather than mutated as bytes, so the result is
    // valid UTF-8 by construction and no fallible conversion is needed. Every
    // masked byte becomes a one-byte space and the line breaks are kept, so the
    // copy has the same length as the original and every offset still lands on
    // the same character.
    let mut masked = String::with_capacity(text.len());
    let mut cursor = 0;
    for range in ranges {
        masked.push_str(&text[cursor..range.start]);
        for byte in text[range.start..range.end].bytes() {
            masked.push(if byte == b'\n' || byte == b'\r' { char::from(byte) } else { ' ' });
        }
        cursor = range.end;
    }
    masked.push_str(&text[cursor..]);
    masked
}

/// Byte ranges of the managed regions in `text`, from opening sentinel line to
/// closing sentinel line inclusive.
fn toml_region_ranges(text: &str, syntax: CommentSyntax) -> Vec<ByteRange> {
    toml_region_ranges_with_ids(text, syntax)
        .into_iter()
        .map(|(_, range)| range)
        .collect()
}

/// Lexical sentinel pairs, independent of the host format.
fn managed_region_ranges_with_ids(text: &str, syntax: CommentSyntax) -> Vec<(String, ByteRange)> {
    if syntax == CommentSyntax::Xml {
        region_ranges_in_lines(text, syntax, xml_comment_lines(text).into_iter())
    } else {
        region_ranges_in_lines(text, syntax, iterate_lines(text))
    }
}

fn toml_region_ranges_with_ids(text: &str, syntax: CommentSyntax) -> Vec<(String, ByteRange)> {
    region_ranges_in_lines(text, syntax, toml_comment_lines(text))
}

fn region_ranges_in_lines(text: &str, syntax: CommentSyntax, lines: impl Iterator<Item = ByteRange>) -> Vec<(String, ByteRange)> {
    let mut ranges = Vec::new();
    let mut start = None;
    for line in lines {
        let trimmed = text[line.start..line.end].trim();
        if let Some(id) = syntax.marker_id(trimmed, true) {
            start.get_or_insert_with(|| (id.to_owned(), line.start));
        } else if let Some(closing_id) = syntax.marker_id(trimmed, false)
            && start.as_ref().is_some_and(|(id, _)| id == closing_id)
            && let Some((id, open_at)) = start.take()
        {
            ranges.push((
                id,
                ByteRange {
                    start: open_at,
                    end: line.end,
                },
            ));
        }
    }
    ranges
}

/// Drop leading blank lines, so relocated residue does not carry the gap that
/// separated it from the header it used to sit under.
fn trim_leading_blank_lines(text: &str) -> &str {
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start_matches(is_horizontal_whitespace);
        // #[gamma::skip(literal.str_to_empty, tag = "timeout", reason = "an empty line-ending probe prevents the iterator from finding a terminating boundary and exceeds the campaign budget")]
        match trimmed.strip_prefix('\n').or_else(|| trimmed.strip_prefix("\r\n")) {
            Some(next) => rest = next,
            None => return rest,
        }
    }
}

struct LineIter<'a> {
    text: &'a str,
    pos: usize,
}

impl Iterator for LineIter<'_> {
    type Item = ByteRange;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.text.len() {
            return None;
        }
        let start = self.pos;
        let rest = &self.text[start..];
        let end = match rest.as_bytes().iter().position(|byte| matches!(byte, b'\r' | b'\n')) {
            Some(i) if rest.as_bytes()[i] == b'\r' && rest.as_bytes().get(i + 1) == Some(&b'\n') => start + i + 2,
            Some(i) => start + i + 1,
            None => self.text.len(),
        };
        // Progress guard: every yielded line must strictly advance `pos`.
        // Catches infinite-loop regressions (and infinite-loop mutants
        // generated by `cargo mutants` against the arithmetic / comparison
        // operators above) in debug builds.
        debug_assert!(end > start, "LineIter::next must make progress");
        // #[gamma::skip(assign_value.default, stmt.delete_assign, tag = "timeout", reason = "without advancing pos, LineIter repeats the same range forever and necessarily times out")]
        self.pos = end;
        Some(ByteRange { start, end })
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use toml_edit::{Document, Value};

    use super::*;

    #[test]
    fn json_scan_distinguishes_comment_delimiters_and_quoted_escapes() {
        for text in [
            "\"\"",
            "'x'",
            "// a \" quoted comment\n",
            "// a ' quoted comment\r\n",
            "/* comment */",
            "/**/",
            "\"escaped\\\"quote\"",
            "\"escaped\\\\backslash\"",
            "// comment\n\"closed\"",
        ] {
            super::validate_json_comment_scan(text).unwrap_or_else(|error| panic!("{text:?}: {error}"));
        }
        for text in ["/*/", "/* unterminated", "/ * \"", "// comment\n\"", "// comment\r\"", "\"\\\""] {
            let error = super::validate_json_comment_scan(text).unwrap_err();
            let expected = if text.starts_with("/*") {
                "JSON-like host contains an unterminated block comment; close it before managing regions"
            } else {
                "JSON-like host contains an unterminated quoted string; close it before managing regions"
            };
            assert_eq!(error.to_string(), expected, "{text:?}");
        }
        let text = "/*/\n// hidden\n*/\n// visible\n";
        assert_eq!(
            super::json_comment_lines(text)
                .map(|range| &text[range.start..range.end])
                .collect::<Vec<_>>(),
            ["// visible\n"]
        );
    }

    #[test]
    fn carriage_return_alone_is_a_complete_region_separator() {
        for (text, expected) in [
            ("repository-owned\r", "repository-owned\r\r"),
            ("repository-owned\r\r", "repository-owned\r\r"),
            ("repository-ownedx", "repository-ownedx\r\r"),
            ("repository-owned\0", "repository-owned\0\r\r"),
        ] {
            let mut output = text.to_owned();
            super::separate_region(&mut output, "\r");
            assert_eq!(output, expected, "{text:?}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native 60-level TOML nesting fixture; small array-region removal and byte-boundary cases remain interpreted"
    )]
    fn removing_a_deeply_nested_array_region_preserves_adjacent_blank_lines() {
        // Representative deep input, not a parser or traversal limit.
        let table = format!("[{}leaf]\n", "nested.".repeat(60));
        let source = format!("{table}values = [\n# >>> anvil-managed: x\n1,\n# <<< anvil-managed: x\n\n]\n");
        toml_edit::Document::parse(source.as_str()).unwrap();
        assert_eq!(
            remove_toml_region(&source, "x", CommentSyntax::Hash).unwrap(),
            format!("{table}values = [\n\n]\n")
        );
    }

    #[test]
    fn an_unpaired_marker_inside_xml_cdata_does_not_require_repair() {
        let text = "<root><![CDATA[\n<!-- >>> anvil-managed: survivor -->\n]]></root>\n";
        assert_eq!(
            repair_markers(text, "survivor", CommentSyntax::Xml),
            MarkerRepair::Repaired(text.to_owned())
        );
    }

    #[test]
    fn dotted_child_adoption_reports_the_exact_deleted_source_ranges() {
        let text = "[workspace.lints]\nrust.unsafe_code = \"forbid\"\n";
        let managed = headed_tables("[workspace.lints.rust]\nunsafe_code = \"forbid\"\n").unwrap();
        let candidates = headed_tables(text).unwrap();
        let boundaries = adoption_boundaries(&candidates, &[]);
        let mut deletions = Vec::new();
        let result = adopt_dotted_child_assignments_with_deletions(text, &managed, &candidates, &boundaries, &[], &mut deletions);
        assert!(matches!(result, Some(TomlAdoption::Adopted { .. })));
        assert_eq!(
            deletions,
            [ByteRange {
                start: "[workspace.lints]\n".len(),
                end: text.len(),
            }]
        );
    }

    #[test]
    fn survivor_raw_markers_and_xml_ranges_use_their_distinct_scanners() {
        for syntax in [CommentSyntax::Hash, CommentSyntax::SlashSlash, CommentSyntax::Xml] {
            let opener = syntax.marker("survivor", true);
            let closer = syntax.marker("survivor", false);
            assert!(raw_marker_line_present(&format!("  {opener}\n"), "survivor", syntax));
            assert!(raw_marker_line_present(&format!("{closer}\n"), "survivor", syntax));
            assert!(!raw_marker_line_present("ordinary text\n", "survivor", syntax));
            assert!(!raw_marker_line_present(&opener, "other", syntax));
        }
        let text = "<root>\n<!-- >>> anvil-managed: survivor -->\n<body />\n<!-- <<< anvil-managed: survivor -->\n</root>\n";
        assert_eq!(
            managed_region_ranges_with_ids(text, CommentSyntax::Xml),
            [(
                "survivor".to_owned(),
                ByteRange {
                    start: text.find("<!-- >>>").unwrap(),
                    end: text.find("</root>").unwrap(),
                }
            )]
        );
        let cdata =
            "<root>\n<![CDATA[\n<!-- >>> anvil-managed: survivor -->\n<body />\n<!-- <<< anvil-managed: survivor -->\n]]>\n</root>\n";
        assert_eq!(managed_region_ranges_with_ids(cdata, CommentSyntax::Xml).len(), 0);
        assert_eq!(
            repair_markers(cdata, "survivor", CommentSyntax::Xml),
            MarkerRepair::Repaired(cdata.to_owned())
        );
        assert!(CommentSyntax::Xml.is_header_comment("<!-- user guidance -->"));
        assert!(!CommentSyntax::Xml.is_header_comment("<!-- user guidance"));
    }

    #[test]
    fn survivor_xml_bounds_and_errors_preserve_nested_and_qualified_names() {
        for text in ["</r>", "</r>\n", "  </r>\r\n", "  </r>  \n"] {
            let start = text.find("</r>").unwrap();
            assert_eq!(complete_line_start(text, start..start + 4), Some(0), "{text:?}");
        }
        for text in ["</r>x", "</r>\0", "prefix </r>", "</r><!-- trailing -->"] {
            let start = text.find("</r>").unwrap();
            assert_eq!(complete_line_start(text, start..start + 4), None, "{text:?}");
        }
        assert_eq!(
            xml_document_root("<a:r><b:r></a:r>").unwrap_err(),
            "the XML host closes `a:r` while `b:r` is still open"
        );
        assert_eq!(
            xml_document_root("<outer><middle><inner>").unwrap_err(),
            "the XML host has no closing element for `inner`"
        );
        let text = "<outer>\n<inner>\n</inner>\n</outer>";
        let bounds = xml_document_root(text).unwrap().unwrap();
        assert_eq!(bounds.opening_end, "<outer>".len());
        assert_eq!(bounds.closing_start, text.find("</outer>").unwrap());
        assert_eq!(bounds.closing_line_start, Some(text.find("</outer>").unwrap()));
    }
    const SYN: CommentSyntax = CommentSyntax::Hash;

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn dotted_root_setting_conflicts_report_the_full_key_path() {
        let adoption = adopt_unmanaged_toml_tables("settings.feature = true\n", "settings.feature = false\n", SYN);

        let TomlAdoption::Conflict {
            table,
            key,
            managed,
            hand_written,
        } = adoption
        else {
            panic!("a different dotted setting must be reported as a conflict: {adoption:?}");
        };

        assert_eq!(table, "<root>");
        assert_eq!(key, "settings.feature");
        assert_eq!(managed, "false");
        assert_eq!(hand_written, "true");
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn nonempty_legacy_bodies_without_the_parent_header_stay_masked() {
        let text = "# >>> anvil-managed: anvil-lints\nunrelated = \"not a parent header\"\n# <<< anvil-managed: anvil-lints\n";
        assert_eq!(mask_legacy_lint_region_to_header(text, SYN), mask_managed_regions(text, SYN));
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn lint_placement_uses_the_earliest_legacy_region_or_exact_eof() {
        let text = concat!(
            "# >>> anvil-managed: anvil-lints\n[lints]\n# <<< anvil-managed: anvil-lints\n",
            "# >>> anvil-managed: anvil-workspace-lints\n[workspace.lints]\n# <<< anvil-managed: anvil-workspace-lints\n",
        );
        assert_eq!(lint_region_placement("anvil-rust-lints", Some(text)), Some(RegionPlacement::At(0)));
        let plain = "root = 1\n";
        assert_eq!(
            lint_region_placement("anvil-rust-lints", Some(plain)),
            Some(RegionPlacement::At(plain.len()))
        );
    }

    #[test]
    fn separators_preserve_exact_region_bytes_for_every_placement() {
        let rendered = "# >>> anvil-managed: fixture\nx = 1\n# <<< anvil-managed: fixture\n";
        assert_eq!(
            upsert_region("user = 2", "fixture", "x = 1", SYN).expect("valid host"),
            format!("user = 2\n\n{rendered}")
        );
        assert_eq!(
            upsert_region_with_placement("# header", "fixture", "x = 1", SYN, RegionPlacement::Start).expect("valid host"),
            format!("# header\n\n{rendered}")
        );
        assert_eq!(
            upsert_region_with_placement("before\nafter", "fixture", "x = 1", SYN, RegionPlacement::At(7))
                .expect("line-boundary insertion"),
            format!("before\n\n{rendered}\nafter")
        );
    }

    #[test]
    fn allocation_estimates_do_not_restrict_short_residue_or_long_insertions() {
        assert_eq!(tidy_residue("x", "\r\n"), "x\r\n");
        let text = "# >>> anvil-managed: fixture\n# <<< anvil-managed: fixture\n";
        let extra = "retained = 1\n".repeat(100);
        assert_eq!(
            insert_after_region(text, "fixture", &extra, SYN).expect("large residue is valid"),
            format!("{text}{extra}")
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn root_adoption_keeps_headers_and_no_match_is_observably_unchanged() {
        assert_eq!(
            adopted_text("# keep\nroot = 1\n[package]\nname = \"fixture\"\n", "root = 1\n"),
            "# keep\n[package]\nname = \"fixture\"\n"
        );
        assert!(matches!(
            adopt_unmanaged_toml_tables("other = 2\n", "root = 1\n", SYN),
            TomlAdoption::Unchanged
        ));
    }

    #[test]
    fn line_endings_are_carriage_return_and_line_feed_only() {
        assert!(is_line_ending('\r'));
        assert!(is_line_ending('\n'));
        assert!(!is_line_ending(' '));
        assert!(!is_line_ending('\t'));
    }

    /// The host text adoption produces, for the cases that expect no residue.
    ///
    /// Asserting the residue is empty here rather than discarding it keeps
    /// these tests honest: a change that started keeping hand-written entries
    /// would otherwise pass unnoticed.
    fn adopted_text(text: &str, body: &str) -> String {
        match adopt_unmanaged_toml_tables(text, body, SYN) {
            TomlAdoption::Unchanged => text.to_owned(),
            TomlAdoption::Adopted { text, residue } => {
                assert_eq!(residue, "", "unexpected residue kept from the hand-written table");
                text
            }
            TomlAdoption::Conflict { table, key, .. } => panic!("unexpected conflict on `{key}` in `[{table}]`"),
            TomlAdoption::Unrelocatable { table, tail_table } => {
                panic!("unexpected refusal to relocate `[{table}]` past `[{tail_table}]`")
            }
        }
    }

    /// The host text and the residue adoption kept, for the cases that expect
    /// hand-written entries to survive.
    fn adopted_with_residue(text: &str, body: &str) -> (String, String) {
        match adopt_unmanaged_toml_tables(text, body, SYN) {
            TomlAdoption::Adopted { text, residue } => (text, residue),
            other => panic!("expected the table to be adopted, got {other:?}"),
        }
    }

    #[test]
    fn missing_region_returns_none() {
        assert_eq!(find_region("user content\n", "anvil-x", SYN).unwrap(), None);
    }

    /// The line-oriented scanner could not read a multi-line string — its quote
    /// state does not survive the line break — so adoption used to decline for
    /// the whole host whenever one appeared anywhere in it, disabling the
    /// feature rather than handling the case. The parser has no such trouble.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_multi_line_string_no_longer_defeats_adoption() {
        let text = "[lints]\nworkspace = true\n\n[package]\ndescription = \"\"\"\nnote # not a comment\n\"\"\"\n";
        let adopted = adopted_text(text, "[lints]\nworkspace = true\n");

        assert_eq!(
            adopted, "[package]\ndescription = \"\"\"\nnote # not a comment\n\"\"\"\n",
            "the adoptable table is taken and the string is left alone:\n{adopted}"
        );
    }

    /// A bracketed line *inside* a multi-line string is a value, not a table
    /// header. Reading it as one would start dropping in the middle of the
    /// user's string and remove part of a user-authored value.
    #[test]
    fn a_bracketed_line_inside_a_multi_line_string_is_not_a_table_header() {
        let text = "[package]\ndescription = \"\"\"\n[lints]\nworkspace = true\n\"\"\"\n";
        let adopted = adopted_text(text, "[lints]\nworkspace = true\n");

        assert_eq!(adopted, text, "the string's content is left intact:\n{adopted}");
    }

    /// A single-line basic string uses a different delimiter run and must
    /// not be mistaken for a multi-line one, or ordinary adoption would stop
    /// working wherever a quoted value appears.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn an_ordinary_quoted_value_still_permits_adoption() {
        let text = "[advisories]\nyanked = \"deny\"\n";
        let adopted = adopted_text(text, "[advisories]\nyanked = \"deny\"\n");

        assert_eq!(adopted, "", "the table is still adopted:\n{adopted}");
    }

    /// A value differing only inside a quoted `#` is a genuine disagreement,
    /// not a comment to be stripped. Treating the `#` as a comment would
    /// truncate both values to the same prefix and adopt — that is, delete —
    /// a table that declares something else.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_quoted_hash_keeps_two_differing_values_distinct() {
        let adoption = adopt_unmanaged_toml_tables("[advisories]\nignore = [\"a#b\"]\n", "[advisories]\nignore = [\"a#c\"]\n", SYN);

        assert_eq!(
            adoption,
            TomlAdoption::Conflict {
                table: "advisories".to_owned(),
                key: "ignore".to_owned(),
                managed: "[\"a#c\"]".to_owned(),
                hand_written: "[\"a#b\"]".to_owned(),
            },
            "the disagreement is reported rather than resolved"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn adoption_compares_parsed_values_not_their_source_notation() {
        let body = "[settings]\nvalues = [1, 2]\npolicy = { a = true, b = \"a#b\" }\ncount = 1000\n";
        let text = "[settings]\ncount=1_000 # our policy\npolicy={b='a#b',a=true}\nvalues=[ 1,\n 2, ]\nkeep = 'ours'\n";
        let TomlAdoption::Adopted { text, residue } = adopt_unmanaged_toml_tables(text, body, CommentSyntax::Hash) else {
            panic!("equivalent parsed values should be emitted once");
        };
        assert_eq!(text.trim().len(), 0);
        assert_eq!(residue, "keep = 'ours'\n");
        let parsed = format!("{body}{residue}").parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(parsed["settings"]["keep"].as_str(), Some("ours"));
    }

    /// The defect behind issue #148: a hand-written table carrying
    /// configuration the managed body does not declare cannot simply be
    /// deleted, and appending the region beside it produces two identical
    /// headers, which TOML rejects. The hand-written entry is kept and handed
    /// back for the caller to re-emit after the region, inside the table the
    /// region opens.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_hand_written_entry_the_body_does_not_declare_is_kept_as_residue() {
        let text = "[advisories]\nignore = [\"RUSTSEC-9999-0001\"]\n";
        let (adopted, residue) = adopted_with_residue(text, "[advisories]\nyanked = \"deny\"\n");

        assert_eq!(adopted, "", "the hand-written header is adopted:\n{adopted}");
        assert_eq!(residue, "ignore = [\"RUSTSEC-9999-0001\"]\n", "the user's entry survives");
    }

    /// Residue is carried across as its original source slice, so the comments
    /// a user wrote to explain a setting travel with the setting. Rebuilding it
    /// from parsed values would silently discard the reasoning and leave a bare
    /// key behind.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn residue_keeps_the_comments_written_around_it() {
        let text = "[advisories]\nyanked = \"deny\"\n# waiting on upstream\nignore = [\"RUSTSEC-9999-0001\"] # ours\n";
        let (_, residue) = adopted_with_residue(text, "[advisories]\nyanked = \"deny\"\n");

        assert_eq!(
            residue, "# waiting on upstream\nignore = [\"RUSTSEC-9999-0001\"] # ours\n",
            "both the leading and the trailing comment travel with the entry"
        );
    }

    /// Residue stops at the table it came from. An entry belonging to a later
    /// table must not be dragged along, or it would silently change meaning:
    /// relocated under the region's header it becomes a setting of a different
    /// table entirely.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn residue_does_not_reach_past_the_adopted_table() {
        let text = "[advisories]\nignore = [\"X\"]\n\n[bans]\nmultiple-versions = \"warn\"\n";
        let (adopted, residue) = adopted_with_residue(text, "[advisories]\nyanked = \"deny\"\n");

        assert_eq!(residue, "ignore = [\"X\"]\n", "only the adopted table's entry is taken");
        assert_eq!(
            adopted, "[bans]\nmultiple-versions = \"warn\"\n",
            "the following table is left where it is:\n{adopted}"
        );
    }

    /// hand-written `workspace=true` declares exactly what the rendered
    /// `workspace = true` does, and TOML does not care about the spacing. A
    /// source-text comparison judged them different, declined adoption, and
    /// appended the duplicate header this module exists to remove.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn spacing_around_the_assignment_does_not_defeat_adoption() {
        let adopted = adopted_text("[lints]\nworkspace=true\n", "[lints]\nworkspace = true\n");

        assert_eq!(adopted, "", "the table is adopted despite the spacing:\n{adopted}");
    }

    /// Entry order is not configuration either. Two tables listing the same
    /// settings in a different order are the same table to TOML, so adoption
    /// must not turn the ordering into a duplicate header.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn entry_order_does_not_defeat_adoption() {
        let text = "[advisories]\nyanked = \"deny\"\nunmaintained = \"warn\"\n";
        let adopted = adopted_text(text, "[advisories]\nunmaintained = \"warn\"\nyanked = \"deny\"\n");

        assert_eq!(adopted, "", "the table is adopted despite the order:\n{adopted}");
    }

    /// `["a.b"]` is one table whose name contains a dot; `[a.b]` is table `b`
    /// nested in table `a`. Reducing a header to a joined string would
    /// make them compare equal and delete a table the body never declared,
    /// which is why the path is compared as segments.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_quoted_dotted_key_is_not_a_nested_path() {
        let text = "[\"a.b\"]\nx = 1\n";
        let adopted = adopted_text(text, "[a.b]\nx = 1\n");

        assert_eq!(adopted, text, "the differently-named table is preserved:\n{adopted}");
    }

    /// `[bin]` beside `[[bin]]` is not a file TOML accepts at all — the second
    /// header is a duplicate key — so the parser cannot read it and adoption
    /// declines. That is the safe answer: the array element is never deleted,
    /// which is what the exclusion exists to guarantee. The line scanner this
    /// replaced did read such a file, and had to carry the array-of-tables
    /// exclusion into the rewrite to avoid deleting the element.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn an_array_of_tables_survives_a_table_sharing_its_name() {
        let text = "[bin]\nname = \"x\"\n\n[[bin]]\nname = \"x\"\n";
        let adopted = adopted_text(text, "[bin]\nname = \"x\"\n");

        assert_eq!(adopted, text, "the array element survives:\n{adopted}");
    }

    /// A trailing comment on a key line carries no configuration, so it must
    /// not defeat the key comparison. If it did, the hand-written table would
    /// be judged un-adoptable and the duplicate header would be appended --
    /// which is precisely the unparseable manifest this module exists to
    /// prevent.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_key_line_with_a_trailing_comment_is_still_adoptable() {
        let text = "[lints]\nworkspace = true # our policy\n";
        let adopted = adopted_text(text, "[lints]\nworkspace = true\n");

        assert_eq!(adopted, "", "the hand-written table is adopted whole:\n{adopted}");
    }

    /// A `#` inside a quoted value is data, not a comment. Stripping it would
    /// truncate the value and could make two genuinely different keys compare
    /// equal, adopting -- and therefore deleting -- a table that differs.
    #[test]
    fn a_hash_inside_a_quoted_value_is_not_treated_as_a_comment() {
        let adoption = adopt_unmanaged_toml_tables(
            "[advisories]\nignore = [\"RUSTSEC-1#1\"]\n",
            "[advisories]\nignore = [\"RUSTSEC-2#2\"]\n",
            SYN,
        );

        assert!(
            matches!(adoption, TomlAdoption::Conflict { ref key, .. } if key == "ignore"),
            "differing quoted values are a conflict, not a match: {adoption:?}"
        );
    }

    /// TOML allows an array-of-tables header to repeat, so a second `[[bin]]`
    /// is not a duplicate and there is no parse failure to fix. Treating one
    /// as an ordinary table would let adoption delete a genuine array element.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn an_array_of_tables_is_never_adopted() {
        let text = "[[bin]]\nname = \"a\"\n\n[[bin]]\nname = \"b\"\n";
        let adopted = adopted_text(text, "[[bin]]\nname = \"a\"\n");

        assert_eq!(adopted, text, "every array element survives:\n{adopted}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn adoption_continues_after_an_array_of_tables() {
        let text = "[[bin]]\nname = \"a\"\n\n[lints]\nworkspace = true\n";
        let adopted = adopted_text(text, "[lints]\nworkspace = true\n");

        assert_eq!(
            adopted, "[[bin]]\nname = \"a\"\n\n",
            "the later ordinary table is still adopted:\n{adopted}"
        );
    }

    /// An array-of-tables header still marks a table boundary even though it
    /// can never be adopted. Were it not treated as one, the keys beneath it
    /// would be attributed to the table above, making that table look like it
    /// carried extra user keys and silently defeating adoption.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn an_array_of_tables_bounds_the_table_above_it() {
        let text = "[lints]\nworkspace = true\n\n[[bin]]\nname = \"a\"\n";
        let adopted = adopted_text(text, "[lints]\nworkspace = true\n");

        assert_eq!(
            adopted, "[[bin]]\nname = \"a\"\n",
            "[lints] is adopted, the array is not:\n{adopted}"
        );
    }

    /// An adopted table's body ends where a managed region begins. If the
    /// skip were allowed to survive that boundary it would swallow whatever
    /// follows the region's closing sentinel, up to the next table header --
    /// silently deleting user content that adoption never examined.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn adoption_stops_at_a_managed_region_that_follows_the_adopted_table() {
        let text = "[lints]\nworkspace = true\n\n\
                    # >>> anvil-managed: other\n\
                    other = true\n\
                    # <<< anvil-managed: other\n\
                    # a user comment\n";
        let adopted = adopted_text(text, "[lints]\nworkspace = true\n");

        assert!(
            adopted.contains("# a user comment"),
            "content after the region survives:\n{adopted}"
        );
    }

    /// A whole-line element of a multi-line array has the shape of a table
    /// header. Reading it as one splits the table it belongs to: the lines
    /// above it lose the rest of the array, no longer parse, and the table is
    /// dropped from the candidates -- leaving the duplicate this exists to
    /// remove.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn an_array_element_on_its_own_line_is_not_a_table_header() {
        let text = "[lints]\nworkspace = true\npairs = [\n  [1, 2]\n]\n";
        let adopted = adopted_text(text, text);

        assert_eq!(adopted, "", "the table is adopted whole:\n{adopted}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn adoption_preserves_an_existing_managed_region() {
        let text = "[lints]\nworkspace = true\n\n\
                    # >>> anvil-managed: existing\n\
                    [lints]\n\
                    workspace = true\n\
                    # <<< anvil-managed: existing\n";
        let adopted = adopted_text(text, "[lints]\nworkspace = true\n");

        assert!(adopted.starts_with("# >>> anvil-managed: existing"));
        assert!(adopted.contains("[lints]\nworkspace = true\n# <<< anvil-managed: existing"));
    }

    /// A table inside an existing managed region is the region's, not a
    /// candidate. Were its lines read as though they were the user's, the
    /// region's own copy would supply the coverage the hand-written table
    /// lacks, and the extra key beneath the hand-written header would be
    /// deleted as part of a duplicate it never was.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_table_inside_a_managed_region_does_not_make_an_unmanaged_one_adoptable() {
        let text = "[lints]\nworkspace = true\nrust.unsafe_code = \"forbid\"\n\n\
                    # >>> anvil-managed: existing\n\
                    [lints]\n\
                    workspace = true\n\
                    # <<< anvil-managed: existing\n";
        let (adopted, residue) = adopted_with_residue(text, "[lints]\nworkspace = true\n");

        assert_eq!(
            residue, "rust.unsafe_code = \"forbid\"\n",
            "the unmanaged-only key is kept, not deleted"
        );
        assert!(
            adopted.contains("# >>> anvil-managed: existing"),
            "the existing region survives:\n{adopted}"
        );
    }

    /// Two dotted assignments sharing a prefix are one dotted sub-table to the
    /// parser, which hands the whole sub-table back under a single key. Reading
    /// that key's position as the position of every leaf beneath it gave the
    /// first leaf an empty source slice, so a hand-written setting was deleted
    /// with the table it sat in and no residue was kept for it.
    #[test]
    fn each_dotted_assignment_keeps_its_own_source_slice() {
        let text = "[lints]\nrust.a_custom = \"warn\"\nrust.unsafe_op_in_unsafe_fn = \"warn\"\n";
        let (adopted, residue) = adopted_with_residue(text, "[lints]\nrust.unsafe_op_in_unsafe_fn = \"warn\"\n");

        assert_eq!(adopted, "", "the hand-written header is adopted:\n{adopted}");
        assert_eq!(
            residue, "rust.a_custom = \"warn\"\n",
            "the unmanaged dotted assignment survives with its own prefix"
        );
    }

    /// The managed leaf may be written first, so the survivor is the *last* of
    /// the group. Its slice must still stop at the end of its own line rather
    /// than running to the next header, or the residue would swallow whatever
    /// the user wrote after it.
    #[test]
    fn a_dotted_assignment_after_a_managed_one_keeps_its_own_slice() {
        let text = "[lints]\nrust.unsafe_op_in_unsafe_fn = \"warn\"\nrust.a_custom = \"warn\"\n\n[bans]\nx = 1\n";
        let (adopted, residue) = adopted_with_residue(text, "[lints]\nrust.unsafe_op_in_unsafe_fn = \"warn\"\n");

        assert_eq!(residue, "rust.a_custom = \"warn\"\n", "only the unmanaged assignment is kept");
        assert_eq!(adopted, "[bans]\nx = 1\n", "the following table is left alone:\n{adopted}");
    }

    /// Residue is re-emitted after the region's closing sentinel, so TOML reads
    /// it as part of the LAST table the body opens. A body that opens more than
    /// one table therefore cannot relocate an earlier table's extras — doing so
    /// silently turns a `[Hunspell]` setting into a `[Hunspell.quirks]` one,
    /// which still parses and is never read. Refusing is the only answer that
    /// keeps the setting meaning what it says.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn residue_that_would_land_in_another_table_is_refused() {
        let text = "[Hunspell]\nlang = \"en_US\"\ntransform_regex = [\"^'\"]\n";
        let adoption = adopt_unmanaged_toml_tables(
            text,
            "[Hunspell]\nlang = \"en_US\"\n\n[Hunspell.quirks]\nallow_concatenation = true\n",
            SYN,
        );

        assert_eq!(
            adoption,
            TomlAdoption::Unrelocatable {
                table: "Hunspell".to_owned(),
                tail_table: "Hunspell.quirks".to_owned(),
            },
            "the setting is not quietly moved into the trailing table"
        );
    }

    /// The refusal is about where residue *lands*, not about how many tables the
    /// body opens: extras belonging to the last table are still relocatable, and
    /// a multi-table body that produces no residue at all still adopts.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn residue_from_the_body_s_last_table_is_still_relocated() {
        let body = "[Hunspell]\nlang = \"en_US\"\n\n[Hunspell.quirks]\nallow_concatenation = true\n";
        let text = "[Hunspell]\nlang = \"en_US\"\n\n[Hunspell.quirks]\nallow_concatenation = true\ntransform_regex = [\"^'\"]\n";
        let (adopted, residue) = adopted_with_residue(text, body);

        assert_eq!(adopted, "", "both hand-written headers are adopted:\n{adopted}");
        assert_eq!(
            residue, "transform_regex = [\"^'\"]\n",
            "the extra setting of the trailing table travels with it"
        );
    }

    /// A dotted assignment with no comment above it is located by the start of
    /// its own line, which is one byte past the newline that ends the line
    /// before. Starting *at* that newline instead drags a blank line into the
    /// residue — invisible at the edges, where the residue is trimmed, but not
    /// between two kept entries.
    #[test]
    fn a_relocated_assignment_starts_after_the_preceding_newline() {
        let text = "[lints]\nrust.a = 1\n# managed below\nrust.b = 2\nrust.c = 3\n";
        let (_, residue) = adopted_with_residue(text, "[lints]\nrust.b = 2\n");

        assert_eq!(
            residue, "rust.a = 1\nrust.c = 3\n",
            "no blank line is introduced between the kept assignments"
        );
    }

    /// Two tables under one parent are different tables. Comparing only the
    /// first segment of a dotted header would make `[workspace.lints]` and
    /// `[workspace.package]` collide, and adoption would delete a table the
    /// managed body never declared.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_dotted_header_is_compared_past_its_first_segment() {
        let text = "[workspace.package]\nedition = \"2024\"\n";
        let adopted = adopted_text(text, "[workspace.lints]\nedition = \"2024\"\n");

        assert_eq!(adopted, text, "the differently-named table is preserved:\n{adopted}");
    }

    #[test]
    fn finds_region_with_body() {
        let text = "before\n\
                    # >>> anvil-managed: anvil-x\n\
                    body line 1\n\
                    body line 2\n\
                    # <<< anvil-managed: anvil-x\n\
                    after\n";
        let region = find_region(text, "anvil-x", SYN).unwrap().unwrap();
        assert_eq!(region.body_str(), "body line 1\nbody line 2\n");
        assert!(!region.is_empty());
    }

    #[test]
    fn finds_empty_region() {
        let text = "\
            # >>> anvil-managed: anvil-x\n\
            # <<< anvil-managed: anvil-x\n";
        let region = find_region(text, "anvil-x", SYN).unwrap().unwrap();
        assert_eq!(region.body_str(), "");
        assert!(region.is_empty());
    }

    #[test]
    fn region_with_only_whitespace_is_empty() {
        let text = "\
            # >>> anvil-managed: anvil-x\n\
            \n\
            \t\n\
            # <<< anvil-managed: anvil-x\n";
        let region = find_region(text, "anvil-x", SYN).unwrap().unwrap();
        assert!(region.is_empty());
    }

    #[test]
    fn duplicate_opener_errors() {
        let text = "\
            # >>> anvil-managed: x\n\
            # >>> anvil-managed: x\n\
            # <<< anvil-managed: x\n";
        let err = find_region(text, "x", SYN).unwrap_err();
        assert!(err.to_string().contains("duplicate opening sentinel"));
    }

    #[test]
    fn unterminated_region_errors() {
        let text = "# >>> anvil-managed: x\nbody\n";
        let err = find_region(text, "x", SYN).unwrap_err();
        assert!(err.to_string().contains("no closing sentinel"));
    }

    #[test]
    fn closer_before_opener_errors() {
        let text = "# <<< anvil-managed: x\n# >>> anvil-managed: x\n";
        let err = find_region(text, "x", SYN).unwrap_err();
        assert!(err.to_string().contains("before its opener"));
    }

    #[test]
    fn upsert_replaces_existing_body() {
        let text = "before\n\
                    # >>> anvil-managed: x\n\
                    old body\n\
                    # <<< anvil-managed: x\n\
                    after\n";
        let new = upsert_region(text, "x", "new body line 1\nnew body line 2\n", SYN).unwrap();
        assert!(new.contains("new body line 1"));
        assert!(!new.contains("old body"));
        // User content outside the region is preserved byte-for-byte.
        assert!(new.starts_with("before\n"));
        assert!(new.ends_with("after\n"));
    }

    #[test]
    fn upsert_appends_when_absent() {
        let text = "user file\n";
        let new = upsert_region(text, "x", "body\n", SYN).unwrap();
        assert!(new.starts_with("user file\n"));
        assert!(new.contains("# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n"));
    }

    #[test]
    fn upsert_appends_with_exactly_one_blank_separator() {
        // Text ends with single \n: must add one extra blank line so there is
        // exactly one blank line between user content and the sentinel.
        let text = "user file\n";
        let new = upsert_region(text, "x", "body\n", SYN).unwrap();
        assert_eq!(new, "user file\n\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n");
    }

    #[test]
    fn upsert_does_not_add_extra_blank_when_text_ends_with_double_newline() {
        // Catches mutation of the `&&` in `!ends_with("\n\n") && !is_empty()`:
        // if flipped to `||`, an extra blank line would be inserted here.
        let text = "user file\n\n";
        let new = upsert_region(text, "x", "body\n", SYN).unwrap();
        assert_eq!(new, "user file\n\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n");
    }

    #[test]
    fn upsert_into_empty_file() {
        let new = upsert_region("", "x", "body\n", SYN).unwrap();
        assert_eq!(new, "# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native placement/body/newline matrix; focused CRLF insertion, removal and residue boundaries remain interpreted"
    )]
    fn generated_regions_and_separators_match_host_line_endings() {
        for newline in ["\n", "\r\n"] {
            let region = format!("# >>> anvil-managed: x{newline}body{newline}next{newline}# <<< anvil-managed: x{newline}");
            for body in ["body\nnext\n", "body\r\nnext\r\n", "body\r\nnext\n", "body\nnext"] {
                for gap in ["", newline] {
                    let before = format!("before{newline}{gap}");
                    let after = format!("{gap}after{newline}");
                    let appended = upsert_region(&before, "x", body, SYN).unwrap();
                    assert_eq!(appended, format!("before{newline}{newline}{region}"));
                    let prepended = upsert_region_with_placement(&after, "x", body, SYN, RegionPlacement::Start).unwrap();
                    assert_eq!(prepended, format!("{region}{newline}after{newline}"));
                    let host = format!("{before}{after}");
                    let inserted = upsert_region_with_placement(&host, "x", body, SYN, RegionPlacement::At(before.len())).unwrap();
                    assert_eq!(inserted, format!("before{newline}{newline}{region}{newline}after{newline}"));
                }
            }
        }
    }

    #[test]
    fn generated_regions_default_to_lf_without_a_host_line_ending() {
        for host in ["", "unterminated"] {
            for placement in [RegionPlacement::Start, RegionPlacement::End, RegionPlacement::At(host.len())] {
                let out = upsert_region_with_placement(host, "x", "body\r\n", SYN, placement).unwrap();
                assert!(!out.contains('\r'));
                assert!(out.contains("# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n"));
                if !host.is_empty() {
                    assert!(out.contains("unterminated\n\n") || out.ends_with("\n\nunterminated"));
                }
            }
        }
    }

    #[test]
    fn mixed_host_uses_first_line_ending_without_normalizing_user_content() {
        for (host, newline) in [("first\r\nsecond\n", "\r\n"), ("first\nsecond\r\n", "\n")] {
            let out = upsert_region(host, "x", "body\n", SYN).unwrap();
            assert_eq!(
                out,
                format!("{host}{newline}# >>> anvil-managed: x{newline}body{newline}# <<< anvil-managed: x{newline}")
            );
        }
    }

    #[test]
    fn crlf_updates_and_start_repositioning_preserve_line_endings() {
        let before = "before\r\n\r\n";
        let old = "# >>> anvil-managed: x\r\nold\r\n# <<< anvil-managed: x\r\n";
        let host = format!("{before}{old}");
        for body in ["new\n", ""] {
            let rendered = if body.is_empty() {
                "# >>> anvil-managed: x\r\n# <<< anvil-managed: x\r\n"
            } else {
                "# >>> anvil-managed: x\r\nnew\r\n# <<< anvil-managed: x\r\n"
            };
            let updated = upsert_region(&host, "x", body, SYN).unwrap();
            assert_eq!(updated, format!("{before}{rendered}"));
            assert_eq!(upsert_region(&updated, "x", body, SYN).unwrap(), updated);
            let moved = upsert_region_with_placement(&host, "x", body, SYN, RegionPlacement::Start).unwrap();
            assert_eq!(moved, format!("{rendered}\r\nbefore\r\n"));
            assert_eq!(
                upsert_region_with_placement(&moved, "x", body, SYN, RegionPlacement::Start).unwrap(),
                moved
            );
        }
    }

    #[test]
    fn crlf_insertion_after_an_unterminated_line_adds_a_complete_separator() {
        let host = "first\r\nlast";
        for placement in [RegionPlacement::End, RegionPlacement::At(host.len())] {
            let out = upsert_region_with_placement(host, "x", "body\n", SYN, placement).unwrap();
            assert_eq!(
                out,
                "first\r\nlast\r\n\r\n# >>> anvil-managed: x\r\nbody\r\n# <<< anvil-managed: x\r\n"
            );
        }
    }

    #[test]
    fn crlf_region_removal_consumes_a_complete_adjacent_blank_line() {
        let region = "# >>> anvil-managed: x\r\nbody\r\n# <<< anvil-managed: x\r\n";
        for (host, expected) in [
            (format!("before\r\n\r\n{region}"), "before\r\n"),
            (format!("before\r\n\r\n{region}\r\nafter\r\n"), "before\r\n\r\nafter\r\n"),
        ] {
            assert_eq!(remove_region(&host, "x", SYN).unwrap(), expected);
        }
    }

    #[test]
    fn bare_cr_region_introduction_and_removal_restore_the_host() {
        let host = "user\r";
        let introduced = upsert_region(host, "x", "body\n", SYN).unwrap();

        assert_eq!(introduced, "user\r\r# >>> anvil-managed: x\rbody\r# <<< anvil-managed: x\r");
        assert_eq!(remove_region(&introduced, "x", SYN).unwrap(), host);
    }

    #[test]
    fn crlf_residue_insertion_supplies_matching_terminators_and_separator() {
        let region = "# >>> anvil-managed: x\r\n[advisories]\r\n# <<< anvil-managed: x";
        assert_eq!(
            insert_after_region(region, "x", "ignore = []", SYN).unwrap(),
            format!("{region}\r\nignore = []\r\n")
        );
        let host = format!("{region}\r\n[licenses]\r\n");
        assert_eq!(
            insert_after_region(&host, "x", "ignore = []", SYN).unwrap(),
            format!("{region}\r\nignore = []\r\n\r\n[licenses]\r\n")
        );
    }

    /// `At` exists for hosts whose region order is semantic: a region added in a
    /// later release has to land at its declared position, not at end-of-file.
    /// The offset the caller computes points at the end of the preceding
    /// region's sentinel, so the split must fall on the following line boundary.
    #[test]
    fn at_placement_on_a_line_boundary_does_not_skip_the_following_line() {
        // The offset callers actually pass is a line start -- a preceding
        // region's `end_line.end`. Advancing past the next newline would put
        // the region after the first line of the gap and split it in two.
        let host = "# >>> anvil-managed: a\nbody\n# <<< anvil-managed: a\n# my gap line\nRUN later\n";
        let offset = host.find("# my gap line").unwrap();
        let new = upsert_region_with_placement(host, "x", "body\n", SYN, RegionPlacement::At(offset)).unwrap();
        assert_eq!(
            new,
            "# >>> anvil-managed: a\nbody\n# <<< anvil-managed: a\n\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n\n# my gap line\nRUN later\n",
            "the region belongs above the gap content, not inside it"
        );
    }

    #[test]
    fn at_placement_inserts_after_the_line_containing_the_offset() {
        let host = "# syntax=docker/dockerfile:1\nFROM base\n";
        // Offset lands mid-way through line 1; the region must go *after* that
        // whole line, never inside it.
        let new = upsert_region_with_placement(host, "x", "body\n", SYN, RegionPlacement::At(5)).unwrap();
        assert_eq!(
            new,
            "# syntax=docker/dockerfile:1\n\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n\nFROM base\n"
        );
    }

    #[test]
    fn at_placement_inside_a_multi_byte_character_rounds_to_the_next_line() {
        // Nothing in the type says a caller's byte offset falls on a character
        // boundary, and splitting a `str` at one that does not panics. An
        // offset inside a character is mid-line by definition, so it rounds
        // forward to the next line just as any other mid-line offset does.
        let host = "# rünlevel note\nFROM base\n";
        let inside = host.find('ü').unwrap() + 1;
        assert!(!host.is_char_boundary(inside), "the fixture must place the offset mid-character");
        let new = upsert_region_with_placement(host, "x", "body\n", SYN, RegionPlacement::At(inside)).unwrap();
        assert_eq!(
            new,
            "# rünlevel note\n\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n\nFROM base\n"
        );
    }

    #[test]
    fn at_placement_into_empty_text_adds_no_leading_blank() {
        let new = upsert_region_with_placement("", "x", "body\n", SYN, RegionPlacement::At(0)).unwrap();
        assert_eq!(new, "# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n");
    }

    #[test]
    fn at_placement_does_not_double_the_separating_blank_line() {
        // Preceding content already ends with a blank line, so no second one.
        let host = "FROM base\n\nRUN later\n";
        let new = upsert_region_with_placement(host, "x", "body\n", SYN, RegionPlacement::At(10)).unwrap();
        assert_eq!(
            new,
            "FROM base\n\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n\nRUN later\n"
        );
    }

    #[test]
    fn at_placement_separates_the_region_from_the_content_that_follows() {
        // The tail does not start with a newline, so one is inserted -- without
        // it the closing sentinel and the next instruction would share a line.
        let host = "FROM base\nRUN later\n";
        let new = upsert_region_with_placement(host, "x", "body\n", SYN, RegionPlacement::At(0)).unwrap();
        assert_eq!(
            new,
            "# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n\nFROM base\nRUN later\n"
        );
    }

    #[test]
    fn at_placement_updates_an_existing_region_where_it_already_is() {
        // The offset only decides where an *absent* region lands. One already
        // present is replaced in place, so a stale offset cannot move it.
        let host = "FROM base\n# >>> anvil-managed: x\nold\n# <<< anvil-managed: x\nRUN later\n";
        let new = upsert_region_with_placement(host, "x", "new\n", SYN, RegionPlacement::At(0)).unwrap();
        assert_eq!(new, "FROM base\n# >>> anvil-managed: x\nnew\n# <<< anvil-managed: x\nRUN later\n");
    }

    #[test]
    fn start_placement_prepends_absent_region() {
        let new = upsert_region_with_placement(
            "[git]\nremote_branch = \"origin/main\"\n",
            "x",
            "trip_wire_patterns = []\n",
            SYN,
            RegionPlacement::Start,
        )
        .unwrap();
        assert_eq!(
            new,
            "# >>> anvil-managed: x\ntrip_wire_patterns = []\n# <<< anvil-managed: x\n\n[git]\nremote_branch = \"origin/main\"\n"
        );
        let _: toml_edit::DocumentMut = new.parse().expect("root key before table must be valid TOML");
    }

    #[test]
    fn start_placement_moves_existing_region_from_end() {
        let text = "[git]\nremote_branch = \"origin/main\"\n\n# >>> anvil-managed: x\nold = true\n# <<< anvil-managed: x\n";
        let new = upsert_region_with_placement(text, "x", "trip_wire_patterns = []\n", SYN, RegionPlacement::Start).unwrap();
        assert!(new.starts_with("# >>> anvil-managed: x\ntrip_wire_patterns = []\n"));
        assert_eq!(new.matches("# >>> anvil-managed: x").count(), 1);
        let _: toml_edit::DocumentMut = new.parse().expect("moved root key must be valid TOML");
    }

    #[test]
    fn upsert_empties_region() {
        let text = "# >>> anvil-managed: x\nfilled\n# <<< anvil-managed: x\n";
        let new = upsert_region(text, "x", "", SYN).unwrap();
        let region = find_region(&new, "x", SYN).unwrap().unwrap();
        assert!(region.is_empty());
    }

    #[test]
    fn render_region_with_empty_body() {
        let s = render_region("x", "", SYN, "\n");
        assert_eq!(s, "# >>> anvil-managed: x\n# <<< anvil-managed: x\n");
    }

    #[test]
    fn render_region_adds_trailing_newline() {
        let s = render_region("x", "body", SYN, "\n");
        assert_eq!(s, "# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n");
    }

    #[test]
    fn remove_region_excises_markers_and_body() {
        // The dual of upsert_region: takes a host with a region and
        // returns the host without it. Adjacent blank lines on both
        // sides of the region are consumed so the spliced result
        // doesn't leave a visible gap where the region used to be.
        let text = "before\n\
                    \n\
                    # >>> anvil-managed: x\n\
                    body line 1\n\
                    body line 2\n\
                    # <<< anvil-managed: x\n\
                    \n\
                    after\n";
        let out = remove_region(text, "x", SYN).unwrap();
        assert_eq!(out, "before\n\nafter\n");
    }

    #[test]
    fn remove_region_absent_region_is_a_noop() {
        let text = "no region in sight\n";
        let out = remove_region(text, "x", SYN).unwrap();
        assert_eq!(out, text);
    }

    #[test]
    fn remove_region_at_eof_drops_trailing_blank() {
        let text = "before\n\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n";
        let out = remove_region(text, "x", SYN).unwrap();
        assert_eq!(out, "before\n");
    }

    #[test]
    fn remove_region_mid_file_eats_the_blank_below_not_the_one_above() {
        // Blank line below the region, none above. Eating the one below is
        // what closes the gap; pulling back a leading blank that is not there
        // leaves it open, so the two branches are not interchangeable.
        let text = "before\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n\nafter\n";
        let out = remove_region(text, "x", SYN).unwrap();
        assert_eq!(out, "before\nafter\n");
    }

    #[test]
    fn slash_slash_syntax_works() {
        let text = "// >>> anvil-managed: x\nbody\n// <<< anvil-managed: x\n";
        let region = find_region(text, "x", CommentSyntax::SlashSlash).unwrap().unwrap();
        assert_eq!(region.body_str(), "body\n");
    }

    #[test]
    fn header_comment_detection_excludes_markers_for_every_syntax() {
        for (syntax, header, opener, closer) in [
            (
                CommentSyntax::Hash,
                "# copyright",
                "# >>> anvil-managed: x",
                "# <<< anvil-managed: x",
            ),
            (
                CommentSyntax::SlashSlash,
                "// copyright",
                "// >>> anvil-managed: x",
                "// <<< anvil-managed: x",
            ),
            (
                CommentSyntax::Xml,
                "<!-- copyright -->",
                "<!-- >>> anvil-managed: x -->",
                "<!-- <<< anvil-managed: x -->",
            ),
        ] {
            assert!(syntax.is_header_comment(header));
            assert!(!syntax.is_header_comment(opener));
            assert!(!syntax.is_header_comment(closer));
            assert!(!syntax.is_header_comment("not a comment"));
        }
    }

    #[test]
    fn marker_id_distinguishes_openers_and_closers_for_every_syntax() {
        for (syntax, opener, closer) in [
            (CommentSyntax::Hash, "# >>> anvil-managed: x", "# <<< anvil-managed: x"),
            (CommentSyntax::SlashSlash, "// >>> anvil-managed: x", "// <<< anvil-managed: x"),
            (CommentSyntax::Xml, "<!-- >>> anvil-managed: x -->", "<!-- <<< anvil-managed: x -->"),
        ] {
            assert_eq!(syntax.marker_id(opener, true), Some("x"));
            assert_eq!(syntax.marker_id(opener, false), None);
            assert_eq!(syntax.marker_id(closer, true), None);
            assert_eq!(syntax.marker_id(closer, false), Some("x"));
        }
    }

    #[test]
    fn xml_syntax_renders_a_complete_comment_line_pair() {
        let new = upsert_region(
            "",
            "anvil-cloudbuild-projects",
            "<Project Include=\"src/demo\" />\n",
            CommentSyntax::Xml,
        )
        .unwrap();
        assert_eq!(
            new,
            "<!-- >>> anvil-managed: anvil-cloudbuild-projects -->\n\
             <Project Include=\"src/demo\" />\n\
             <!-- <<< anvil-managed: anvil-cloudbuild-projects -->\n"
        );
    }

    #[test]
    fn xml_syntax_finds_and_updates_in_place_without_touching_surrounding_xml() {
        let text = concat!(
            "<?xml version=\"1.0\"?>\r\n",
            "<Project>\r\n",
            "  <ItemGroup Label=\"user-before\" />\r\n",
            "  <!-- >>> anvil-managed: anvil-cloudbuild-projects -->\r\n",
            "  <Project Include=\"old.proj\" />\r\n",
            "  <!-- <<< anvil-managed: anvil-cloudbuild-projects -->\r\n",
            "  <Target Name=\"UserAfter\" />\r\n",
            "</Project>\r\n",
        );
        let region = find_region(text, "anvil-cloudbuild-projects", CommentSyntax::Xml).unwrap().unwrap();
        assert_eq!(region.body_str(), "  <Project Include=\"old.proj\" />\r\n");

        let updated = upsert_region(
            text,
            "anvil-cloudbuild-projects",
            "  <Project Include=\"new.proj\" />\n",
            CommentSyntax::Xml,
        )
        .unwrap();
        assert_eq!(
            updated,
            concat!(
                "<?xml version=\"1.0\"?>\r\n",
                "<Project>\r\n",
                "  <ItemGroup Label=\"user-before\" />\r\n",
                "<!-- >>> anvil-managed: anvil-cloudbuild-projects -->\r\n",
                "  <Project Include=\"new.proj\" />\r\n",
                "<!-- <<< anvil-managed: anvil-cloudbuild-projects -->\r\n",
                "  <Target Name=\"UserAfter\" />\r\n",
                "</Project>\r\n",
            )
        );
    }

    #[test]
    fn xml_syntax_refuses_unpaired_markers() {
        let text = "<Project>\n<!-- >>> anvil-managed: x -->\n<ItemGroup />\n</Project>\n";
        assert_eq!(
            find_region(text, "x", CommentSyntax::Xml).unwrap_err().to_string(),
            "region 'x' has an opening sentinel but no closing sentinel"
        );
        assert_eq!(repair_markers(text, "x", CommentSyntax::Xml), MarkerRepair::Unpaired);
    }

    #[test]
    fn xml_marker_shaped_text_must_be_a_complete_xml_comment_line() {
        let text = "<Project>\n\
                    <PropertyGroup><Note>&lt;!-- >>> anvil-managed: x --&gt;</Note></PropertyGroup>\n\
                    <!-- prefix >>> anvil-managed: x -->\n\
                    <!-- >>> anvil-managed: x --> suffix\n\
                    body\n\
                    <!-- <<< anvil-managed: x --> suffix\n\
                    </Project>\n";
        assert_eq!(find_region(text, "x", CommentSyntax::Xml).unwrap(), None);
        assert_eq!(
            repair_markers(text, "x", CommentSyntax::Xml),
            MarkerRepair::Repaired(text.to_owned())
        );
    }

    #[test]
    fn xml_marker_shaped_lines_inside_cdata_are_not_regions() {
        let text = "<Project>\n<![CDATA[\n<!-- >>> anvil-managed: x -->\nuser text\n<!-- <<< anvil-managed: x -->\n]]>\n</Project>\n";

        assert_eq!(find_region(text, "x", CommentSyntax::Xml).unwrap(), None);
        assert_eq!(
            repair_markers(text, "x", CommentSyntax::Xml),
            MarkerRepair::Repaired(text.to_owned())
        );
    }

    #[test]
    fn xml_comment_lines_require_the_comment_to_fill_the_trimmed_line() {
        let text = "<root>\nprefix <!-- first -->\n<!-- second --> suffix\n  <!-- third -->  \n</root>\n";
        let third_start = text.find("  <!-- third").unwrap();
        let third_end = text[third_start..].find('\n').map_or(text.len(), |offset| third_start + offset + 1);
        assert_eq!(
            xml_comment_lines(text),
            vec![ByteRange {
                start: third_start,
                end: third_end,
            }]
        );
    }

    #[test]
    fn xml_comment_ranges_report_only_actual_comment_tokens() {
        let text = "<root><!--c--><![CDATA[z]]><?data value?></root>";
        let comment_start = text.find("<!--").unwrap();
        let comment_end = comment_start + "<!--c-->".len();

        assert_eq!(
            xml_comment_ranges(text),
            vec![ByteRange {
                start: comment_start,
                end: comment_end,
            }]
        );
    }

    #[test]
    fn xml_marker_shaped_lines_inside_dtd_entities_are_not_regions() {
        let text = "<!DOCTYPE root [\n\
                    <!ENTITY generated \"\n\
                    <!-- >>> anvil-managed: x -->\n\
                    user text\n\
                    <!-- <<< anvil-managed: x -->\n\
                    \">\n\
                    ]>\n\
                    <root />\n";

        assert_eq!(find_region(text, "x", CommentSyntax::Xml).unwrap(), None);
        assert_eq!(
            repair_markers(text, "x", CommentSyntax::Xml),
            MarkerRepair::Repaired(text.to_owned())
        );
    }

    #[test]
    fn xml_root_close_detection_is_vocabulary_agnostic_and_ignores_non_element_content() {
        let text = concat!(
            "<build:graph xmlns:build=\"urn:build\">\n",
            "<!--\n  </build:graph>\n-->\n",
            "<![CDATA[\n  </build:graph>\n]]>\n",
            "<?data\n  </build:graph>\n?>\n",
            "<child />\n",
            "  </build:graph>\n",
        );
        assert_eq!(
            xml_document_root(text).unwrap(),
            Some(XmlRootBounds {
                opening_end: text.find(">\n").unwrap() + 1,
                closing_start: text.rfind("</build:graph>").unwrap(),
                closing_line_start: Some(text.rfind("  </build:graph>").unwrap()),
            })
        );
    }

    #[test]
    fn xml_root_close_detection_refuses_compact_self_closing_and_malformed_documents() {
        assert_eq!(
            xml_document_root("<root></root>\n").unwrap(),
            Some(XmlRootBounds {
                opening_end: "<root>".len(),
                closing_start: "<root>".len(),
                closing_line_start: None,
            })
        );
        assert_eq!(xml_document_root("<root />\n").unwrap(), None);
        assert_eq!(
            xml_document_root("<build:root>\n</other:root>\n").unwrap_err(),
            "the XML host closes `other:root` while `build:root` is still open"
        );
    }

    #[test]
    fn xml_root_state_helpers_report_prefixed_unmatched_and_incomplete_documents() {
        let mut empty = Vec::new();
        assert_eq!(
            close_xml_element(&mut empty, "build", "graph").unwrap_err(),
            "the XML host closes `build:graph` without a matching opening element"
        );

        let mut nested = vec![("build", "graph")];
        assert_eq!(
            close_xml_element(&mut nested, "other", "graph").unwrap_err(),
            "the XML host closes `other:graph` while `build:graph` is still open"
        );

        assert_eq!(
            finish_xml_root(false, Some(7), None).unwrap_err(),
            "the XML host has an incomplete document element"
        );
        assert_eq!(
            finish_xml_root(false, None, Some((7, None))).unwrap_err(),
            "the XML host has an incomplete document element"
        );
    }

    #[test]
    fn xml_document_root_rejects_trailing_elements_and_text() {
        assert_eq!(
            xml_document_root("<root>\n</root>\n</extra>\n").unwrap_err(),
            "the XML host is malformed: unknown token at 3:1"
        );
        assert_eq!(
            xml_document_root("<root>\n</root>\ntrailing\n").unwrap_err(),
            "the XML host is malformed: unknown token at 3:1"
        );
        assert_eq!(
            xml_document_root("<root>\n</root>\n<extra />\n").unwrap_err(),
            "the XML host is malformed: unknown token at 3:1"
        );
        assert_eq!(
            xml_document_root("<!-- only a comment -->\n").unwrap_err(),
            "the XML host has no document element"
        );
        assert_eq!(
            xml_document_root("<root>\n").unwrap_err(),
            "the XML host has no closing element for `root`"
        );
        assert_eq!(
            finish_xml_root(false, Some(1), None).unwrap_err(),
            "the XML host has an incomplete document element"
        );
        assert_eq!(
            close_xml_element(&mut Vec::new(), "", "root").unwrap_err(),
            "the XML host closes `root` without a matching opening element"
        );
    }

    #[test]
    fn xml_document_root_requires_the_closing_tag_to_fill_its_line() {
        assert_eq!(
            xml_document_root("<root>\n</root><!-- trailing -->\n")
                .unwrap()
                .unwrap()
                .closing_line_start,
            None
        );
        assert_eq!(
            xml_document_root("<root>\n  </root>  \n").unwrap().unwrap().closing_line_start,
            Some("<root>\n".len())
        );
    }

    #[test]
    fn xml_marker_shaped_lines_inside_processing_instructions_are_not_regions() {
        let text = "<Project>\n<?data\n<!-- >>> anvil-managed: x -->\nuser text\n<!-- <<< anvil-managed: x -->\n?>\n</Project>\n";

        assert_eq!(find_region(text, "x", CommentSyntax::Xml).unwrap(), None);
        assert_eq!(
            repair_markers(text, "x", CommentSyntax::Xml),
            MarkerRepair::Repaired(text.to_owned())
        );
    }

    #[test]
    fn hash_syntax_ignores_slash_slash_sentinels() {
        let text = "// >>> anvil-managed: x\nbody\n// <<< anvil-managed: x\n";
        assert_eq!(find_region(text, "x", SYN).unwrap(), None);
    }

    #[test]
    fn finds_multiple_distinct_regions() {
        let text = "\
            # >>> anvil-managed: a\n\
            body-a\n\
            # <<< anvil-managed: a\n\
            user content between\n\
            # >>> anvil-managed: b\n\
            body-b\n\
            # <<< anvil-managed: b\n";
        let a = find_region(text, "a", SYN).unwrap().unwrap();
        let b = find_region(text, "b", SYN).unwrap().unwrap();
        assert_eq!(a.body_str(), "body-a\n");
        assert_eq!(b.body_str(), "body-b\n");
    }

    #[test]
    fn region_sentinels_indented_still_recognized() {
        // Sentinels with leading whitespace should be recognized — useful
        // in YAML where indentation matters in the host file.
        let text = "  # >>> anvil-managed: x\nbody\n  # <<< anvil-managed: x\n";
        let region = find_region(text, "x", SYN).unwrap().unwrap();
        assert_eq!(region.body_str(), "body\n");
    }

    #[test]
    fn duplicate_closing_sentinel_errors() {
        let text = "\
            # >>> anvil-managed: x\n\
            body\n\
            # <<< anvil-managed: x\n\
            # <<< anvil-managed: x\n";
        let err = find_region(text, "x", SYN).unwrap_err();
        assert!(err.to_string().contains("duplicate closing sentinel"), "{err}");
    }

    #[test]
    fn upsert_appends_to_file_without_trailing_newline() {
        // Host text that is non-empty but does NOT end in a newline:
        // upsert must insert the missing newline before the blank-line
        // separator (covers the `!text.ends_with('\n')` append branch).
        let new = upsert_region("user file", "x", "body\n", SYN).unwrap();
        assert_eq!(new, "user file\n\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n");
    }

    #[test]
    fn finds_region_when_closing_sentinel_lacks_trailing_newline() {
        // The closing sentinel is the last line and the file does not end
        // in a newline: exercises the LineIter end-of-text branch.
        let text = "# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x";
        let region = find_region(text, "x", SYN).unwrap().unwrap();
        assert_eq!(region.body_str(), "body\n");
    }

    /// Residue is inserted after the region the same pass spliced it in, so a
    /// region that is not there means the splice did not do what it reported.
    /// Reporting that is what keeps the user's configuration from being
    /// dropped in silence.
    #[test]
    fn residue_insertion_reports_a_region_the_splice_did_not_leave_behind() {
        let err = insert_after_region("user content\n", "x", "ignore = []\n", SYN).unwrap_err();

        assert!(err.to_string().contains("region 'x' is missing"), "the region is named:\n{err}");
    }

    /// A host whose last line is the closing sentinel, and a residue block
    /// written without one, both lack the newline the next line needs. Without
    /// them the residue would be appended to the sentinel and to whatever
    /// follows it, turning two lines into one.
    #[test]
    fn residue_insertion_supplies_the_newlines_the_host_and_the_residue_lack() {
        let text = "# >>> anvil-managed: x\nyanked = \"deny\"\n# <<< anvil-managed: x";
        let out = insert_after_region(text, "x", "ignore = []", SYN).unwrap();

        assert_eq!(
            out,
            "# >>> anvil-managed: x\nyanked = \"deny\"\n# <<< anvil-managed: x\nignore = []\n"
        );
    }

    /// Residue that already ends in a newline still needs a blank line before
    /// the content that followed the region. Run straight together, the next
    /// line's leading comment would read as part of the relocated entry.
    #[test]
    fn residue_insertion_separates_the_residue_from_what_followed_the_region() {
        let text = "# >>> anvil-managed: x\nyanked = \"deny\"\n# <<< anvil-managed: x\n[bans]\nmultiple-versions = \"warn\"\n";
        let out = insert_after_region(text, "x", "ignore = []\n", SYN).unwrap();

        assert_eq!(
            out,
            "# >>> anvil-managed: x\nyanked = \"deny\"\n# <<< anvil-managed: x\nignore = []\n\n[bans]\nmultiple-versions = \"warn\"\n"
        );
    }

    /// The same host with no gap at all after the region. The separator the
    /// insertion has to supply is the one case where nothing in the file can be
    /// copied, so a hard-coded `\n` would go unnoticed on LF hosts and split a
    /// CRLF host's line endings.
    #[test]
    fn residue_insertion_separates_with_the_hosts_newline_when_there_is_no_gap() {
        for newline in ["\n", "\r\n"] {
            let prefix = format!("# >>> anvil-managed: x{newline}[advisories]{newline}# <<< anvil-managed: x{newline}");
            let residue = format!("ignore = []{newline}");
            let rest = format!("[bans]{newline}");
            let text = format!("{prefix}{rest}");

            let out = insert_after_region(&text, "x", &residue, SYN).unwrap();

            assert_eq!(out, format!("{prefix}{residue}{newline}{rest}"));
            assert!(
                newline == "\n" || !out.replace("\r\n", "").contains('\n'),
                "a CRLF host must not gain a lone LF: {out:?}"
            );
        }
    }

    #[test]
    fn residue_insertion_preserves_existing_lf_and_crlf_gaps() {
        for newline in ["\n", "\r\n"] {
            for blank_lines in [1, 2] {
                let prefix = format!("# >>> anvil-managed: x{newline}[advisories]{newline}# <<< anvil-managed: x{newline}");
                let residue = format!("ignore = []{newline}");
                let rest = format!("{}# User bans{newline}[bans]{newline}", newline.repeat(blank_lines));
                let text = format!("{prefix}{rest}");

                let out = insert_after_region(&text, "x", &residue, SYN).unwrap();

                assert_eq!(out, format!("{prefix}{residue}{rest}"));
            }
        }
    }

    /// Without a complete pair, every non-marker byte remains unmanaged.
    #[test]
    fn an_unterminated_region_does_not_hide_unmanaged_values() {
        let text = "[advisories]\n# >>> anvil-managed: x\nyanked = \"deny\"\n";
        let masked = mask_managed_regions(text, SYN);

        assert_eq!(masked, text);
        assert_eq!(
            masked.parse::<toml_edit::DocumentMut>().unwrap()["advisories"]["yanked"].as_str(),
            Some("deny")
        );
    }

    /// An entry's source slice starts at its leading trivia, so it carries the
    /// blank lines that separated it from the header it used to sit under.
    /// Kept, that gap would push the relocated entry away from the region whose
    /// table now owns it.
    #[test]
    fn relocated_residue_loses_the_blank_lines_above_it() {
        assert_eq!(trim_leading_blank_lines("\n  \n\tignore = []\n"), "\tignore = []\n");
    }

    /// The terminator `tidy_residue` restores is the one the residue was
    /// written with. A lone `\n` appended to a CRLF block would leave the
    /// relocated configuration with a line ending the rest of the file does not
    /// use, in a host `insert_after_region` already goes out of its way to keep
    /// consistent.
    #[test]
    fn relocated_residue_keeps_the_line_ending_it_was_written_with() {
        assert_eq!(
            tidy_residue("\r\n\r\nignore = []\r\nyanked = \"warn\"\r\n", "\n"),
            "ignore = []\r\nyanked = \"warn\"\r\n",
            "a CRLF residue stays CRLF to its last line"
        );
        assert_eq!(
            tidy_residue("\n\nignore = []\nyanked = \"warn\"\n", "\r\n"),
            "ignore = []\nyanked = \"warn\"\n",
            "an LF residue is unaffected"
        );
    }

    /// A single-line CRLF residue carries no interior `\r\n` once its own
    /// terminator is trimmed, so the newline style has to be read from the
    /// residue as it arrived rather than from what survives trimming.
    #[test]
    fn a_single_line_crlf_residue_keeps_its_terminator() {
        assert_eq!(tidy_residue("\r\nignore = []\r\n", "\n"), "ignore = []\r\n");
    }

    /// A residue with no line ending needs a terminator matching the host.
    #[test]
    fn an_unterminated_residue_uses_the_host_line_ending() {
        for newline in ["\n", "\r\n"] {
            assert_eq!(tidy_residue("ignore = []", newline), format!("ignore = []{newline}"));
        }
    }

    /// A dotted key is configuration like any other. Not descending into it
    /// would hide a genuine disagreement, and the hand-written value would be
    /// deleted in favour of the managed one instead of being reported.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_differing_dotted_key_is_reported_as_a_conflict() {
        let adoption = adopt_unmanaged_toml_tables(
            "[lints]\nrust.unsafe_code = \"forbid\"\n",
            "[lints]\nrust.unsafe_code = \"allow\"\n",
            SYN,
        );

        assert_eq!(
            adoption,
            TomlAdoption::Conflict {
                table: "lints".to_owned(),
                key: "rust.unsafe_code".to_owned(),
                managed: "\"allow\"".to_owned(),
                hand_written: "\"forbid\"".to_owned(),
            },
            "the dotted key is compared rather than skipped"
        );
    }

    /// A root-scope body has no header to compare, so its adoption reads the
    /// whole host as one table. A host that does not parse cannot be read that
    /// way, and rewriting it from a partial understanding would delete
    /// assignments this never saw. The headed path already refuses such a host;
    /// the root path has to refuse it for the same reason.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn an_unparsable_host_is_left_alone_by_root_adoption() {
        let adoption = adopt_unmanaged_toml_tables("edition = = \"2024\"\n", "edition = \"2024\"\n", SYN);

        assert_eq!(adoption, TomlAdoption::Unchanged, "an unreadable host must not be rewritten");
    }

    /// Datetime values are ordinary TOML values and have to compare like the
    /// rest. A canonical form that did not cover them would make two different
    /// timestamps look equal, and the hand-written one would be deleted in
    /// favour of the managed one instead of being reported.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_differing_root_datetime_is_reported_as_a_conflict() {
        let adoption = adopt_unmanaged_toml_tables("stamp = 1979-05-27T07:32:00Z\n", "stamp = 2001-01-01T00:00:00Z\n", SYN);

        assert_eq!(
            adoption,
            TomlAdoption::Conflict {
                table: "<root>".to_owned(),
                key: "stamp".to_owned(),
                managed: "2001-01-01T00:00:00Z".to_owned(),
                hand_written: "1979-05-27T07:32:00Z".to_owned(),
            },
            "the datetimes are compared by value rather than collapsing to one form"
        );
    }

    /// `[workspace.package]` declares table `package`, not a key of
    /// `[workspace]`. Folding its values into the parent's would make the
    /// managed table look as though it already declared `package.edition`, and
    /// the hand-written copy of that key would be deleted instead of kept.
    ///
    /// Kept, here, means refused: the key belongs to `[workspace]`, and the
    /// body's last header is `[workspace.package]`, so there is nowhere after
    /// the region that still reads it as a `[workspace]` setting.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_nested_headed_table_is_not_part_of_the_table_that_declares_it() {
        let text = "[workspace]\nmembers = []\npackage.edition = \"2024\"\n";
        let body = "[workspace]\nmembers = []\n\n[workspace.package]\nedition = \"2024\"\n";
        let adoption = adopt_unmanaged_toml_tables(text, body, SYN);

        assert_eq!(
            adoption,
            TomlAdoption::Unrelocatable {
                table: "workspace".to_owned(),
                tail_table: "workspace.package".to_owned(),
            },
            "the hand-written dotted key is neither folded into the managed table nor relocated"
        );
    }

    /// The same distinction seen from the host: a nested headed table is not an
    /// entry of the table above it. Counted as one, it would be relocated out
    /// from under its own header and become a setting of a different table.
    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn a_nested_headed_table_is_not_an_entry_of_the_table_above_it() {
        let text = "[workspace]\nmembers = []\n\n[workspace.package]\nedition = \"2024\"\n";
        let adopted = adopted_text(text, "[workspace]\nmembers = []\n");

        assert_eq!(
            adopted, "[workspace.package]\nedition = \"2024\"\n",
            "the nested table stays where it was written:\n{adopted}"
        );
    }

    /// Only retiring regions are masked; spans and line endings stay stable.
    #[test]
    fn masking_keeps_the_named_region_and_every_line_break() {
        let text = "[advisories]\n\
                    # >>> anvil-managed: a\n\
                    yanked = \"deny\"\n\
                    # <<< anvil-managed: a\n\
                    # >>> anvil-managed: b\n\
                    unmaintained = \"warn\"\n\
                    # <<< anvil-managed: b\n";
        let masked = mask_retiring_managed_regions(text, SYN, &BTreeSet::from(["a".to_owned()]));

        assert_eq!(masked.len(), text.len(), "every byte offset is where it was");
        assert_eq!(
            masked.matches('\n').count(),
            text.matches('\n').count(),
            "the line breaks survive the blanking:\n{masked}"
        );
        assert!(
            masked.contains("unmaintained = \"warn\""),
            "the region under consideration is left readable:\n{masked}"
        );
        assert!(!masked.contains("yanked = \"deny\""), "the other region is blanked:\n{masked}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn legacy_lint_mask_restores_only_a_nonleading_table_header() {
        let text = "# >>> anvil-managed: anvil-workspace-lints\n\
                    # old catalog\n\
                    [workspace.lints]\n\
                    rust.unsafe_code = \"warn\"\n\
                    # <<< anvil-managed: anvil-workspace-lints\n";
        let masked = mask_legacy_lint_region_to_header(text, SYN);

        assert!(
            masked.contains("[workspace.lints]"),
            "the parent table remains parseable:\n{masked}"
        );
        assert!(!masked.contains("# old catalog"), "other legacy content stays masked:\n{masked}");
        assert!(!masked.contains("rust.unsafe_code"), "managed assignments stay masked:\n{masked}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn legacy_lint_mask_ignores_a_region_without_its_expected_parent_header() {
        let text = "# >>> anvil-managed: anvil-workspace-lints\n\
                    [workspace.metadata]\n\
                    policy = true\n\
                    # <<< anvil-managed: anvil-workspace-lints\n";

        assert_eq!(mask_legacy_lint_region_to_header(text, SYN), mask_managed_regions(text, SYN));
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn lint_region_placement_uses_the_next_namespace_and_canonical_table_boundary() {
        let clippy = "# >>> anvil-managed: anvil-workspace-clippy-lints\n\
                      [workspace.lints.clippy]\n\
                      # <<< anvil-managed: anvil-workspace-clippy-lints\n";
        let with_profile = format!("{clippy}\n[profile.release]\nlto = true\n");

        assert_eq!(
            lint_region_placement("anvil-workspace-rustdoc-lints", Some(&with_profile)),
            Some(RegionPlacement::At(0)),
            "rustdoc belongs before the existing Clippy region"
        );
        assert_eq!(
            lint_region_placement("anvil-workspace-clippy-lints", Some(&with_profile)),
            Some(RegionPlacement::End),
            "an existing region updates in place"
        );
        assert_eq!(
            lint_region_placement("anvil-workspace-rust-lints", Some("[profile.release]\nlto = true\n")),
            Some(RegionPlacement::At(0)),
            "the first lint table precedes Cargo profiles"
        );
        assert_eq!(lint_region_placement("unrelated", Some(&with_profile)), None);
        assert_eq!(
            lint_region_placement("anvil-rust-lints", None),
            Some(RegionPlacement::End),
            "a new host appends its first region"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn metadata_region_placement_never_moves_assignments_into_the_new_table() {
        let owned_keys = "[workspace]\nmembers = []\n# >>> anvil-managed: other\nresolver = \"2\"\n\n\
                          [profile.release]\nlto = true\n# <<< anvil-managed: other\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(owned_keys)),
            Some(RegionPlacement::End),
            "a table inserted at the region opener would capture the region's leading workspace keys"
        );

        let commented = "[workspace]\n# >>> anvil-managed: other\n# Release.\n\n[profile.release]\n# <<< anvil-managed: other\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(commented)),
            Some(RegionPlacement::At("[workspace]\n".len())),
            "a region holding only comments ahead of the table still moves as a whole"
        );

        let root_package = "[package]\nname = \"p\"\n\n[workspace]\nmembers = [\".\"]\n\n\
                            # >>> anvil-managed: anvil-lints\n[lints]\nworkspace = true\n# <<< anvil-managed: anvil-lints\n\n\
                            [profile.release]\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(root_package)),
            Some(RegionPlacement::At(
                root_package
                    .find("# >>> anvil-managed: anvil-lints")
                    .expect("the fixture declares the stub")
            )),
            "a root package's live lint stub still bounds the workspace tables"
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native multi-scenario metadata placement policy; focused table-boundary and byte-offset cases remain interpreted"
    )]
    fn metadata_region_placement_keeps_the_root_tables_together() {
        let clippy = "[workspace]\n\
                      # >>> anvil-managed: anvil-workspace-clippy-lints\n\
                      [workspace.lints.clippy]\n\
                      # <<< anvil-managed: anvil-workspace-clippy-lints\n";
        let workspace = format!("{clippy}\n# Release tuning.\n# More.\n[profile.release]\nlto = true\n");
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(&workspace)),
            Some(RegionPlacement::At(clippy.len() + 1)),
            "the region follows the last workspace table, above the profile's own comments"
        );

        let adjacent = format!("{clippy}# Release tuning.\n[profile.release]\n");
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(&adjacent)),
            Some(RegionPlacement::At(clippy.len())),
            "a closing marker is never crossed"
        );

        let spaced = "[workspace]\n# >>> anvil-managed: other\n\n[profile.release]\n# <<< anvil-managed: other\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(spaced)),
            Some(RegionPlacement::At("[workspace]\n".len())),
            "a following table inside a managed region resolves to its opening marker"
        );

        let multiline = "[workspace.package]\nnote = \"\"\"\n# Heading\n# Summary\"\"\"\n[profile.release]\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(multiline)),
            Some(RegionPlacement::At(
                multiline.find("[profile.release]").expect("the fixture declares a profile")
            )),
            "string contents that look like comments are not walked"
        );

        let closed = "[workspace]\n# >>> anvil-managed: other\n# <<< anvil-managed: other\n[profile.release]\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(closed)),
            Some(RegionPlacement::At(
                closed.find("[profile.release]").expect("the fixture declares a profile")
            )),
            "a table directly after a closed region is not inside it"
        );

        let later = "[workspace]\n[profile.release]\n# >>> anvil-managed: other\n# <<< anvil-managed: other\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(later)),
            Some(RegionPlacement::At("[workspace]\n".len())),
            "a region after the following table does not claim it"
        );

        let indented = "[workspace]\n# Release.\n  [profile.release]\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(indented)),
            Some(RegionPlacement::At("[workspace]\n".len())),
            "an indented header still carries its comment lines"
        );

        let legacy_workspace = "[workspace]\n# >>> anvil-managed: anvil-workspace-lints\n[workspace.lints.clippy]\n\
                                # <<< anvil-managed: anvil-workspace-lints\n[workspace.lints.clippy]\n[profile.release]\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(legacy_workspace)),
            Some(RegionPlacement::At(
                legacy_workspace.find("[profile.release]").expect("the fixture declares a profile")
            )),
            "a retiring workspace lint region does not make the manifest unparseable"
        );

        let legacy_package = "[package]\n# >>> anvil-managed: anvil-lints\n[lints.clippy]\n\
                              # <<< anvil-managed: anvil-lints\n[lints.clippy]\n";
        assert_eq!(
            metadata_region_placement("anvil-spellotron", Some(legacy_package)),
            Some(RegionPlacement::At(
                legacy_package.rfind("[lints.clippy]").expect("the fixture declares lints")
            )),
            "a retiring package lint region does not make the manifest unparseable"
        );

        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some("[package]\nname = \"p\"\n")),
            Some(RegionPlacement::End),
            "a manifest without the root's tables appends the region"
        );

        let package = "[package]\nname = \"p\"\n\n[dependencies]\n[lints.clippy]\n";
        assert_eq!(
            metadata_region_placement("anvil-spellotron", Some(package)),
            Some(RegionPlacement::At(
                package.find("[dependencies]").expect("the fixture declares dependencies")
            )),
            "package metadata precedes the dependency tables"
        );

        let existing = "[workspace]\n[profile.release]\n# >>> anvil-managed: anvil-workspace-spellotron\n\
                        # <<< anvil-managed: anvil-workspace-spellotron\n";
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some(existing)),
            Some(RegionPlacement::End),
            "an existing region updates in place"
        );
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", Some("[workspace]\nmembers = []\n")),
            Some(RegionPlacement::End),
            "nothing follows the workspace tables"
        );
        assert_eq!(
            metadata_region_placement("anvil-workspace-spellotron", None),
            Some(RegionPlacement::End)
        );
        assert_eq!(metadata_region_placement("anvil-workspace-clippy-lints", Some(clippy)), None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn differing_dotted_child_assignment_is_a_conflict() {
        let adoption = adopt_unmanaged_toml_tables(
            "[workspace.lints]\nrust.unsafe_op_in_unsafe_fn = \"deny\"\n",
            "[workspace.lints.rust]\nunsafe_op_in_unsafe_fn = \"warn\"\n",
            SYN,
        );

        assert_eq!(
            adoption,
            TomlAdoption::Conflict {
                table: "workspace.lints".to_owned(),
                key: "workspace.lints.rust.unsafe_op_in_unsafe_fn".to_owned(),
                managed: "\"warn\"".to_owned(),
                hand_written: "\"deny\"".to_owned(),
            }
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn exact_namespace_inline_table_is_refused_instead_of_panicking() {
        let adoption = adopt_unmanaged_toml_tables(
            "[workspace.lints]\nrust = { missing_docs = \"warn\" }\n",
            "[workspace.lints.rust]\nunsafe_op_in_unsafe_fn = \"warn\"\n",
            SYN,
        );

        assert_eq!(
            adoption,
            TomlAdoption::Unrelocatable {
                table: "workspace.lints.rust".to_owned(),
                tail_table: "workspace.lints.rust".to_owned(),
            }
        );
    }

    #[test]
    fn dotted_namespace_stripping_preserves_leading_trivia_and_quoted_namespaces() {
        assert_eq!(
            strip_dotted_namespace("\n# policy\n  \"rust\".missing_docs = \"warn\"\n", "rust"),
            Some("\n# policy\n  missing_docs = \"warn\"\n".to_owned())
        );
        assert_eq!(
            strip_dotted_namespace("'rust'.missing_docs = \"warn\"\n", "rust"),
            Some("missing_docs = \"warn\"\n".to_owned())
        );
        assert_eq!(strip_dotted_namespace("clippy.panic = \"warn\"\n", "rust"), None);
    }

    #[test]
    fn legacy_lint_ids_map_only_the_six_split_regions() {
        for id in [
            "anvil-workspace-rust-lints",
            "anvil-workspace-rustdoc-lints",
            "anvil-workspace-clippy-lints",
        ] {
            assert_eq!(legacy_lint_region_id(id), Some("anvil-workspace-lints"));
        }
        for id in ["anvil-rust-lints", "anvil-rustdoc-lints", "anvil-clippy-lints"] {
            assert_eq!(legacy_lint_region_id(id), Some("anvil-lints"));
        }
        assert_eq!(legacy_lint_region_id("anvil-deny-bans"), None);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native profile/patch/legacy placement policy; focused table scanning and insertion boundaries remain interpreted"
    )]
    fn lint_placement_uses_the_earliest_profile_patch_or_legacy_boundary() {
        let text = "[package]\nname = \"x\"\n\n[profile.release]\nlto = true\n\n[patch.crates-io]\nx = \"1\"\n";
        assert_eq!(
            lint_region_placement("anvil-rust-lints", Some(text)),
            Some(RegionPlacement::At(text.find("[profile.release]").unwrap()))
        );

        let legacy = "# >>> anvil-managed: anvil-lints\n[lints]\nworkspace = true\n# <<< anvil-managed: anvil-lints\n";
        let text = format!("[package]\nname = \"x\"\n\n{legacy}\n[profile.release]\nlto = true\n");
        assert_eq!(
            lint_region_placement("anvil-rust-lints", Some(&text)),
            Some(RegionPlacement::At(text.find("# >>> anvil-managed: anvil-lints").unwrap()))
        );
    }

    #[test]
    fn masking_and_line_iteration_preserve_exact_boundaries() {
        let text = "head\r\n# >>> anvil-managed: a\r\nbody\r\n# <<< anvil-managed: a\r\ntail";
        let retiring = BTreeSet::from(["a".to_owned()]);
        let masked = mask_retiring_managed_regions(text, SYN, &retiring);
        assert_eq!(masked.len(), text.len());
        let retired = managed_region_ranges_with_ids(text, SYN)[0].1;
        for (index, (original, actual)) in text.bytes().zip(masked.bytes()).enumerate() {
            let expected = if (retired.start..retired.end).contains(&index) && original != b'\r' && original != b'\n' {
                b' '
            } else {
                original
            };
            assert_eq!(actual, expected, "masked byte at offset {index}");
        }
        assert_eq!(mask_retiring_managed_regions(text, SYN, &BTreeSet::new()), text);

        let ranges: Vec<_> = iterate_lines("a\nbb\nccc").collect();
        assert_eq!(
            ranges,
            [
                ByteRange { start: 0, end: 2 },
                ByteRange { start: 2, end: 5 },
                ByteRange { start: 5, end: 8 },
            ]
        );
    }

    #[test]
    fn region_scanning_continues_after_unmatched_markers() {
        let text = "# <<< anvil-managed: stray\n\
                    # >>> anvil-managed: a\n\
                    body\n\
                    # <<< anvil-managed: wrong\n\
                    # <<< anvil-managed: a\n\
                    # >>> anvil-managed: b\n\
                    body\n\
                    # <<< anvil-managed: b\n";
        assert_eq!(managed_region_ids(text, SYN), ["a", "b"]);
    }

    #[test]
    fn upsert_propagates_malformed_marker_errors() {
        let malformed = "# >>> anvil-managed: r\nbody\n";
        let err = upsert_region(malformed, "r", "new body\n", SYN).unwrap_err();
        assert!(err.to_string().contains("opening sentinel"), "{err}");
    }

    #[test]
    fn trimming_leading_blank_lines_handles_tabs_and_both_newlines() {
        assert_eq!(trim_leading_blank_lines(" \t\r\n\t\nvalue"), "value");
        assert_eq!(trim_leading_blank_lines("\tvalue"), "\tvalue");
    }

    #[test]
    fn json_scan_handles_escaped_crlf_and_bare_cr_prefixes() {
        validate_json_comment_scan("\"escaped\\\r\nvalue\"").unwrap();
        assert_eq!(leading_newline_len("\rvalue"), 1);
    }

    // Marker parsing, repair, and placement contracts.

    #[test]
    fn mutation_contract_marker_repair_preserves_exact_line_boundaries() {
        let text = "# >>> anvil-managed: x\n\
                    # >>> anvil-managed: x\n\
                    body\n\
                    # <<< anvil-managed: x\n\
                    # <<< anvil-managed: x";
        assert_eq!(
            repair_markers(text, "x", SYN),
            MarkerRepair::Repaired("# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n".to_owned())
        );
    }

    #[test]
    fn mutation_contract_sentinel_trimming_removes_cr_and_lf_but_not_nul() {
        let text = "# >>> anvil-managed: x\r\nbody\r\n# <<< anvil-managed: x\r\n";
        assert_eq!(find_region(text, "x", SYN).unwrap().unwrap().body_str(), "body\r\n");
        assert_eq!(find_region("# >>> anvil-managed: x\0\n", "x", SYN).unwrap(), None);
    }

    #[test]
    fn mutation_contract_at_offset_is_clamped_to_the_host_length() {
        let actual = upsert_region_with_placement("host\n", "x", "body\n", SYN, RegionPlacement::At(usize::MAX)).unwrap();
        assert_eq!(actual, "host\n\n# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x\n");
    }

    #[test]
    fn mutation_contract_managed_sentinels_end_the_header() {
        for sentinel in ["# >>> anvil-managed: x\n", "# <<< anvil-managed: x\n"] {
            assert_eq!(start_region_offset(sentinel, SYN), 0);
        }
    }

    #[test]
    fn mutation_contract_fallible_region_operations_propagate_errors() {
        let malformed = "# >>> anvil-managed: x\nbody\n";
        upsert_region(malformed, "x", "new\n", SYN).unwrap_err();
        insert_after_region(malformed, "x", "extra\n", SYN).unwrap_err();
    }

    // Legacy lint-region migration contracts.

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_empty_legacy_region_reports_exact_table_names() {
        let text = "# >>> anvil-managed: anvil-lints\n\
                    # <<< anvil-managed: anvil-lints\n\
                    [lints]\n\
                    workspace = true\n";
        assert_eq!(
            adopt_unmanaged_toml_tables(text, "[lints]\nworkspace = true\n", SYN),
            TomlAdoption::Unrelocatable {
                table: "lints".to_owned(),
                tail_table: "lints".to_owned(),
            }
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_legacy_region_order_prefers_workspace_lints() {
        let text = "# >>> anvil-managed: anvil-workspace-lints\n\
                    # <<< anvil-managed: anvil-workspace-lints\n\
                    # >>> anvil-managed: anvil-lints\n\
                    # <<< anvil-managed: anvil-lints\n\
                    [workspace.lints]\n\
                    workspace = true\n\
                    [lints]\n\
                    workspace = true\n";
        let adoption = adopt_unmanaged_toml_tables(text, "[workspace.lints]\nworkspace = true\n[lints]\nworkspace = true\n", SYN);
        assert!(matches!(
            adoption,
            TomlAdoption::Unrelocatable { ref table, .. } if table == "workspace.lints"
        ));
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_legacy_masking_continues_to_the_second_region_kind() {
        let text = "# >>> anvil-managed: anvil-workspace-lints\n\
                    [workspace.metadata]\n\
                    # <<< anvil-managed: anvil-workspace-lints\n\
                    # >>> anvil-managed: anvil-lints\n\
                    [lints]\n\
                    # <<< anvil-managed: anvil-lints\n";
        let masked = mask_legacy_lint_region_to_header(text, SYN);
        assert!(masked.contains("[lints]"), "the second legacy header is restored:\n{masked}");
        assert!(!masked.contains("[workspace.metadata]"));
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_legacy_adoption_stops_at_the_next_managed_region() {
        let text = "# >>> anvil-managed: anvil-lints\n\
                    # <<< anvil-managed: anvil-lints\n\
                    rust.custom = \"warn\"\n\
                    # >>> anvil-managed: keep\n\
                    protected = true\n\
                    # <<< anvil-managed: keep\n";
        let adoption = adopt_unmanaged_toml_tables(text, "[lints.rust]\nmanaged = \"warn\"\n", SYN);
        assert!(
            matches!(
                adoption,
                TomlAdoption::Adopted { ref text, ref residue }
                    if text.contains("# >>> anvil-managed: keep")
                        && residue == "custom = \"warn\"\n"
            ),
            "the following managed region must not become dotted residue: {adoption:?}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn legacy_adoption_orders_managed_boundaries_before_later_table_headers() {
        let text = "# >>> anvil-managed: anvil-lints\n\
                    # <<< anvil-managed: anvil-lints\n\
                    rust.custom = \"warn\"\n\
                    # >>> anvil-managed: keep\n\
                    protected = true\n\
                    # <<< anvil-managed: keep\n\
                    [package]\n\
                    name = \"fixture\"\n";

        let adoption = adopt_unmanaged_toml_tables(text, "[lints.rust]\nmanaged = \"warn\"\n", SYN);

        let TomlAdoption::Adopted { text: remaining, residue } = adoption else {
            panic!("legacy dotted assignments should be adopted: {adoption:?}");
        };
        assert_eq!(residue, "custom = \"warn\"\n");
        assert!(remaining.contains("# >>> anvil-managed: keep\nprotected = true\n# <<< anvil-managed: keep\n"));
        assert!(remaining.ends_with("[package]\nname = \"fixture\"\n"));
        assert!(!remaining.contains("rust.custom"));
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_array_tables_never_match_managed_ordinary_tables() {
        assert_eq!(
            adopt_unmanaged_toml_tables("[bin]\nname = \"app\"\n", "[[bin]]\nname = \"app\"\n", SYN),
            TomlAdoption::Unchanged
        );
        assert_eq!(
            adopt_unmanaged_toml_tables("[[lints]]\nrust.foo = \"warn\"\n", "[lints.rust]\nfoo = \"warn\"\n", SYN),
            TomlAdoption::Unchanged
        );
    }

    // Dotted-table adoption and protected-boundary contracts.

    #[test]
    fn mutation_contract_dotted_adoption_rejects_invalid_internal_shapes() {
        let empty_path = HeadedTable {
            path: Vec::new(),
            header: ByteRange { start: 0, end: 0 },
            array_of_tables: false,
            values: TableValues::new(),
            entries: Vec::new(),
        };
        assert_eq!(adopt_dotted_child_assignments("", &[empty_path], &[], &[], &[]), None);

        let managed = HeadedTable {
            path: vec!["bin".to_owned(), "child".to_owned()],
            header: ByteRange { start: 0, end: 0 },
            array_of_tables: false,
            values: TableValues::new(),
            entries: Vec::new(),
        };
        let array_candidate = HeadedTable {
            path: vec!["bin".to_owned()],
            header: ByteRange { start: 0, end: 0 },
            array_of_tables: true,
            values: TableValues::new(),
            entries: vec![TableEntry {
                path: vec!["child".to_owned(), "extra".to_owned()],
                value: "1".to_owned(),
                span: ByteRange { start: 0, end: 15 },
            }],
        };
        assert_eq!(
            adopt_dotted_child_assignments("child.extra = 1", &[managed], &[array_candidate], &[15], &[],),
            None
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_patch_is_a_lint_insertion_boundary() {
        let text = "[package]\nname = \"x\"\n\n[patch.crates-io]\nx = \"1\"\n";
        assert_eq!(
            lint_region_placement("anvil-rust-lints", Some(text)),
            Some(RegionPlacement::At(text.find("[patch.crates-io]").unwrap()))
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_workspace_legacy_region_is_a_lint_insertion_boundary() {
        let legacy = "# >>> anvil-managed: anvil-workspace-lints\n\
                      [workspace.lints]\n\
                      workspace = true\n\
                      # <<< anvil-managed: anvil-workspace-lints\n";
        let text = format!("[workspace]\nmembers = []\n\n{legacy}");
        assert_eq!(
            lint_region_placement("anvil-workspace-rust-lints", Some(&text)),
            Some(RegionPlacement::At(text.find("# >>> anvil-managed:").unwrap()))
        );
    }

    // Residue preservation and canonical-value contracts.

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_dotted_adoption_continues_after_unrelated_entries() {
        let text = "[lints]\nworkspace = true\nrust.custom = \"warn\"\nrust.managed = \"warn\"\n";
        let (adopted, residue) = adopted_with_residue(text, "[lints.rust]\nmanaged = \"warn\"\n");
        assert_eq!(adopted, "[lints]\nworkspace = true\n");
        assert_eq!(residue, "custom = \"warn\"\n");
    }

    #[test]
    fn mutation_contract_dotted_adoption_uses_exact_protected_boundaries() {
        fn adoption(text: &str, entry_start: usize, protected: ByteRange) -> Option<TomlAdoption> {
            let managed = HeadedTable {
                path: vec!["lints".to_owned(), "rust".to_owned()],
                header: ByteRange { start: 0, end: 0 },
                array_of_tables: false,
                values: TableValues::new(),
                entries: Vec::new(),
            };
            let candidate = HeadedTable {
                path: vec!["lints".to_owned()],
                header: ByteRange { start: 0, end: 0 },
                array_of_tables: false,
                values: TableValues::new(),
                entries: vec![TableEntry {
                    path: vec!["rust".to_owned(), "custom".to_owned()],
                    value: "\"warn\"".to_owned(),
                    span: ByteRange {
                        start: entry_start,
                        end: text.len(),
                    },
                }],
            };
            adopt_dotted_child_assignments(text, &[managed], &[candidate], &[text.len()], &[protected])
        }

        for (text, entry_start, protected, expected_text) in [
            ("Xrust.custom = \"warn\"\n", 0, ByteRange { start: 0, end: 1 }, "X"),
            ("XYrust.custom = \"warn\"\n", 1, ByteRange { start: 0, end: 2 }, "XY"),
            ("XYrust.custom = \"warn\"\n", 2, ByteRange { start: 0, end: 2 }, "XY"),
        ] {
            let Some(TomlAdoption::Adopted { text, residue }) = adoption(text, entry_start, protected) else {
                panic!("the synthetic dotted entry must be adopted");
            };
            assert_eq!(text, expected_text);
            assert_eq!(residue, "custom = \"warn\"\n");
        }
    }

    #[test]
    fn mutation_contract_dotted_adoption_uses_exact_entry_and_table_ends() {
        let text = "rust.custom = \"warn\"TAIL";
        let boundary = text.find("TAIL").unwrap();
        let managed = HeadedTable {
            path: vec!["lints".to_owned(), "rust".to_owned()],
            header: ByteRange { start: 0, end: 0 },
            array_of_tables: false,
            values: TableValues::new(),
            entries: Vec::new(),
        };
        let candidate = HeadedTable {
            path: vec!["lints".to_owned()],
            header: ByteRange { start: 0, end: 0 },
            array_of_tables: false,
            values: TableValues::new(),
            entries: vec![TableEntry {
                path: vec!["rust".to_owned(), "custom".to_owned()],
                value: "\"warn\"".to_owned(),
                span: ByteRange { start: 0, end: text.len() },
            }],
        };

        assert_eq!(
            adopt_dotted_child_assignments(text, &[managed], &[candidate], &[boundary], &[]),
            Some(TomlAdoption::Adopted {
                text: "TAIL".to_owned(),
                residue: "custom = \"warn\"\n".to_owned(),
            })
        );
    }

    #[test]
    fn mutation_contract_final_clippy_parent_residue_stops_at_the_table_boundary() {
        let text = "workspace = trueXTAIL";
        let boundary = text.find("TAIL").unwrap();
        let managed = HeadedTable {
            path: vec!["lints".to_owned(), "clippy".to_owned()],
            header: ByteRange { start: 0, end: 0 },
            array_of_tables: false,
            values: TableValues::new(),
            entries: Vec::new(),
        };
        let candidate = HeadedTable {
            path: vec!["lints".to_owned()],
            header: ByteRange { start: 0, end: 0 },
            array_of_tables: false,
            values: TableValues::new(),
            entries: vec![TableEntry {
                path: vec!["workspace".to_owned()],
                value: "true".to_owned(),
                span: ByteRange { start: 0, end: text.len() },
            }],
        };

        assert_eq!(
            adopt_dotted_child_assignments(text, &[managed], &[candidate], &[boundary], &[]),
            Some(TomlAdoption::Adopted {
                text: "TAIL".to_owned(),
                residue: "[lints]\nworkspace = trueX\n".to_owned(),
            })
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_final_clippy_adoption_keeps_parent_residue() {
        let text = "[lints]\nworkspace = true\nclippy.custom = \"warn\"\nclippy.managed = \"warn\"\n[package]\nname = \"x\"\n";
        let (adopted, residue) = adopted_with_residue(text, "[lints.clippy]\nmanaged = \"warn\"\n");
        assert_eq!(adopted, "[lints]\n[package]\nname = \"x\"\n");
        assert_eq!(residue, "custom = \"warn\"\n[lints]\nworkspace = true\n");
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_no_matching_dotted_namespace_is_unchanged() {
        assert_eq!(
            adopt_unmanaged_toml_tables("[lints]\nworkspace = true\n", "[lints.rust]\nunsafe_code = \"warn\"\n", SYN),
            TomlAdoption::Unchanged
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_unrelocatable_table_path_uses_dot_separators() {
        let adoption = adopt_unmanaged_toml_tables(
            "[workspace]\nmembers = []\npackage.edition = \"2024\"\n",
            "[workspace]\nmembers = []\n[workspace.package]\nedition = \"2024\"\n",
            SYN,
        );
        assert_eq!(
            adoption,
            TomlAdoption::Unrelocatable {
                table: "workspace".to_owned(),
                tail_table: "workspace.package".to_owned(),
            }
        );
    }

    #[test]
    fn mutation_contract_inline_tables_have_canonical_values() {
        let value: Value = "{ z = 2, a = true }".parse().unwrap();
        assert_eq!(canonical_value(&value), r#"{"a": "true", "z": "2"}"#);
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn mutation_contract_root_adoption_stops_at_managed_regions() {
        let text = "edition = \"2024\"\n\
                    # >>> anvil-managed: keep\n\
                    setting = true\n\
                    # <<< anvil-managed: keep\n";
        assert_eq!(
            adopt_unmanaged_toml_tables(text, "edition = \"2024\"\n", SYN),
            TomlAdoption::Adopted {
                text: "# >>> anvil-managed: keep\nsetting = true\n# <<< anvil-managed: keep\n".to_owned(),
                residue: String::new(),
            }
        );
    }

    #[test]
    fn mutation_contract_entry_spans_are_sorted_and_bounded() {
        let text = "[lints]\nrust.first = 1\nplain = 2\nrust.last = 3\n";
        let tables = headed_tables(text).unwrap();
        let entries = &tables[0].entries;
        assert_eq!(
            entries
                .iter()
                .map(|entry| &text[entry.span.start..entry.span.end])
                .collect::<Vec<_>>(),
            ["rust.first = 1\n", "plain = 2\n", "rust.last = 3\n"]
        );
        assert_eq!(entries.last().unwrap().span.end, text.len());
    }

    #[test]
    fn mutation_contract_entry_start_defaults_to_byte_zero() {
        assert_eq!(entry_start(&Key::new("missing-span"), "value = 1"), 0);

        let document = Document::parse("first = 1\n").unwrap();
        let (key, _) = document.as_table().get_key_value("first").expect("the fixture declares the key");
        assert_eq!(entry_start(key, "first = 1\n"), 0);
    }

    #[test]
    fn mutation_contract_unterminated_closer_is_fully_masked() {
        let text = "# >>> anvil-managed: x\nbody\n# <<< anvil-managed: x";
        let masked = mask_managed_regions(text, SYN);
        assert_eq!(masked.len(), text.len());
        assert!(masked.chars().all(|character| character == ' ' || character == '\n'));
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn root_adoption_preserves_every_protected_boundary_and_exact_eof() {
        for newline in ["\n", "\r\n"] {
            let protected = render_region("retained", "generated = 7", SYN, newline);
            let header = format!("[later]{newline}value = 8{newline}");
            let text = format!("other = 2{newline}owned = 1{newline}{protected}{header}");
            let expected = format!("other = 2{newline}{protected}{header}");
            assert_eq!(
                adopt_unmanaged_toml_tables(&text, "owned = 1\n", SYN),
                TomlAdoption::Adopted {
                    text: expected,
                    residue: String::new()
                }
            );
        }
        assert_eq!(
            adopt_unmanaged_toml_tables("owned = 1", "owned = 1\n", SYN),
            TomlAdoption::Adopted {
                text: String::new(),
                residue: String::new()
            }
        );
        assert_eq!(
            adopt_unmanaged_toml_tables("unrelated = 1", "owned = 1\n", SYN),
            TomlAdoption::Unchanged
        );
        assert_eq!(entry_start(&Key::new("unspanned"), ""), 0);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native nested diagnostic-path matrix; focused dotted-key parsing and conflict cases remain interpreted"
    )]
    fn nested_adoption_refusals_preserve_complete_dot_separated_paths() {
        for (text, body, table, key) in [
            (
                "[lints.rust]\nsetting = 1\n",
                "[lints.rust]\nsetting = 2\n",
                "lints.rust",
                "setting",
            ),
            (
                "[workspace.lints]\nrust.setting = 1\n",
                "[workspace.lints.rust]\nsetting = 2\n",
                "workspace.lints",
                "workspace.lints.rust.setting",
            ),
            (
                "[tool.child]\nsetting = 1\n",
                "[tool.child]\nsetting = 2\n",
                "tool.child",
                "setting",
            ),
        ] {
            let TomlAdoption::Conflict {
                table: actual_table,
                key: actual_key,
                managed,
                hand_written,
            } = adopt_unmanaged_toml_tables(text, body, SYN)
            else {
                panic!("differing values require a conflict")
            };
            assert_eq!(actual_table, table);
            assert_eq!(actual_key, key);
            assert_eq!(managed, "2");
            assert_eq!(hand_written, "1");
        }
        let TomlAdoption::Unrelocatable { table, tail_table } = adopt_unmanaged_toml_tables(
            "[first.child]\nextra = 1\n[last.child]\nowned = 2\n",
            "[first.child]\nowned = 1\n[last.child]\nowned = 2\n",
            SYN,
        ) else {
            panic!("extras outside the final managed table cannot move")
        };
        assert_eq!(table, "first.child");
        assert_eq!(tail_table, "last.child");
    }

    #[test]
    #[cfg_attr(miri, ignore = "native TOML adoption/placement policy")]
    fn clippy_outside_lints_does_not_move_unrelated_parent_values() {
        let text = "[tool]\nother = 9\nclippy.managed = 1\n";
        let TomlAdoption::Adopted { text, residue } = adopt_unmanaged_toml_tables(text, "[tool.clippy]\nmanaged = 1\n", SYN) else {
            panic!("the matching dotted assignment is adopted")
        };
        assert_eq!(text, "[tool]\nother = 9\n");
        assert_eq!(residue, "");
    }

    #[test]
    fn mixed_legacy_header_and_protected_boundaries_find_the_nearest_successor() {
        for mut boundaries in [[9, 3, 7, 1], [7, 1, 9, 3], [3, 9, 1, 7]] {
            sort_boundaries(&mut boundaries);
            assert_eq!(boundaries, [1, 3, 7, 9]);
            for (start, expected) in [(0, 1), (1, 3), (2, 3), (3, 7), (7, 9), (9, 12)] {
                assert_eq!(boundary_after(&boundaries, start, 12), expected);
            }
        }
    }
    #[test]
    fn regression_json_comment_boundaries_preserve_exact_physical_lines() {
        for (text, expected) in [
            ("\"\"\n// actual\n", vec!["// actual\n"]),
            ("'a\\'b'\n// actual\n", vec!["// actual\n"]),
            ("\"\\\\\"\n// actual\n", vec!["// actual\n"]),
            ("\"a\\\n// hidden\nb\"\n// actual\n", vec!["// actual\n"]),
            ("/* *x\n// hidden\n*/\n// actual\n", vec!["// actual\n"]),
            ("/**/\"x\n// hidden\n\"\n// actual\n", vec!["// actual\n"]),
            ("/**//*\n// hidden\n*/\n// actual\n", vec!["// actual\n"]),
            ("/* */'x\n// hidden\n'\n// actual\n", vec!["// actual\n"]),
            ("// \" /*\n// actual\n", vec!["// \" /*\n", "// actual\n"]),
            ("x/ x* \n// actual\n", vec!["// actual\n"]),
            ("//\n// actual\n", vec!["//\n", "// actual\n"]),
            (" /\n// actual\n", vec!["// actual\n"]),
            (" /*/\n// hidden\n*/\n// actual\n", vec!["// actual\n"]),
            ("/* * /\n// hidden\n*/\n// actual\n", vec!["// actual\n"]),
            ("not a comment\n", vec![]),
        ] {
            assert_eq!(
                json_comment_lines(text)
                    .map(|range| &text[range.start..range.end])
                    .collect::<Vec<_>>(),
                expected,
                "{text:?}"
            );
        }
    }

    #[test]
    fn regression_json_validation_handles_adjacent_lexical_delimiters() {
        for text in [
            "\"a\\\r\n\"",
            "\"a\\\rb\"",
            "\"a\\\r\"",
            "\"\\\\\"",
            "/**/x",
            "//\r\n",
            "/* * / */",
            "//\"",
        ] {
            validate_json_comment_scan(text).unwrap_or_else(|error| panic!("{text:?}: {error}"));
        }
        let unterminated_quote = "JSON-like host contains an unterminated quoted string; close it before managing regions";
        for (text, expected) in [
            ("/**/\"", unterminated_quote),
            ("/**//\"", unterminated_quote),
            ("//\n\"", unterminated_quote),
            ("\"a\\\r\n\"\n\"", unterminated_quote),
            (
                "\"a\\x\n\"",
                "JSON-like host contains an unescaped line ending inside a quoted string; escape it or close the string",
            ),
            (
                "/* * /",
                "JSON-like host contains an unterminated block comment; close it before managing regions",
            ),
            ("'a\\'", unterminated_quote),
        ] {
            let error = validate_json_comment_scan(text).unwrap_err();
            assert_eq!(error.to_string(), expected, "{text:?}");
        }
        let error = HostScanner::Json
            .remove("/* unfinished", "id", CommentSyntax::SlashSlash)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "JSON-like host contains an unterminated block comment; close it before managing regions"
        );
    }
}
