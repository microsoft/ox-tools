// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Additive Dependabot exclusions for catalog-owned GitHub Actions files.
//!
//! YAML events locate insertion points; the repository's original source is
//! never serialized or replaced. This is not whole-file or managed-region
//! ownership: exclusions supplied by the repository remain its own.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use ohno::{AppError, IntoAppError as _};
use saphyr_parser::{Event, Parser};

use crate::{Artifact, Backend, Catalog};

const KEEP_UPDATES: &str = "# anvil: keep-generated-action-updates";

#[ohno::error]
#[display("expected Dependabot configuration version 2 (found {actual:?})")]
struct UnsupportedVersionError {
    actual: String,
}

#[ohno::error]
#[display("{context} is missing `{field}`")]
struct MissingFieldError {
    field: &'static str,
    context: &'static str,
}

#[ohno::error]
#[display("expand YAML aliases, anchors, or tags on the Dependabot containers that need editing")]
struct SharedContainerError;

#[ohno::error]
#[display("expand YAML merge keys in the GitHub Actions Dependabot job before adding exclusions")]
struct MergedJobError;

#[ohno::error]
#[display("cyclic YAML merge defaults prevent determining the Dependabot `{field}` setting; expand the merge")]
struct CyclicMergeError {
    field: &'static str,
}

#[ohno::error]
#[display("expected a scalar Dependabot setting; expand YAML aliases used for this value")]
struct ExpectedScalarError;

#[ohno::error]
#[display("expected a YAML list for Dependabot `updates` or `exclude-paths`")]
struct ExpectedSequenceError;

#[ohno::error]
#[display("expected a YAML mapping for the Dependabot configuration or update job; expand aliases used here")]
struct ExpectedMappingError;

#[ohno::error]
#[display("duplicate Dependabot mapping key `{key}`; remove the duplicate before adding exclusions")]
struct DuplicateKeyError {
    key: String,
}

#[ohno::error]
#[display("Dependabot configuration is empty; restore its version and update jobs")]
struct EmptyConfigurationError;

#[ohno::error]
#[display("Dependabot configuration must contain exactly one YAML document")]
struct MultipleDocumentsError;

/// Exact paths Dependabot would otherwise update in the selected catalog.
pub(crate) fn generated_action_paths(catalog: &Catalog, backends: &[Backend]) -> Vec<&'static str> {
    if !backends.contains(&Backend::GitHub) {
        return Vec::new();
    }
    let mut paths: Vec<_> = catalog
        .artifacts()
        .iter()
        .filter_map(|artifact| match artifact {
            Artifact::OwnedFile(spec) if spec.gate.is_none_or(|gate| backends.contains(&gate)) => Some(spec.path),
            _ => None,
        })
        .filter(|path| {
            let workflow = path.strip_prefix(".github/workflows/").is_some_and(|name| {
                !name.contains('/')
                    && Path::new(name)
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("yml") || extension.eq_ignore_ascii_case("yaml"))
            });
            let action = matches!(path.rsplit('/').next(), Some("action.yml" | "action.yaml"));
            workflow || action
        })
        .collect();
    paths.sort_unstable();
    paths
}

/// Add missing exclusions, returning no replacement when nothing needs changing.
pub(crate) fn update(text: &str, paths: &[&str]) -> Result<Option<String>, AppError> {
    if paths.is_empty()
        || text
            .trim_start_matches('\u{feff}')
            // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "The character pattern matches either line ending regardless of array order.")]
            .split(['\r', '\n'])
            .take_while(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
            .any(|line| line.trim() == KEEP_UPDATES)
    {
        return Ok(None);
    }

    let root = parse(text)?;
    let fields = root.fields()?;
    let version = fields.get("version").map(|node| node.resolve(&root).scalar()).transpose()?;
    if version != Some("2") {
        return Err(UnsupportedVersionError::new(version.unwrap_or("<missing>").to_owned()).into());
    }
    let updates = fields
        .get("updates")
        .ok_or_else(|| MissingFieldError::new("updates", "Dependabot configuration"))?
        .resolve(&root);
    let paths: Vec<_> = paths.iter().map(|path| literal_glob_path(path)).collect();
    let mut insertions = Vec::new();
    let mut lookups = FieldLookups::default();
    for job in updates.sequence()? {
        let job = job.resolve(&root);
        let ecosystem = job
            .effective_field(&root, "package-ecosystem", &mut lookups)?
            .ok_or_else(|| MissingFieldError::new("package-ecosystem", "Dependabot update job"))?
            .scalar()?;
        if ecosystem != "github-actions" {
            continue;
        }
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "effective_field already validated this same immutable mapping and its keys above.")]
        let fields = job.fields()?;
        let exclusions = job.effective_field(&root, "exclude-paths", &mut lookups)?;
        let existing = exclusions.map(|node| node.sequence()).transpose()?.unwrap_or_default();
        let existing = existing
            .iter()
            .map(|node| node.resolve(&root).scalar())
            .collect::<Result<Vec<_>, _>>()?;
        let missing: Vec<_> = paths.iter().map(String::as_str).filter(|path| !existing.contains(path)).collect();
        if missing.is_empty() {
            continue;
        }
        if fields.contains_key("<<") {
            return Err(MergedJobError::new().into());
        }
        root.require_unshared()?;
        updates.require_unshared()?;
        job.require_unshared()?;
        if let Some(exclusions) = exclusions {
            exclusions.require_unshared()?;
        }
        insertions.push(match exclusions {
            Some(sequence) => sequence_insertion(text, sequence, &missing),
            None => job_insertion(text, job, &missing),
        });
    }
    if insertions.is_empty() {
        return Ok(None);
    }
    insertions.sort_unstable_by_key(|(offset, _)| std::cmp::Reverse(*offset));
    let mut output = text.to_owned();
    for (offset, body) in insertions {
        output.insert_str(offset, &body);
    }
    // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "This defensive reparse can fail only if insertion has a bug: parser-validated container boundaries receive JSON-quoted paths.")]
    parse(&output).into_app_err("adding generated-file exclusions would produce invalid YAML")?;
    Ok(Some(output))
}

