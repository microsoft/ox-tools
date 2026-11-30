// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Source-preserving updates for the generated Codecov policy.
//!
//! The repository keeps ownership of its Codecov file. Anvil edits only the
//! policy values needed to coordinate its uploads and coverage gate, leaving
//! display, ignore, and other repository settings in their original form.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt::Write as _;

use ohno::{AppError, IntoAppError as _};
use saphyr_parser::{Event, Parser};

/// Counts upload-producing platform legs in the generated PR coverage job.
pub(crate) fn pull_request_upload_count(workflow: &str) -> Option<usize> {
    let root = parse(workflow).ok()?;
    let jobs = root.fields().ok()?.get("jobs")?.1;
    let job = jobs.fields().ok()?.get("pr-test")?.1;
    let job_fields = job.fields().ok()?;
    let strategy = job_fields.get("strategy")?.1;
    let matrix = strategy.fields().ok()?.get("matrix")?.1;
    let matrix_fields = matrix.fields().ok()?;
    if matrix_fields.len() != 1 {
        return None;
    }
    let os = matrix_fields.get("os")?.1;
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
    if platforms.is_empty() {
        return None;
    }

    let steps = job_fields.get("steps")?.1;
    let steps = match &steps.kind {
        Kind::Sequence => &steps.children,
        _ => return None,
    };
    let uploads: Vec<_> = steps
        .iter()
        .filter(|step| {
            step.fields().is_ok_and(|fields| {
                fields
                    .get("name")
                    .is_some_and(|(_, name)| matches!(&name.kind, Kind::Scalar(value) if value == "Upload coverage to Codecov"))
            })
        })
        .collect();
    if uploads.len() != 1 {
        return None;
    }
    let upload = uploads[0].fields().ok()?;
    let Kind::Scalar(condition) = &upload.get("if")?.1.kind else {
        return None;
    };
    let excluded = condition
        .split("matrix.os != '")
        .skip(1)
        .filter_map(|value| value.split_once('\''))
        .map(|(platform, _)| platform);
    let excluded: Vec<_> = excluded.collect();
    if excluded.iter().any(|platform| !platforms.contains(platform)) {
        return None;
    }
    let count = platforms.iter().filter(|platform| !excluded.contains(platform)).count();
    (count != 0).then_some(count)
}

