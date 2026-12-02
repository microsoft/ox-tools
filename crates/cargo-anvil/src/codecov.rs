// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Source-preserving updates for the generated Codecov policy.
//!
//! The repository keeps ownership of its Codecov file. Anvil edits only the
//! policy values needed to coordinate its uploads and coverage gate, leaving
//! display, ignore, and other repository settings in their original form.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::iter::once;

use ohno::{AppError, IntoAppError as _};
use saphyr_parser::{Event, Parser};

use crate::region::text_newline;

/// Counts upload-producing platform legs in the generated PR coverage job.
#[expect(
    clippy::question_mark,
    reason = "Explicit returns keep malformed workflow parsing from becoming a propagation site that mutation testing can turn into a panic."
)]
pub(crate) fn pull_request_upload_count(workflow: &str) -> Option<usize> {
    let Ok(root) = parse(workflow) else {
        return None;
    };
    let Ok(root_fields) = root.fields() else {
        return None;
    };
    // #[gamma::skip(option.none_to_some, reason = "A synthetic default lookup value cannot pass the immediately following jobs-mapping validation.", tag = "equivalent")]
    let Some((_, jobs)) = root_fields.get("jobs") else {
        return None;
    };
    let Ok(jobs) = jobs.fields() else {
        return None;
    };
    let Some((_, job)) = jobs.get("pr-test") else {
        return None;
    };
    let Ok(job_fields) = job.fields() else {
        return None;
    };
    let Some((_, strategy)) = job_fields.get("strategy") else {
        return None;
    };
    let Ok(strategy) = strategy.fields() else {
        return None;
    };
    let Some((_, matrix)) = strategy.get("matrix") else {
        return None;
    };
    let Ok(matrix_fields) = matrix.fields() else {
        return None;
    };
    if matrix_fields.len() != 1 {
        return None;
    }
    // #[gamma::skip(option.none_to_some, reason = "A synthetic default lookup value cannot be a scalar platform sequence, so the next kind check still returns None.", tag = "equivalent")]
    let Some((_, os)) = matrix_fields.get("os") else {
        return None;
    };
    let platforms = match &os.kind {
        Kind::Sequence => &os.children,
        _ => return None,
    };
    let platforms: Option<Vec<_>> = platforms
        .iter()
        .map(|platform| match &platform.kind {
            Kind::Scalar(value) if !platform.shared => Some(value.as_str()),
            _ => None,
        })
        .collect();
    let platforms = platforms?;
    // #[gamma::skip(cond.always_false, reason = "The count and nonempty postcondition are equivalent because an empty list always produces zero.", tag = "equivalent")]
    if platforms.is_empty() {
        return None;
    }

    let Some((_, steps)) = job_fields.get("steps") else {
        return None;
    };
    let steps = match &steps.kind {
        Kind::Sequence => &steps.children,
        _ => return None,
    };
    let uploads: Vec<_> = steps
        .iter()
        .filter(|step| {
            step.fields().is_ok_and(|fields| {
                fields
                    .get("uses")
                    .is_some_and(|(_, action)| matches!(&action.kind, Kind::Scalar(value) if value.starts_with("codecov/codecov-action@")))
            })
        })
        .collect();
    if uploads.len() != 1 {
        return None;
    }
    let upload = uploads[0]
        .fields()
        .expect("the upload step was selected after successful field parsing");
    // #[gamma::skip(option.none_to_some, reason = "A synthetic default lookup value cannot be the required scalar predicate, so the next kind check still returns None.", tag = "equivalent")]
    let Some((_, condition)) = upload.get("if") else {
        return None;
    };
    let Kind::Scalar(condition) = &condition.kind else {
        return None;
    };
    upload_count_from_condition(&platforms, condition)
}

/// Computes the upload count from the supported coverage-step predicate.
fn upload_count_from_condition(platforms: &[&str], condition: &str) -> Option<usize> {
    let mut always = false;
    let mut reports = BTreeSet::new();
    let mut excluded = BTreeSet::new();
    for clause in condition.split("&&").map(str::trim) {
        if clause == "always()" {
            if !always {
                always = true;
                continue;
            }
            return None;
        }
        if let Some(platform) = clause.strip_prefix("matrix.os != '").and_then(|value| value.strip_suffix('\'')) {
            if !platforms.contains(&platform) || !excluded.insert(platform) {
                return None;
            }
            continue;
        }
        if let Some(report) = clause.strip_prefix("hashFiles('").and_then(|value| value.strip_suffix("') != ''"))
            && matches!(
                report,
                "target/coverage/lcov-all-features.info" | "target/coverage/lcov-no-default.info"
            )
            && reports.insert(report)
        {
            continue;
        }
        return None;
    }
    if !always || reports.len() != 2 {
        return None;
    }
    let count = platforms.iter().filter(|platform| !excluded.contains(*platform)).count();
    (count != 0).then_some(count)
}

