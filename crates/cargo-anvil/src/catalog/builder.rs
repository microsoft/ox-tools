// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The [`Catalog`] value and its [`CatalogBuilder`].
//!
//! A catalog pairs a [`CliMeta`] identity with an ordered set of
//! [`Artifact`]s. [`Catalog::anvil`] is the built-in base; a fork starts
//! from it via [`Catalog::into_builder`] (or from empty via
//! [`Catalog::builder`]) and customizes the identity and artifacts through
//! the three uniform verbs, then calls [`CatalogBuilder::build`].

use std::collections::{BTreeMap, BTreeSet};

use ohno::{AppError, bail};

use crate::JsonArrayRegionSpec;
use crate::catalog::artifact::Artifact;
use crate::catalog::meta::CliMeta;
use crate::catalog::{HostSelector, RegionId, RegionSpec, TomlArrayRegionSpec};
use crate::checksum::checksum_str;

// U+001F (unit separator) cannot appear in paths/ids and is vanishingly
// unlikely in bodies, so it disambiguates the joined fields.
const SEP: char = '\u{1f}';

/// The set of artifacts a tool emits, plus its CLI identity.
#[derive(Debug, Clone)]
pub struct Catalog {
    cli: CliMeta,
    artifacts: Vec<Artifact>,
    json_array_paths: Vec<(HostSelector, RegionId, Vec<String>)>,
    toml_array_paths: Vec<(HostSelector, RegionId, Vec<String>)>,
}

impl Catalog {
    /// Expand unchanged built-ins for this update's planning only.
    pub(crate) fn for_workspace(&self, workspace: &crate::workspace::Workspace) -> Self {
        let mut catalog = self.clone();
        for (default, template) in crate::anvil::artifacts::workspace_templates() {
            if let Some(artifact) = catalog.artifacts.iter_mut().find(|artifact| **artifact == default) {
                *artifact = template.clone().with_body(workspace.render(template.body()));
            }
        }
        catalog
    }

    /// Assemble a catalog from its parts. The base-catalog constructor
    /// ([`Catalog::anvil`], defined in the `anvil` module) and the builder go
    /// through this so the fields stay private to the reusable engine.
    pub(crate) fn from_parts(cli: CliMeta, artifacts: Vec<Artifact>) -> Self {
        Self {
            cli,
            artifacts,
            json_array_paths: Vec::new(),
            toml_array_paths: Vec::new(),
        }
    }

    /// Start a new, empty catalog from a CLI identity.
    #[must_use]
    pub fn builder(cli: CliMeta) -> CatalogBuilder {
        CatalogBuilder {
            cli,
            artifacts: Vec::new(),
            json_array_paths: Vec::new(),
            toml_array_paths: Vec::new(),
            errors: Vec::new(),
        }
    }

    /// Start a builder from this catalog, to customize it.
    #[must_use]
    pub fn into_builder(self) -> CatalogBuilder {
        CatalogBuilder {
            cli: self.cli,
            artifacts: self.artifacts,
            json_array_paths: self.json_array_paths,
            toml_array_paths: self.toml_array_paths,
            errors: Vec::new(),
        }
    }

    /// The CLI identity.
    #[must_use]
    pub fn cli(&self) -> &CliMeta {
        &self.cli
    }

    /// The ordered artifact set.
    #[must_use]
    pub fn artifacts(&self) -> &[Artifact] {
        &self.artifacts
    }

    /// The JSON array property components for this region identity, if opted in.
    #[must_use]
    pub fn json_array_path(&self, region: &RegionSpec) -> Option<&[String]> {
        self.json_array_paths
            .iter()
            .find(|(host, id, _)| host == &region.host && id == &region.id)
            .map(|(_, _, path)| path.as_slice())
    }

    /// The TOML array key components for this region identity, if opted in.
    #[must_use]
    pub fn toml_array_path(&self, region: &RegionSpec) -> Option<&[String]> {
        self.toml_array_paths
            .iter()
            .find(|(host, id, _)| host == &region.host && id == &region.id)
            .map(|(_, _, path)| path.as_slice())
    }

    /// A `sha256:…` checksum over the whole catalog — every artifact's
    /// identity, rendered body, and static TOML array selector metadata, in
    /// canonical (sorted) order.
    ///
    /// Deterministic and independent of any repository or [`CliMeta`].
    /// Whole-file and region entries are order-independent. Sections composing
    /// the same physical owned file are order-sensitive because catalog order
    /// is their rendering order. Two builds that share a `tool_version` but
    /// differ in any artifact, section order, or array selector produce
    /// different checksums. See [`updates.md`](../../docs/design/updates.md)
    /// and [`extensibility.md`](../../docs/design/extensibility.md).
    #[must_use]
    pub fn checksum(&self) -> String {
        let mut section_ordinals = BTreeMap::<&str, usize>::new();
        let mut entries: Vec<String> = self
            .artifacts
            .iter()
            .map(|artifact| {
                let ordinal = if let Artifact::OwnedFileSection(spec) = artifact {
                    let next = section_ordinals.entry(spec.path).or_default();
                    let current = *next;
                    *next += 1;
                    Some(current)
                } else {
                    None
                };
                canonical_repr(artifact, ordinal)
            })
            .collect();
        entries.extend(
            crate::anvil::artifacts::workspace_templates()
                .filter(|(default, _)| self.artifacts.contains(default))
                .map(|(_, template)| format!("workspace-template{SEP}{}", canonical_repr(&template, Some(0)))),
        );
        entries.extend(
            self.json_array_paths
                .iter()
                .map(|(host, id, path)| format!("json-array-path{SEP}{}{SEP}{}{SEP}{path:?}", host_repr(host), id.as_str())),
        );
        entries.extend(
            self.toml_array_paths
                .iter()
                .map(|(host, id, path)| format!("array-path{SEP}{}{SEP}{}{SEP}{path:?}", host_repr(host), id.as_str())),
        );
        entries.sort();
        checksum_str(&entries.join("\n"))
    }
}