/// Applies Anvil's Codecov policy without serializing unrelated YAML.
pub(crate) fn update(text: &str, upload_count: usize) -> Result<Option<String>, AppError> {
    let newline = crate::region::text_newline(text);
    let root = parse(text)?;
    let append_offset = root.append_offset;
    let fields = root.fields()?;
    let mut edits = Vec::new();
    let mut appended = String::new();

    match fields.get("comment") {
        Some((_, value)) => {
            if value.kind != Kind::Scalar("false".to_owned()) {
                let comment = value.block_mapping(text, "comment")?;
                set_scalar_field(text, comment, "after_n_builds", &upload_count.to_string(), &mut edits)?;
            }
        }
        None => {
            let _ = write!(
                appended,
                "# Wait for every generated coverage upload before posting the comment.{newline}comment:{newline}  after_n_builds: {upload_count}{newline}"
            );
        }
    }

    if let Some((_, value)) = fields.get("coverage") {
        let coverage = value.block_mapping(text, "coverage")?;
        let fields = coverage.fields()?;
        match fields.get("status") {
            Some((_, value)) => {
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
        if !appended.is_empty() {
            appended.push('\n');
        }
        let _ = write!(
            appended,
            "# cargo-anvil is the merge gate; Codecov remains a coverage display.{newline}coverage:{newline}  status:{newline}    project: false{newline}    patch: false{newline}"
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

    edits.sort_unstable_by_key(|edit| Reverse(edit.start));
    let mut updated = text.to_owned();
    for edit in edits {
        updated.replace_range(edit.start..edit.end, &edit.body);
    }
    // #[gamma::skip(try.propagate_to_unwrap, reason = "Parser-validated replacement ranges and constant YAML values make reparse failure an implementation defect.")]
    parse(&updated).into_app_err("updating Codecov policy would produce invalid YAML")?;
    Ok(Some(updated))
}

/// Renders a complete repository policy when no Codecov file exists.
pub(crate) fn default_policy(upload_count: usize) -> String {
    format!(
        "# Wait for every generated coverage upload before posting the comment.\ncomment:\n  after_n_builds: {upload_count}\n\n\
         # cargo-anvil is the merge gate; Codecov remains a coverage display.\ncoverage:\n  status:\n    project: false\n    patch: false\n"
    )
}

/// Adds or replaces one plain field in a block mapping.
fn set_scalar_field(text: &str, mapping: &Node, field: &'static str, scalar: &str, edits: &mut Vec<Edit>) -> Result<(), AppError> {
    let fields = mapping.fields()?;
    let Some((key, value)) = fields.get(field) else {
        insert_fields(text, mapping, &format!("{field}: {scalar}"), edits)?;
        return Ok(());
    };
    if value.kind == Kind::Scalar(scalar.to_owned()) && value_source(text, value).is_some_and(|source| source == scalar) {
        return Ok(());
    }
    value.require_replaceable()?;
    let trailing = match &value.kind {
        Kind::Sequence | Kind::Mapping => &text[value.content_end()..value.end],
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
    for field in ["project", "patch"] {
        set_scalar_field(text, status, field, "false", edits)?;
    }
    Ok(())
}

/// Inserts block-mapping fields before the first existing field.
fn insert_fields(text: &str, mapping: &Node, fields: &str, edits: &mut Vec<Edit>) -> Result<(), AppError> {
    let first = mapping
        .children
        .as_chunks::<2>()
        .0
        .first()
        .ok_or_else(|| UnsupportedStructureError::new("an edited mapping is empty"))?
        .first()
        .expect("a YAML mapping pair always contains its key");
    let start = line_start(text, first.offset);
    let prefix = &text[start..first.offset];
    if !prefix.chars().all(|character| character == ' ') {
        return Err(UnsupportedStructureError::new("an edited mapping uses an explicit key marker").into());
    }
    let newline = crate::region::text_newline(text);
    let indent = " ".repeat(prefix.len());
    let body = fields
        .lines()
        .map(|line| format!("{indent}{line}"))
        .collect::<Vec<_>>()
        .join(newline);
    edits.push(Edit {
        start,
        end: start,
        body: format!("{body}{newline}"),
    });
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

/// Finds the byte offset at the beginning of a token's line.
fn line_start(text: &str, offset: usize) -> usize {
    text[..offset].rfind(['\r', '\n']).map_or(0, |index| index + 1)
}

/// Reads a parser node's exact source bytes when its span is usable.
fn value_source<'a>(text: &'a str, value: &Node) -> Option<&'a str> {
    text.get(value.offset..value.end)
}

/// One source-preserving replacement in a Codecov document.
#[derive(Debug)]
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
    /// Exclusive byte offset after the node's closing token.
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
                _ => return Err(UnsupportedStructureError::new("a non-scalar mapping key").into()),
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
            return Err(UnsupportedStructureError::new("a flow-style mapping in the edited path").into());
        }
        Ok(self)
    }

    /// Rejects aliases and tagged collections where replacement could change sharing.
    fn require_replaceable(&self) -> Result<(), AppError> {
        if matches!(self.kind, Kind::Alias(_)) || self.shared {
            return Err(UnsupportedStructureError::new("an alias, tag, or collection value in the edited path").into());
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
    let source = text.strip_prefix('\u{feff}').unwrap_or(text);
    let prefix = text.len() - source.len();
    let offsets: Vec<_> = source
        .char_indices()
        .map(|(index, _)| index + prefix)
        .chain(std::iter::once(text.len()))
        .collect();

    for event in Parser::new_from_str(source) {
        let (event, span) = event.into_app_err("Codecov configuration is not valid YAML")?;
        match event {
            Event::Scalar(value, _, anchor, tag) => push_node(
                &mut stack,
                &mut root,
                Node {
                    kind: Kind::Scalar(value.into_owned()),
                    offset: offsets[span.start.index()],
                    end: offsets[span.end.index()],
                    shared: anchor != 0 || tag.is_some(),
                    children: Vec::new(),
                    append_offset: text.len(),
                },
            )?,
            Event::SequenceStart(anchor, tag) => stack.push(Node {
                kind: Kind::Sequence,
                offset: offsets[span.start.index()],
                end: 0,
                shared: anchor != 0 || tag.is_some(),
                children: Vec::new(),
                append_offset: text.len(),
            }),
            Event::MappingStart(anchor, tag) => stack.push(Node {
                kind: Kind::Mapping,
                offset: offsets[span.start.index()],
                end: 0,
                shared: anchor != 0 || tag.is_some(),
                children: Vec::new(),
                append_offset: text.len(),
            }),
            Event::Alias(anchor) => push_node(
                &mut stack,
                &mut root,
                Node {
                    kind: Kind::Alias(anchor),
                    offset: offsets[span.start.index()],
                    end: offsets[span.end.index()],
                    shared: false,
                    children: Vec::new(),
                    append_offset: text.len(),
                },
            )?,
            Event::SequenceEnd | Event::MappingEnd => {
                let mut node = stack.pop().expect("the YAML parser balances collection start and end events");
                node.end = offsets[span.end.index()];
                push_node(&mut stack, &mut root, node)?;
            }
            Event::DocumentEnd => {
                let offset = offsets[span.start.index()];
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
#[display("cannot edit the Codecov YAML because it contains {structure}")]
struct UnsupportedStructureError {
    structure: &'static str,
}

#[ohno::error]
#[display("expand aliases, anchors, or tags on Codecov `{path}` before updating the policy")]
struct SharedContainerError {
    path: &'static str,
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn synthetic_workflow(matrix: &str, steps: &str) -> String {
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

        for invalid in [
            synthetic_workflow(
                "        os: linux\n",
                "      - name: Upload coverage to Codecov\n        if: always()\n",
            ),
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
                "      - name: Upload coverage to Codecov\n        if: always()\n"
            )),
            Some(1)
        );
        assert_eq!(
            pull_request_upload_count(&synthetic_workflow("        os: [linux]\n", "      coverage")),
            None
        );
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
    fn adds_missing_nested_mappings_without_reordering_existing_settings() {
        let source = "comment:\n  layout: diff\ncoverage:\n  precision: 2\n";
        let output = update(source, 3).unwrap().unwrap();
        assert!(output.starts_with("comment:\n  after_n_builds: 3\n  layout: diff"));
        assert!(output.contains("coverage:\n  status:\n    project: false\n    patch: false\n  precision: 2"));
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
        for source in [
            "coverage: &shared\n  status:\n    project: false\n    patch: false\n",
            "coverage:\n  status: {project: true, patch: true}\n",
            "coverage:\n  status:\n    project: false\n    project: true\n    patch: false\n",
            "defaults: &defaults\n  layout: diff\ncomment:\n  <<: *defaults\ncoverage:\n  status:\n    project: false\n    patch: false\n",
        ] {
            assert!(update(source, 3).is_err(), "{source}");
        }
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
        assert!(output.starts_with("ignore:\n  - fixtures\n"), "{output}");
        assert!(output.find("comment:").unwrap() > output.find("ignore:").unwrap());
        assert!(output.contains("comment:\n  after_n_builds: 3"));
        assert!(output.contains("coverage:\n  status:"));
        assert_eq!(update(&output, 3).unwrap(), None);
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
        assert!(insert_fields("", &empty_mapping, "field: true", &mut Vec::new()).is_err());
        assert_eq!(append_prefix("", "\n"), "");
        assert_eq!(append_prefix("value", "\n"), "\n\n");

        let explicit = parse("comment:\n  ? layout\n  : diff\n").unwrap();
        let comment = explicit.fields().unwrap()["comment"].1;
        assert!(insert_fields("comment:\n  ? layout\n  : diff\n", comment, "after_n_builds: 3", &mut Vec::new()).is_err());

        let sequence = parse("- item\n").unwrap();
        _ = sequence.fields().unwrap_err();
        let complex_key = parse("? [key]\n: value\n").unwrap();
        _ = complex_key.fields().unwrap_err();
        let scalar = parse("true\n").unwrap();
        _ = scalar.block_mapping("true\n", "value").unwrap_err();
        let alias = parse("value: &value true\ncopy: *value\n").unwrap();
        let copy = alias.fields().unwrap()["copy"].1;
        assert!(copy.require_replaceable().is_err());
    }

    #[test]
    fn parser_rejects_multiple_documents_and_empty_input() {
        _ = parse("").unwrap_err();
        _ = parse("---\na: b\n---\nc: d\n").unwrap_err();
    }

    #[test]
    fn inserts_fields_before_an_explicit_document_end() {
        let source = "comment: false\n...\n# trailing\n";
        let output = update(source, 3).unwrap().unwrap();
        assert!(output.contains("patch: false\n...\n# trailing"));
        assert!(output.contains("...\n# trailing"));
        assert!(output.find("coverage:").unwrap() < output.find("...\n").unwrap());
        assert_eq!(update(&output, 3).unwrap(), None);
    }
}