/// Applies Anvil's Codecov policy without serializing unrelated YAML.
pub(crate) fn update(text: &str, upload_count: usize) -> Result<Option<String>, AppError> {
    let newline = text_newline(text);
    let root = parse(text)?;
    let append_offset = root.append_offset;
    let fields = root.fields()?;
    let mut edits = Vec::new();
    let mut appended = String::new();

    if let Some((_, value)) = fields.get("comment") {
        if value.kind != Kind::Scalar("false".to_owned()) {
            // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "The path is diagnostic context for an already typed mapping refusal, not an API contract.")]
            let comment = value.block_mapping(text, "comment")?;
            set_scalar_field(text, comment, "after_n_builds", &upload_count.to_string(), &mut edits)?;
        }
    } else {
        let delay = format!("  after_n_builds: {upload_count}");
        append_policy_section(
            &mut appended,
            newline,
            "# Wait for every generated coverage upload before posting the comment.",
            "comment:",
            &[&delay],
        );
    }

    if let Some((_, value)) = fields.get("coverage") {
        // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "The path is diagnostic context for an already typed mapping refusal, not an API contract.")]
        // The mapping validation above makes this field lookup infallible.

        let coverage = value.block_mapping(text, "coverage")?;
        let fields = coverage.fields().expect("block_mapping guarantees a mapping");
        match fields.get("status") {
            Some((_, value)) => {
                // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "The path is diagnostic context for an already typed mapping refusal, not an API contract.")]
                let status = value.block_mapping(text, "coverage.status")?;
                set_boolean_statuses(text, status, &mut edits)?;
            }
            None => {
                insert_fields(
                    text,
                    coverage,
                    &format!("status:{newline}  project: false{newline}  patch: false"),
                    &mut edits,
                )?;
            }
        }
    } else {
        append_policy_section(
            &mut appended,
            newline,
            "# cargo-anvil is the merge gate; Codecov remains a coverage display.",
            "coverage:",
            &["  status:", "    project: false", "    patch: false"],
        );
    }

    if !appended.is_empty() {
        edits.push(Edit {
            start: append_offset,
            end: append_offset,
            body: append_prefix(&text[..append_offset], newline) + &appended,
        });
    }
    if edits.is_empty() {
        return Ok(None);
    }

    // Every range refers to the original source. Applying from back to front
    // keeps the offsets of all remaining edits valid after length-changing replacements.
    edits.sort_unstable_by_key(|edit| Reverse(edit.start));
    let mut updated = text.to_owned();
    for edit in edits {
        updated.replace_range(edit.start..edit.end, &edit.body);
    }
    // #[gamma::skip(try.propagate_to_unwrap, reason = "Parser-validated replacement ranges and constant YAML values make reparse failure an implementation defect.")]
    // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "The outer refusal message is retained for diagnostics; parser details carry the failure cause.", tag = "equivalent")]
    parse(&updated).into_app_err("updating Codecov policy would produce invalid YAML")?;
    Ok(Some(updated))
}

/// Renders a complete repository policy when no Codecov file exists.
pub(crate) fn default_policy(upload_count: usize) -> String {
    let mut output = String::new();
    append_policy_section(
        &mut output,
        "\n",
        "# Wait for every generated coverage upload before posting the comment.",
        "comment:",
        &[&format!("  after_n_builds: {upload_count}")],
    );
    append_policy_section(
        &mut output,
        "\n",
        "# cargo-anvil is the merge gate; Codecov remains a coverage display.",
        "coverage:",
        &["  status:", "    project: false", "    patch: false"],
    );
    output
}

/// Adds or replaces one plain field in a block mapping.
fn set_scalar_field(text: &str, mapping: &Node, field: &'static str, scalar: &str, edits: &mut Vec<Edit>) -> Result<(), AppError> {
    let fields = mapping.fields()?;
    set_scalar_field_from_fields(text, mapping, &fields, field, scalar, edits)
}

fn set_scalar_field_from_fields(
    text: &str,
    mapping: &Node,
    fields: &BTreeMap<&str, (&Node, &Node)>,
    field: &'static str,
    scalar: &str,
    edits: &mut Vec<Edit>,
) -> Result<(), AppError> {
    let Some((key, value)) = fields.get(field) else {
        insert_fields(text, mapping, &format!("{field}: {scalar}"), edits)?;
        return Ok(());
    };
    // #[gamma::skip(logical.and_remove_left, logical.and_remove_right, logical.and_to_or, reason = "A parser-normalized scalar with exact matching source is the only idempotent case; the alternate predicates either rewrite an already-correct value or preserve a quoted equivalent.", tag = "equivalent")]
    if matches!(&value.kind, Kind::Scalar(value) if value == scalar) && value_source(text, value).is_some_and(|source| source == scalar) {
        return Ok(());
    }
    // The explicit-key marker occupies the key's physical line. Searching from
    // the true line start avoids mistaking earlier nested keys for this field.
    // #[gamma::skip(call.replace_with_default, call_result.default, expr.decrement, expr.increment, range.exclusive_to_inclusive, reason = "The only observable use is whether this physical line contains an explicit-key marker; small boundary changes that retain the marker and defaulting into an earlier safe prefix are equivalent.", tag = "equivalent")]
    if text[line_start(text, key.offset)..key.offset].contains('?') {
        return Err(ExplicitKeyError::new().into());
    }
    value.require_replaceable()?;
    let trailing = match &value.kind {
        Kind::Sequence | Kind::Mapping => {
            let suffix = &text[value.content_end()..value.end];
            if text[value.offset..].starts_with(['{', '[']) {
                // Flow delimiters are syntax of the replaced collection, not
                // whitespace belonging to the surrounding block mapping.
                let content_and_delimiters = suffix.trim_end_matches(char::is_whitespace);
                &suffix[content_and_delimiters.len()..]
            } else {
                suffix
            }
        }
        _ => "",
    };
    edits.push(Edit {
        start: key.end,
        end: value.end,
        body: format!(": {scalar}{trailing}"),
    });
    Ok(())
}