/// Canonical, collision-resistant string for one artifact: its full identity
/// (including gate / syntax) followed by its rendered body. Owned-file sections
/// also carry their per-path rendering ordinal.
fn canonical_repr(artifact: &Artifact, section_ordinal: Option<usize>) -> String {
    match artifact {
        Artifact::OwnedFile(spec) => {
            format!("file{SEP}{}{SEP}gate={}{SEP}{}", spec.path, gate_repr(spec.gate), spec.body)
        }
        Artifact::OwnedFileSection(spec) => {
            let ordinal = section_ordinal.expect("owned-file sections are assigned a per-path catalog ordinal");
            format!(
                "file-section{SEP}{}{SEP}{}{SEP}order={ordinal}{SEP}gate={}{SEP}{}",
                spec.path,
                spec.id,
                gate_repr(spec.gate),
                spec.body
            )
        }
        Artifact::Region(spec) => {
            format!(
                "region{SEP}{}{SEP}{}{SEP}{}{SEP}{}",
                host_repr(&spec.host),
                spec.id.as_str(),
                syntax_repr(spec.syntax),
                spec.body
            )
        }
    }
}

fn gate_repr(gate: Option<crate::backend::Backend>) -> String {
    gate.map_or_else(|| "none".to_owned(), |backend| backend.name().to_owned())
}

fn host_repr(host: &crate::catalog::HostSelector) -> String {
    match host {
        crate::catalog::HostSelector::Path(path) => format!("path:{path}"),
        crate::catalog::HostSelector::EachMemberManifest => "each_member_manifest".to_owned(),
        crate::catalog::HostSelector::WorkspaceCargoToml => "workspace_cargo_toml".to_owned(),
        crate::catalog::HostSelector::SingleCrateCargoToml => "single_crate_cargo_toml".to_owned(),
    }
}

fn syntax_repr(syntax: crate::region::CommentSyntax) -> &'static str {
    match syntax {
        crate::region::CommentSyntax::Hash => "hash",
        crate::region::CommentSyntax::SlashSlash => "slashslash",
        crate::region::CommentSyntax::Xml => "xml",
    }
}

/// A builder for customizing a [`Catalog`].
///
/// The three artifact verbs are uniform — all operate on the [`Artifact`]
/// unit and are loud on mismatch. Errors are accumulated and surfaced by
/// [`CatalogBuilder::build`], so a chain reads cleanly while still failing if
/// any edit was invalid.
#[derive(Debug, Clone)]
pub struct CatalogBuilder {
    cli: CliMeta,
    artifacts: Vec<Artifact>,
    json_array_paths: Vec<(HostSelector, RegionId, Vec<String>)>,
    toml_array_paths: Vec<(HostSelector, RegionId, Vec<String>)>,
    errors: Vec<String>,
}

impl CatalogBuilder {
    /// Set the cargo subcommand token, deriving `bin_name` as
    /// `cargo-{name}`.
    #[must_use]
    pub fn subcommand(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.cli.bin_name = format!("cargo-{name}");
        self.cli.subcommand = name;
        self
    }

    /// Set the `about` text shown in `--help`.
    #[must_use]
    pub fn about(mut self, about: impl Into<String>) -> Self {
        self.cli.about = about.into();
        self
    }

