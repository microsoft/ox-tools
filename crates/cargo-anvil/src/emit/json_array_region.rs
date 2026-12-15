// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Source-span-based placement of regions inside JSON arrays.

use std::collections::BTreeSet;
use std::ops::Range;

use jsonc_parser::ast::{Array, Object, Value};
use jsonc_parser::common::Range as JsonRange;
use jsonc_parser::{CollectOptions, ParseOptions, parse_to_ast};

use crate::emit::managed_region::{ManagedRegionRefusal, ManagedRegionRequest, RefusalRemedy, plan_region_with_splice};
use crate::manifest::Manifest;
use crate::plan::PlanItem;
use crate::region::{
    HostScanner, Region, RegionPlacement, find_region_in_lines, json_comment_lines, remove_located_region, render_body_with_newline,
    text_newline,
};
use crate::{CommentSyntax, JsonArrayRegionSpec};

fn refusal(reason: impl std::fmt::Display, remedy: RefusalRemedy) -> ManagedRegionRefusal {
    ManagedRegionRefusal::new(ohno::app_err!("{reason}"), remedy)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsonValidationCondition {
    ParentNotObject { path: Vec<String> },
    AmbiguousSelector { path: Vec<String>, property: String },
    HostNotObject,
    GeneratedBodyEmpty,
    GeneratedEntryNotString,
    DuplicateGeneratedEntry { entry: String },
    GeneratedSentinel,
    GeneratedTrailingCommaMissing,
    ScaffoldMissing,
    SelectedItemNotArray { path: Vec<String> },
    DuplicateProperty { property: String },
    MissingManagedRegion { id: String },
    RequiredEntryCount { entry: String, count: usize },
}

impl std::fmt::Display for JsonValidationCondition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ParentNotObject { path } => write!(f, "the parent of JSON array {path:?} is not an object"),
            Self::AmbiguousSelector { path, property } => {
                write!(
                    f,
                    "the JSON array selector {path:?} is ambiguous because property {property:?} occurs more than once"
                )
            }
            Self::HostNotObject => f.write_str("JSON array hosts must contain an object"),
            Self::GeneratedBodyEmpty => f.write_str("generated array bodies must contain at least one string entry"),
            Self::GeneratedEntryNotString => f.write_str("generated array entries must be strings"),
            Self::DuplicateGeneratedEntry { entry } => write!(f, "generated JSON array entry {entry:?} occurs more than once"),
            Self::GeneratedSentinel => f.write_str("JSON array-entry bodies must not contain managed-region sentinel comments"),
            Self::GeneratedTrailingCommaMissing => f.write_str("JSON array-entry bodies must end with a trailing comma"),
            Self::ScaffoldMissing => f.write_str("the selected JSON property is missing after scaffolding"),
            Self::SelectedItemNotArray { path } => write!(f, "the selected JSON item {path:?} is not an array"),
            Self::DuplicateProperty { property } => {
                write!(
                    f,
                    "JSON object property {property:?} occurs more than once, so array ownership is ambiguous"
                )
            }
            Self::MissingManagedRegion { id } => {
                write!(f, "managed JSON array region {id:?} is missing after composition")
            }
            Self::RequiredEntryCount { entry, count } => {
                write!(f, "required JSON array entry {entry:?} occurs {count} times after composition")
            }
        }
    }
}

#[ohno::error]
#[display("{}", condition)]
struct JsonValidationError {
    condition: JsonValidationCondition,
}

fn validation_refusal(condition: JsonValidationCondition, remedy: RefusalRemedy) -> ManagedRegionRefusal {
    ManagedRegionRefusal::new(JsonValidationError::new(condition).into(), remedy)
}

fn parse_options() -> ParseOptions {
    ParseOptions {
        allow_comments: true,
        allow_trailing_commas: true,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    }
}

fn parse(text: &str) -> Result<jsonc_parser::ParseResult<'_>, ManagedRegionRefusal> {
    parse_to_ast(text, &CollectOptions::default(), &parse_options()).map_err(|error| refusal(error, RefusalRemedy::HostAlreadyUnparsable))
}

fn value_range(value: &Value<'_>) -> Range<usize> {
    match value {
        Value::StringLit(value) => value.range.start..value.range.end,
        Value::NumberLit(value) => value.range.start..value.range.end,
        Value::BooleanLit(value) => value.range.start..value.range.end,
        Value::NullKeyword(value) => value.range.start..value.range.end,
        Value::Object(value) => value.range.start..value.range.end,
        Value::Array(value) => value.range.start..value.range.end,
    }
}

fn closing_delimiter_offset(range: &JsonRange) -> usize {
    range.end - 1
}

fn lookup<'a>(root: &'a Value<'a>, path: &[String]) -> Result<Option<&'a Value<'a>>, ManagedRegionRefusal> {
    let mut value = root;
    for key in path {
        let object = value.as_object().ok_or_else(|| {
            validation_refusal(
                JsonValidationCondition::ParentNotObject { path: path.to_vec() },
                RefusalRemedy::ArrayShape,
            )
        })?;
        let mut properties = object.properties.iter().filter(|property| property.name.as_str() == key);
        let Some(property) = properties.next() else {
            return Ok(None);
        };
        if properties.next().is_some() {
            return Err(validation_refusal(
                JsonValidationCondition::AmbiguousSelector {
                    path: path.to_vec(),
                    property: key.clone(),
                },
                RefusalRemedy::ArrayShape,
            ));
        }
        value = &property.value;
    }
    Ok(Some(value))
}

/// Validate the template independently of repository state.
pub(crate) fn validate_spec(spec: &JsonArrayRegionSpec) -> Result<(), ManagedRegionRefusal> {
    match &spec.region.host {
        crate::HostSelector::Path(host) if is_json_host(host) => {}
        crate::HostSelector::Path(_) => {
            return Err(refusal("JSON array hosts must have a .json suffix", RefusalRemedy::ArrayShape));
        }
        _ => {
            return Err(refusal(
                "JSON array regions require a literal path host selector",
                RefusalRemedy::ArrayShape,
            ));
        }
    }
    if spec.path.is_empty() || spec.region.syntax != CommentSyntax::SlashSlash {
        return Err(refusal(
            "a JSON array region requires a nonempty property path and slash-slash comment syntax",
            RefusalRemedy::InvalidGeneratedJson,
        ));
    }
    body_strings(&spec.region.body)?;
    Ok(())
}

pub(crate) fn is_json_host(host: &str) -> bool {
    host.to_ascii_lowercase().ends_with(".json")
}