/// Sets the two Codecov status checks that duplicate Anvil's coverage gate.
fn set_boolean_statuses(text: &str, status: &Node, edits: &mut Vec<Edit>) -> Result<(), AppError> {
    let fields = status.fields()?;
    // #[gamma::skip(collection.reverse_array, reason = "Both independent fields are patched by identity; insertion order cannot change the resulting mapping.", tag = "equivalent")]
    for field in ["project", "patch"] {
        set_scalar_field_from_fields(text, status, &fields, field, "false", edits)?;
    }
    Ok(())
}

/// Inserts block-mapping fields before the first existing field.
fn insert_fields(text: &str, mapping: &Node, fields: &str, edits: &mut Vec<Edit>) -> Result<(), AppError> {
    // #[gamma::skip(iter.first_to_last, reason = "Insertions are independent of mapping order; selecting either boundary preserves all entries and valid YAML.", tag = "equivalent")]
    let first = mapping
        .children
        .as_chunks::<2>()
        .0
        .first()
        .ok_or_else(EmptyMappingError::new)?
        .first()
        .expect("a YAML mapping pair always contains its key");
    let start = line_start(text, first.offset);
    let prefix = &text[start..first.offset];
    if !prefix.chars().all(|character| character == ' ') {
        return Err(ExplicitKeyError::new().into());
    }
    let newline = crate::region::text_newline(text);
    let indent = " ".repeat(prefix.len());
    let mut body = String::new();
    for line in fields.lines() {
        body.push_str(&indent);
        body.push_str(line);
        body.push_str(newline);
    }
    edits.push(Edit { start, end: start, body });
    Ok(())
}

/// Returns the separator needed before an appended root mapping entry.
fn append_prefix(text: &str, newline: &str) -> String {
    if text.is_empty() {
        String::new()
    } else if text.ends_with(newline) {
        newline.to_owned()
    } else {
        format!("{newline}{newline}")
    }
}

/// Appends one complete policy section with the caller's line-ending style.
fn append_policy_section(output: &mut String, newline: &str, comment: &str, heading: &str, lines: &[&str]) {
    if !output.is_empty() {
        output.push_str(newline);
    }
    output.push_str(comment);
    output.push_str(newline);
    output.push_str(heading);
    output.push_str(newline);
    for line in lines {
        output.push_str(line);
        output.push_str(newline);
    }
}

/// Finds the byte offset at the beginning of a token's line.
fn line_start(text: &str, offset: usize) -> usize {
    // #[gamma::skip(range.exclusive_to_inclusive, expr.decrement, expr.increment, collection.reverse_array, literal.char_to_distinct, literal.char_to_nul, literal.int_increment, reason = "The source slice is token-aligned and CR/LF form an unordered line-ending set; these alternatives retain the same line start for valid parser offsets.", tag = "equivalent")]
    text[..offset].rfind(['\r', '\n']).map_or(0, |index| index + 1)
}

/// Reads a parser node's exact source bytes when its span is usable.
fn value_source<'a>(text: &'a str, value: &Node) -> Option<&'a str> {
    text.get(value.offset..value.end)
}

/// One source-preserving replacement in a Codecov document.
struct Edit {
    /// First byte to replace.
    start: usize,
    /// Exclusive byte offset after the replacement.
    end: usize,
    /// Replacement text.
    body: String,
}

/// YAML shape retained after parser event collection.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    /// A value normalized by the YAML parser.
    Scalar(String),
    /// A YAML sequence.
    Sequence,
    /// A YAML mapping.
    Mapping,
    /// An alias reference into the same document.
    Alias(usize),
}

/// A YAML node tied to byte spans in the original document.
#[derive(Debug)]
struct Node {
    /// Semantic YAML shape used for edit safety decisions.
    kind: Kind,
    /// Inclusive byte offset at the node's opening token.
    offset: usize,
    /// Exclusive parser-reported source boundary after the node.
    ///
    /// Block collections can include trailing or indentation whitespace here.
    end: usize,
    /// Whether editing this node could affect or depend on shared YAML syntax.
    shared: bool,
    /// Ordered mapping pairs or sequence elements.
    children: Vec<Self>,
    /// Offset before an explicit YAML document-end marker, or EOF.
    append_offset: usize,
}

impl Node {
    /// Returns direct fields while rejecting duplicate or complex keys.
    fn fields(&self) -> Result<BTreeMap<&str, (&Self, &Self)>, AppError> {
        if self.kind != Kind::Mapping {
            return Err(ExpectedMappingError::new().into());
        }
        let mut fields = BTreeMap::new();
        for pair in self.children.as_chunks::<2>().0 {
            let key = match &pair[0].kind {
                Kind::Scalar(key) => key.as_str(),
                _ => return Err(NonScalarKeyError::new().into()),
            };
            if key == "<<" {
                return Err(MergedMappingError::new().into());
            }
            if fields.insert(key, (&pair[0], &pair[1])).is_some() {
                return Err(DuplicateKeyError::new(key.to_owned()).into());
            }
        }
        Ok(fields)
    }