    /// Set the version string shown in `--version`.
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.cli.version = version.into();
        self
    }

    /// Position of an artifact with the same identity as `artifact`, if any.
    fn position_of(&self, artifact: &Artifact) -> Option<usize> {
        let key = artifact.key();
        self.artifacts.iter().position(|a| a.key() == key)
    }

    /// Append an artifact. Records an error (surfaced by [`Self::build`]) if
    /// an artifact with the same identity already exists.
    #[must_use]
    pub fn with_artifact(mut self, artifact: Artifact) -> Self {
        if self.position_of(&artifact).is_some() {
            self.errors.push(format!(
                "with_artifact: an artifact with identity {:?} already exists; use replace_artifact to override it",
                artifact.key()
            ));
        } else {
            self.artifacts.push(artifact);
        }
        self
    }

    /// Append an ordinary region with opt-in TOML array placement.
    ///
    /// Duplicate host/id identities are rejected, including ordinary regions.
    /// Replacement preserves the selector; removal removes it.
    /// The path must contain at least one TOML key component (not a dotted
    /// expression); quoted or empty TOML keys are supported as literal components.
    /// The host must have a `.toml` suffix (case insensitive).
    /// The region must use hash comments and contain at least one TOML string
    /// entry, allowing whitespace and comments, with a trailing comma after the
    /// last entry. Empty string values are valid; empty generated bodies are not.
    /// Actual full-line managed-region sentinel comments are not valid body content;
    /// marker-looking string values remain valid entries.
    /// Invalid specifications are reported by [`Self::build`].
    /// Ownership migrations and dependencies on other regions' table headers refuse.
    #[must_use]
    pub fn with_toml_array_region(mut self, spec: TomlArrayRegionSpec) -> Self {
        let placement = (spec.region.host.clone(), spec.region.id, spec.path);
        let artifact = Artifact::region(spec.region);
        if self.position_of(&artifact).is_some() {
            self.errors.push(format!(
                "with_toml_array_region: an artifact with identity {:?} already exists; use replace_artifact to override it",
                artifact.key()
            ));
        } else {
            self.toml_array_paths.push(placement);
            self.artifacts.push(artifact);
        }
        self
    }

    /// Append an ordinary region with opt-in JSON array placement.
    ///
    /// Duplicate host/id identities are rejected, including ordinary regions.
    /// Replacement preserves the selector; removal removes it.
    /// The path must contain at least one literal JSON object-property name.
    /// The host must have a `.json` suffix (case insensitive).
    /// The region must use slash-slash comments and contain at least one JSON
    /// string entry, allowing JSONC comments, with a trailing comma after the
    /// last entry. Invalid specifications are reported by [`Self::build`].
    /// Ownership migrations and dependencies on other regions' object or array
    /// delimiters refuse.
    #[must_use]
    pub fn with_json_array_region(mut self, spec: JsonArrayRegionSpec) -> Self {
        let placement = (spec.region.host.clone(), spec.region.id, spec.path);
        let artifact = Artifact::region(spec.region);
        if self.position_of(&artifact).is_some() {
            self.errors.push(format!(
                "with_json_array_region: an artifact with identity {:?} already exists; use replace_artifact to override it",
                artifact.key()
            ));
        } else {
            self.json_array_paths.push(placement);
            self.artifacts.push(artifact);
        }
        self
    }

    /// Override an existing artifact in place (preserving its position).
    /// Records an error if no artifact with that identity exists.
    #[must_use]
    pub fn replace_artifact(mut self, artifact: Artifact) -> Self {
        match self.position_of(&artifact) {
            Some(index) => self.artifacts[index] = artifact,
            None => self.errors.push(format!(
                "replace_artifact: no artifact with identity {:?} exists; use with_artifact to add it",
                artifact.key()
            )),
        }
        self
    }

    /// Remove an artifact. Records an error if no artifact with that identity
    /// exists.
    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "uniform artifact-verb signature; only the artifact's identity is read"
    )]
    pub fn without_artifact(mut self, artifact: Artifact) -> Self {
        match self.position_of(&artifact) {
            Some(index) => {
                if let Artifact::Region(region) = &artifact {
                    self.json_array_paths
                        .retain(|(host, id, _)| host != &region.host || id != &region.id);
                    self.toml_array_paths
                        .retain(|(host, id, _)| host != &region.host || id != &region.id);
                }
                self.artifacts.remove(index);
            }
            None => self
                .errors
                .push(format!("without_artifact: no artifact with identity {:?} exists", artifact.key())),
        }
        self
    }

    /// Finalize the catalog, failing if any verb recorded an error or if the
    /// artifact set violates a structural invariant.
    ///
    /// # Errors
    ///
    /// Returns an error if any `with_artifact` / `with_toml_array_region` /
    /// `with_json_array_region` / `replace_artifact` /
    /// `without_artifact` call violated its add/override/remove invariant, or
    /// if an owned file under `justfiles/` is not a `.just` recipe. TOML array
    /// regions also fail validation for invalid selectors, syntax, generated
    /// entry bodies, sentinel comments, or a missing final comma. JSON array
    /// regions likewise fail validation for invalid selectors, generated entry
    /// bodies, sentinel comments, missing final commas, or region syntax that
    /// is incompatible with the JSON host.
    pub fn build(self) -> Result<Catalog, AppError> {
        let mut errors = self.errors;
        errors.extend(self.artifacts.iter().filter_map(non_recipe_under_justfiles));
        errors.extend(structural_errors(&self.artifacts));
        errors.extend(self.artifacts.iter().filter_map(|artifact| {
            let region = artifact.region_spec()?;
            let (_, _, path) = self
                .json_array_paths
                .iter()
                .find(|(host, id, _)| host == &region.host && id == &region.id)?;
            let spec = JsonArrayRegionSpec {
                region: region.clone(),
                path: path.clone(),
            };
            crate::emit::json_array_region::validate_spec(&spec)
                .err()
                .map(|refusal| format!("JSON array region '{}': {}", spec.region.id, refusal.reason))
        }));
        errors.extend(self.artifacts.iter().filter_map(|artifact| {
            let region = artifact.region_spec()?;
            let (_, _, path) = self
                .toml_array_paths
                .iter()
                .find(|(host, id, _)| host == &region.host && id == &region.id)?;
            let spec = TomlArrayRegionSpec {
                region: region.clone(),
                path: path.clone(),
            };
            crate::emit::toml_array_region::validate_spec(&spec)
                .err()
                .map(|refusal| format!("TOML array region '{}': {}", spec.region.id, refusal.reason))
        }));
        errors.extend(self.artifacts.iter().filter_map(|artifact| {
            let region = artifact.region_spec()?;
            let json_host = self.json_array_paths.iter().any(|(host, _, _)| host == &region.host);
            (json_host && region.syntax != crate::region::CommentSyntax::SlashSlash)
                .then(|| format!("region '{}' has comment syntax incompatible with its JSON array host", region.id))
        }));
        errors.extend(self.artifacts.iter().filter_map(|artifact| {
            let region = artifact.region_spec()?;
            let toml_host = self.toml_array_paths.iter().any(|(host, _, _)| host == &region.host);
            (toml_host && region.syntax != crate::region::CommentSyntax::Hash)
                .then(|| format!("region '{}' has comment syntax incompatible with its TOML array host", region.id))
        }));
        errors.extend(self.artifacts.iter().filter_map(|artifact| {
            let region = artifact.region_spec()?;
            let invalid = region.id.as_str().contains("--")
                || region.id.as_str().contains('\r')
                || region.id.as_str().contains('\n')
                || region
                    .id
                    .as_str()
                    .chars()
                    .any(|character| !matches!(character, '\u{9}' | '\u{A}' | '\u{D}' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}'));
            (region.syntax == crate::region::CommentSyntax::Xml && invalid).then(|| {
                format!(
                    "region '{}' cannot use XML comments because its id contains '--', CR, LF, or a character XML 1.0 forbids",
                    region.id
                )
            })
        }));
        if !errors.is_empty() {
            bail!("invalid catalog for '{}':\n  - {}", self.cli.subcommand, errors.join("\n  - "));
        }
        Ok(Catalog {
            cli: self.cli,
            artifacts: self.artifacts,
            json_array_paths: self.json_array_paths,
            toml_array_paths: self.toml_array_paths,
        })
    }
}