fn body_strings(body: &str) -> Result<Vec<String>, ManagedRegionRefusal> {
    let source = format!("[\n{body}\n]");
    let parsed = parse_to_ast(&source, &CollectOptions::default(), &parse_options())
        .map_err(|error| refusal(error, RefusalRemedy::InvalidGeneratedJson))?;
    let array = parsed
        .value
        .as_ref()
        .and_then(Value::as_array)
        .expect("a successfully parsed source beginning with '[' has an array root");
    if array.elements.is_empty() {
        return Err(validation_refusal(
            JsonValidationCondition::GeneratedBodyEmpty,
            RefusalRemedy::InvalidGeneratedJson,
        ));
    }
    let strings = array
        .elements
        .iter()
        .map(|value| {
            value.as_string_lit().map(|value| value.value.to_string()).ok_or_else(|| {
                validation_refusal(
                    JsonValidationCondition::GeneratedEntryNotString,
                    RefusalRemedy::InvalidGeneratedJson,
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut unique = BTreeSet::new();
    if let Some(duplicate) = strings.iter().find(|value| !unique.insert(value.as_str())) {
        return Err(validation_refusal(
            JsonValidationCondition::DuplicateGeneratedEntry {
                entry: (*duplicate).clone(),
            },
            RefusalRemedy::InvalidGeneratedJson,
        ));
    }
    if json_comment_lines(&source).any(|line| {
        let comment = source[
            // #[gamma::skip(range.exclusive_to_inclusive, reason = "body_strings appends a newline and closing bracket; including the next byte after a full comment line cannot change its leading sentinel spelling")]
            line.start..line.end]
            .trim();
        comment.starts_with("// >>> anvil-managed:") || comment.starts_with("// <<< anvil-managed:")
    }) {
        return Err(validation_refusal(
            JsonValidationCondition::GeneratedSentinel,
            RefusalRemedy::InvalidGeneratedJson,
        ));
    }
    let last = value_range(array.elements.last().expect("the nonempty array was checked above"));
    if separator_comma(
        &source[
            // #[gamma::skip(range.exclusive_to_inclusive, reason = "including the closing bracket cannot change whether the preceding gap contains a comma")]
            last.end..
            // #[gamma::skip(expr.increment, expr.decrement, reason = "the closing bracket is preceded by the newline appended above; adding the bracket or removing that newline cannot change comma visibility")]
            closing_delimiter_offset(&array.range)],
    )
    .is_none()
    {
        return Err(validation_refusal(
            JsonValidationCondition::GeneratedTrailingCommaMissing,
            RefusalRemedy::InvalidGeneratedJson,
        ));
    }
    Ok(strings)
}

fn render_body(body: &str, indent: &str, newline: &str) -> String {
    let mut rendered = String::with_capacity(
        // #[gamma::skip(arith.add_to_mul, arith.mul_to_add, reason = "these nonnegative allocation estimates change capacity only; rendered bytes are determined by the following appends")]
        body.len() + indent.len() * body.lines().count(),
    );
    let body = render_body_with_newline(body, "\n");
    for line in body.split_inclusive('\n') {
        let content = line.trim_end_matches('\n');
        if !content.trim().is_empty() {
            rendered.push_str(indent);
            rendered.push_str(content);
        }
        rendered.push_str(newline);
    }
    rendered
}

fn line_indent(text: &str, offset: usize) -> &str {
    let start = text[..offset]
        .rfind(
            // #[gamma::skip(collection.reverse_array, reason = "rfind treats the character array as an unordered set")]
            ['\r', '\n'],
        )
        .map_or(0, |index| index + 1);
    let prefix = &text[
        // #[gamma::skip(range.exclusive_to_inclusive, expr.increment, tag = "equivalent", reason = "callers pass ASCII structural-token offsets; including that token preserves the preceding indentation")]
        start..offset];
    &prefix[..prefix.len()
        - prefix
            .trim_start_matches(
                // #[gamma::skip(collection.reverse_array, reason = "trim_start_matches treats the character array as an unordered set")]
                [' ', '\t'],
            )
            .len()]
}

fn region_indent<'a>(text: &'a str, region: &Region<'_>) -> &'a str {
    let line = &text[
        // #[gamma::skip(range.exclusive_to_inclusive, reason = "an opening sentinel is followed by a body or closing sentinel; including one next byte cannot alter its leading indentation")]
        region.start_line.start..region.start_line.end];
    &line[..line.len()
        - line
            .trim_start_matches(
                // #[gamma::skip(collection.reverse_array, reason = "trim_start_matches treats the character array as an unordered set")]
                [' ', '\t'],
            )
            .len()]
}

fn closing_line_start(text: &str, close: usize) -> Option<usize> {
    let start = text[
        // #[gamma::skip(range.exclusive_to_inclusive, reason = "close points at a non-newline closing delimiter, so including it cannot change the preceding line boundary")]
        ..
        // #[gamma::skip(expr.increment, reason = "including the non-newline closing delimiter cannot change the preceding line boundary")]
        close]
        .rfind(
            // #[gamma::skip(collection.reverse_array, reason = "rfind treats the character array as an unordered set")]
            ['\r', '\n'],
        )
        .map_or(0, |index| index + 1);
    text[start..close]
        .chars()
        .all(|character| matches!(character, ' ' | '\t'))
        .then_some(start)
}

fn indent_unit(text: &str, object: &Object<'_>) -> String {
    let parent = line_indent(
        text,
        // #[gamma::skip(expr.increment, reason = "including the non-whitespace closing brace cannot change its leading indentation")]
        closing_delimiter_offset(&object.range),
    );
    object
        .properties
        .first()
        .map(|property| line_indent(text, property.range.start))
        .and_then(|indent| indent.strip_prefix(parent))
        .filter(|indent| !indent.is_empty())
        .unwrap_or("  ")
        .to_owned()
}

fn nested_property(path: &[String], base_indent: &str, unit: &str, newline: &str) -> String {
    let mut output = String::new();
    for (index, key) in path.iter().enumerate() {
        let indent = format!("{base_indent}{}", unit.repeat(index + 1));
        let key = serde_json::to_string(key).expect("serializing a string to JSON cannot fail");
        output.push_str(&indent);
        output.push_str(&key);
        if index + 1 == path.len() {
            output.push_str(": []");
        } else {
            output.push_str(": {");
            output.push_str(newline);
        }
    }
    for index in (0..path.len().saturating_sub(1)).rev() {
        output.push_str(newline);
        output.push_str(base_indent);
        output.push_str(&unit.repeat(index + 1));
        output.push('}');
    }
    output
}

/// Create only missing object/array scaffolding, leaving existing bytes intact.
fn scaffold(text: &str, path: &[String]) -> Result<String, ManagedRegionRefusal> {
    if text.trim().is_empty() {
        let newline = text_newline(text);
        let property = nested_property(path, "", "  ", newline);
        return Ok(format!("{{{newline}{property}{newline}}}{newline}"));
    }
    let parsed = parse(text)?;
    let root = parsed
        .value
        .as_ref()
        .ok_or_else(|| validation_refusal(JsonValidationCondition::HostNotObject, RefusalRemedy::ArrayShape))?;
    let regions = validated_regions(text)?;
    let mut value = root;
    for (index, key) in path.iter().enumerate() {
        let object = value.as_object().ok_or_else(|| {
            validation_refusal(
                JsonValidationCondition::ParentNotObject { path: path.to_vec() },
                RefusalRemedy::ArrayShape,
            )
        })?;
        let mut properties = object.properties.iter().filter(|property| property.name.as_str() == key);
        if let Some(property) = properties.next() {
            if properties.next().is_some() {
                return Err(validation_refusal(
                    JsonValidationCondition::AmbiguousSelector {
                        path: path.to_vec(),
                        property: key.clone(),
                    },
                    RefusalRemedy::ArrayShape,
                ));
            }
            value = &property.value;
            continue;
        }

        let newline = text_newline(text);
        let parent_indent = line_indent(
            text,
            // #[gamma::skip(expr.increment, reason = "including the closing non-whitespace brace leaves line_indent's line start and leading whitespace unchanged", tag = "equivalent")]
            closing_delimiter_offset(&object.range),
        );
        let unit = indent_unit(text, object);
        let property = nested_property(&path[index..], parent_indent, &unit, newline);
        let close = closing_delimiter_offset(&object.range);
        let insert_at = closing_line_start(text, close).unwrap_or(close);
        let (prefix, separator, gap, prefix_newline) = if let Some(last) = object.properties.last() {
            let separator = if separator_comma(
                &text[
                    // #[gamma::skip(range.exclusive_to_inclusive, reason = "insert_at points at closing-line whitespace or the closing brace, neither can add a separator comma")]
                    last.range.end..
                    // #[gamma::skip(expr.increment, reason = "insert_at points at closing-line whitespace or the closing brace, neither can add a separator comma")]
                    insert_at],
            )
            .is_none()
            {
                if regions.iter().any(|region| {
                    // #[gamma::skip(range.inclusive_to_exclusive, reason = "a parsed property ends before the full-line closing sentinel starts, never exactly at region.body.end")]
                    (region.body.start..=region.body.end).contains(&last.range.end)
                }) {
                    return Err(refusal(
                        "scaffolding would add a separator inside another managed region",
                        RefusalRemedy::EnclosingOwnership,
                    ));
                }
                ","
            } else {
                ""
            };
            let gap = &text[last.range.end..insert_at];
            let prefix_newline = if gap.ends_with(
                // #[gamma::skip(collection.reverse_array, reason = "ends_with treats this character array as a set; its order is immaterial")]
                ['\r', '\n'],
            ) {
                ""
            } else {
                newline
            };
            (&text[..last.range.end], separator, gap, prefix_newline)
        } else {
            (&text[..insert_at], "", "", newline)
        };
        let output = [
            prefix,
            separator,
            gap,
            prefix_newline,
            &property,
            newline,
            parent_indent,
            &text[close..],
        ]
        .concat();
        // #[gamma::skip(try.propagate_to_unwrap, reason = "the input was parsed and only a serialized property plus a missing separator was inserted outside protected regions; scaffolding preserves JSONC syntax")]
        parse(&output)?;
        return Ok(output);
    }
    Err(validation_refusal(
        JsonValidationCondition::ScaffoldMissing,
        RefusalRemedy::ArrayScaffold,
    ))
}

/// Validate all JSON ownership boundaries.
pub(crate) fn validated_regions(text: &str) -> Result<Vec<Region<'_>>, ManagedRegionRefusal> {
    let mut regions = Vec::new();
    let mut open = None;
    let mut seen = BTreeSet::new();
    for line in json_comment_lines(text) {
        let content = text[line.start..line.end].trim();
        if let Some(id) = content.strip_prefix("// >>> anvil-managed:") {
            let id = id.trim();
            if id.is_empty() || open.is_some() || !seen.insert(id) {
                return Err(refusal("duplicate or nested opening sentinel", RefusalRemedy::MalformedMarkers));
            }
            open = Some((id, line));
        } else if let Some(id) = content.strip_prefix("// <<< anvil-managed:") {
            let id = id.trim();
            let Some((_, start)) = open.take().filter(|(opening, _)| *opening == id) else {
                return Err(refusal(
                    "closing sentinel without its matching opener",
                    RefusalRemedy::MalformedMarkers,
                ));
            };
            let region = find_region_in_lines(text, id, CommentSyntax::SlashSlash, [start, line].into_iter())
                .map_err(|error| refusal(error, RefusalRemedy::MalformedMarkers))?
                .ok_or_else(|| refusal("unusable sentinel lines", RefusalRemedy::MalformedMarkers))?;
            regions.push(region);
        }
    }
    if open.is_some() {
        return Err(refusal(
            "opening sentinel without its matching close",
            RefusalRemedy::MalformedMarkers,
        ));
    }
    Ok(regions)
}

/// Plan through the ordinary checksum/edited-body policy with a JSON array splice.
pub(crate) fn plan_json_array_region(
    manifest: &Manifest,
    host_text: Option<&str>,
    host: &str,
    spec: &JsonArrayRegionSpec,
) -> Result<PlanItem, ManagedRegionRefusal> {
    validate_spec(spec)?;
    let original = host_text.unwrap_or("");
    let regions = validated_regions(original)?;
    let parsed = parse(original)?;
    let scaffolded;
    let (base, parsed, regions) = if parsed
        .value
        .as_ref()
        .is_some_and(|root| lookup(root, &spec.path).ok().flatten().is_some())
    {
        (original, parsed, regions)
    } else {
        scaffolded = scaffold(original, &spec.path)?;
        // #[gamma::skip(try.propagate_to_unwrap, reason = "scaffold parsed its output before returning it; the text is unchanged")]
        let parsed = parse(&scaffolded)?;
        // #[gamma::skip(try.propagate_to_unwrap, reason = "scaffold preserves validated marker lines and inserts only serialized property names, never sentinel comments")]
        let regions = validated_regions(&scaffolded)?;
        (scaffolded.as_str(), parsed, regions)
    };
    let root = parsed.value.as_ref().expect("the selected path existed in a parsed JSON value");
    // #[gamma::skip(try.propagate_to_unwrap, reason = "the original lookup succeeded or scaffold resolved the same selector; scaffolding rejects duplicate properties and non-object parents")]
    let selected = lookup(root, &spec.path)?;
    let array = selected.and_then(Value::as_array).ok_or_else(|| {
        validation_refusal(
            JsonValidationCondition::SelectedItemNotArray { path: spec.path.clone() },
            RefusalRemedy::ArrayShape,
        )
    })?;
    // #[gamma::skip(range.exclusive_to_inclusive, reason = "marker line offsets cannot equal the byte just after the selected closing bracket")]
    let span = array.range.start..array.range.end;
    for other in &regions {
        if other.id == spec.region.id.as_str() {
            continue;
        }
        // #[gamma::skip(range.exclusive_to_inclusive, reason = "ownership ends after a full sentinel line; a selected array starts after a property key and ends after a closing bracket, neither offset can equal that line boundary")]
        let ownership = other.start_line.start..other.end_line.end;
        if ownership.contains(&span.start) || ownership.contains(&span.end) {
            return Err(refusal(
                format!(
                    "the selected array belongs to managed region '{}'; retire its enclosing ownership before managing array entries",
                    other.id
                ),
                RefusalRemedy::EnclosingOwnership,
            ));
        }
        let without = remove_region_exact(base, other);
        validate_neighbor_splice(base, &without, std::slice::from_ref(&spec.path))?;
    }
    let region = regions.into_iter().find(|region| region.id == spec.region.id.as_str());
    if let Some(region) = &region {
        if !span.contains(&region.start_line.start) || !span.contains(&region.end_line.end) {
            return Err(refusal(
                "the managed region is outside its selected JSON array",
                RefusalRemedy::MisplacedArrayMarkers,
            ));
        }
        if array.elements.iter().any(|value| {
            let value = value_range(value);
            contains_interior(&value, region.body.start) || contains_interior(&value, region.body.end)
        }) {
            return Err(refusal(
                "the region splits a JSON array value",
                RefusalRemedy::MisplacedArrayMarkers,
            ));
        }
    }
    let newline = text_newline(original);
    let indent = region
        .as_ref()
        .map_or_else(|| array_indent(base, array), |region| region_indent(base, region).to_owned());
    let body = render_body(&spec.region.body, &indent, newline);
    let rendered = format!(
        "{indent}// >>> anvil-managed: {}{newline}{body}{indent}// <<< anvil-managed: {}{newline}",
        spec.region.id, spec.region.id
    );
    let request = ManagedRegionRequest {
        host_relpath: host,
        region_id: spec.region.id.as_str(),
        rendered_body: &body,
        syntax: CommentSyntax::SlashSlash,
        placement: RegionPlacement::End,
        newline:
        // #[gamma::skip(option.some_to_none, reason = "newline was inferred from original host text exactly as the managed-region fallback infers it")]
        Some(newline),
    };
    plan_region_with_splice(manifest, host_text, request, HostScanner::Json, || {
        let spliced = if let Some(region) = region {
            format!("{}{}{}", &base[..region.start_line.start], rendered, &base[region.end_line.end..])
        } else {
            let adopted = adopt_entries(base, array, &spec.region.body)?;
            let at = span.start + 1;
            let rest = &adopted[at..];
            let rest = rest.strip_prefix(newline).unwrap_or(rest);
            format!("{}{newline}{rendered}{rest}", &adopted[..at])
        };
        // #[gamma::skip(try.propagate_to_unwrap, reason = "both host and generated string entries were parsed; whole-entry adoption and an interior non-splitting region splice preserve JSONC syntax")]
        parse(&spliced).map_err(|refusal| ManagedRegionRefusal::new(refusal.reason, RefusalRemedy::InvalidGeneratedJson))?;
        // #[gamma::skip(try.propagate_to_unwrap, reason = "original markers and generated body were validated; composition adds exactly one matching pair outside all other regions")]
        validated_regions(&spliced)?;
        Ok(spliced)
    })
    .map(|item| item.with_json_array_path(spec.path.clone()))
}

fn array_indent(text: &str, array: &Array<'_>) -> String {
    let parent = line_indent(text, array.range.start);
    if let Some(indent) = array
        .elements
        .first()
        .map(|value| line_indent(text, value_range(value).start))
        .filter(|indent| indent.len() > parent.len())
    {
        indent.to_owned()
    } else {
        format!("{parent}  ")
    }
}

fn contains_interior(span: &Range<usize>, offset: usize) -> bool {
    span.contains(&offset) && span.start != offset
}

/// Validate neighboring splices against live JSON array selectors.
pub(crate) fn validate_neighbor_splice(before: &str, after: &str, paths: &[Vec<String>]) -> Result<(), ManagedRegionRefusal> {
    let original = parse(before)?;
    let updated = parse(after).map_err(|refusal| ManagedRegionRefusal::new(refusal.reason, RefusalRemedy::BetweenManagedRegions))?;
    validated_regions(after)?;
    if let Some(root) = &updated.value {
        validate_unique_properties(root)?;
    }
    let map_offset = splice_offset_map(before, after);
    for path in paths {
        let Some(original_array) = original
            .value
            .as_ref()
            .and_then(|root| lookup(root, path).ok().flatten())
            .and_then(Value::as_array)
        else {
            continue;
        };
        let span = original_array.range.start..original_array.range.end;
        let mapped = map_offset(span.start).zip(map_offset(span.end - 1));
        let remaining = updated
            .value
            .as_ref()
            .and_then(|root| lookup(root, path).ok().flatten())
            .and_then(Value::as_array)
            .map(|array| array.range.start..array.range.end);
        if mapped
            .zip(remaining)
            .is_none_or(|((start, end), remaining)| remaining != (start..end + 1))
        {
            return Err(refusal(
                format!("this change would remove or rebind the live JSON array selector {path:?}"),
                RefusalRemedy::ArrayDependency,
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_required_entries(text: &str, spec: &JsonArrayRegionSpec) -> Result<(), ManagedRegionRefusal> {
    if find_region_in_lines(text, spec.region.id.as_str(), CommentSyntax::SlashSlash, json_comment_lines(text))
        .map_err(|error| refusal(error, RefusalRemedy::MalformedMarkers))?
        .is_none()
    {
        return Err(validation_refusal(
            JsonValidationCondition::MissingManagedRegion {
                id: spec.region.id.as_str().to_owned(),
            },
            RefusalRemedy::ArrayDependency,
        ));
    }
    let parsed = parse(text)?;
    let root = parsed
        .value
        .as_ref()
        .ok_or_else(|| validation_refusal(JsonValidationCondition::HostNotObject, RefusalRemedy::ArrayShape))?;
    let array = lookup(root, &spec.path)?.and_then(Value::as_array).ok_or_else(|| {
        validation_refusal(
            JsonValidationCondition::SelectedItemNotArray { path: spec.path.clone() },
            RefusalRemedy::ArrayShape,
        )
    })?;
    for required in body_strings(&spec.region.body)? {
        let count = array
            .elements
            .iter()
            .filter(|value| value.as_string_lit().is_some_and(|value| value.value == required))
            .count();
        if count != 1 {
            return Err(validation_refusal(
                JsonValidationCondition::RequiredEntryCount { entry: required, count },
                RefusalRemedy::ArrayDependency,
            ));
        }
    }
    Ok(())
}

/// Validate that a recorded structural region still belongs wholly to its
/// recorded JSON array.
pub(crate) fn validate_recorded_placement(text: &str, id: &str, path: &[String]) -> Result<(), ManagedRegionRefusal> {
    let regions = validated_regions(text)?;
    let Some(region) = regions.iter().find(|region| region.id == id) else {
        return Ok(());
    };
    let parsed = parse(text)?;
    let root = parsed
        .value
        .as_ref()
        .ok_or_else(|| validation_refusal(JsonValidationCondition::HostNotObject, RefusalRemedy::ArrayShape))?;
    let array = lookup(root, path)?.and_then(Value::as_array).ok_or_else(|| {
        validation_refusal(
            JsonValidationCondition::SelectedItemNotArray { path: path.to_vec() },
            RefusalRemedy::ArrayShape,
        )
    })?;
    // #[gamma::skip(range.exclusive_to_inclusive, reason = "full-line sentinel offsets cannot equal the byte immediately after the selected closing bracket")]
    let span = array.range.start..array.range.end;
    if !span.contains(&region.start_line.start) || !span.contains(&region.end_line.end) {
        return Err(refusal(
            "the managed region is outside its recorded JSON array",
            RefusalRemedy::MisplacedArrayMarkers,
        ));
    }
    if array.elements.iter().any(|value| {
        let value = value_range(value);
        contains_interior(&value, region.body.start) || contains_interior(&value, region.body.end)
    }) {
        return Err(refusal(
            "the region splits a JSON array value",
            RefusalRemedy::MisplacedArrayMarkers,
        ));
    }
    Ok(())
}

fn validate_unique_properties(value: &Value<'_>) -> Result<(), ManagedRegionRefusal> {
    if let Some(object) = value.as_object() {
        let mut names = BTreeSet::new();
        for property in &object.properties {
            let name = property.name.as_str();
            if !names.insert(name) {
                return Err(validation_refusal(
                    JsonValidationCondition::DuplicateProperty { property: name.to_owned() },
                    RefusalRemedy::ArrayShape,
                ));
            }
            validate_unique_properties(&property.value)?;
        }
    } else if let Some(array) = value.as_array() {
        for element in &array.elements {
            validate_unique_properties(element)?;
        }
    }
    Ok(())
}

/// Recover selectors from existing array-contained markers.
pub(crate) fn existing_array_paths(text: &str) -> Result<Vec<Vec<String>>, ManagedRegionRefusal> {
    fn visit<'a>(value: &'a Value<'a>, path: &mut Vec<&'a str>, markers: &[usize], paths: &mut Vec<Vec<String>>) {
        if let Some(array) = value.as_array()
            && markers.iter().any(|offset| {
                // #[gamma::skip(range.exclusive_to_inclusive, reason = "a full-line comment cannot begin immediately after a closing bracket on that same physical line")]
                (array.range.start..array.range.end).contains(offset)
            })
        {
            paths.push(path.iter().map(|component| (*component).to_owned()).collect());
        }
        if let Some(object) = value.as_object() {
            for property in &object.properties {
                let name = property.name.as_str();
                path.push(name);
                // #[gamma::skip(call_result.default, tag = "equivalent", reason = "visit returns unit; default_after retains every recursive update to paths")]
                visit(&property.value, path, markers, paths);
                path.pop();
            }
        }
    }
    let parsed = parse(text)?;
    if let Some(root) = &parsed.value {
        validate_unique_properties(root)?;
    }
    let markers: Vec<_> = json_comment_lines(text)
        .filter_map(|line| {
            let comment = text[line.start..line.end].trim();
            (comment.starts_with("// >>> anvil-managed:") || comment.starts_with("// <<< anvil-managed:")).then_some(line.start)
        })
        .collect();
    let mut paths = Vec::new();
    if let Some(root) = &parsed.value {
        // #[gamma::skip(call_result.default, tag = "equivalent", reason = "visit returns unit; default_after retains the traversal and collected paths")]
        visit(root, &mut Vec::new(), &markers, &mut paths);
    }
    Ok(paths)
}

pub(crate) fn offset_inside_array(text: &str, offset: usize) -> bool {
    fn visit(value: &Value<'_>, offset: usize) -> bool {
        value
            .as_array()
            .is_some_and(|array| (array.range.start..array.range.end).contains(&offset))
            || value
                .as_object()
                .is_some_and(|object| object.properties.iter().any(|property| visit(&property.value, offset)))
    }
    parse(text)
        .ok()
        .and_then(|parsed| parsed.value)
        .is_some_and(|root| visit(&root, offset))
}

/// Conservatively map source identity across one splice.
///
/// Offsets are UTF-8 byte offsets. Only bytes in the common prefix and the
/// non-overlapping common suffix retain identity; every offset in the changed
/// interval maps to `None`, even when replacement text happens to contain the
/// same bytes. This prevents a replacement array from masquerading as the
/// original repository-owned selector during neighboring-region validation.
fn splice_offset_map(before: &str, after: &str) -> impl Fn(usize) -> Option<usize> + use<> {
    let prefix: usize = before
        .chars()
        .zip(after.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let suffix: usize = before[prefix..]
        .chars()
        .rev()
        .zip(after[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let before_end = before.len() - suffix;
    let after_end = after.len() - suffix;
    move |offset| {
        if offset < prefix {
            Some(offset)
        } else if offset >= before_end {
            Some(after_end + offset - before_end)
        } else {
            None
        }
    }
}

fn adopt_entries(text: &str, array: &Array<'_>, body: &str) -> Result<String, ManagedRegionRefusal> {
    let generated = body_strings(body)?;
    let protected = validated_regions(text)?;
    let values: Vec<_> = array.elements.iter().collect();
    let mut removals = Vec::new();
    for generated in generated {
        let protected_match = values.iter().any(|value| {
            let span = value_range(value);
            value.as_string_lit().is_some_and(|value| value.value == generated)
                && protected
                    .iter()
                    .any(|region| (region.start_line.start..region.end_line.end).contains(&span.start))
        });
        if protected_match {
            return Err(refusal(
                format!("required JSON array entry {generated:?} is already owned by another managed region"),
                RefusalRemedy::EnclosingOwnership,
            ));
        }
        let matching = values
            .iter()
            .enumerate()
            .filter(|(_, value)| value.as_string_lit().is_some_and(|value| value.value == generated));
        for (index, value) in matching {
            let span = value_range(value);
            let next = values
                .get(
                    // #[gamma::skip(literal.int_increment, reason = "valid adjacent array values always have a separator before the immediate next value; scanning through one more value cannot change the first visible comma")]
                    index + 1,
                )
                .map_or_else(|| closing_delimiter_offset(&array.range), |value| value_range(value).start);
            if let Some(comma) = separator_comma(
                &text[
                    // #[gamma::skip(range.exclusive_to_inclusive, reason = "next points at the first byte of a parsed value or the closing bracket, never a comma; one additional byte cannot expose a separator")]
                    span.end..next],
            ) {
                let comma = span.end + comma..span.end + comma + 1;
                if protected
                    .iter()
                    .any(|region| (region.start_line.start..region.end_line.end).contains(&comma.start))
                {
                    return Err(refusal(
                        "the matching array entry's separator belongs to another managed region",
                        RefusalRemedy::EnclosingOwnership,
                    ));
                }
                removals.push(comma);
            }
            removals.push(span);
        }
    }
    removals.sort_by_key(|range| range.start);
    let mut adopted = String::with_capacity(text.len());
    let mut cursor = 0;
    for range in removals {
        adopted.push_str(&text[cursor..range.start]);
        cursor = range.end;
    }
    adopted.push_str(&text[cursor..]);
    Ok(adopted)
}

fn separator_comma(gap: &str) -> Option<usize> {
    let bytes = gap.as_bytes();
    let mut index = 0;
    let mut string = false;
    let mut escaped = false;
    let mut line_comment = false;
    let mut block_comment = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if string {
            if escaped {
                escaped =
                // #[gamma::skip(assign_value.default, reason = "bool Default is false, identical to the assigned value")]
                false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                string =
                // #[gamma::skip(assign_value.default, reason = "bool Default is false, identical to this assigned value")]
                false;
            }
        } else if line_comment {
            if matches!(byte, b'\r' | b'\n') {
                line_comment =
                // #[gamma::skip(assign_value.default, reason = "bool Default is false, identical to this assigned value")]
                false;
            }
        } else if block_comment {
            if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                block_comment =
                // #[gamma::skip(assign_value.default, reason = "bool Default is false, identical to this assigned value")]
                false;
                index += 1;
            }
        } else if byte == b'"' {
            string = true;
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            line_comment = true;
            // #[gamma::skip(stmt.delete_assign, literal.int_decrement, reason = "rescanning the second opening slash while in a line comment cannot change its newline boundary or comma visibility")]
            index += 1;
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            block_comment = true;
            index += 1;
        } else if byte == b',' {
            return Some(index);
        }
        // #[gamma::skip(literal.int_decrement, stmt.delete_assign, tag = "timeout", reason = "Removing the scan increment or reducing it to zero leaves an ordinary byte at the same index forever.")]
        index += 1;
    }
    None
}

fn remove_region_exact(text: &str, region: &Region<'_>) -> String {
    format!("{}{}", &text[..region.start_line.start], &text[region.end_line.end..])
}

pub(crate) fn remove_json_region(text: &str, id: &str, syntax: CommentSyntax) -> Result<String, ohno::AppError> {
    let region = find_region_in_lines(text, id, syntax, json_comment_lines(text))?;
    if let Some(region) = &region
        && offset_inside_array(text, region.start_line.start)
    {
        return Ok(remove_region_exact(text, region));
    }
    Ok(remove_located_region(text, region))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::checksum::checksum_str;
    use crate::decision::Decision;
    use crate::{Catalog, CliMeta, HostSelector, RegionId, RegionSpec};

    const ENTRY: &str = r#""build\\Extensions\\Anvil","#;

    #[test]
    fn regression_lookup_rejects_duplicate_selected_properties_directly() {
        let parsed = parse("{\"entries\":[],\"entries\":[]}").unwrap();
        let refusal = lookup(parsed.value.as_ref().unwrap(), &["entries".to_owned()]).unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::ArrayShape);
        assert_eq!(
            validation_condition(&refusal),
            &JsonValidationCondition::AmbiguousSelector {
                path: vec!["entries".to_owned()],
                property: "entries".to_owned(),
            }
        );
        let mut invalid = spec();
        invalid.path.clear();
        assert_eq!(validate_spec(&invalid).unwrap_err().remedy, RefusalRemedy::InvalidGeneratedJson);
        assert_eq!(
            plan_json_array_region(&Manifest::default(), Some("{}"), "CloudBuild.json", &invalid)
                .unwrap_err()
                .remedy,
            RefusalRemedy::InvalidGeneratedJson
        );
        assert!(parse(r#"{"escape":"\x41"}"#).is_err());
        assert_eq!(body_strings("\"managed\",\n// normal comment\n").unwrap(), ["managed"]);
    }

    #[test]
    fn regression_rendering_and_indentation_preserve_blank_lines_tabs_and_cr() {
        assert_eq!(render_body("\"x\",", "        ", "\n"), "        \"x\",\n");
        assert_eq!(render_body("", "", "\n"), "");
        assert_eq!(
            render_body("\"one\",\r\n \t\r\n\"two\",", "\t", "\r\n"),
            "\t\"one\",\r\n\r\n\t\"two\",\r\n"
        );
        assert_eq!(render_body("\"one\",\n\"two\",\n", "  ", "\n"), "  \"one\",\n  \"two\",\n");
        assert_eq!(line_indent("a\r\t value\nnext", 9), "\t ");
        assert_eq!(line_indent("x\nnext", 1), "");
        assert_eq!(line_indent("x\rnext", 1), "");
        let text = "\t // >>> anvil-managed: id\n\"one\",\n\t // <<< anvil-managed: id\n";
        let region = validated_regions(text).unwrap().remove(0);
        assert_eq!(region_indent(text, &region), "\t ");
        assert_eq!(closing_line_start("x\r\t}", 3), Some(2));
        assert_eq!(closing_line_start("x\n\t}", 3), Some(2));
        assert_eq!(closing_line_start("x\r}", 2), Some(2));
        assert_eq!(closing_line_start("x\n}", 2), Some(2));
        assert_eq!(closing_line_start("x}", 1), None);
        assert_eq!(
            nested_property(&["a".to_owned(), "b".to_owned(), "c".to_owned()], "  ", "\t", "\r\n"),
            "  \t\"a\": {\r\n  \t\t\"b\": {\r\n  \t\t\t\"c\": []\r\n  \t\t}\r\n  \t}"
        );
        let text = "{\n  \"first\": 1,\n\t\"last\": 2\n}";
        let parsed = parse(text).unwrap();
        assert_eq!(indent_unit(text, parsed.value.as_ref().unwrap().as_object().unwrap()), "  ");
        let text = "{\"entries\":[\n\t\"first\",\n    \"last\"\n]}";
        let parsed = parse(text).unwrap();
        let array = lookup(parsed.value.as_ref().unwrap(), &["entries".to_owned()])
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(array_indent(text, array), "\t");
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn regression_scaffolding_and_marker_errors_are_returned_with_exact_reasons() {
        let text = "{\n// <<< anvil-managed: id\n}";
        let refusal = validated_regions(text).unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::MalformedMarkers);
        assert_eq!(refusal.reason.to_string(), "closing sentinel without its matching opener");
        assert_eq!(
            scaffold(text, &["entries".to_owned()]).unwrap_err().remedy,
            RefusalRemedy::MalformedMarkers
        );
        assert_eq!(
            plan(Some(text), &Manifest::default()).unwrap_err().remedy,
            RefusalRemedy::MalformedMarkers
        );
        for text in ["{\"last\":1}", "{\"last\":1\n}", "{\"last\":1,\n}"] {
            assert!(scaffold(text, &["entries".to_owned()]).unwrap().contains("\"last\":1,"));
        }
        for (text, expected) in [
            (
                "// >>> anvil-managed:id\n// <<< anvil-managed: id\n",
                "closing sentinel for region 'id' before its opener",
            ),
            (
                "// >>> anvil-managed: id\n// <<< anvil-managed:id\n",
                "region 'id' has an opening sentinel but no closing sentinel",
            ),
            ("// >>> anvil-managed:id\n// <<< anvil-managed:id\n", "unusable sentinel lines"),
        ] {
            let refusal = validated_regions(text).unwrap_err();
            assert_eq!(refusal.remedy, RefusalRemedy::MalformedMarkers);
            assert_eq!(refusal.reason.to_string(), expected);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn regression_required_and_recorded_validation_return_parse_lookup_and_body_errors() {
        let mut spec = spec();
        spec.path = vec!["entries".to_owned()];
        spec.region.id = RegionId::new("entries");
        let markers = "// >>> anvil-managed: entries\n// <<< anvil-managed: entries\n";
        assert_eq!(
            validate_required_entries("// <<< anvil-managed: entries\n", &spec)
                .unwrap_err()
                .remedy,
            RefusalRemedy::MalformedMarkers
        );
        assert_eq!(
            validate_required_entries("// >>> anvil-managed: entries\n", &spec)
                .unwrap_err()
                .remedy,
            RefusalRemedy::MalformedMarkers
        );
        let invalid = "{\n// >>> anvil-managed: entries\n// <<< anvil-managed: entries\n";
        assert_eq!(
            validate_required_entries(invalid, &spec).unwrap_err().remedy,
            RefusalRemedy::HostAlreadyUnparsable
        );
        assert_eq!(
            validate_recorded_placement(invalid, "entries", &spec.path).unwrap_err().remedy,
            RefusalRemedy::HostAlreadyUnparsable
        );
        assert_eq!(
            validate_recorded_placement("// >>> anvil-managed: entries\n", "entries", &spec.path)
                .unwrap_err()
                .remedy,
            RefusalRemedy::MalformedMarkers
        );
        let ambiguous = "{\n// >>> anvil-managed: entries\n// <<< anvil-managed: entries\n\"entries\":[],\"entries\":[]}";
        for refusal in [
            validate_required_entries(ambiguous, &spec).unwrap_err(),
            validate_recorded_placement(ambiguous, "entries", &spec.path).unwrap_err(),
        ] {
            assert_eq!(refusal.remedy, RefusalRemedy::ArrayShape);
            assert!(matches!(
                validation_condition(&refusal),
                JsonValidationCondition::AmbiguousSelector { .. }
            ));
        }
        spec.region.body = "1,".to_owned();
        let text = "{\n// >>> anvil-managed: entries\n// <<< anvil-managed: entries\n\"entries\":[]}";
        assert_eq!(
            validate_required_entries(text, &spec).unwrap_err().remedy,
            RefusalRemedy::InvalidGeneratedJson
        );
        assert_eq!(validated_regions(markers).unwrap().len(), 1);
        for source in ["{\"outer\":{\"x\":1,\"x\":2}}", "{\"outer\":[{\"x\":1,\"x\":2}]}"] {
            assert_eq!(existing_array_paths(source).unwrap_err().remedy, RefusalRemedy::ArrayShape);
        }
    }

    #[test]
    fn regression_selector_discovery_keeps_sibling_paths_and_each_marker_direction() {
        let source = "{ \"a\": [\n// >>> anvil-managed: a\n], \"b\": [\n// <<< anvil-managed: b\n], \"c\": [\n// ordinary\n] }";
        assert_eq!(existing_array_paths(source).unwrap(), [vec!["a".to_owned()], vec!["b".to_owned()]]);
        assert_eq!(
            existing_array_paths("{\"a\":[\n// ordinary\n]}").unwrap(),
            Vec::<Vec<String>>::new()
        );
        assert!(!offset_inside_array("[]", 2));
        assert!(offset_inside_array("[]", 0));
        assert!(offset_inside_array("[]", 1));
        assert!(!offset_inside_array("{\"a\":[]}", 7));
        assert!(offset_inside_array("{\"a\":[]}", 5));
        assert!(offset_inside_array("{\"a\":[]}", 6));
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn regression_neighbor_checks_continue_after_current_regions_and_absent_selectors() {
        let mut spec = spec();
        spec.path = vec!["entries".to_owned()];
        spec.region.id = RegionId::new("entries");
        spec.region.body = "\"required\",\n".to_owned();
        // The suffix region owns the selected array's closing bracket.
        let text = "{\"entries\":[\n// >>> anvil-managed: entries\n\"required\",\n// <<< anvil-managed: entries\n// >>> anvil-managed: suffix\n]\n// <<< anvil-managed: suffix\n}";
        assert_eq!(
            plan_json_array_region(&Manifest::default(), Some(text), "config.json", &spec)
                .unwrap_err()
                .remedy,
            RefusalRemedy::EnclosingOwnership
        );
        // Removing the separator region deletes the comma between object properties.
        let text = "{\"first\":true\n// >>> anvil-managed: separator\n,\n// <<< anvil-managed: separator\n\"entries\":[\n// >>> anvil-managed: entries\n\"required\",\n// <<< anvil-managed: entries\n]}";
        assert_eq!(
            plan_json_array_region(&Manifest::default(), Some(text), "config.json", &spec)
                .unwrap_err()
                .remedy,
            RefusalRemedy::BetweenManagedRegions
        );
        assert_eq!(
            validate_neighbor_splice(
                "{\"entries\":[]}",
                "{\"entries\":{}}",
                &[vec!["absent".to_owned()], vec!["entries".to_owned()]],
            )
            .unwrap_err()
            .remedy,
            RefusalRemedy::ArrayDependency
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn regression_misplaced_and_split_markers_keep_exact_diagnostics() {
        let mut spec = spec();
        spec.path = vec!["entries".to_owned()];
        spec.region.id = RegionId::new("entries");
        spec.region.body = "\"required\",\n".to_owned();
        let outside = "{\"entries\":[]\n// >>> anvil-managed: entries\n// <<< anvil-managed: entries\n}";
        let refusal = plan_json_array_region(&Manifest::default(), Some(outside), "config.json", &spec).unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::MisplacedArrayMarkers);
        assert_eq!(refusal.reason.to_string(), "the managed region is outside its selected JSON array");
        let split = "{\"entries\":[null,{\n// >>> anvil-managed: entries\n\"key\":true}\n// <<< anvil-managed: entries\n]}";
        for refusal in [
            plan_json_array_region(&Manifest::default(), Some(split), "config.json", &spec).unwrap_err(),
            validate_recorded_placement(split, "entries", &spec.path).unwrap_err(),
        ] {
            assert_eq!(refusal.remedy, RefusalRemedy::MisplacedArrayMarkers);
            assert_eq!(refusal.reason.to_string(), "the region splits a JSON array value");
        }
        let text = "{\"entries\":[\"required\"\n// >>> anvil-managed: other\n,\n// <<< anvil-managed: other\n\"tail\"]}";
        let parsed = parse(text).unwrap();
        let array = lookup(parsed.value.as_ref().unwrap(), &spec.path)
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap();
        let refusal = adopt_entries(text, array, &spec.region.body).unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::EnclosingOwnership);
        assert_eq!(
            refusal.reason.to_string(),
            "the matching array entry's separator belongs to another managed region"
        );
    }

    #[test]
    fn regression_adoption_distinguishes_unrelated_protected_values_and_adjacent_entries() {
        let text = "{\"entries\":[\"managed\",\"user\",\n// >>> anvil-managed: other\n\"protected\",\n// <<< anvil-managed: other\n\"managed\",\"tail\"]}";
        let parsed = parse(text).unwrap();
        let array = lookup(parsed.value.as_ref().unwrap(), &["entries".to_owned()])
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(
            adopt_entries(text, array, "\"managed\",").unwrap(),
            "{\"entries\":[\"user\",\n// >>> anvil-managed: other\n\"protected\",\n// <<< anvil-managed: other\n\"tail\"]}"
        );
        assert_eq!(
            adopt_entries(text, array, "1,").unwrap_err().remedy,
            RefusalRemedy::InvalidGeneratedJson
        );
        let malformed = "{\"entries\":[\n// >>> anvil-managed: unmatched\n\"user\"]}";
        let parsed = parse(malformed).unwrap();
        let array = lookup(parsed.value.as_ref().unwrap(), &["entries".to_owned()])
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(
            adopt_entries(malformed, array, "\"managed\",").unwrap_err().remedy,
            RefusalRemedy::MalformedMarkers
        );
        let text = "{\"entries\":[\"managed\"\n// >>> anvil-managed: other\n// <<< anvil-managed: other\n,\"tail\"]}";
        let parsed = parse(text).unwrap();
        let array = lookup(parsed.value.as_ref().unwrap(), &["entries".to_owned()])
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(
            adopt_entries(text, array, "\"managed\",").unwrap(),
            "{\"entries\":[\n// >>> anvil-managed: other\n// <<< anvil-managed: other\n\"tail\"]}"
        );
    }

    #[test]
    fn scaffold_preserves_exact_indentation_and_newline_boundaries() {
        let path = vec!["entries".to_owned()];
        for (source, expected) in [
            ("{}", "{\n  \"entries\": []\n}"),
            ("{  }", "{  \n  \"entries\": []\n}"),
            ("{\n\t\"keep\": true,\n}", "{\n\t\"keep\": true,\n\t\"entries\": []\n}"),
            ("{\r\"keep\": true\r}", "{\r\"keep\": true,\r  \"entries\": []\r}"),
            ("{ \"keep\": true, }", "{ \"keep\": true, \n  \"entries\": []\n}"),
            ("{\n  }", "{\n\n    \"entries\": []\n  }"),
        ] {
            assert_eq!(scaffold(source, &path).unwrap(), expected, "{source:?}");
        }
        assert_eq!(line_indent("  value", 2), "  ");
        assert_eq!(closing_line_start("  }", 2), Some(0));
        let refusal = scaffold("{broken", &path).unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::HostAlreadyUnparsable);
    }

    /// Commas remain visible only outside strings and comments, with byte offsets
    /// preserved across escapes. Overlapping `/*/`, `*/`, and stray `*` cases
    /// distinguish entering a comment from actually terminating one.
    #[test]
    fn separator_scanner_reports_exact_offsets_across_lexical_transitions() {
        for (gap, expected) in [
            (",", Some(0)),
            ("/* /,x *x, */ ,", Some(14)),
            ("// ,\r,", Some(5)),
            ("// ,\n,", Some(5)),
            ("//\n,", Some(3)),
            ("x/ ,", Some(3)),
            ("x* ,", Some(3)),
            ("/**/,", Some(4)),
            ("/* */*,", Some(6)),
            ("/*/,*/", None),
            ("//,", None),
            ("\"\",", Some(2)),
            (r#""a\"b", "#, Some(6)),
            (r#""\\", "#, Some(4)),
            (r#""a","b", "#, Some(3)),
            ("/*,*/\"x\",", Some(8)),
        ] {
            assert_eq!(separator_comma(gap), expected, "{gap:?}");
        }
    }

    fn spec() -> JsonArrayRegionSpec {
        JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("CloudBuild.json".to_owned()),
                id: RegionId::new("anvil-source-root"),
                body: format!("{ENTRY}\n"),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()],
        }
    }

    fn plan(text: Option<&str>, manifest: &Manifest) -> Result<PlanItem, ManagedRegionRefusal> {
        plan_json_array_region(manifest, text, "CloudBuild.json", &spec())
    }

    fn validation_condition(refusal: &ManagedRegionRefusal) -> &JsonValidationCondition {
        &refusal
            .reason
            .downcast_ref::<JsonValidationError>()
            .expect("planner-defined validation failures retain their typed leaf")
            .condition
    }

    #[test]
    fn validation_conditions_render_specific_context() {
        let cases = [
            (
                JsonValidationCondition::ParentNotObject {
                    path: vec!["outer".to_owned(), "entries".to_owned()],
                },
                "the parent of JSON array [\"outer\", \"entries\"] is not an object",
            ),
            (
                JsonValidationCondition::AmbiguousSelector {
                    path: vec!["entries".to_owned()],
                    property: "entries".to_owned(),
                },
                "the JSON array selector [\"entries\"] is ambiguous because property \"entries\" occurs more than once",
            ),
            (JsonValidationCondition::HostNotObject, "JSON array hosts must contain an object"),
            (
                JsonValidationCondition::GeneratedBodyEmpty,
                "generated array bodies must contain at least one string entry",
            ),
            (
                JsonValidationCondition::GeneratedEntryNotString,
                "generated array entries must be strings",
            ),
            (
                JsonValidationCondition::DuplicateGeneratedEntry {
                    entry: "managed".to_owned(),
                },
                "generated JSON array entry \"managed\" occurs more than once",
            ),
            (
                JsonValidationCondition::GeneratedSentinel,
                "JSON array-entry bodies must not contain managed-region sentinel comments",
            ),
            (
                JsonValidationCondition::GeneratedTrailingCommaMissing,
                "JSON array-entry bodies must end with a trailing comma",
            ),
            (
                JsonValidationCondition::ScaffoldMissing,
                "the selected JSON property is missing after scaffolding",
            ),
            (
                JsonValidationCondition::SelectedItemNotArray {
                    path: vec!["entries".to_owned()],
                },
                "the selected JSON item [\"entries\"] is not an array",
            ),
            (
                JsonValidationCondition::DuplicateProperty {
                    property: "flag".to_owned(),
                },
                "JSON object property \"flag\" occurs more than once, so array ownership is ambiguous",
            ),
            (
                JsonValidationCondition::MissingManagedRegion { id: "entries".to_owned() },
                "managed JSON array region \"entries\" is missing after composition",
            ),
            (
                JsonValidationCondition::RequiredEntryCount {
                    entry: "managed".to_owned(),
                    count: 2,
                },
                "required JSON array entry \"managed\" occurs 2 times after composition",
            ),
        ];

        for (condition, expected) in cases {
            assert_eq!(condition.to_string(), expected);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn catalog_rejects_invalid_json_array_specs() {
        let cases = [
            (
                "CloudBuild.json",
                CommentSyntax::Hash,
                format!("{ENTRY}\n"),
                "slash-slash comment syntax",
            ),
            ("CloudBuild.jsonc", CommentSyntax::SlashSlash, format!("{ENTRY}\n"), ".json suffix"),
            (
                "CloudBuild.json",
                CommentSyntax::SlashSlash,
                String::new(),
                "at least one string entry",
            ),
            (
                "CloudBuild.json",
                CommentSyntax::SlashSlash,
                "\"one\",\n\"one\",\n".to_owned(),
                "occurs more than once",
            ),
            (
                "CloudBuild.json",
                CommentSyntax::SlashSlash,
                "\"one\"\n".to_owned(),
                "trailing comma",
            ),
        ];
        for (host, syntax, body, expected) in cases {
            let mut invalid = spec();
            invalid.region.host = HostSelector::Path(host.to_owned());
            invalid.region.syntax = syntax;
            invalid.region.body = body;
            let error = Catalog::builder(CliMeta::new("anvil"))
                .with_json_array_region(invalid)
                .build()
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn json_array_specs_require_literal_json_paths() {
        for host in [
            HostSelector::EachMemberManifest,
            HostSelector::WorkspaceCargoToml,
            HostSelector::SingleCrateCargoToml,
        ] {
            let mut invalid = spec();
            invalid.region.host = host;
            let refusal = validate_spec(&invalid).unwrap_err();
            assert_eq!(refusal.remedy, RefusalRemedy::ArrayShape);
            assert_eq!(
                refusal.reason.to_string(),
                "JSON array regions require a literal path host selector"
            );
        }
    }

    #[test]
    fn parser_helpers_cover_json_value_shapes_and_lookup_outcomes() {
        let parsed = parse(r#"{"values":["text",1,true,null,{},[]],"scalar":1}"#).unwrap();
        let root = parsed.value.as_ref().unwrap();
        let values = lookup(root, &["values".to_owned()]).unwrap().unwrap().as_array().unwrap();

        assert_eq!(
            values
                .elements
                .iter()
                .map(|value| &r#"{"values":["text",1,true,null,{},[]],"scalar":1}"#[value_range(value)])
                .collect::<Vec<_>>(),
            ["\"text\"", "1", "true", "null", "{}", "[]"]
        );
        assert_eq!(lookup(root, &["missing".to_owned()]).unwrap(), None);
        let error = lookup(root, &["scalar".to_owned(), "child".to_owned()]).unwrap_err();
        assert_eq!(error.remedy, RefusalRemedy::ArrayShape);
        assert_eq!(
            validation_condition(&error),
            &JsonValidationCondition::ParentNotObject {
                path: vec!["scalar".to_owned(), "child".to_owned()]
            }
        );
        let scalar = parse("1").unwrap().value.unwrap();
        assert_eq!(
            lookup(&scalar, &["child".to_owned()]).unwrap_err().remedy,
            RefusalRemedy::ArrayShape
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn template_validation_rejects_invalid_json_types_and_sentinels() {
        for (body, expected) in [
            ("\"unterminated,\n", RefusalRemedy::InvalidGeneratedJson),
            ("1,\n", RefusalRemedy::InvalidGeneratedJson),
            ("\"managed\",\n// >>> anvil-managed: nested\n", RefusalRemedy::InvalidGeneratedJson),
            ("\"managed\",\n// <<< anvil-managed: nested\n", RefusalRemedy::InvalidGeneratedJson),
        ] {
            let refusal = body_strings(body).unwrap_err();
            assert_eq!(refusal.remedy, expected);
        }
        assert_eq!(
            validation_condition(&body_strings("1,\n").unwrap_err()),
            &JsonValidationCondition::GeneratedEntryNotString
        );
        assert_eq!(
            validation_condition(&body_strings("\"managed\",\n// >>> anvil-managed: nested\n").unwrap_err()),
            &JsonValidationCondition::GeneratedSentinel
        );
    }

    #[test]
    fn strict_jsonc_options_reject_json5_extensions() {
        for source in [
            "{unquoted: []}",
            "{'single': []}",
            "{\"hex\": 0xff}",
            "{\"plus\": +1}",
            "{\"point\": .5}",
            "{\"infinite\": Infinity}",
            "{\"missing\": true \"comma\": false}",
        ] {
            let Err(refusal) = parse(source) else {
                panic!("JSON5 extension unexpectedly parsed: {source}");
            };
            assert_eq!(refusal.remedy, RefusalRemedy::HostAlreadyUnparsable);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native JSONC duplicate-adoption scenario; focused JSON parsing, offsets and splicing remain interpreted"
    )]
    fn introduction_preserves_jsonc_and_adopts_all_duplicate_entries() {
        let source = concat!(
            "{\n",
            "  // repository comment\n",
            "  \"EnlistmentRootPaths\": {\n",
            "    \"SourceRootDirs\": [\n",
            "      \"build\\\\Extensions\\\\Anvil\",\n",
            "      /* retained */ \"src\",\n",
            "      \"build\\\\Extensions\\\\Anvil\",\n",
            "    ],\n",
            "    \"Other\": true,\n",
            "  },\n",
            "  \"Tail\": 1,\n",
            "}\n",
        );
        let item = plan(Some(source), &Manifest::default()).unwrap();
        let output = item.spliced_host.as_deref().unwrap();

        assert_eq!(
            output,
            concat!(
                "{\n",
                "  // repository comment\n",
                "  \"EnlistmentRootPaths\": {\n",
                "    \"SourceRootDirs\": [\n",
                "      // >>> anvil-managed: anvil-source-root\n",
                "      \"build\\\\Extensions\\\\Anvil\",\n",
                "      // <<< anvil-managed: anvil-source-root\n",
                "      \n",
                "      /* retained */ \"src\",\n",
                "      \n",
                "    ],\n",
                "    \"Other\": true,\n",
                "  },\n",
                "  \"Tail\": 1,\n",
                "}\n",
            )
        );
        assert_eq!(item.decision, Decision::Write);

        let mut manifest = Manifest::default();
        manifest.set_region(
            "CloudBuild.json",
            "anvil-source-root",
            item.rendered_checksum.clone().expect("a write records the rendered body checksum"),
        );
        assert_eq!(plan(Some(output), &manifest).unwrap().decision, Decision::InSync);
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn missing_path_is_scaffolded_by_insertion() {
        let source = "{\n  \"RepositoryOwned\": true\n}\n";
        let output = plan(Some(source), &Manifest::default())
            .unwrap()
            .spliced_host
            .expect("the missing path requires a write");

        assert!(output.contains("\"RepositoryOwned\": true,"));
        assert!(output.contains("\"EnlistmentRootPaths\": {"));
        assert!(output.contains("\"SourceRootDirs\": ["));
        assert!(output.contains(ENTRY));
        assert_eq!(parse(&output).unwrap().value.unwrap().as_object().unwrap().properties.len(), 2);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native parent-scaffolding policy; focused JSON parsing, offsets and splicing remain interpreted"
    )]
    fn missing_path_scaffolds_inline_parent_objects_without_cutting_existing_values() {
        for source in [
            "{\n  \"EnlistmentRootPaths\": {\"Other\": true}\n}\n",
            "{\"EnlistmentRootPaths\": {}}\n",
        ] {
            let output = plan(Some(source), &Manifest::default())
                .unwrap()
                .spliced_host
                .expect("the missing array requires scaffolding");

            parse(&output).unwrap();
            assert!(output.contains("\"SourceRootDirs\": ["));
            if source.contains("\"Other\"") {
                assert!(output.contains("\"Other\": true,"));
            }
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native scaffold-layout matrix; focused JSON lexical and splice boundaries remain interpreted"
    )]
    fn scaffolding_preserves_exact_inline_and_multiline_separator_layouts() {
        let inline = plan(Some("{\"EnlistmentRootPaths\":{\"Other\":true}}\n"), &Manifest::default())
            .unwrap()
            .spliced_host
            .unwrap();
        assert!(inline.contains("\"Other\":true,\n  \"SourceRootDirs\": ["), "{inline}");

        let multiline = plan(
            Some("{\n  \"EnlistmentRootPaths\": {\n    \"Other\": true\n  }\n}\n"),
            &Manifest::default(),
        )
        .unwrap()
        .spliced_host
        .unwrap();
        assert!(multiline.contains("\"Other\": true,\n    \"SourceRootDirs\": ["));
        assert!(!multiline.contains("\"Other\": true,\n\n"));
    }

    #[test]
    fn scaffolding_handles_empty_hosts_and_rejects_unusable_roots_and_paths() {
        let empty = scaffold("", &["outer".to_owned(), "entries".to_owned()]).unwrap();
        assert_eq!(empty, "{\n  \"outer\": {\n    \"entries\": []\n  }\n}\n");

        assert_eq!(
            scaffold("// comment\n", &["entries".to_owned()]).unwrap_err().remedy,
            RefusalRemedy::ArrayShape
        );
        assert_eq!(
            scaffold("[]", &["entries".to_owned()]).unwrap_err().remedy,
            RefusalRemedy::ArrayShape
        );
        assert_eq!(
            scaffold(r#"{"outer":{},"outer":{}}"#, &["outer".to_owned(), "entries".to_owned()])
                .unwrap_err()
                .remedy,
            RefusalRemedy::ArrayShape
        );
        assert_eq!(scaffold("{}", &[]).unwrap_err().remedy, RefusalRemedy::ArrayScaffold);
    }

    #[test]
    fn scaffolding_refuses_to_add_a_separator_inside_neighboring_ownership() {
        let source = concat!(
            "{\n",
            "  \"EnlistmentRootPaths\": {\n",
            "    // >>> anvil-managed: other\n",
            "    \"Other\": true\n",
            "    // <<< anvil-managed: other\n",
            "  }\n",
            "}\n",
        );

        let refusal = plan(Some(source), &Manifest::default()).unwrap_err();

        assert_eq!(refusal.remedy, RefusalRemedy::EnclosingOwnership);
        assert_eq!(
            refusal.reason.to_string(),
            "scaffolding would add a separator inside another managed region"
        );
    }

    #[test]
    fn comments_and_marker_shaped_strings_are_not_ownership_boundaries() {
        let source = concat!(
            "{\n",
            "  \"text\": \"// >>> anvil-managed: anvil-source-root\",\n",
            "  /* // <<< anvil-managed: anvil-source-root */\n",
            "  \"EnlistmentRootPaths\": { \"SourceRootDirs\": [] }\n",
            "}\n",
        );
        let output = plan(Some(source), &Manifest::default())
            .unwrap()
            .spliced_host
            .expect("the region is absent");

        assert!(output.contains("\"text\": \"// >>> anvil-managed: anvil-source-root\""));
        assert!(output.contains("/* // <<< anvil-managed: anvil-source-root */"));
        assert_eq!(validated_regions(&output).unwrap().len(), 1);
    }

    #[test]
    fn malformed_json_marker_topologies_refuse() {
        for source in [
            "// >>> anvil-managed:\n",
            "// >>> anvil-managed: one\n// >>> anvil-managed: two\n",
            "// <<< anvil-managed: one\n",
            "// >>> anvil-managed: one\n// <<< anvil-managed: two\n",
            "// >>> anvil-managed: one\n",
            concat!(
                "// >>> anvil-managed: one\n",
                "// <<< anvil-managed: one\n",
                "// >>> anvil-managed: one\n",
                "// <<< anvil-managed: one\n",
            ),
            "// >>> anvil-managed:one\n// <<< anvil-managed:one\n",
        ] {
            let refusal = validated_regions(source).unwrap_err();
            assert_eq!(refusal.remedy, RefusalRemedy::MalformedMarkers);
        }
        assert_eq!(
            validated_regions("// >>> anvil-managed:\n").unwrap_err().reason.to_string(),
            "duplicate or nested opening sentinel"
        );
        assert_eq!(
            validated_regions("// >>> anvil-managed: one\n// >>> anvil-managed: two\n")
                .unwrap_err()
                .reason
                .to_string(),
            "duplicate or nested opening sentinel"
        );
    }

    #[test]
    fn misplaced_enclosing_and_split_value_ownership_refuse() {
        let cases = [
            concat!(
                "{\n",
                "  // >>> anvil-managed: other\n",
                "  \"EnlistmentRootPaths\": {\"SourceRootDirs\": []}\n",
                "  // <<< anvil-managed: other\n",
                "}\n",
            ),
            concat!(
                "{\n",
                "  // >>> anvil-managed: anvil-source-root\n",
                "  // <<< anvil-managed: anvil-source-root\n",
                "  \"EnlistmentRootPaths\": {\"SourceRootDirs\": []}\n",
                "}\n",
            ),
            concat!(
                "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[{\n",
                "// >>> anvil-managed: anvil-source-root\n",
                "\"value\": true\n",
                "// <<< anvil-managed: anvil-source-root\n",
                "}]}}\n",
            ),
        ];

        for source in cases {
            let refusal = plan(Some(source), &Manifest::default()).unwrap_err();
            assert!(matches!(
                refusal.remedy,
                RefusalRemedy::EnclosingOwnership | RefusalRemedy::MisplacedArrayMarkers
            ));
        }
    }

    #[test]
    fn ownership_boundaries_are_checked_independently() {
        let enclosing_start = concat!(
            "{\n",
            "// >>> anvil-managed: other\n",
            "\"EnlistmentRootPaths\":{\"SourceRootDirs\":[\n",
            "// <<< anvil-managed: other\n",
            "]}}\n",
        );
        assert_eq!(
            plan(Some(enclosing_start), &Manifest::default()).unwrap_err().remedy,
            RefusalRemedy::EnclosingOwnership
        );

        let enclosing_end = concat!(
            "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[\n",
            "// >>> anvil-managed: other\n",
            "]}\n",
            "// <<< anvil-managed: other\n",
            "}\n",
        );
        assert_eq!(
            plan(Some(enclosing_end), &Manifest::default()).unwrap_err().remedy,
            RefusalRemedy::EnclosingOwnership
        );

        for source in [
            concat!(
                "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[{\n",
                "// >>> anvil-managed: anvil-source-root\n",
                "\"value\": true}\n",
                "// <<< anvil-managed: anvil-source-root\n",
                "]}}\n",
            ),
            concat!(
                "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[\n",
                "// >>> anvil-managed: anvil-source-root\n",
                "{\"value\": true\n",
                "// <<< anvil-managed: anvil-source-root\n",
                "}]}}\n",
            ),
        ] {
            assert_eq!(
                plan(Some(source), &Manifest::default()).unwrap_err().remedy,
                RefusalRemedy::MisplacedArrayMarkers
            );
        }
    }

    #[test]
    fn selected_region_requires_both_markers_inside_the_array() {
        for source in [
            concat!(
                "{\"EnlistmentRootPaths\":{\n",
                "// >>> anvil-managed: anvil-source-root\n",
                "\"SourceRootDirs\":[\n",
                "\"build\\\\Extensions\\\\Anvil\",\n",
                "// <<< anvil-managed: anvil-source-root\n",
                "]}}\n",
            ),
            concat!(
                "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[\n",
                "// >>> anvil-managed: anvil-source-root\n",
                "\"build\\\\Extensions\\\\Anvil\",\n",
                "]\n",
                "// <<< anvil-managed: anvil-source-root\n",
                "}}\n",
            ),
        ] {
            assert_eq!(
                plan(Some(source), &Manifest::default()).unwrap_err().remedy,
                RefusalRemedy::MisplacedArrayMarkers
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn independent_neighboring_region_preserves_the_selected_array() {
        let source = concat!(
            "{\n",
            "  \"EnlistmentRootPaths\": {\"SourceRootDirs\": []},\n",
            "  // >>> anvil-managed: settings\n",
            "  \"Settings\": {\"enabled\": true}\n",
            "  // <<< anvil-managed: settings\n",
            "}\n",
        );

        let output = plan(Some(source), &Manifest::default())
            .unwrap()
            .spliced_host
            .expect("the JSON array region is introduced");

        assert!(output.contains("\"Settings\": {\"enabled\": true}"));
        assert!(output.contains(ENTRY));
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn malformed_wrong_typed_and_ambiguous_hosts_refuse() {
        let cases = [
            ("{", RefusalRemedy::HostAlreadyUnparsable, None),
            (
                "{\"EnlistmentRootPaths\": 1}",
                RefusalRemedy::ArrayShape,
                Some(JsonValidationCondition::ParentNotObject {
                    path: vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()],
                }),
            ),
            (
                "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":{}}}",
                RefusalRemedy::ArrayShape,
                Some(JsonValidationCondition::SelectedItemNotArray {
                    path: vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()],
                }),
            ),
            (
                "{\"EnlistmentRootPaths\":{},\"EnlistmentRootPaths\":{}}",
                RefusalRemedy::ArrayShape,
                Some(JsonValidationCondition::AmbiguousSelector {
                    path: vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()],
                    property: "EnlistmentRootPaths".to_owned(),
                }),
            ),
        ];
        for (source, remedy, condition) in cases {
            let refusal = plan(Some(source), &Manifest::default()).unwrap_err();
            assert_eq!(refusal.remedy, remedy, "{source}");
            if let Some(condition) = condition {
                assert_eq!(validation_condition(&refusal), &condition, "{source}");
            }
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native edit/regeneration lifecycle; focused JSON parsing, offsets and splicing remain interpreted"
    )]
    fn edited_managed_content_refuses_and_empty_content_regenerates() {
        let introduced = plan(Some("{}\n"), &Manifest::default()).unwrap();
        let output = introduced.spliced_host.as_deref().unwrap();
        let checksum = introduced
            .rendered_checksum
            .as_deref()
            .expect("a region write records its body checksum");
        let mut manifest = Manifest::default();
        manifest.set_region("CloudBuild.json", "anvil-source-root", checksum.to_owned());

        let edited = output.replace("build\\\\Extensions\\\\Anvil", "edited");
        let refusal = plan(Some(&edited), &manifest).unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::EditedRegion);

        let empty = output.replace(&format!("      {ENTRY}\n"), "");
        assert_eq!(plan(Some(&empty), &manifest).unwrap().decision, Decision::Write);
    }

    #[test]
    fn preindented_templates_reuse_existing_marker_indentation() {
        let spec = JsonArrayRegionSpec {
            region: RegionSpec {
                body: "  \"managed\",\n".to_owned(),
                ..spec().region
            },
            path: vec!["entries".to_owned()],
        };
        let first = plan_json_array_region(&Manifest::default(), Some("{\"entries\":[]}\n"), "CloudBuild.json", &spec).unwrap();
        let output = first.spliced_host.as_deref().expect("the region is introduced");
        let mut manifest = Manifest::default();
        manifest.set_region(
            "CloudBuild.json",
            "anvil-source-root",
            first
                .rendered_checksum
                .clone()
                .expect("a region write records the rendered body checksum"),
        );

        let second = plan_json_array_region(&manifest, Some(output), "CloudBuild.json", &spec).unwrap();

        assert_eq!(second.decision, Decision::InSync);
        assert_eq!(second.spliced_host, None);
    }

    #[test]
    fn array_indent_uses_only_deeper_element_indentation() {
        for (source, expected) in [
            ("{\"entries\":[\"value\"]}", "  "),
            ("{\n  \"entries\": [\n      \"value\"\n  ]\n}", "      "),
        ] {
            let parsed = parse(source).unwrap();
            let array = lookup(parsed.value.as_ref().unwrap(), &["entries".to_owned()])
                .unwrap()
                .unwrap()
                .as_array()
                .unwrap();
            assert_eq!(array_indent(source, array), expected);
        }
    }

    #[test]
    fn neighboring_splice_validation_covers_parse_absence_and_rebinding() {
        let path = vec!["entries".to_owned()];
        validate_neighbor_splice("", "", std::slice::from_ref(&path)).unwrap();
        assert_eq!(
            validate_neighbor_splice("{", "{}", std::slice::from_ref(&path)).unwrap_err().remedy,
            RefusalRemedy::HostAlreadyUnparsable
        );
        assert_eq!(
            validate_neighbor_splice(r#"{"entries":[]}"#, "{", std::slice::from_ref(&path))
                .unwrap_err()
                .remedy,
            RefusalRemedy::BetweenManagedRegions
        );
        validate_neighbor_splice(r#"{"other":1}"#, r#"{"other":2}"#, std::slice::from_ref(&path)).unwrap();
        assert_eq!(
            validate_neighbor_splice(r#"{"entries":[]}"#, r#"{"entries":{} }"#, std::slice::from_ref(&path))
                .unwrap_err()
                .remedy,
            RefusalRemedy::ArrayDependency
        );
        assert_eq!(
            validate_neighbor_splice(
                r#"{"entries":[],"old":true,"flag":false}"#,
                r#"{"entries":[],"flag":true,"flag":false}"#,
                std::slice::from_ref(&path),
            )
            .unwrap_err()
            .remedy,
            RefusalRemedy::ArrayShape
        );
        validate_neighbor_splice(
            r#"{"entries":[],"other":1}"#,
            r#"{"entries":[],"other":2}"#,
            std::slice::from_ref(&path),
        )
        .unwrap();
    }

    #[test]
    fn selector_discovery_and_offset_queries_cover_nested_and_ambiguous_hosts() {
        let source = concat!(
            "{\"outer\":{\"entries\":[\n",
            "// >>> anvil-managed: entries\n",
            "\"managed\",\n",
            "// <<< anvil-managed: entries\n",
            "]}}\n",
        );
        assert_eq!(
            existing_array_paths(source).unwrap(),
            [vec!["outer".to_owned(), "entries".to_owned()]]
        );
        assert_eq!(existing_array_paths("// comment\n").unwrap().len(), 0);
        assert_eq!(
            existing_array_paths(r#"{"outer":{"entries":[]},"outer":{}}"#).unwrap_err().remedy,
            RefusalRemedy::ArrayShape
        );

        let parsed = parse(r#"{"outer":[1],"scalar":2}"#).unwrap();
        let root = parsed.value.as_ref().unwrap();
        let array = lookup(root, &["outer".to_owned()]).unwrap().unwrap().as_array().unwrap();
        assert!(offset_inside_array(r#"{"outer":[1],"scalar":2}"#, array.range.start));
        assert!(!offset_inside_array(r#"{"outer":[1],"scalar":2}"#, 1));
        assert!(!offset_inside_array("{", 0));
    }

    #[test]
    fn splice_offset_mapping_distinguishes_unchanged_and_replaced_bytes() {
        let map = splice_offset_map("α[old]ω", "α[newer]ω");
        assert_eq!(
            (0.."α[old]ω".len()).map(map).collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(2), None, None, None, Some(8), Some(9), Some(10)]
        );
        let insert = splice_offset_map("[]", "[x]");
        assert_eq!((0..2).map(insert).collect::<Vec<_>>(), vec![Some(0), Some(2)]);
    }

    #[test]
    fn adoption_refuses_entries_or_separators_owned_by_neighbors() {
        let owned_entry = concat!(
            "{\"entries\":[\n",
            "// >>> anvil-managed: other\n",
            "\"managed\",\n",
            "// <<< anvil-managed: other\n",
            "]}\n",
        );
        let mut spec = spec();
        spec.path = vec!["entries".to_owned()];
        spec.region.body = "\"managed\",\n".to_owned();
        let parsed = parse(owned_entry).unwrap();
        let array = lookup(parsed.value.as_ref().unwrap(), &spec.path)
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(
            adopt_entries(owned_entry, array, &spec.region.body).unwrap_err().remedy,
            RefusalRemedy::EnclosingOwnership
        );

        let owned_separator = concat!(
            "{\"entries\":[\"managed\"\n",
            "// >>> anvil-managed: other\n",
            ",\n",
            "// <<< anvil-managed: other\n",
            "\"user\"]}\n",
        );
        let parsed = parse(owned_separator).unwrap();
        let array = lookup(parsed.value.as_ref().unwrap(), &spec.path)
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(
            adopt_entries(owned_separator, array, &spec.region.body).unwrap_err().remedy,
            RefusalRemedy::EnclosingOwnership
        );

        let single_entry = "{\"entries\":[\"managed\"]}";
        let parsed = parse(single_entry).unwrap();
        let array = lookup(parsed.value.as_ref().unwrap(), &spec.path)
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(adopt_entries(single_entry, array, &spec.region.body).unwrap(), "{\"entries\":[]}");
    }

    #[test]
    fn noncanonical_opening_marker_cannot_be_paired_with_a_canonical_closer() {
        let refusal = plan(
            Some("// >>> anvil-managed:entries\n// <<< anvil-managed: entries\n"),
            &Manifest::default(),
        )
        .unwrap_err();
        assert_eq!(refusal.remedy, RefusalRemedy::MalformedMarkers);
        assert_eq!(
            refusal.reason.to_string(),
            "closing sentinel for region 'entries' before its opener"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn required_entry_validation_handles_absent_and_wrong_shaped_regions() {
        let mut spec = spec();
        spec.path = vec!["entries".to_owned()];
        spec.region.id = RegionId::new("entries");
        spec.region.body = "\"managed\",\n".to_owned();

        assert_eq!(
            validate_required_entries("// >>> anvil-managed: entries\n", &spec)
                .unwrap_err()
                .remedy,
            RefusalRemedy::MalformedMarkers
        );
        assert_eq!(
            validation_condition(&validate_required_entries("{\"entries\":[]}", &spec).unwrap_err()),
            &JsonValidationCondition::MissingManagedRegion { id: "entries".to_owned() }
        );

        let no_root = concat!("// >>> anvil-managed: entries\n", "// <<< anvil-managed: entries\n",);
        assert_eq!(
            validation_condition(&validate_required_entries(no_root, &spec).unwrap_err()),
            &JsonValidationCondition::HostNotObject
        );

        let wrong_type = concat!(
            "{\n",
            "// >>> anvil-managed: entries\n",
            "\"entries\": {},\n",
            "// <<< anvil-managed: entries\n",
            "\"tail\": true\n",
            "}\n",
        );
        assert_eq!(
            validation_condition(&validate_required_entries(wrong_type, &spec).unwrap_err()),
            &JsonValidationCondition::SelectedItemNotArray {
                path: vec!["entries".to_owned()]
            }
        );
    }

    #[test]
    fn rendered_array_body_preserves_internal_blank_lines_and_normalizes_line_endings() {
        assert_eq!(
            render_body("\"first\",\r\n \t\r\n\"second\",\r\n", "  ", "\r\n"),
            "  \"first\",\r\n\r\n  \"second\",\r\n"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn recorded_placement_covers_absent_wrong_shaped_moved_and_split_regions() {
        let path = vec!["entries".to_owned()];
        validate_recorded_placement("{\"entries\":[]}", "entries", &path).unwrap();

        let no_root = concat!("// >>> anvil-managed: entries\n", "// <<< anvil-managed: entries\n");
        assert_eq!(
            validate_recorded_placement(no_root, "entries", &path).unwrap_err().remedy,
            RefusalRemedy::ArrayShape
        );

        let wrong_shape = concat!(
            "{\n",
            "  \"entries\": {},\n",
            "  // >>> anvil-managed: entries\n",
            "  // <<< anvil-managed: entries\n",
            "}\n",
        );
        assert_eq!(
            validate_recorded_placement(wrong_shape, "entries", &path).unwrap_err().remedy,
            RefusalRemedy::ArrayShape
        );

        let moved = concat!(
            "{\n",
            "  \"entries\": [],\n",
            "  // >>> anvil-managed: entries\n",
            "  // <<< anvil-managed: entries\n",
            "}\n",
        );
        assert_eq!(
            validate_recorded_placement(moved, "entries", &path).unwrap_err().remedy,
            RefusalRemedy::MisplacedArrayMarkers
        );

        let opens_outside = concat!(
            "{\n",
            "  // >>> anvil-managed: entries\n",
            "  \"entries\": [\n",
            "    // <<< anvil-managed: entries\n",
            "  ]\n",
            "}\n",
        );
        assert_eq!(
            validate_recorded_placement(opens_outside, "entries", &path).unwrap_err().remedy,
            RefusalRemedy::MisplacedArrayMarkers
        );

        let closes_outside = concat!(
            "{\n",
            "  \"entries\": [\n",
            "    // >>> anvil-managed: entries\n",
            "  ],\n",
            "  // <<< anvil-managed: entries\n",
            "}\n",
        );
        assert_eq!(
            validate_recorded_placement(closes_outside, "entries", &path).unwrap_err().remedy,
            RefusalRemedy::MisplacedArrayMarkers
        );

        let split = concat!(
            "{\n",
            "  \"entries\": [\n",
            "    // >>> anvil-managed: entries\n",
            "    {\"key\": true\n",
            "    // <<< anvil-managed: entries\n",
            "    }\n",
            "  ]\n",
            "}\n",
        );
        assert_eq!(
            validate_recorded_placement(split, "entries", &path).unwrap_err().remedy,
            RefusalRemedy::MisplacedArrayMarkers
        );

        let starts_inside = concat!(
            "{\n",
            "  \"entries\": [\n",
            "    {\"key\":\n",
            "    // >>> anvil-managed: entries\n",
            "    true},\n",
            "    // <<< anvil-managed: entries\n",
            "  ]\n",
            "}\n",
        );
        assert_eq!(
            validate_recorded_placement(starts_inside, "entries", &path).unwrap_err().remedy,
            RefusalRemedy::MisplacedArrayMarkers
        );

        let ends_inside = concat!(
            "{\n",
            "  \"entries\": [\n",
            "    // >>> anvil-managed: entries\n",
            "    {\"key\": true,\n",
            "    // <<< anvil-managed: entries\n",
            "    \"tail\": false},\n",
            "  ]\n",
            "}\n",
        );
        assert_eq!(
            validate_recorded_placement(ends_inside, "entries", &path).unwrap_err().remedy,
            RefusalRemedy::MisplacedArrayMarkers
        );
    }

    #[test]
    fn separator_scanner_ignores_strings_and_both_comment_forms() {
        let gap = "\"text,still\" /* , */ // ,\n ,";
        assert_eq!(separator_comma(gap), gap.rfind(','));
        assert_eq!(separator_comma(r#""escaped\\\",still string""#), None);
        assert_eq!(separator_comma("/* unterminated"), None);
    }

    #[test]
    fn json_comment_scanner_ignores_strings_and_block_comments() {
        let source = "\"escaped \\\" // string data\"\r\n/* // block data */\r\n  // actual comment\r\n";

        let comments = json_comment_lines(source)
            .map(|range| source[range.start..range.end].trim().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(comments, ["// actual comment"]);
        HostScanner::Json
            .find("'unterminated", "id", CommentSyntax::SlashSlash)
            .unwrap_err();
    }

    #[test]
    fn array_retirement_removes_only_owned_bytes() {
        let introduced = plan(
            Some("{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[\"src\"]}}\n"),
            &Manifest::default(),
        )
        .unwrap()
        .spliced_host
        .expect("the region is introduced");
        let retired = remove_json_region(&introduced, "anvil-source-root", CommentSyntax::SlashSlash).unwrap();

        assert!(!retired.contains("anvil-managed"));
        assert!(!retired.contains(ENTRY));
        assert!(retired.contains("\"src\""));
        parse(&retired).unwrap();
    }

    #[test]
    fn json_host_scanner_handles_region_operations_inside_and_outside_arrays() {
        let array = concat!(
            "{\"entries\":[\n",
            "// >>> anvil-managed: entries\n",
            "\"managed\",\n",
            "// <<< anvil-managed: entries\n",
            "]}\n",
        );
        assert_eq!(HostScanner::Json.ids(array, CommentSyntax::SlashSlash), ["entries"]);
        let padded = "{\"entries\":[\n\n// >>> anvil-managed: entries\n\"managed\",\n// <<< anvil-managed: entries\n\n]}";
        assert_eq!(
            remove_json_region(padded, "entries", CommentSyntax::SlashSlash).unwrap(),
            "{\"entries\":[\n\n\n]}"
        );
        let inserted = HostScanner::Json
            .insert_after(array, "entries", "// after\n", CommentSyntax::SlashSlash)
            .unwrap();
        assert!(inserted.contains("// <<< anvil-managed: entries\n// after\n"));

        let outside = concat!(
            "{\n",
            "// >>> anvil-managed: settings\n",
            "\"setting\": true\n",
            "// <<< anvil-managed: settings\n",
            "}\n",
        );
        let removed = remove_json_region(outside, "settings", CommentSyntax::SlashSlash).unwrap();
        assert_eq!(removed, "{\n}\n");
        assert_eq!(
            remove_json_region("// >>> anvil-managed: broken\n", "broken", CommentSyntax::SlashSlash)
                .unwrap_err()
                .to_string(),
            "region 'broken' has an opening sentinel but no closing sentinel"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "native JSON planning/diagnostic matrix")]
    fn checksum_includes_json_array_selector_metadata() {
        let first = Catalog::builder(CliMeta::new("anvil"))
            .with_json_array_region(spec())
            .build()
            .unwrap();
        let mut changed = spec();
        changed.path.push("Nested".to_owned());
        let second = Catalog::builder(CliMeta::new("anvil"))
            .with_json_array_region(changed)
            .build()
            .unwrap();

        assert_ne!(first.checksum(), second.checksum());
        assert_eq!(
            checksum_str(first.artifacts()[0].body()),
            checksum_str(second.artifacts()[0].body())
        );
    }
}