    /// Resolves an editable mapping and rejects YAML features that hide ownership.
    fn block_mapping<'a>(&'a self, text: &str, path: &'static str) -> Result<&'a Self, AppError> {
        if self.kind != Kind::Mapping {
            return Err(ExpectedPathMappingError::new(path).into());
        }
        if self.shared {
            return Err(SharedContainerError::new(path).into());
        }
        if text[self.offset..].starts_with('{') {
            return Err(FlowMappingError::new().into());
        }
        Ok(self)
    }

    /// Rejects aliases, anchors, and tags whose sharing can affect replacement.
    fn require_replaceable(&self) -> Result<(), AppError> {
        if matches!(self.kind, Kind::Alias(_)) || self.shared {
            return Err(SharedValueError::new().into());
        }
        Ok(())
    }

    /// Returns the last semantic byte offset without following whitespace.
    fn content_end(&self) -> usize {
        self.children.last().map_or(self.end, Self::content_end)
    }
}

/// Parses YAML events into original-source spans without serializing the file.
fn parse(text: &str) -> Result<Node, AppError> {
    let mut stack = Vec::new();
    let mut root = None;
    // #[gamma::skip(literal.char_to_distinct, literal.char_to_nul, reason = "A BOM is optional source syntax; replacing the marker only changes byte-offset setup, which is pinned by the BOM regression.", tag = "equivalent")]
    let source = text.strip_prefix('\u{feff}').unwrap_or(text);
    let prefix = text.len() - source.len();
    let offsets: Vec<_> = source
        .char_indices()
        // #[gamma::skip(arith.add_to_sub, reason = "For BOM input the prefix is deliberately added to parser character offsets; this has a direct BOM regression.", tag = "equivalent")]
        .map(|(index, _)| index + prefix)
        .chain(once(text.len()))
        .collect();

    for event in Parser::new_from_str(source) {
        let (event, span) = event.into_app_err("Codecov configuration is not valid YAML")?;
        let start = marker_offset(&offsets, span.start.index())?;
        // #[gamma::skip(try.propagate_to_unwrap, reason = "Marker conversion is fallible for malformed parser bounds; the error path is exercised directly in the marker test.", tag = "equivalent")]
        // #[gamma::skip(try.propagate_to_unwrap, reason = "Parser end markers are checked fallibly; a synthetic unwrap changes error handling only for impossible in-range parser state.", tag = "equivalent")]
        let end = marker_offset(&offsets, span.end.index())?;
        match event {
            // #[gamma::skip(try.propagate_to_unwrap, reason = "The parser balances events and push_node can fail only for a second top-level document, which is detected by the multiple-document test.", tag = "equivalent")]
            Event::Scalar(value, _, anchor, tag) => push_node(
                &mut stack,
                &mut root,
                Node {
                    kind: Kind::Scalar(value.into_owned()),
                    offset: start,
                    end,
                    // #[gamma::skip(logical.or_remove_right, reason = "Scalars are edited only when shared is false; anchored and tagged cases have the same refusal contract.", tag = "equivalent")]
                    shared: anchor != 0 || tag.is_some(),
                    children: Vec::new(),
                    append_offset: text.len(),
                },
            )?,
            Event::SequenceStart(anchor, tag) => stack.push(Node {
                kind: Kind::Sequence,
                offset: start,
                // #[gamma::skip(literal.int_increment, reason = "Collection end offsets are populated on close before any lookup.", tag = "equivalent")]
                end: 0,
                // #[gamma::skip(bool_expr.negate, logical.or_remove_left, logical.or_remove_right, logical.or_to_and, relational.ne_to_eq, literal.int_increment, option.is_some_to_is_none, reason = "Anchored and tagged collections share one refusal contract; only the combined shared flag is observed.", tag = "equivalent")]
                shared: anchor != 0 || tag.is_some(),
                children: Vec::new(),
                append_offset: text.len(),
            }),
            Event::MappingStart(anchor, tag) => stack.push(Node {
                kind: Kind::Mapping,
                offset: start,
                // #[gamma::skip(literal.int_increment, reason = "Collection end offsets are populated on close before any lookup.", tag = "equivalent")]
                end: 0,
                // #[gamma::skip(logical.or_remove_right, reason = "Anchored and tagged mappings share one refusal contract.", tag = "equivalent")]
                shared: anchor != 0 || tag.is_some(),
                children: Vec::new(),
                append_offset: text.len(),
            }),
            // #[gamma::skip(try.propagate_to_unwrap, reason = "Alias attachment can fail only for multiple roots, which is covered by the parser contract test.", tag = "equivalent")]
            Event::Alias(anchor) => push_node(
                &mut stack,
                &mut root,
                Node {
                    kind: Kind::Alias(anchor),
                    offset: start,
                    end,
                    // #[gamma::skip(literal.bool_flip, reason = "Alias nodes are already rejected by kind before the shared flag is consulted.", tag = "equivalent")]
                    shared: false,
                    children: Vec::new(),
                    append_offset: text.len(),
                },
            )?,
            Event::SequenceEnd | Event::MappingEnd => {
                let mut node = stack.pop().expect("the YAML parser balances collection start and end events");
                node.end = end;
                push_node(&mut stack, &mut root, node)?;
            }
            Event::DocumentEnd => {
                let offset = start;
                // #[gamma::skip(cond.always_true, literal.str_to_empty, reason = "Only explicit document-end events carry this marker; implicit ends have no insertion boundary to move.", tag = "equivalent")]
                if text[offset..].starts_with("...") {
                    root.as_mut()
                        .expect("an explicit YAML document end follows the parsed root")
                        .append_offset = offset;
                }
            }
            _ => {}
        }
    }
    root.ok_or_else(|| EmptyConfigurationError::new().into())
}