fn structural_errors(artifacts: &[Artifact]) -> Vec<String> {
    let owned_paths: BTreeSet<&str> = artifacts
        .iter()
        .filter_map(|artifact| match artifact {
            Artifact::OwnedFile(spec) => Some(spec.path),
            Artifact::OwnedFileSection(_) | Artifact::Region(_) => None,
        })
        .collect();
    let region_hosts: BTreeSet<&str> = artifacts
        .iter()
        .filter_map(|artifact| match artifact {
            Artifact::Region(spec) => match &spec.host {
                crate::catalog::HostSelector::Path(path) => Some(path.as_str()),
                crate::catalog::HostSelector::WorkspaceCargoToml | crate::catalog::HostSelector::SingleCrateCargoToml => Some("Cargo.toml"),
                crate::catalog::HostSelector::EachMemberManifest => None,
            },
            Artifact::OwnedFile(_) | Artifact::OwnedFileSection(_) => None,
        })
        .collect();
    let mut section_gates = BTreeMap::<&str, Option<crate::backend::Backend>>::new();
    let mut errors = Vec::new();

    for artifact in artifacts {
        let Artifact::OwnedFileSection(spec) = artifact else {
            continue;
        };
        if spec.path.is_empty() || spec.id.is_empty() {
            errors.push("owned-file sections require nonempty paths and ids".to_owned());
        }
        if owned_paths.contains(spec.path) {
            errors.push(format!(
                "owned-file section '{}'/'{}' conflicts with a whole owned file at the same path",
                spec.path, spec.id
            ));
        }
        if region_hosts.contains(spec.path) {
            errors.push(format!(
                "owned-file section '{}'/'{}' conflicts with a managed-region host at the same path",
                spec.path, spec.id
            ));
        }
        match section_gates.get(spec.path) {
            Some(gate) if *gate != spec.gate => errors.push(format!(
                "owned-file sections composing '{}' use inconsistent backend gates",
                spec.path
            )),
            Some(_) => {}
            None => {
                section_gates.insert(spec.path, spec.gate);
            }
        }
    }
    errors
}

