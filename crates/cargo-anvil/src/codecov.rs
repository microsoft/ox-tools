// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Source-preserving updates for the generated Codecov policy.
//!
//! The repository keeps ownership of its Codecov file. Anvil edits only the
//! policy values needed to coordinate its uploads and coverage gate, leaving
//! display, ignore, and other repository settings in their original form.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use ohno::{AppError, IntoAppError as _};
use saphyr_parser::{Event, Parser};

/// Applies Anvil's Codecov policy without serializing unrelated YAML.
pub(crate) fn update(text: &str) -> Result<Option<String>, AppError> {
    let newline = crate::region::text_newline(text);
    let root = parse(text)?;
    let fields = root.fields()?;
    let mut edits = Vec::new();
    let mut appended = String::new();

    match fields.get("codecov") {
        Some((_, value)) => {
            let codecov = value.block_mapping(text, "codecov")?;
            let fields = codecov.fields()?;
            match fields.get("notify") {
                Some((_, value)) => {
                    let notify = value.block_mapping(text, "codecov.notify")?;
                    set_scalar_field(text, notify, "manual_trigger", "true", &mut edits)?;
                }
                None => {
                    insert_fields(text, codecov, &format!("notify:{newline}  manual_trigger: true"), &mut edits)?;
                }
            }
        }
        None => {
            appended.push_str(&format!(
                "# cargo-anvil sends this notification after its coverage matrix completes.{newline}codecov:{newline}  notify:{newline}    manual_trigger: true{newline}"
            ));
        }
    }

    match fields.get("coverage") {
        Some((_, value)) => {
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
        }
        None => {
            if !appended.is_empty() {
                appended.push('\n');
            }
            appended.push_str(&format!(
                "# cargo-anvil is the merge gate; Codecov remains a coverage display.{newline}coverage:{newline}  status:{newline}    project: false{newline}    patch: false{newline}"
            ));
        }
    }

    if !appended.is_empty() {
        edits.push(Edit {
            start: text.len(),
            end: text.len(),
            body: append_prefix(text, newline) + &appended,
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
pub(crate) fn default_policy() -> String {
    concat!(
        "# cargo-anvil sends this notification after its coverage matrix completes.\n",
        "codecov:\n",
        "  notify:\n",
        "    manual_trigger: true\n",
        "\n",
        "# cargo-anvil is the merge gate; Codecov remains a coverage display.\n",
        "coverage:\n",
        "  status:\n",
        "    project: false\n",
        "    patch: false\n",
    )
    .to_owned()
}

/// Adds or replaces one scalar field in an unshared block mapping.
fn set_scalar_field(text: &str, mapping: &Node, field: &'static str, scalar: &'static str, edits: &mut Vec<Edit>) -> Result<(), AppError> {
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
        .chunks_exact(2)
        .next()
        .ok_or_else(|| UnsupportedStructureError::new("an edited mapping is empty"))?
        .first()
        .expect("chunks_exact guarantees a first key");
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
    if text.is_empty() || text.ends_with(newline) {
        String::new()
    } else {
        newline.to_owned()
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
    /// A scalar's parser-normalized value.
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

    /// Returns the last semantic token while excluding dedent whitespace.
    fn content_end(&self) -> usize {
        self.children.last().map_or(self.end, Node::content_end)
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
                },
            )?,
            Event::SequenceStart(anchor, tag) => stack.push(Node {
                kind: Kind::Sequence,
                offset: offsets[span.start.index()],
                end: 0,
                shared: anchor != 0 || tag.is_some(),
                children: Vec::new(),
            }),
            Event::MappingStart(anchor, tag) => stack.push(Node {
                kind: Kind::Mapping,
                offset: offsets[span.start.index()],
                end: 0,
                shared: anchor != 0 || tag.is_some(),
                children: Vec::new(),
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
                },
            )?,
            Event::SequenceEnd | Event::MappingEnd => {
                let mut node = stack.pop().expect("the YAML parser balances collection start and end events");
                node.end = offsets[span.end.index()];
                push_node(&mut stack, &mut root, node)?;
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

    #[test]
    fn creates_complete_default_policy() {
        let policy = default_policy();
        assert_eq!(update(&policy).unwrap(), None);
        assert!(policy.contains("manual_trigger: true"));
        assert!(policy.contains("project: false"));
        assert!(policy.contains("patch: false"));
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
        let output = update(source).unwrap().unwrap();
        assert!(output.contains("layout: condensed_header, condensed_files"));
        assert!(output.contains("precision: 1"));
        assert!(output.contains("target: 98.7") == false);
        assert!(output.contains("ignore:\n  - fixtures"));
        assert!(output.contains("project: false"));
        assert!(output.contains("patch: false"));
        assert!(output.contains("manual_trigger: true"));
        assert_eq!(update(&output).unwrap(), None);
    }

    #[test]
    fn adds_missing_nested_mappings_without_reordering_existing_settings() {
        let source = "codecov:\n  branch: stable\ncoverage:\n  precision: 2\n";
        let output = update(source).unwrap().unwrap();
        assert!(output.starts_with("codecov:\n  notify:\n    manual_trigger: true\n  branch: stable"));
        assert!(output.contains("coverage:\n  status:\n    project: false\n    patch: false\n  precision: 2"));
        assert_eq!(update(&output).unwrap(), None);
    }

    #[test]
    fn preserves_crlf_and_unicode_offsets() {
        let source = "comment:\r\n  layout: diff # café\r\ncoverage:\r\n  status:\r\n    project: true\r\n    patch: false\r\n";
        let output = update(source).unwrap().unwrap();
        assert!(!output.contains('\n') || output.replace("\r\n", "").contains('\n') == false);
        assert!(output.contains("# café\r\n"));
        assert_eq!(output.matches("manual_trigger").count(), 1);
        assert_eq!(update(&output).unwrap(), None);
    }

    #[test]
    fn refuses_ambiguous_yaml_features() {
        for source in [
            "coverage: &shared\n  status:\n    project: false\n    patch: false\n",
            "coverage:\n  status: {project: true, patch: true}\n",
            "coverage:\n  status:\n    project: false\n    project: true\n    patch: false\n",
        ] {
            assert!(update(source).is_err(), "{source}");
        }
    }
}