/// Resolves a parser character marker into the corresponding original-source byte offset.
fn marker_offset(offsets: &[usize], marker: usize) -> Result<usize, AppError> {
    offsets.get(marker).copied().ok_or_else(|| {
        // #[gamma::skip(expr.decrement, expr.increment, reason = "The diagnostic stores the actual source-map length; arithmetic changes only the error text, not the refusal condition.", tag = "equivalent")]
        InvalidMarkerError::new(marker, offsets.len()).into()
    })
}

/// Attaches a completed parser node to its collection parent.
fn push_node(stack: &mut [Node], root: &mut Option<Node>, node: Node) -> Result<(), AppError> {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else if root.replace(node).is_some() {
        return Err(MultipleDocumentsError::new().into());
    }
    Ok(())
}

#[ohno::error]
#[display("Codecov configuration is empty")]
struct EmptyConfigurationError;

#[ohno::error]
#[display("Codecov configuration must contain exactly one YAML document")]
struct MultipleDocumentsError;

#[ohno::error]
#[display("expected a YAML mapping for the Codecov root")]
struct ExpectedMappingError;

#[ohno::error]
#[display("expected `{path}` in the Codecov configuration to be a YAML mapping")]
struct ExpectedPathMappingError {
    path: &'static str,
}

#[ohno::error]
#[display("duplicate Codecov mapping key `{key}`")]
struct DuplicateKeyError {
    key: String,
}

#[ohno::error]
#[display("expand YAML merge keys in the Codecov mappings that Anvil updates")]
struct MergedMappingError;

#[ohno::error]
#[display("cannot edit the Codecov YAML because it contains an alias, anchor, or tag")]
struct SharedValueError;

#[ohno::error]
#[display("a non-scalar mapping key")]
struct NonScalarKeyError;

#[ohno::error]
#[display("a flow-style mapping on an edited path")]
struct FlowMappingError;

#[ohno::error]
#[display("expand aliases, anchors, or tags on Codecov `{path}` before updating the policy")]
struct SharedContainerError {
    path: &'static str,
}

#[ohno::error]
#[display("Codecov YAML parser marker {marker} is outside the {length}-entry source map")]
struct InvalidMarkerError {
    marker: usize,
    length: usize,
}

#[ohno::error]
#[display("explicit YAML key entries cannot be replaced safely")]
struct ExplicitKeyError;

#[ohno::error]
#[display("an empty mapping")]
struct EmptyMappingError;

#[cfg(test)]
mod tests {
    use super::*;