fn literal_glob_path(path: &str) -> String {
    let mut pattern = String::new();
    for character in path.chars() {
        if matches!(character, '\\' | '*' | '?' | '[' | ']' | '{' | '}') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern
}

fn quoted_paths(paths: &[&str]) -> String {
    serde_json::to_string(paths).expect("serializing a slice of Rust strings to JSON cannot fail")
}

fn sequence_insertion(text: &str, sequence: &Node, paths: &[&str]) -> (usize, String) {
    if text[sequence.offset..].starts_with('[') {
        let separator = if sequence.children.is_empty() { "" } else { ", " };
        let paths = quoted_paths(paths);
        let paths = &paths[1..paths.len() - 1];
        return (sequence.offset + 1, format!("{paths}{separator}"));
    }
    let start = line_start(text, sequence.offset);
    // #[gamma::skip(range.exclusive_to_inclusive, tag = "equivalent", reason = "Including the first sequence token cannot change the prefix's leading spaces.")]
    let prefix = &text[start..sequence.offset];
    let indent = &prefix[..prefix.len() - prefix.trim_start_matches(' ').len()];
    (start, block_entries(paths, indent, crate::region::text_newline(text)))
}

/// Insert before the whole first entry, retaining the job's existing `- ` prefix.
/// Restoring spaces at the mapping column displaces that entry without duplicating
/// the sequence marker; the mapping offset also retains an explicit `?` indicator.
fn job_insertion(text: &str, job: &Node, paths: &[&str]) -> (usize, String) {
    if text[job.offset..].starts_with('{') {
        return (job.offset + 1, format!("exclude-paths: {}, ", quoted_paths(paths)));
    }
    let start = line_start(text, job.offset);
    let indent = " ".repeat(job.offset - start);
    let newline = crate::region::text_newline(text);
    let entries = block_entries(paths, &format!("{indent}  "), newline);
    (job.offset, format!("exclude-paths:{newline}{entries}{indent}"))
}

fn block_entries(paths: &[&str], indent: &str, newline: &str) -> String {
    let mut body = String::new();
    for path in paths {
        let path = serde_json::to_string(path).expect("serializing a Rust string to JSON cannot fail");
        let _ = write!(body, "{indent}- {path}{newline}");
    }
    body
}

fn line_start(text: &str, offset: usize) -> usize {
    // #[gamma::skip(range.exclusive_to_inclusive, expr.increment, tag = "equivalent", reason = "Callers pass a non-newline token offset, so including that token leaves the preceding line ending unchanged.")]
    let prefix = &text[..offset];
    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "The character pattern finds the last occurrence of either line ending regardless of array order.")]
    prefix.rfind(['\r', '\n']).map_or(0, |index| index + 1)
}

/// The semantic shape needed for selection, not a YAML serializer's value model.
/// Aliases retain anchor identities instead of copying their targets.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Scalar(String),
    Sequence,
    Mapping,
    Alias(usize),
}

/// An event-tree node tied to byte offsets in the original UTF-8 source.
/// Mapping children alternate keys and values; collections retain anchor/tag
/// sharing for edit safety, while scalar anchors remain read-only lookup targets.
#[derive(Debug)]
struct Node {
    kind: Kind,
    offset: usize,
    anchor: usize,
    shared: bool,
    children: Vec<Self>,
}

/// Per-document results keyed by resolved mapping position and requested field.
/// Missing values are completed results too; only active merges denote cycles.
#[derive(Debug, Default)]
struct FieldLookups<'a> {
    active: Vec<usize>,
    completed: BTreeMap<(usize, &'static str), Option<&'a Node>>,
    #[cfg(test)]
    visits: usize,
}

impl Node {
    /// Resolve one alias by identity without expanding a potentially cyclic graph.
    fn resolve<'a>(&'a self, root: &'a Self) -> &'a Self {
        match self.kind {
            Kind::Alias(anchor) => root
                .find_anchor(anchor)
                .expect("the YAML parser emits aliases only for declared anchors retained in this tree"),
            _ => self,
        }
    }

    fn find_anchor(&self, anchor: usize) -> Option<&Self> {
        if self.anchor == anchor {
            Some(self)
        } else {
            self.children.iter().find_map(|child| child.find_anchor(anchor))
        }
    }

    fn require_unshared(&self) -> Result<(), AppError> {
        if self.shared {
            return Err(SharedContainerError::new().into());
        }
        Ok(())
    }

    fn scalar(&self) -> Result<&str, AppError> {
        match &self.kind {
            Kind::Scalar(value) => Ok(value),
            _ => Err(ExpectedScalarError::new().into()),
        }
    }

    fn sequence(&self) -> Result<&[Self], AppError> {
        if self.kind != Kind::Sequence {
            return Err(ExpectedSequenceError::new().into());
        }
        Ok(&self.children)
    }

    fn fields(&self) -> Result<BTreeMap<&str, &Self>, AppError> {
        if self.kind != Kind::Mapping {
            return Err(ExpectedMappingError::new().into());
        }
        let mut fields = BTreeMap::new();
        for pair in self.children.as_chunks::<2>().0 {
            let key = pair[0].scalar()?;
            if fields.insert(key, &pair[1]).is_some() {
                return Err(DuplicateKeyError::new(key.to_owned()).into());
            }
        }
        Ok(fields)
    }