/// `justfiles/` is the recipe tree: `just` parses every file the container
/// build copies from it, so a non-recipe owned file there makes the tool set
/// harder to reason about than one kept in a tool-owned directory. Image
/// identity is not at stake — the digest covers every file the build context
/// admits, not only `*.just` — so this is a legibility rule, enforced at
/// catalog-construction time to keep a derived catalog honest about where its
/// assets live.
fn non_recipe_under_justfiles(artifact: &Artifact) -> Option<String> {
    let path = match artifact {
        Artifact::OwnedFile(spec) => spec.path,
        Artifact::OwnedFileSection(spec) => spec.path,
        Artifact::Region(_) => return None,
    };
    let extension = std::path::Path::new(path).extension();
    if !path.starts_with("justfiles/") || extension.is_some_and(|value| value == "just") {
        return None;
    }
    Some(format!(
        "owned file '{path}' is not a .just recipe; non-recipe artifacts must live outside justfiles/ (it is the recipe tree, not an asset directory)"
    ))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::CommentSyntax;
    use crate::anvil::artifacts;

    fn region_catalog() -> Catalog {
        Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(artifacts::region::rustfmt().with_body("max_width = 100\n"))
            .with_artifact(artifacts::region::clippy().with_body("msrv = \"1.85\"\n"))
            .build()
            .unwrap()
    }

    #[test]
    fn json_validation_does_not_apply_to_a_same_id_on_another_host() {
        let ordinary = RegionSpec {
            host: HostSelector::Path("settings.toml".to_owned()),
            id: RegionId::new("entries"),
            body: "enabled = true\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_json_array_region(JsonArrayRegionSpec {
                region: RegionSpec {
                    host: HostSelector::Path("settings.json".to_owned()),
                    id: ordinary.id,
                    body: "\"managed\",\n".to_owned(),
                    syntax: CommentSyntax::SlashSlash,
                },
                path: vec!["entries".to_owned()],
            })
            .with_artifact(Artifact::region(ordinary.clone()))
            .build()
            .unwrap();
        assert_eq!(catalog.json_array_path(&ordinary), None);
        assert_eq!(catalog.artifacts().len(), 2);
    }

    #[test]
    fn rejects_conflicting_array_host_comment_syntax() {
        let array = TomlArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.toml".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::Hash,
            },
            path: vec!["plugins".to_owned()],
        };
        let error = Catalog::builder(CliMeta::new("anvil"))
            .with_toml_array_region(array)
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("config.toml".to_owned()),
                id: RegionId::new("other"),
                body: "setting = true\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            }))
            .build()
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid catalog for 'anvil':\n  - region 'other' has comment syntax incompatible with its TOML array host"
        );
    }

    #[test]
    fn rejects_conflicting_json_array_host_comment_syntax() {
        let array = JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["plugins".to_owned()],
        };
        let error = Catalog::builder(CliMeta::new("anvil"))
            .with_json_array_region(array)
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("other"),
                body: "\"setting\": true\n".to_owned(),
                syntax: CommentSyntax::Hash,
            }))
            .build()
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid catalog for 'anvil':\n  - region 'other' has comment syntax incompatible with its JSON array host"
        );
    }

    #[test]
    fn rejects_duplicate_json_array_region_identity() {
        let array = JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["plugins".to_owned()],
        };

        let error = Catalog::builder(CliMeta::new("anvil"))
            .with_json_array_region(array.clone())
            .with_json_array_region(array)
            .build()
            .unwrap_err();

        assert!(error.to_string().contains("with_json_array_region: an artifact with identity"));
    }

    #[test]
    fn json_array_spec_remains_unwind_safe_for_downstream_catalogs() {
        fn assert_traits<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}

        assert_traits::<JsonArrayRegionSpec>();
    }

    #[test]
    fn subcommand_derives_bin_name() {
        let catalog = region_catalog().into_builder().subcommand("myforge").build().unwrap();
        assert_eq!(catalog.cli().subcommand, "myforge");
        assert_eq!(catalog.cli().bin_name, "cargo-myforge");
    }

    #[test]
    fn with_artifact_appends_new() {
        let before = region_catalog().artifacts().len();
        let catalog = region_catalog()
            .into_builder()
            .with_artifact(Artifact::owned_file("justfiles/anvil/extra.just", "x\n"))
            .build()
            .unwrap();
        assert_eq!(catalog.artifacts().len(), before + 1);
    }

    #[test]
    fn with_artifact_errors_on_duplicate() {
        let err = region_catalog()
            .into_builder()
            .with_artifact(artifacts::region::rustfmt())
            .build()
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "got: {err}");
    }

    #[test]
    fn replace_artifact_overrides_in_place() {
        let catalog = region_catalog()
            .into_builder()
            .replace_artifact(artifacts::region::rustfmt().with_body("custom = true\n"))
            .build()
            .unwrap();
        let body = catalog
            .artifacts()
            .iter()
            .find(|a| a.key() == artifacts::region::rustfmt().key())
            .unwrap()
            .body();
        assert_eq!(body, "custom = true\n");
    }

    #[test]
    fn replace_artifact_updates_the_exact_nonzero_index() {
        let first = Artifact::owned_file("first", "first-body");
        let second = Artifact::owned_file("second", "second-body");
        let catalog = Catalog::builder(CliMeta::new("tool"))
            .with_artifact(first.clone())
            .with_artifact(second)
            .replace_artifact(Artifact::owned_file("second", "replacement"))
            .build()
            .unwrap();

        assert_eq!(catalog.artifacts()[0].key(), first.key());
        assert_eq!(catalog.artifacts()[0].body(), "first-body");
        assert_eq!(catalog.artifacts()[1].body(), "replacement");
    }

    #[test]
    fn replace_artifact_errors_when_absent() {
        let err = region_catalog()
            .into_builder()
            .replace_artifact(Artifact::owned_file("justfiles/anvil/absent.just", "x"))
            .build()
            .unwrap_err();
        assert!(err.to_string().contains("no artifact with identity"), "got: {err}");
    }

    #[test]
    fn without_artifact_removes() {
        let before = region_catalog().artifacts().len();
        let catalog = region_catalog()
            .into_builder()
            .without_artifact(artifacts::region::clippy())
            .build()
            .unwrap();
        assert_eq!(catalog.artifacts().len(), before - 1);
        assert!(catalog.artifacts().iter().all(|a| a.key() != artifacts::region::clippy().key()));
    }

    #[test]
    fn without_artifact_errors_when_absent() {
        let err = region_catalog()
            .into_builder()
            .without_artifact(Artifact::owned_file("nope", "x"))
            .build()
            .unwrap_err();
        assert!(err.to_string().contains("no artifact with identity"), "got: {err}");
    }

    #[test]
    fn build_rejects_non_recipe_owned_files_under_justfiles() {
        let err = region_catalog()
            .into_builder()
            .with_artifact(Artifact::owned_file("justfiles/anvil/container/Containerfile", "FROM scratch\n"))
            .build()
            .unwrap_err();
        assert!(err.to_string().contains("is not a .just recipe"), "got: {err}");
    }

    #[test]
    fn build_accepts_recipes_under_justfiles_and_any_path_outside_it() {
        let catalog = region_catalog()
            .into_builder()
            .with_artifact(Artifact::owned_file("justfiles/anvil/extra.just", "x\n"))
            .with_artifact(Artifact::owned_file(".anvil/container/extra.txt", "x\n"))
            .build()
            .unwrap();
        assert!(
            catalog
                .artifacts()
                .iter()
                .any(|a| a.key() == Artifact::owned_file(".anvil/container/extra.txt", "").key())
        );
    }

    #[test]
    fn builder_from_empty_starts_blank() {
        let catalog = Catalog::builder(CliMeta::new("solo"))
            .with_artifact(Artifact::owned_file("a", "x"))
            .build()
            .unwrap();
        assert_eq!(catalog.artifacts().len(), 1);
        assert_eq!(catalog.cli().subcommand, "solo");
    }

    #[test]
    fn without_array_artifact_removes_only_its_selector_and_checksum_contribution() {
        let array = |host: &str, id: &'static str| TomlArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path(host.to_owned()),
                id: RegionId::new(id),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::Hash,
            },
            path: vec!["entries".to_owned()],
        };
        let removed = array("config.toml", "entries");
        let same_host = array("config.toml", "other");
        let same_id = array("other.toml", "entries");
        let expected = Catalog::builder(CliMeta::new("tool"))
            .with_toml_array_region(same_host.clone())
            .with_toml_array_region(same_id.clone())
            .build()
            .unwrap();
        let before = expected
            .clone()
            .into_builder()
            .with_toml_array_region(removed.clone())
            .build()
            .unwrap();
        let after = before
            .clone()
            .into_builder()
            .without_artifact(Artifact::region(removed.region.clone()))
            .build()
            .unwrap();
        assert_eq!(after.artifacts(), expected.artifacts());
        assert_eq!(after.toml_array_path(&removed.region), None);
        assert_eq!(after.toml_array_path(&same_host.region), Some(same_host.path.as_slice()));
        assert_eq!(after.toml_array_path(&same_id.region), Some(same_id.path.as_slice()));
        assert_eq!(after.checksum(), expected.checksum());
        assert_ne!(after.checksum(), before.checksum());
    }

    #[test]
    fn without_json_array_artifact_removes_its_selector_and_checksum_contribution() {
        let array = JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let before = Catalog::builder(CliMeta::new("tool"))
            .with_json_array_region(array.clone())
            .build()
            .unwrap();
        let after = before
            .clone()
            .into_builder()
            .without_artifact(Artifact::region(array.region.clone()))
            .build()
            .unwrap();

        assert_eq!(after.artifacts().len(), 0);
        assert_eq!(after.json_array_path(&array.region), None);
        assert_ne!(after.checksum(), before.checksum());
    }

    #[test]
    fn without_json_array_artifact_preserves_other_selector_identities() {
        let array = |host: &str, id: &'static str| JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path(host.to_owned()),
                id: RegionId::new(id),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let removed = array("config.json", "entries");
        let same_host = array("config.json", "other");
        let same_id = array("other.json", "entries");
        let catalog = Catalog::builder(CliMeta::new("tool"))
            .with_json_array_region(removed.clone())
            .with_json_array_region(same_host.clone())
            .with_json_array_region(same_id.clone())
            .build()
            .unwrap()
            .into_builder()
            .without_artifact(Artifact::region(removed.region))
            .build()
            .unwrap();

        assert_eq!(catalog.json_array_path(&same_host.region), Some(same_host.path.as_slice()));
        assert_eq!(catalog.json_array_path(&same_id.region), Some(same_id.path.as_slice()));
    }

    #[test]
    fn without_owned_file_preserves_array_selector_and_checksum_contribution() {
        let array = TomlArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.toml".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::Hash,
            },
            path: vec!["entries".to_owned()],
        };
        let expected = Catalog::builder(CliMeta::new("tool"))
            .with_toml_array_region(array.clone())
            .build()
            .unwrap();
        let removed = Artifact::owned_file("removed.txt", "managed");
        let before = expected.clone().into_builder().with_artifact(removed.clone()).build().unwrap();
        let after = before.clone().into_builder().without_artifact(removed).build().unwrap();
        assert_eq!(after.artifacts(), expected.artifacts());
        assert_eq!(after.toml_array_path(&array.region), Some(array.path.as_slice()));
        assert_eq!(after.checksum(), expected.checksum());
        assert_ne!(after.checksum(), before.checksum());
    }

    #[test]
    fn multiple_errors_are_all_reported() {
        let err = region_catalog()
            .into_builder()
            .replace_artifact(Artifact::owned_file("absent-1", "x"))
            .without_artifact(Artifact::owned_file("absent-2", "x"))
            .build()
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("absent-1"), "got: {msg}");
        assert!(msg.contains("absent-2"), "got: {msg}");
    }

    #[test]
    fn checksum_is_independent_of_insertion_order() {
        let a = Artifact::owned_file("a", "1");
        let b = Artifact::owned_file("b", "2");
        let one = Catalog::builder(CliMeta::new("t"))
            .with_artifact(a.clone())
            .with_artifact(b.clone())
            .build()
            .unwrap();
        let two = Catalog::builder(CliMeta::new("t"))
            .with_artifact(b)
            .with_artifact(a)
            .build()
            .unwrap();
        assert_eq!(one.checksum(), two.checksum());
        assert!(one.checksum().starts_with("sha256:"));
    }

    #[test]
    fn owned_file_section_order_changes_the_catalog_checksum() {
        let first = Artifact::owned_file_section(".anvil/composed", "first", "one");
        let second = Artifact::owned_file_section(".anvil/composed", "second", "two");
        let forward = Catalog::builder(CliMeta::new("t"))
            .with_artifact(first.clone())
            .with_artifact(second.clone())
            .build()
            .unwrap();
        let reverse = Catalog::builder(CliMeta::new("t"))
            .with_artifact(second)
            .with_artifact(first)
            .build()
            .unwrap();

        assert_ne!(forward.checksum(), reverse.checksum());
        assert_eq!(
            forward.checksum(),
            "sha256:914832116f4431440f8f105b69c8bf2b9943f3a8ab1aff52924a34d16b2f3701"
        );
    }

    #[test]
    fn owned_file_sections_reject_conflicting_ownership_models() {
        let whole_file = Catalog::builder(CliMeta::new("t"))
            .with_artifact(Artifact::owned_file(".anvil/composed", "whole"))
            .with_artifact(Artifact::owned_file_section(".anvil/composed", "part", "section"))
            .build()
            .unwrap_err();
        assert!(whole_file.to_string().contains("conflicts with a whole owned file"));

        let region_host = Catalog::builder(CliMeta::new("t"))
            .with_artifact(Artifact::region(crate::catalog::RegionSpec {
                host: crate::catalog::HostSelector::Path(".anvil/composed".to_owned()),
                id: crate::catalog::RegionId::new("managed"),
                body: "region".to_owned(),
                syntax: crate::region::CommentSyntax::Hash,
            }))
            .with_artifact(Artifact::owned_file_section(".anvil/composed", "part", "section"))
            .build()
            .unwrap_err();
        assert!(region_host.to_string().contains("conflicts with a managed-region host"));

        for host in [
            crate::catalog::HostSelector::WorkspaceCargoToml,
            crate::catalog::HostSelector::SingleCrateCargoToml,
        ] {
            let error = Catalog::builder(CliMeta::new("t"))
                .with_artifact(Artifact::region(crate::catalog::RegionSpec {
                    host,
                    id: crate::catalog::RegionId::new("managed-root"),
                    body: "region".to_owned(),
                    syntax: crate::region::CommentSyntax::Hash,
                }))
                .with_artifact(Artifact::owned_file_section("Cargo.toml", "part", "section"))
                .build()
                .unwrap_err();
            assert!(error.to_string().contains("conflicts with a managed-region host"), "{error}");
        }
    }

    #[test]
    fn owned_file_sections_require_consistent_gates() {
        let inconsistent = Catalog::builder(CliMeta::new("t"))
            .with_artifact(Artifact::backend_file_section(
                crate::backend::Backend::GitHub,
                ".anvil/composed",
                "github",
                "one",
            ))
            .with_artifact(Artifact::backend_file_section(
                crate::backend::Backend::Ado,
                ".anvil/composed",
                "ado",
                "two",
            ))
            .build()
            .unwrap_err();
        assert!(inconsistent.to_string().contains("inconsistent backend gates"));
    }

    #[test]
    fn owned_file_sections_require_nonempty_identity() {
        for artifact in [
            Artifact::owned_file_section("", "part", "body"),
            Artifact::owned_file_section(".anvil/composed", "", "body"),
        ] {
            let error = Catalog::builder(CliMeta::new("t")).with_artifact(artifact).build().unwrap_err();
            assert!(error.to_string().contains("require nonempty paths and ids"), "{error}");
        }
    }

    #[test]
    fn checksum_has_a_stable_multi_artifact_encoding() {
        let catalog = Catalog::builder(CliMeta::new("t"))
            .with_artifact(Artifact::owned_file("a", "1"))
            .with_artifact(Artifact::owned_file("b", "2"))
            .build()
            .unwrap();
        assert_eq!(
            catalog.checksum(),
            "sha256:6edb93e9f95756f0ee2f6ff9430f0eab2beb642d58234622ae6acee34fd9eb68"
        );
    }

    #[test]
    fn checksum_records_private_templates_in_addition_to_public_default_bodies() {
        let catalog = Catalog::builder(CliMeta::new("t"))
            .with_artifact(crate::anvil::artifacts::region::delta())
            .build()
            .unwrap();
        assert_eq!(
            catalog.checksum(),
            "sha256:f5de9d9a08209a8053a2cef06fdc1aa9a28a2c99f0f0c5ae569260ca8b11ced5"
        );
    }

    #[cfg_attr(
        miri,
        ignore = "hashes the full embedded anvil catalog; pure safe Rust with no leak/UB to exercise, covered by the native run"
    )]
    #[test]
    fn checksum_is_independent_of_cli_meta() {
        let base = Catalog::anvil().checksum();
        let renamed = Catalog::anvil()
            .into_builder()
            .subcommand("zzz")
            .version("9.9.9")
            .about("totally different")
            .build()
            .unwrap()
            .checksum();
        assert_eq!(base, renamed, "CliMeta must not affect the catalog checksum");
    }

    #[cfg_attr(
        miri,
        ignore = "hashes the full embedded anvil catalog; pure safe Rust with no leak/UB to exercise, covered by the native run"
    )]
    #[test]
    fn checksum_changes_when_a_body_changes() {
        let base = Catalog::anvil().checksum();
        let edited = Catalog::anvil()
            .into_builder()
            .replace_artifact(artifacts::region::rustfmt().with_body("max_width = 80\n"))
            .build()
            .unwrap()
            .checksum();
        assert_ne!(base, edited);
    }

    #[cfg_attr(
        miri,
        ignore = "hashes the full embedded anvil catalog; pure safe Rust with no leak/UB to exercise, covered by the native run"
    )]
    #[test]
    fn checksum_changes_when_an_artifact_is_added_or_removed() {
        let base = Catalog::anvil().checksum();
        let added = Catalog::anvil()
            .into_builder()
            .with_artifact(Artifact::owned_file("justfiles/anvil/extra.just", "x\n"))
            .build()
            .unwrap()
            .checksum();
        let removed = Catalog::anvil()
            .into_builder()
            .without_artifact(artifacts::region::clippy())
            .build()
            .unwrap()
            .checksum();
        assert_ne!(base, added);
        assert_ne!(base, removed);
        assert_ne!(added, removed);
    }

    #[test]
    fn canonical_repr_uses_explicit_stable_tags() {
        let github_file = Artifact::backend_file(crate::backend::Backend::GitHub, "x.txt", "body");
        let ado_file = Artifact::backend_file(crate::backend::Backend::Ado, "x.txt", "body");
        let region = Artifact::region(RegionSpec {
            host: HostSelector::Path("Cargo.toml".to_owned()),
            id: RegionId::new("anvil"),
            body: "region-body".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        });

        let github_repr = canonical_repr(&github_file, None);
        let ado_repr = canonical_repr(&ado_file, None);
        let region_repr = canonical_repr(&region, None);

        assert!(github_repr.contains("gate=github"));
        assert!(github_repr.contains("file"));
        assert!(ado_repr.contains("gate=ado"));
        assert!(region_repr.contains("path:Cargo.toml"));
        assert!(!region_repr.contains("single_crate_cargo_toml"));
        assert!(region_repr.contains("slashslash"));
    }

    #[test]
    fn canonical_repr_tags_xml_region_syntax() {
        let region = Artifact::region(RegionSpec {
            host: HostSelector::Path("dirs.proj".to_owned()),
            id: RegionId::new("anvil-cloudbuild-projects"),
            body: "<Project Include=\"src/demo\" />\n".to_owned(),
            syntax: CommentSyntax::Xml,
        });

        assert_eq!(
            canonical_repr(&region, None),
            format!("region{SEP}path:dirs.proj{SEP}anvil-cloudbuild-projects{SEP}xml{SEP}<Project Include=\"src/demo\" />\n")
        );
    }

    #[test]
    fn build_rejects_xml_region_ids_that_cannot_be_comment_content() {
        for id in [
            "build--projects",
            "build\nprojects",
            "build\rprojects",
            "build\u{0}projects",
            "build\u{1}projects",
        ] {
            let error = Catalog::builder(CliMeta::new("anvil"))
                .with_artifact(Artifact::region(RegionSpec {
                    host: HostSelector::Path("dirs.proj".to_owned()),
                    id: RegionId::new(id),
                    body: "<Project Include=\"src/demo\" />\n".to_owned(),
                    syntax: CommentSyntax::Xml,
                }))
                .build()
                .unwrap_err();

            assert_eq!(
                error.to_string(),
                format!(
                    "invalid catalog for 'anvil':\n  - region '{id}' cannot use XML comments because its id contains '--', CR, LF, or a character XML 1.0 forbids"
                )
            );
        }
    }

    #[test]
    fn survivor_non_xml_region_ids_may_contain_xml_comment_delimiters() {
        for syntax in [CommentSyntax::Hash, CommentSyntax::SlashSlash] {
            let catalog = Catalog::builder(CliMeta::new("anvil"))
                .with_artifact(Artifact::region(RegionSpec {
                    host: HostSelector::Path("host.txt".to_owned()),
                    id: RegionId::new("not--xml"),
                    body: "managed\n".to_owned(),
                    syntax,
                }))
                .build();
            assert!(catalog.is_ok(), "{catalog:?}");
        }
    }

    #[test]
    fn canonical_repr_distinguishes_every_host_gate_and_syntax() {
        let none = canonical_repr(&Artifact::owned_file("x.txt", "body"), None);
        assert!(none.contains("gate=none"));

        for (host, tag) in [
            (crate::catalog::HostSelector::EachMemberManifest, "each_member_manifest"),
            (crate::catalog::HostSelector::WorkspaceCargoToml, "workspace_cargo_toml"),
            (crate::catalog::HostSelector::SingleCrateCargoToml, "single_crate_cargo_toml"),
        ] {
            let artifact = Artifact::region(crate::catalog::RegionSpec {
                host,
                id: crate::catalog::RegionId::new("test"),
                body: "body".to_owned(),
                syntax: crate::region::CommentSyntax::Hash,
            });
            let repr = canonical_repr(&artifact, None);
            assert!(repr.contains(tag), "{repr}");
            assert!(repr.contains("hash"), "{repr}");
        }
    }

    #[test]
    fn builder_sets_about_and_version_exactly() {
        let catalog = Catalog::builder(CliMeta::new("tool"))
            .about("specific help")
            .version("1.2.3")
            .build()
            .unwrap();
        assert_eq!(catalog.cli().about, "specific help");
        assert_eq!(catalog.cli().version, "1.2.3");
    }
}