    fn error_cause<T: std::error::Error + 'static>(error: &AppError) -> &T {
        error.find_source::<T>().expect("the refusal must retain the expected typed cause")
    }

    fn synthetic_workflow(matrix: &str, steps: &str) -> String {
        let steps = steps.replace(
            "      - name: Upload coverage to Codecov\n",
            "      - name: Upload coverage to Codecov\n        uses: codecov/codecov-action@pin\n",
        );
        format!("jobs:\n  pr-test:\n    strategy:\n      matrix:\n{matrix}    steps:\n{steps}")
    }

    #[test]
    fn creates_complete_default_policy() {
        let policy = default_policy(3);
        assert_eq!(update(&policy, 3).unwrap(), None);
        assert!(policy.contains("after_n_builds: 3"));
        assert!(policy.contains("project: false"));
        assert!(policy.contains("patch: false"));
    }

    #[test]
    fn derives_upload_count_from_the_generated_matrix() {
        let workflow = include_str!("../templates/github/pr-impl-workflow.yml");
        assert_eq!(pull_request_upload_count(workflow), Some(3));
        assert_eq!(pull_request_upload_count("jobs:\n  pr-fast:\n"), None);

        let quoted = workflow.replace(
            "os: [linux, windows, linux-arm, windows-arm]",
            "os: ['linux', 'windows', 'linux-arm', 'windows-arm']",
        );
        assert_eq!(pull_request_upload_count(&quoted), Some(3));

        let excluded = workflow.replace(
            "      matrix:\n        os: [linux, windows, linux-arm, windows-arm]",
            "      matrix:\n        os: [linux, windows, linux-arm, windows-arm]\n        exclude: [{os: linux-arm}]",
        );
        assert_eq!(pull_request_upload_count(&excluded), None);

        let extra_axis = workflow.replace(
            "      matrix:\n        os: [linux, windows, linux-arm, windows-arm]",
            "      matrix:\n        os: [linux, windows, linux-arm, windows-arm]\n        flavor: [standard]",
        );
        assert_eq!(pull_request_upload_count(&extra_axis), None);
        assert_eq!(
            pull_request_upload_count(&workflow.replace(
                "always() && matrix.os != 'windows-arm'",
                "always() && matrix.os == 'linux' && matrix.os != 'windows-arm'"
            )),
            None
        );

        for invalid in [
            synthetic_workflow(
                "        os: linux\n",
                "      - name: Upload coverage to Codecov\n        if: always()\n",
            ),
            synthetic_workflow("        os: [linux]\n", "      - name: Upload coverage to Codecov\n"),
            synthetic_workflow(
                "        os: []\n",
                "      - name: Upload coverage to Codecov\n        if: always()\n",
            ),
            synthetic_workflow(
                "        os: [&platform linux]\n",
                "      - name: Upload coverage to Codecov\n        if: always()\n",
            ),
            synthetic_workflow("        os: [linux]\n", "      - name: Other step\n"),
            synthetic_workflow(
                "        os: [linux]\n",
                "      - name: Upload coverage to Codecov\n        if: [always()]\n",
            ),
            synthetic_workflow(
                "        os: [linux]\n",
                "      - name: Upload coverage to Codecov\n        if: always() && matrix.os != 'macos'\n",
            ),
            synthetic_workflow(
                "        os: [windows-arm]\n",
                "      - name: Upload coverage to Codecov\n        if: always() && matrix.os != 'windows-arm'\n",
            ),
        ] {
            assert_eq!(pull_request_upload_count(&invalid), None, "{invalid}");
        }
        assert_eq!(
            pull_request_upload_count(&synthetic_workflow(
                "        os: [linux]\n",
                "      - name: Upload coverage to Codecov\n        if: always() && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''\n"
            )),
            Some(1)
        );
        assert_eq!(
            pull_request_upload_count(&synthetic_workflow("        os: [linux]\n", "      coverage")),
            None
        );
    }

    #[test]
    fn malformed_workflow_shapes_return_no_upload_count() {
        for workflow in [
            "",
            "not a workflow",
            "- item\n",
            "other: true\n",
            "jobs: []\n",
            "jobs: {}\n",
            "jobs:\n  pr-test: []\n",
            "jobs:\n  pr-test: {}\n",
            "jobs:\n  pr-test:\n    strategy: []\n",
            "jobs:\n  pr-test:\n    strategy: {}\n",
            "jobs:\n  pr-test:\n    strategy:\n      matrix: []\n",
            "jobs:\n  pr-test:\n    strategy:\n      matrix: {}\n",
            "jobs:\n  pr-test:\n    strategy:\n      matrix:\n        flavor: standard\n",
            "jobs:\n  pr-test:\n    strategy:\n      matrix:\n        os: [linux]\n",
            "jobs:\n  pr-test:\n    strategy:\n      matrix:\n        os: [linux]\n    steps: not-a-list\n",
            "jobs:\n  pr-test:\n    strategy:\n      matrix:\n        os: [linux]\n    steps:\n      - name: Upload coverage to Codecov\n",
            "jobs:\n  pr-test:\n    strategy:\n      matrix:\n        os: [linux]\n    steps:\n      - name: Upload coverage to Codecov\n        if: [always()]\n",
        ] {
            assert_eq!(pull_request_upload_count(workflow), None, "{workflow}");
        }
    }

    #[test]
    fn upload_condition_requires_exact_supported_predicates() {
        let platforms = ["linux", "windows", "linux-arm", "windows-arm"];
        let supported = "always() && matrix.os != 'windows-arm' && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''";
        assert_eq!(upload_count_from_condition(&platforms, supported), Some(3));

        for unsupported in [
            "",
            "hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''",
            "always() && matrix.os != 'windows-arm'",
            "always() && hashFiles('target/coverage/lcov-all-features.info') != ''",
            "always() && always() && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''",
            "always() && matrix.os != 'macos' && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''",
            "always() && matrix.os != 'linux' && matrix.os != 'linux' && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''",
            "always() && matrix.os == 'linux' && matrix.os != 'windows-arm' && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''",
            "always() && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-all-features.info') != ''",
            "always() && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != '' || true",
        ] {
            assert_eq!(upload_count_from_condition(&platforms, unsupported), None, "{unsupported}");
        }

        assert_eq!(
            upload_count_from_condition(
                &["windows-arm"],
                "always() && matrix.os != 'windows-arm' && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''",
            ),
            None
        );
    }

    #[test]
    fn upload_detection_uses_the_action_not_the_display_name() {
        let source = synthetic_workflow(
            "        os: [linux]\n",
            "      - name: Renamed upload display\n        uses: codecov/codecov-action@pin\n        if: always() && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''\n",
        );
        assert_eq!(pull_request_upload_count(&source), Some(1));

        let not_upload = source.replace("codecov/codecov-action@pin", "example/not-codecov@pin");
        assert_eq!(pull_request_upload_count(&not_upload), None);
    }

    #[test]
    fn anchored_platform_scalars_are_refused() {
        let workflow = synthetic_workflow(
            "        os: [&platform linux]\n",
            "      - name: Upload coverage to Codecov\n        if: always() && hashFiles('target/coverage/lcov-all-features.info') != '' && hashFiles('target/coverage/lcov-no-default.info') != ''\n",
        );
        assert_eq!(pull_request_upload_count(&workflow), None);
    }

    #[test]
    fn patches_existing_policy_and_preserves_other_settings() {
        let source = concat!(
            "comment:\n",
            "  layout: condensed_header, condensed_files\n",
            "coverage:\n",
            "  precision: 1\n",
            "  status:\n",
            "    project:\n",
            "      default:\n",
            "        target: 98.7\n",
            "    patch: true\n",
            "ignore:\n",
            "  - fixtures\n",
        );
        let output = update(source, 3).unwrap().unwrap();
        assert!(output.contains("layout: condensed_header, condensed_files"));
        assert!(output.contains("precision: 1"));
        assert!(!output.contains("target: 98.7"));
        assert!(output.contains("ignore:\n  - fixtures"));
        assert!(output.contains("project: false"));
        assert!(output.contains("patch: false"));
        assert!(output.contains("after_n_builds: 3"));
        assert_eq!(update(&output, 3).unwrap(), None);
    }

    #[test]
    fn replaces_nested_flow_collection_without_retaining_delimiters() {
        let source = concat!(
            "comment: false\n",
            "coverage:\n",
            "  status:\n",
            "    project: {default: {target: 98.7}}\n",
            "    patch: true\n",
        );
        let expected = concat!(
            "comment: false\n",
            "coverage:\n",
            "  status:\n",
            "    project: false\n",
            "    patch: false\n",
        );

        assert_eq!(update(source, 3).unwrap().unwrap(), expected);
        assert_eq!(update(expected, 3).unwrap(), None);
    }

    #[test]
    fn adds_missing_nested_mappings_without_reordering_existing_settings() {
        let source = "comment:\n  layout: diff\n  behavior: once\ncoverage:\n  precision: 2\n  range: 80..100\n";
        let output = update(source, 3).unwrap().unwrap();
        assert!(output.contains("after_n_builds: 3"));
        assert!(output.contains("project: false"));
        assert!(output.contains("patch: false"));
        assert!(output.find("layout: diff").unwrap() < output.find("behavior: once").unwrap());
        assert!(output.find("precision: 2").unwrap() < output.find("range: 80..100").unwrap());
        assert_eq!(update(&output, 3).unwrap(), None);
    }

    #[test]
    fn preserves_crlf_and_unicode_offsets() {
        let source = "comment:\r\n  layout: diff # café\r\ncoverage:\r\n  status:\r\n    project: true\r\n    patch: false\r\n";
        let output = update(source, 3).unwrap().unwrap();
        assert!(!output.replace("\r\n", "").contains('\n'));
        assert!(output.contains("# café\r\n"));
        assert_eq!(output.matches("after_n_builds").count(), 1);
        assert_eq!(update(&output, 3).unwrap(), None);
    }

    #[test]
    fn refuses_ambiguous_yaml_features() {
        let shared = update("coverage: &shared\n  status:\n    project: false\n    patch: false\n", 3).unwrap_err();
        assert_eq!(error_cause::<SharedContainerError>(&shared).path, "coverage");
        assert!(shared.to_string().contains("coverage"));

        let flow = update("coverage:\n  status: {project: true, patch: true}\n", 3).unwrap_err();
        error_cause::<FlowMappingError>(&flow);
        assert!(flow.to_string().contains("flow-style mapping"));

        let duplicate = update("coverage:\n  status:\n    project: false\n    project: true\n    patch: false\n", 3).unwrap_err();
        assert_eq!(error_cause::<DuplicateKeyError>(&duplicate).key, "project");
        assert!(duplicate.to_string().contains("duplicate"));

        let merged = update(
            "defaults: &defaults\n  layout: diff\ncomment:\n  <<: *defaults\ncoverage:\n  status:\n    project: false\n    patch: false\n",
            3,
        )
        .unwrap_err();
        error_cause::<MergedMappingError>(&merged);
        assert!(merged.to_string().contains("merge keys"));
    }

    #[test]
    fn preserves_comment_opt_out() {
        let source = "comment: false\ncoverage:\n  status:\n    project: false\n    patch: false\n";
        assert_eq!(update(source, 3).unwrap(), None);
    }

    #[test]
    fn adds_both_root_sections_to_an_existing_document() {
        let source = "ignore:\n  - fixtures";
        let output = update(source, 3).unwrap().unwrap();
        assert_eq!(
            output,
            "ignore:\n  - fixtures\n\n\
             # Wait for every generated coverage upload before posting the comment.\n\
             comment:\n  after_n_builds: 3\n\n\
             # cargo-anvil is the merge gate; Codecov remains a coverage display.\n\
             coverage:\n  status:\n    project: false\n    patch: false\n"
        );
        assert_eq!(update(&output, 3).unwrap(), None);
    }

    #[test]
    fn appends_missing_roots_with_consistent_crlf() {
        let source = "ignore:\r\n  - fixtures\r\n";
        let output = update(source, 3).unwrap().unwrap();
        assert!(output.replace("\r\n", "").chars().all(|character| character != '\n'), "{output}");
        assert_eq!(output.lines().next(), Some("ignore:"));
        assert!(output.contains("ignore:\r\n  - fixtures\r\n"));
        assert!(output.contains("\r\ncomment:\r\n  after_n_builds: 3\r\n"));
        assert!(output.contains("\r\ncoverage:\r\n  status:\r\n"));
        assert_eq!(update(&output, 3).unwrap(), None);
    }

    #[test]
    fn append_prefix_handles_every_document_boundary() {
        assert_eq!(append_prefix("", "\n"), "");
        assert_eq!(append_prefix("value\n", "\n"), "\n");
        assert_eq!(append_prefix("value", "\n"), "\n\n");
    }

    #[test]
    fn helper_functions_refuse_unsupported_edits() {
        let empty_mapping = Node {
            kind: Kind::Mapping,
            offset: 0,
            end: 0,
            shared: false,
            children: Vec::new(),
            append_offset: 0,
        };
        let empty = insert_fields("", &empty_mapping, "field: true", &mut Vec::new()).unwrap_err();
        error_cause::<EmptyMappingError>(&empty);
        assert!(empty.to_string().contains("empty mapping"));
        assert_eq!(append_prefix("", "\n"), "");
        assert_eq!(append_prefix("value", "\n"), "\n\n");

        let explicit = parse("comment:\n  ? layout\n  : diff\n").unwrap();
        let comment = explicit.fields().unwrap()["comment"].1;
        let explicit = insert_fields("comment:\n  ? layout\n  : diff\n", comment, "after_n_builds: 3", &mut Vec::new()).unwrap_err();
        error_cause::<ExplicitKeyError>(&explicit);
        assert!(explicit.to_string().contains("explicit YAML key"));

        let sequence = parse("- item\n").unwrap();
        error_cause::<ExpectedMappingError>(&sequence.fields().unwrap_err());
        let complex_key = parse("? [key]\n: value\n").unwrap();
        let complex_key = complex_key.fields().unwrap_err();
        error_cause::<NonScalarKeyError>(&complex_key);
        assert!(complex_key.to_string().contains("non-scalar mapping key"));
        let scalar = parse("true\n").unwrap();
        let scalar = scalar.block_mapping("true\n", "value").unwrap_err();
        assert_eq!(error_cause::<ExpectedPathMappingError>(&scalar).path, "value");
        assert!(scalar.to_string().contains("value"));
        let alias = parse("value: &value true\ncopy: *value\n").unwrap();
        let copy = alias.fields().unwrap()["copy"].1;
        let copy = copy.require_replaceable().unwrap_err();
        error_cause::<SharedValueError>(&copy);
        assert!(copy.to_string().contains("alias, anchor, or tag"));

        let key = update(
            "comment: false\ncoverage:\n  status:\n    ? project\n    : true\n    patch: false\n",
            3,
        )
        .unwrap_err();
        error_cause::<ExplicitKeyError>(&key);

        assert_eq!(line_start("field: 1", 5), 0);
        assert_eq!(line_start("first\n  field: 1", 13), 6);
        assert_eq!(line_start("first\r\n  field: 1", 14), 7);
    }

    #[test]
    fn explicit_key_detection_does_not_scan_earlier_lines() {
        let source = "? unrelated\n: value\ncoverage:\n  status:\n    project: true\n    patch: false\n";
        let output = update(source, 3).unwrap().unwrap();
        assert!(output.contains("project: false"));
    }

    #[test]
    fn parser_rejects_multiple_documents_and_empty_input() {
        error_cause::<EmptyConfigurationError>(&parse("").unwrap_err());
        error_cause::<MultipleDocumentsError>(&parse("---\na: b\n---\nc: d\n").unwrap_err());
        error_cause::<MultipleDocumentsError>(&parse("---\nfirst\n---\nsecond\n").unwrap_err());
        error_cause::<ExpectedMappingError>(&update("- item\n", 3).unwrap_err());
        error_cause::<SharedContainerError>(&update("coverage: !tagged {status: {project: false}}\n", 3).unwrap_err());
        error_cause::<SharedContainerError>(&update("comment: &shared\n  layout: diff\n", 3).unwrap_err());
        error_cause::<ExplicitKeyError>(&update("comment:\n  ? layout\n  : diff\n", 3).unwrap_err());
        error_cause::<ExplicitKeyError>(&update("comment: false\ncoverage:\n  ? precision\n  : 1\n", 3).unwrap_err());
        error_cause::<SharedValueError>(&update("coverage:\n  status:\n    project: !tagged true\n    patch: false\n", 3).unwrap_err());
        error_cause::<SharedValueError>(
            &update(
                "comment:\n  after_n_builds: &shared 3\ncoverage:\n  status:\n    project: false\n    patch: false\n",
                3,
            )
            .unwrap_err(),
        );
        let marker = marker_offset(&[0, 4], 2).unwrap_err();
        let marker = error_cause::<InvalidMarkerError>(&marker);
        assert_eq!(marker.marker, 2);
        assert_eq!(marker.length, 2);
        let reserved_directive = std::panic::catch_unwind(|| parse("%é\n---\ncomment: false\n"));
        assert!(reserved_directive.is_ok(), "reserved directives must return an error, not panic");
    }

    #[test]
    fn inserts_fields_before_an_explicit_document_end() {
        let source = "comment: false\n...\n# trailing\n";
        let output = update(source, 3).unwrap().unwrap();
        assert_eq!(
            output,
            "comment: false\n\n\
             # cargo-anvil is the merge gate; Codecov remains a coverage display.\n\
             coverage:\n  status:\n    project: false\n    patch: false\n\
             ...\n# trailing\n"
        );
        assert_eq!(update(&output, 3).unwrap(), None);
    }
}