    /// Read only one effective setting. Explicit values win; merge sequences
    /// use their first matching default. Cache completed values and absence so
    /// repeated merge targets are not expanded; active source offsets detect cycles.
    fn effective_field<'a>(
        &'a self,
        root: &'a Self,
        field: &'static str,
        lookups: &mut FieldLookups<'a>,
    ) -> Result<Option<&'a Self>, AppError> {
        let node = self.resolve(root);
        let key = (node.offset, field);
        if let Some(value) = lookups.completed.get(&key) {
            return Ok(*value);
        }
        #[cfg(test)]
        {
            lookups.visits += 1;
        }
        let fields = node.fields()?;
        if let Some(value) = fields.get(field) {
            let value = Some(value.resolve(root));
            lookups.completed.insert(key, value);
            return Ok(value);
        }
        let Some(defaults) = fields.get("<<").map(|defaults| defaults.resolve(root)) else {
            lookups.completed.insert(key, None);
            return Ok(None);
        };
        if lookups.active.contains(&node.offset) {
            return Err(CyclicMergeError::new(field).into());
        }
        lookups.active.push(node.offset);
        let defaults = if defaults.kind == Kind::Sequence {
            defaults.children.as_slice()
        } else {
            std::slice::from_ref(defaults)
        };
        let result = defaults.iter().try_fold(None, |value, defaults| {
            if value.is_some() {
                Ok(value)
            } else {
                defaults.effective_field(root, field, lookups)
            }
        });
        lookups.active.pop();
        let value = result?;
        lookups.completed.insert(key, value);
        Ok(value)
    }
}

/// Retain parser shapes and positions without serializing the document again.
/// Character-to-byte conversion includes the BOM prefix, so every node indexes
/// the original source; closed collections attach to their parent in event order.
fn parse(text: &str) -> Result<Node, AppError> {
    let mut stack: Vec<Node> = Vec::new();
    let mut root = None;
    let source = text.strip_prefix('\u{feff}').unwrap_or(text);
    let prefix = text.len() - source.len();
    // The string parser reports character offsets, not UTF-8 byte offsets.
    let offsets: Vec<_> = source
        .char_indices()
        .map(|(index, _)| index + prefix)
        // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Only empty end-of-input scalars use this sentinel; they cannot be edited containers or valid mapping lookup targets.")]
        .chain(std::iter::once(text.len()))
        .collect();
    for event in Parser::new_from_str(source) {
        let (event, span) = event.into_app_err("Dependabot configuration is not valid YAML")?;
        let (kind, anchor, shared, opening) = match event {
            Event::Scalar(value, _, anchor, _) => (
                Kind::Scalar(value.into_owned()),
                anchor,
                // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Scalar nodes are never edited as containers, so their sharing flag is never consulted.")]
                false,
                false,
            ),
            Event::SequenceStart(anchor, tag) => (Kind::Sequence, anchor, anchor != 0 || tag.is_some(), true),
            Event::MappingStart(anchor, tag) => (Kind::Mapping, anchor, anchor != 0 || tag.is_some(), true),
            Event::Alias(anchor) => (
                Kind::Alias(anchor),
                // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Aliases declare no anchors; parser-assigned alias identities are nonzero, so neither zero nor one can shadow an earlier declared target.")]
                0,
                // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "An alias is resolved to its declared container before sharing is checked; the alias's own flag is never consulted.")]
                false,
                false,
            ),
            Event::SequenceEnd | Event::MappingEnd => {
                let node = stack.pop().expect("YAML parser balances collection start and end events");
                push_node(&mut stack, &mut root, node)?;
                continue;
            }
            _ => continue,
        };
        let node = Node {
            kind,
            offset: offsets[span.start.index()],
            anchor,
            shared,
            children: Vec::new(),
        };
        if opening {
            stack.push(node);
        } else {
            push_node(&mut stack, &mut root, node)?;
        }
    }
    root.ok_or_else(|| EmptyConfigurationError::new().into())
}

/// Attach one completed value; parser event order preserves mapping key/value pairs.
fn push_node(stack: &mut [Node], root: &mut Option<Node>, node: Node) -> Result<(), AppError> {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else if root.replace(node).is_some() {
        return Err(MultipleDocumentsError::new().into());
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::CliMeta;

    const PATHS: &[&str] = &[".github/actions/anvil-setup/action.yml", ".github/workflows/anvil-pr-impl.yml"];
    const JOB: &str = concat!(
        "version: 2\n",
        "updates:\n",
        "  - package-ecosystem: github-actions\n",
        "    directory: /\n",
        "    schedule: {interval: weekly}\n",
    );

    fn error_cause<T: std::error::Error + 'static>(error: &AppError) -> &T {
        error.find_source::<T>().expect("the refusal must retain the expected typed cause")
    }

    #[test]
    fn nov7_bom_and_unicode_preserve_edit_offsets_and_idempotence() {
        let source = format!("\u{feff}# café\n{JOB}");
        let output = update(&source, PATHS).unwrap().unwrap();
        assert_eq!(
            output,
            source.replace(
                "  - package-ecosystem:",
                "  - exclude-paths:\n      - \".github/actions/anvil-setup/action.yml\"\n      - \".github/workflows/anvil-pr-impl.yml\"\n    package-ecosystem:"
            )
        );
        assert_eq!(update(&output, PATHS).unwrap(), None);
    }

    #[test]
    fn nov7_non_bom_prefixes_are_not_silently_discarded() {
        let error = update(&format!("x{JOB}"), PATHS).unwrap_err();
        assert_eq!(error_cause::<UnsupportedVersionError>(&error).actual, "<missing>");

        let error = update(&format!("\0{JOB}"), PATHS).unwrap_err();
        error_cause::<saphyr_parser::ScanError>(&error);
    }

    #[test]
    fn exclusions_are_exact_selected_catalog_paths_not_prefix_globs() {
        let catalog = Catalog::builder(CliMeta::new("test"))
            .with_artifact(Artifact::backend_file(Backend::GitHub, ".github/workflows/generated.yaml", ""))
            .with_artifact(Artifact::owned_file(".github/actions/generated/action.yml", ""))
            .with_artifact(Artifact::owned_file(".github/actions/generated/helper.json", ""))
            .with_artifact(Artifact::owned_file("action.yml", ""))
            .with_artifact(Artifact::owned_file("action.yaml", ""))
            .with_artifact(Artifact::owned_file("actions/inner/action.yml", ""))
            .with_artifact(Artifact::owned_file(".github/workflows/nested/workflow.yml", ""))
            .with_artifact(Artifact::owned_file(".github/workflows/notes.txt", ""))
            .with_artifact(Artifact::owned_file("justfiles/anvil/extra.just", ""))
            .with_artifact(Artifact::backend_file(Backend::Ado, ".github/workflows/ado-only.yml", ""))
            .build()
            .unwrap();
        assert_eq!(
            generated_action_paths(&catalog, &[Backend::GitHub]),
            [
                ".github/actions/generated/action.yml",
                ".github/workflows/generated.yaml",
                "action.yaml",
                "action.yml",
                "actions/inner/action.yml",
            ]
        );
        assert_eq!(generated_action_paths(&catalog, &[]).len(), 0);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native repository-policy round trip; focused block/flow and Unicode patching remain interpreted"
    )]
    fn adds_exclusions_without_replacing_repository_settings() {
        let source = format!(
            "{JOB}    cooldown:\n      default-days: 7\n    groups:\n      actions:\n        patterns: ['*']\n\
             \n  - package-ecosystem: cargo\n    directory: /\n    schedule: {{interval: daily}}\n"
        );
        let output = update(&source, PATHS).unwrap().unwrap();
        let addition = concat!(
            "exclude-paths:\n",
            "      - \".github/actions/anvil-setup/action.yml\"\n",
            "      - \".github/workflows/anvil-pr-impl.yml\"\n",
            "    ",
        );
        assert_eq!(output.replace(addition, ""), source);
        assert!(update(&output, PATHS).unwrap().is_none());
        assert!(!output.contains("codeql.yml"));
        assert!(!output.contains("anvil-*"));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain explicit-key/newline permutations; focused block/flow patching and byte-boundary tests remain interpreted"
    )]
    fn explicit_job_keys_retain_their_complete_mapping_entry() {
        let source = concat!(
            "version: 2\nupdates:\n",
            "  - ? package-ecosystem\n",
            "    : github-actions\n",
            "    directory: /\n",
            "    schedule: {interval: weekly}\n",
        );
        let expected = concat!(
            "version: 2\nupdates:\n",
            "  - exclude-paths:\n",
            "      - \".github/actions/anvil-setup/action.yml\"\n",
            "      - \".github/workflows/anvil-pr-impl.yml\"\n",
            "    ? package-ecosystem\n",
            "    : github-actions\n",
            "    directory: /\n",
            "    schedule: {interval: weekly}\n",
        );
        for newline in ["\n", "\r\n", "\r"] {
            let source = source.replace('\n', newline);
            let output = update(&source, PATHS).unwrap().unwrap();
            assert_eq!(output, expected.replace('\n', newline));
            assert_eq!(update(&output, PATHS).unwrap(), None);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain ecosystem merge policy permutations; focused alias, cache and cycle tests remain interpreted"
    )]
    fn inherited_cargo_ecosystems_do_not_require_repeating_the_key() {
        let source = concat!(
            "version: 2\nupdates:\n",
            "  - &cargo\n",
            "    package-ecosystem: cargo\n",
            "    directory: /\n",
            "    schedule: {interval: weekly}\n",
            "  - <<: *cargo\n",
            "    directory: /tools\n",
        );
        assert_eq!(update(source, PATHS).unwrap(), None);
        let source = format!("{source}{}", JOB.split_once("updates:\n").unwrap().1);
        let output = update(&source, PATHS).unwrap().unwrap();
        assert_eq!(
            output,
            source.replace(
                "  - package-ecosystem: github-actions",
                "  - exclude-paths:\n      - \".github/actions/anvil-setup/action.yml\"\n\
                 \x20     - \".github/workflows/anvil-pr-impl.yml\"\n    package-ecosystem: github-actions",
            ),
        );
        assert_eq!(update(&output, PATHS).unwrap(), None);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain ecosystem precedence permutations; focused alias, cache and cycle tests remain interpreted"
    )]
    fn ecosystem_merge_defaults_follow_precedence_and_explicit_overrides() {
        let defaults = format!(
            "version: 2\nupdates:\n\
             \x20 - &cargo {{package-ecosystem: cargo, directory: /, schedule: {{interval: weekly}}}}\n\
             \x20 - &actions {{package-ecosystem: github-actions, directory: /, exclude-paths: {}}}\n\
             \x20 - &nested {{'<<': *cargo, directory: /nested}}\n",
            quoted_paths(PATHS),
        );
        for job in [
            "  - <<: [*cargo, *actions]\n    directory: /tools\n",
            "  - <<: [*actions, *cargo]\n    directory: /tools\n",
            "  - <<: [{}, *cargo]\n    directory: /tools\n",
            "  - <<: *nested\n    directory: /tools\n",
            "  - <<: *actions\n    package-ecosystem: cargo\n    directory: /tools\n",
            "  - &self\n    <<: *self\n    package-ecosystem: cargo\n    directory: /tools\n",
        ] {
            assert_eq!(update(&format!("{defaults}{job}"), PATHS).unwrap(), None);
        }
        let job = "  - <<: *cargo\n    package-ecosystem: github-actions\n    directory: /tools\n";
        let error = update(&format!("{defaults}{job}"), PATHS).unwrap_err();
        error_cause::<MergedJobError>(&error);
        let error = update("version: 2\nupdates:\n  - &cycle\n    <<: *cycle\n    directory: /\n", PATHS).unwrap_err();
        assert_eq!(error_cause::<CyclicMergeError>(&error).field, "package-ecosystem");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain exclusion precedence permutations; focused alias, cache and cycle tests remain interpreted"
    )]
    fn inherited_exclusions_are_read_only_with_merge_precedence_and_overrides() {
        let paths = quoted_paths(PATHS);
        let defaults = format!(
            "version: 2\nupdates:\n\
             \x20 - &cargo {{package-ecosystem: cargo, directory: /, schedule: {{interval: weekly}}}}\n\
             \x20 - &actions {{package-ecosystem: github-actions, directory: /, exclude-paths: {paths}}}\n",
        );
        for job in [
            "  - <<: *actions\n    target-branch: release\n".to_owned(),
            "  - <<: [*actions, *cargo]\n    target-branch: release\n".to_owned(),
            "  - <<: [{}, *actions]\n    target-branch: release\n".to_owned(),
            "  - <<: [*cargo, *actions]\n    package-ecosystem: github-actions\n    target-branch: release\n".to_owned(),
            "  - <<: {'<<': *actions}\n    target-branch: release\n".to_owned(),
            format!(
                "  - <<: {{package-ecosystem: github-actions, exclude-paths: [vendor/**]}}\n\
                 \x20   exclude-paths: {paths}\n    target-branch: release\n",
            ),
        ] {
            assert_eq!(update(&format!("{defaults}{job}"), PATHS).unwrap(), None);
        }
        for job in [
            "  - <<: *actions\n    exclude-paths: []\n    target-branch: release\n",
            "  - <<: *actions\n    exclude-paths: [vendor/**]\n    target-branch: release\n",
            "  - <<: [{exclude-paths: []}, *actions]\n    target-branch: release\n",
        ] {
            let error = update(&format!("{defaults}{job}"), PATHS).unwrap_err();
            error_cause::<MergedJobError>(&error);
        }
        let error = update(
            &format!("{defaults}  - <<: *actions\n    exclude-paths: null\n    target-branch: release\n"),
            PATHS,
        )
        .unwrap_err();
        error_cause::<ExpectedSequenceError>(&error);
        let error = update(
            "version: 2\nupdates:\n  - &cycle\n    package-ecosystem: github-actions\n    <<: *cycle\n    directory: /\n",
            PATHS,
        )
        .unwrap_err();
        assert_eq!(error_cause::<CyclicMergeError>(&error).field, "exclude-paths");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the deep merge scaling regression; the small completed-lookup/cycle test remains interpreted"
    )]
    fn repeated_merge_targets_do_not_repeat_completed_missing_lookups() {
        const SOURCE: &str = concat!(
            "version: 2\nupdates:\n",
            "  - &level0 {package-ecosystem: cargo, directory: /, schedule: {interval: weekly}}\n",
            "  - &level1 {<<: [*level0, *level0], directory: /level1}\n",
            "  - &level2 {<<: [*level1, *level1], directory: /level2}\n",
            "  - &level3 {<<: [*level2, *level2], directory: /level3}\n",
            "  - &level4 {<<: [*level3, *level3], directory: /level4}\n",
            "  - &level5 {<<: [*level4, *level4], directory: /level5}\n",
            "  - &level6 {<<: [*level5, *level5], directory: /level6}\n",
            "  - &level7 {<<: [*level6, *level6], directory: /level7}\n",
            "  - &level8 {<<: [*level7, *level7], directory: /level8}\n",
            "  - &level9 {<<: [*level8, *level8], directory: /level9}\n",
            "  - &level10 {<<: [*level9, *level9], directory: /level10}\n",
            "  - &level11 {<<: [*level10, *level10], directory: /level11}\n",
            "  - &level12 {<<: [*level11, *level11], directory: /level12}\n",
            "  - &level13 {<<: [*level12, *level12], directory: /level13}\n",
            "  - &level14 {<<: [*level13, *level13], directory: /level14}\n",
            "  - &level15 {<<: [*level14, *level14], directory: /level15}\n",
            "  - {<<: [*level15, *level15], package-ecosystem: github-actions, directory: /}\n",
        );
        let root = parse(SOURCE).unwrap();
        let fields = root.fields().unwrap();
        let jobs = fields["updates"].sequence().unwrap();
        let mut lookups = FieldLookups::default();
        let job = jobs.last().unwrap();
        assert!(job.effective_field(&root, "exclude-paths", &mut lookups).unwrap().is_none());
        assert_eq!(lookups.visits, 17, "each distinct mapping should be evaluated once for this field");
        assert!(job.effective_field(&root, "exclude-paths", &mut lookups).unwrap().is_none());
        assert_eq!(lookups.visits, 17, "an already-completed lookup should not walk its defaults again");
        let ecosystem = job.effective_field(&root, "package-ecosystem", &mut lookups).unwrap().unwrap();
        assert_eq!(ecosystem.scalar().unwrap(), "github-actions");
        assert_eq!(lookups.visits, 18, "different fields need independent lookup results");
        let error = update(SOURCE, PATHS).unwrap_err();
        error_cause::<MergedJobError>(&error);
    }

    #[test]
    fn completed_field_values_are_reused_without_caching_cycle_failures() {
        let source = format!(
            "version: 2\nupdates:\n\
             \x20 - &base {{package-ecosystem: cargo, directory: /, exclude-paths: {}}}\n\
             \x20 - {{<<: *base, directory: /tools}}\n\
             \x20 - &cycle {{package-ecosystem: github-actions, directory: /, <<: *cycle}}\n",
            quoted_paths(PATHS),
        );
        let root = parse(&source).unwrap();
        let fields = root.fields().unwrap();
        let jobs = fields["updates"].sequence().unwrap();
        let mut lookups = FieldLookups::default();
        for job in [&jobs[1], &jobs[0], &jobs[1]] {
            let exclusions = job.effective_field(&root, "exclude-paths", &mut lookups).unwrap().unwrap();
            let values = exclusions
                .sequence()
                .unwrap()
                .iter()
                .map(Node::scalar)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(values, PATHS);
            assert_eq!(
                lookups.visits, 2,
                "completed values must be reused for both the job and its default"
            );
        }
        let ecosystem = jobs[1].effective_field(&root, "package-ecosystem", &mut lookups).unwrap().unwrap();
        assert_eq!(ecosystem.scalar().unwrap(), "cargo");
        assert_eq!(lookups.visits, 4, "a different field must not reuse another field's value");
        for _ in 0..2 {
            let error = jobs[2].effective_field(&root, "exclude-paths", &mut lookups).unwrap_err();
            assert_eq!(error_cause::<CyclicMergeError>(&error).field, "exclude-paths");
            assert!(lookups.active.is_empty(), "failed lookup must unwind its active merge state");
            assert!(!lookups.completed.contains_key(&(jobs[2].offset, "exclude-paths")));
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain separator permutations; focused block/flow patching and Unicode byte boundaries remain interpreted"
    )]
    fn survivor_flow_exclusions_preserve_exact_empty_and_nonempty_separators() {
        for (existing, expected) in [
            (
                "[]",
                "[\".github/actions/anvil-setup/action.yml\",\".github/workflows/anvil-pr-impl.yml\"]",
            ),
            (
                "[vendor/**]",
                "[\".github/actions/anvil-setup/action.yml\",\".github/workflows/anvil-pr-impl.yml\", vendor/**]",
            ),
        ] {
            let source = format!("{JOB}    exclude-paths: {existing} # repository policy\n");
            let output = update(&source, PATHS).unwrap().unwrap();
            assert_eq!(output, format!("{JOB}    exclude-paths: {expected} # repository policy\n"));
            assert_eq!(update(&output, PATHS).unwrap(), None);
        }
    }

    #[test]
    fn survivor_line_starts_include_empty_prefixes_and_adjacent_line_endings() {
        for (source, offset, expected) in [
            ("first", 0, 0),
            ("first", 2, 0),
            ("\nfirst", 1, 1),
            ("\rfirst", 1, 1),
            ("\r\nfirst", 2, 2),
            ("one\r\ntwo\nthree", 10, 9),
        ] {
            assert_eq!(line_start(source, offset), expected, "{source:?} at {offset}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain exclusion-format permutations; focused block/flow patching and idempotence remain interpreted"
    )]
    fn merges_block_and_flow_exclusions_without_duplicates() {
        for exclusions in [
            "    exclude-paths:\n      # repository policy\n      - vendor/**\n",
            "    exclude-paths: [vendor/**] # repository policy\n",
            "    exclude-paths: [] # repository policy\n",
            "    exclude-paths: [ # repository policy\n      vendor/**,\n    ]\n",
        ] {
            let source = format!("{JOB}{exclusions}");
            let output = update(&source, PATHS).unwrap().unwrap();
            assert!(output.contains("# repository policy"));
            assert_eq!(output.contains("vendor/**"), source.contains("vendor/**"));
            assert!(update(&output, PATHS).unwrap().is_none());
            let expanded = update(&output, &[".github/workflows/anvil-pr-impl.yml", ".github/workflows/new.yml"])
                .unwrap()
                .unwrap();
            assert_eq!(expanded.matches(".github/workflows/anvil-pr-impl.yml").count(), 1);
            assert!(expanded.contains(".github/workflows/new.yml"));
            assert!(expanded.contains(".github/actions/anvil-setup/action.yml"));
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain indentless/newline permutations; focused block/flow patching and byte-boundary tests remain interpreted"
    )]
    fn indentless_exclusions_remain_flat_strings_and_idempotent() {
        let source = concat!(
            "version: 2\nupdates:\n",
            "- package-ecosystem: github-actions\n",
            "  directory: /\n",
            "  exclude-paths:\n",
            "  # repository policy\n",
            "  - vendor/**\n",
        );
        for newline in ["\n", "\r\n", "\r"] {
            let source = source.replace('\n', newline);
            let output = update(&source, PATHS).unwrap().unwrap();
            let root = parse(&output).unwrap();
            let fields = root.fields().unwrap();
            let job = &fields["updates"].sequence().unwrap()[0];
            let fields = job.fields().unwrap();
            let values = fields["exclude-paths"]
                .sequence()
                .unwrap()
                .iter()
                .map(Node::scalar)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(values, [PATHS[0], PATHS[1], "vendor/**"]);
            assert!(output.contains("# repository policy"));
            assert!(update(&output, PATHS).unwrap().is_none());
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain anchor/tag policy permutations; focused alias, cache and cycle tests remain interpreted"
    )]
    fn anchored_containers_are_safe_when_no_patch_is_needed() {
        let complete = format!("{JOB}    exclude-paths: {}\n", quoted_paths(PATHS));
        for source in [
            JOB.replace("updates:", "updates: &updates").replace("github-actions", "cargo"),
            JOB.replace("updates:", "updates: !updates").replace("github-actions", "cargo"),
            complete.replace("updates:", "updates: &updates"),
            complete.replace("- package-ecosystem", "- &job\n    package-ecosystem"),
            complete.replace("- package-ecosystem", "- !job\n    package-ecosystem"),
            complete.replace("exclude-paths:", "exclude-paths: &paths"),
            complete.replace("exclude-paths:", "exclude-paths: !paths"),
        ] {
            assert!(update(&source, PATHS).unwrap().is_none(), "{source}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain complete-alias policy permutations; focused alias, cache and cycle tests remain interpreted"
    )]
    fn aliased_exclusions_are_read_only_when_every_generated_path_is_present() {
        let source = format!(
            "{JOB}    target-branch: main\n    exclude-paths: &generated {}\n\
             \x20 - package-ecosystem: github-actions\n    directory: /\n\
             \x20   target-branch: release\n    exclude-paths: *generated\n",
            quoted_paths(PATHS),
        );
        assert!(update(&source, PATHS).unwrap().is_none());
        let scalar_aliases = source
            .replacen(
                "package-ecosystem: github-actions",
                "package-ecosystem: &ecosystem github-actions",
                1,
            )
            .replace("package-ecosystem: github-actions", "package-ecosystem: *ecosystem")
            .replacen(&format!("\"{}\"", PATHS[0]), &format!("&setup \"{}\", *setup", PATHS[0]), 1);
        assert!(update(&scalar_aliases, PATHS).unwrap().is_none());
        let rebound = format!(
            "{}    exclude-paths: &generated [vendor/**]\n{}",
            JOB.replace("github-actions", "cargo"),
            source.split_once("updates:\n").unwrap().1,
        );
        assert!(update(&rebound, PATHS).unwrap().is_none());
    }

    #[test]
    fn aliased_exclusions_that_need_changes_or_contain_cycles_are_refused() {
        let source = format!(
            "{}    exclude-paths: &generated [vendor/**]\n\
             \x20 - package-ecosystem: github-actions\n    directory: /\n\
             \x20   exclude-paths: *generated\n",
            JOB.replace("github-actions", "cargo"),
        );
        let error = update(&source, PATHS).unwrap_err();
        error_cause::<SharedContainerError>(&error);
        let error = update(&format!("{JOB}    exclude-paths: &generated [*generated]\n"), PATHS).unwrap_err();
        error_cause::<ExpectedScalarError>(&error);
        let error = update("version: 2\nupdates: &updates [*updates]\n", PATHS).unwrap_err();
        error_cause::<ExpectedMappingError>(&error);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain directory policy permutations; focused path selection and YAML patching remain interpreted"
    )]
    fn subdirectory_jobs_accept_exact_repository_paths() {
        for directory in [
            "directory: /.github/actions/anvil-setup",
            "directory: /.github/workflows",
            "directory: /repository-owned",
            "directories: ['/', '/.github/actions/anvil-setup', '/repository-owned']",
        ] {
            let source = JOB.replace("directory: /", directory);
            let output = update(&source, PATHS).unwrap().unwrap();
            assert!(output.contains(directory));
            assert!(output.contains(PATHS[0]));
            assert!(output.contains(PATHS[1]));
            assert!(!output.contains("\"action.yml\""));
            assert!(update(&output, PATHS).unwrap().is_none());
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain glob policy permutations; focused path selection and YAML patching remain interpreted"
    )]
    fn literal_glob_filenames_do_not_emit_neighbor_patterns() {
        let paths = [
            ".github/workflows/ci[12].yml",
            ".github/workflows/ci{linux,windows}.yml",
            ".github/workflows/ci?.yml",
            ".github/workflows/ci*.yml",
        ];
        let output = update(JOB, &paths).unwrap().unwrap();
        let root = parse(&output).unwrap();
        let fields = root.fields().unwrap();
        let fields = fields["updates"].sequence().unwrap()[0].fields().unwrap();
        let exclusions = fields["exclude-paths"]
            .sequence()
            .unwrap()
            .iter()
            .map(Node::scalar)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            exclusions,
            [
                r".github/workflows/ci\[12\].yml",
                r".github/workflows/ci\{linux,windows\}.yml",
                r".github/workflows/ci\?.yml",
                r".github/workflows/ci\*.yml",
            ]
        );
        assert!(!exclusions.contains(&".github/workflows/ci1.yml"));
        assert!(!exclusions.contains(&".github/workflows/ci2.yml"));
        assert!(update(&output, &paths).unwrap().is_none());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the multi-job/newline matrix; the small BOM/Unicode/CRLF flow round trip remains interpreted"
    )]
    fn handles_flow_jobs_multiple_branches_unicode_and_crlf() {
        let source = concat!(
            "# repository policy\n",
            "version: 2\n",
            "updates:\n",
            "  - {package-ecosystem: github-actions, directory: '/', schedule: {interval: weekly}}\n",
            "  - package-ecosystem: github-actions\n",
            "    directories: ['/']\n",
            "    target-branch: release\n",
            "    schedule: {interval: monthly}\n",
            "    exclude-paths: ['vendor/**']\n",
        );
        for newline in ["\n", "\r\n", "\r"] {
            let source = source.replace("repository policy", "pol\u{ed}tica").replace('\n', newline);
            let output = update(&source, PATHS).unwrap().unwrap();
            assert!(output.contains("# pol\u{ed}tica"));
            assert!(output.contains("target-branch: release"));
            assert_eq!(output.matches(".github/workflows/anvil-pr-impl.yml").count(), 2);
            assert!(!output.replace(newline, "").contains(['\r', '\n']));
            assert!(update(&output, PATHS).unwrap().is_none());
        }
        let with_bom = format!("\u{feff}{source}");
        let output = update(&with_bom, PATHS).unwrap().unwrap();
        assert!(output.starts_with('\u{feff}'));
        assert!(update(&output, PATHS).unwrap().is_none());
    }

    #[test]
    fn flow_patch_preserves_bom_unicode_and_crlf() {
        let source = concat!(
            "\u{feff}# caf\u{e9}\r\nversion: 2\r\n",
            "updates: [{package-ecosystem: github-actions, directory: '/', exclude-paths: [vendor/**]}]\r\n",
        );
        let paths = &PATHS[..1];
        let output = update(source, paths).unwrap().unwrap();
        assert_eq!(
            output,
            source.replace("[vendor/**]", "[\".github/actions/anvil-setup/action.yml\", vendor/**]")
        );
        assert_eq!(update(&output, paths).unwrap(), None);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain unrelated-ecosystem policy permutations; focused block/flow patching and alias tests remain interpreted"
    )]
    fn leaves_other_ecosystems_and_unrelated_anchors_unchanged() {
        let cargo = JOB.replace("github-actions", "cargo");
        assert!(update(&cargo, PATHS).unwrap().is_none());
        let source = format!("{JOB}    cooldown: &cooldown {{default-days: 7}}\n    labels: []\n");
        assert!(update(&source, PATHS).unwrap().unwrap().contains("&cooldown {default-days: 7}"));
        let unrelated = concat!(
            "version: 2\n",
            "updates:\n",
            "  - &cargo\n",
            "    package-ecosystem: cargo\n",
            "    directory: /\n",
            "    schedule: {interval: daily}\n",
            "  - <<: *cargo\n",
            "    package-ecosystem: cargo\n",
            "    directory: /tools\n",
        );
        assert!(update(unrelated, PATHS).unwrap().is_none());
        let source = format!("{unrelated}{}", JOB.split_once("updates:\n").unwrap().1);
        let updated = update(&source, PATHS).unwrap().unwrap();
        assert!(updated.starts_with(unrelated));
        assert!(updated.contains(".github/workflows/anvil-pr-impl.yml"));
        assert!(update(JOB, &[]).unwrap().is_none());
    }

    #[test]
    fn no_generated_paths_skip_configuration_validation() {
        for source in ["", "version: 1\nupdates: []\n", "version: 2\nupdates: ["] {
            assert_eq!(update(source, &[]).unwrap(), None, "{source:?}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain opt-out comment policy permutations; focused BOM/Unicode parsing and YAML patching remain interpreted"
    )]
    fn only_a_standalone_opt_out_comment_suppresses_generated_path_exclusions() {
        let opted_out = format!("# source repository\n{KEEP_UPDATES}\n{JOB}");
        for newline in ["\n", "\r\n", "\r"] {
            assert!(update(&opted_out.replace('\n', newline), PATHS).unwrap().is_none());
            let indented = format!("\u{feff}  # source repository\n  {KEEP_UPDATES}\n{JOB}");
            assert_eq!(update(&indented.replace('\n', newline), PATHS).unwrap(), None);
        }
        let ordinary_comment = format!("{JOB}    # anvil: keep-generated-action-updates\n");
        assert!(update(&ordinary_comment, PATHS).unwrap().is_some());
        let quoted = format!("{JOB}    labels: [\"{KEEP_UPDATES}\"]\n");
        assert!(update(&quoted, PATHS).unwrap().is_some());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native refusal policy matrix; focused malformed-input and alias-cycle cases remain interpreted"
    )]
    fn configuration_refusals_retain_specific_causes_and_fields() {
        let error = update("", PATHS).unwrap_err();
        error_cause::<EmptyConfigurationError>(&error);
        for (source, expected) in [
            ("version: 1\nupdates: []\n", "1"),
            ("updates: []\n", "<missing>"),
            ("xversion: 2\nupdates: []\n", "<missing>"),
        ] {
            let error = update(source, PATHS).unwrap_err();
            assert_eq!(error_cause::<UnsupportedVersionError>(&error).actual, expected);
        }
        for (source, field, context) in [
            ("version: 2\n", "updates", "Dependabot configuration"),
            ("version: 2\nupdates: [{}]\n", "package-ecosystem", "Dependabot update job"),
        ] {
            let error = update(source, PATHS).unwrap_err();
            let cause = error_cause::<MissingFieldError>(&error);
            assert_eq!((cause.field, cause.context), (field, context));
        }
        for (source, key) in [
            (format!("{JOB}    directory: /\n"), "directory"),
            (format!("{JOB}version: 2\n"), "version"),
        ] {
            let error = update(&source, PATHS).unwrap_err();
            assert_eq!(error_cause::<DuplicateKeyError>(&error).key, key);
        }
        let error = update(&format!("{JOB}    <<: {{labels: []}}\n"), PATHS).unwrap_err();
        error_cause::<MergedJobError>(&error);
        let error = update(&format!("{JOB}---\nversion: 2\nupdates: []\n"), PATHS).unwrap_err();
        error_cause::<MultipleDocumentsError>(&error);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native YAML document-shape matrix; focused malformed-input and alias-cycle cases remain interpreted"
    )]
    fn empty_additional_yaml_documents_are_refused() {
        for source in [
            format!("{JOB}---"),
            format!("{JOB}---\n"),
            format!("{JOB}---\n# empty document\n"),
            format!("{JOB}...\n---\n"),
            format!("---\n{JOB}...\n---\n...\n"),
            format!("---\n---\n{JOB}"),
        ] {
            let error = update(&source, PATHS).unwrap_err();
            error_cause::<MultipleDocumentsError>(&error);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain document-marker permutations; focused malformed/multi-document parsing and byte boundaries remain interpreted"
    )]
    fn single_yaml_document_boundaries_and_marker_strings_are_preserved() {
        let expected = update(JOB, PATHS).unwrap().unwrap();
        for (prefix, suffix) in [
            ("---\n", "...\n"),
            ("%YAML 1.2\n---\n", "...\n# end\n"),
            ("# document\n", "    labels: ['---', '...']\n"),
            ("", "    # ---\n    # ...\n"),
        ] {
            let source = format!("{prefix}{JOB}{suffix}");
            let output = update(&source, PATHS).unwrap().unwrap();
            assert_eq!(output, format!("{prefix}{expected}{suffix}"));
            assert_eq!(update(&output, PATHS).unwrap(), None);
        }
    }

    #[test]
    fn malformed_yaml_retains_the_parser_error_cause() {
        for source in [
            "version: 2\nupdates: [".to_owned(),
            format!("{JOB}  - *missing\n"),
            "\0version: 2\nupdates: []\n".to_owned(),
        ] {
            let error = update(&source, PATHS).unwrap_err();
            let diagnostic = error.to_string();
            let context = diagnostic.lines().nth(1).unwrap().split_once(" (at ").unwrap().0;
            assert_eq!(context, "> Dependabot configuration is not valid YAML");
            error_cause::<saphyr_parser::ScanError>(&error);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native YAML shape/diagnostic matrix; focused malformed-input and alias-cycle cases remain interpreted"
    )]
    fn incorrect_yaml_shapes_retain_the_expected_type_refusal() {
        for source in ["[]\n", "version: 2\nupdates: [github-actions]\n"] {
            let error = update(source, PATHS).unwrap_err();
            error_cause::<ExpectedMappingError>(&error);
        }
        for source in [
            "version: []\nupdates: []\n",
            "version: 2\nupdates: [{? [key]: value}]\n",
            "version: 2\nupdates: [{package-ecosystem: []}]\n",
        ] {
            let error = update(source, PATHS).unwrap_err();
            error_cause::<ExpectedScalarError>(&error);
        }
        for source in ["version: 2\nupdates: {}\n".to_owned(), format!("{JOB}    exclude-paths: null\n")] {
            let error = update(&source, PATHS).unwrap_err();
            error_cause::<ExpectedSequenceError>(&error);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain shared-target policy permutations; focused alias, cache and cycle refusal tests remain interpreted"
    )]
    fn shared_yaml_targets_are_refused_only_when_they_need_editing() {
        for source in [
            format!("{JOB}    exclude-paths: &paths [vendor/**]\n"),
            format!("{JOB}    exclude-paths: !paths [vendor/**]\n"),
            JOB.replace("updates:", "updates: &updates"),
            JOB.replace("updates:", "updates: !updates"),
            JOB.replace("- package-ecosystem", "- &job\n    package-ecosystem"),
            JOB.replace("- package-ecosystem", "- !job\n    package-ecosystem"),
            format!("&root\n{JOB}"),
            format!("!root\n{JOB}"),
            format!("paths: &paths [vendor/**]\n{JOB}    exclude-paths: *paths\n"),
        ] {
            let error = update(&source, PATHS).unwrap_err();
            error_cause::<SharedContainerError>(&error);
        }
    }
}
