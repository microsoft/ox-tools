// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_metadata::{CargoOpt, Dependency, DependencyKind, Metadata, MetadataCommand, Node, Package, PackageId};
use clap::{Parser, ValueEnum};
use ohno::bail;
use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};

use super::Host;
use super::common::{Common, CommonArgs};
use crate::facts::CrateRef;
use crate::{HashMap, HashSet, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, ValueEnum, Deserialize, Serialize, Display, EnumString)]
#[value(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum DependencyType {
    /// Regular production dependencies
    Standard,

    /// Development-only dependencies
    Dev,

    /// Build-only dependencies
    Build,
}

impl DependencyType {
    const ALL: [Self; 3] = [Self::Standard, Self::Dev, Self::Build];
}

const INCLUDE_DEPENDENCY_SUGGESTIONS: bool = false;

#[derive(Parser, Debug)]
pub struct DepsArgs {
    /// Comma-separated list of dependency types to appraise
    #[arg(
        long = "dependency-types",
        value_delimiter = ',',
        value_name = "TYPES",
        default_value = "standard,dev,build"
    )]
    pub dependency_types: Option<Vec<DependencyType>>,

    /// Space or comma separated list of features to activate
    #[arg(short = 'F', long, value_name = "FEATURES", help_heading = "Feature Selection")]
    pub features: Vec<String>,

    /// Activate all available features
    #[arg(long, help_heading = "Feature Selection")]
    pub all_features: bool,

    /// Do not activate the `default` feature
    #[arg(long, help_heading = "Feature Selection")]
    pub no_default_features: bool,

    /// Process only the specified package
    #[arg(short = 'p', long, value_name = "SPEC", help_heading = "Package Selection")]
    pub package: Vec<String>,

    /// Process all packages in the workspace
    #[arg(long, help_heading = "Package Selection")]
    pub workspace: bool,

    #[command(flatten)]
    pub common: CommonArgs,
}

pub async fn process_dependencies<H: Host>(host: &mut H, args: &DepsArgs) -> Result<()> {
    let (mut common, metadata) = Common::new_with_metadata(host, &args.common, |metadata_cmd| {
        configure_metadata_features(metadata_cmd, args);
    })?;
    let all_packages: HashMap<_, _> = metadata.packages.iter().map(|p| (&p.id, p)).collect();
    let resolve_index: HashMap<&PackageId, &Node> = metadata
        .resolve
        .as_ref()
        .map_or_else(HashMap::default, |r| r.nodes.iter().map(|n| (&n.id, n)).collect());

    for pkg_name in &args.package {
        let found = metadata
            .workspace_members
            .iter()
            .filter_map(|id| all_packages.get(id).map(|p| &p.name))
            .any(|name| name == pkg_name);
        if !found {
            bail!("package '{pkg_name}' not found in workspace");
        }
    }

    let target_packages = selected_packages(&metadata, args, &all_packages);
    process_packages(args, &mut common, &all_packages, &resolve_index, target_packages.into_iter()).await
}

fn configure_metadata_features(metadata_cmd: &mut MetadataCommand, args: &DepsArgs) {
    if args.all_features {
        _ = metadata_cmd.features(CargoOpt::AllFeatures);
        return;
    }
    if args.no_default_features {
        _ = metadata_cmd.features(CargoOpt::NoDefaultFeatures);
    }
    _ = metadata_cmd.features(CargoOpt::SomeFeatures(args.features.clone()));
}

fn dependency_type_selected(selected: Option<&Vec<DependencyType>>, dependency_type: DependencyType) -> bool {
    selected.is_none_or(|types| types.is_empty() || types.contains(&dependency_type))
}

fn selected_packages<'a>(metadata: &'a Metadata, args: &DepsArgs, all_packages: &HashMap<&'a PackageId, &'a Package>) -> Vec<&'a Package> {
    if !args.package.is_empty() {
        metadata
            .workspace_members
            .iter()
            .filter_map(|id| all_packages.get(id).copied())
            .filter(|package| args.package.contains(&package.name))
            .collect()
    } else if args.workspace {
        metadata
            .workspace_members
            .iter()
            .filter_map(|id| all_packages.get(id).copied())
            .collect()
    } else if let Some(root) = metadata.root_package() {
        vec![root]
    } else {
        metadata
            .workspace_members
            .iter()
            .filter_map(|id| all_packages.get(id).copied())
            .collect()
    }
}

async fn process_packages<'a, H: Host>(
    args: &DepsArgs,
    common: &mut Common<'_, H>,
    all_packages: &HashMap<&'a PackageId, &'a Package>,
    resolve_index: &HashMap<&'a PackageId, &'a Node>,
    target_packages: impl Iterator<Item = &'a Package>,
) -> Result<()> {
    // Collect all (CrateId, dependency_type) pairs, preserving duplicates
    let mut crate_dep_pairs: Vec<(CrateRef, DependencyType)> = Vec::new();

    let active_dep_types: Vec<_> = DependencyType::ALL
        .into_iter()
        .filter(|dependency_type| dependency_type_selected(args.dependency_types.as_ref(), *dependency_type))
        .collect();

    for package in target_packages {
        for &dep_type in &active_dep_types {
            crate_dep_pairs.extend(build_transitive_deps(all_packages, resolve_index, &package.id, dep_type));
        }
    }

    // Fetch facts for each crate (no suggestions for deps command)
    let crate_refs: Vec<CrateRef> = crate_dep_pairs.into_iter().map(|(crate_ref, _)| crate_ref).collect();
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Collector::collect returns Ok on every path and records provider errors per crate; process_crates preserves that always-Ok outer result")]
    let facts = common.process_crates(&crate_refs, INCLUDE_DEPENDENCY_SUGGESTIONS).await?;

    common.report(facts)
}

/// Expand a set of features transitively using the package's feature declarations.
///
/// For each enabled feature, follows feature-to-feature activations (entries without
/// `:` or `/` separators) to compute the full set of active features.
fn expand_features(pkg: &Package, initial_features: &HashSet<String>) -> HashSet<String> {
    let mut expanded = initial_features.clone();
    let mut queue: Vec<String> = initial_features.iter().cloned().collect();

    while let Some(feature) = queue.pop() {
        if let Some(activations) = pkg.features.get(&feature) {
            for activation in activations {
                if activation.contains(':') || activation.contains('/') {
                    continue;
                }
                if expanded.insert(activation.clone()) {
                    queue.push(activation.clone());
                }
            }
        }
    }

    expanded
}

/// Find the dependency declaration in a package that matches the given library name and kind.
///
/// Falls back to matching any kind if no exact kind match is found.
fn find_dep_declaration<'a>(pkg: &'a Package, dep_lib_name: &str, kind: DependencyKind) -> Option<&'a Dependency> {
    pkg.dependencies
        .iter()
        .find(|d| d.rename.as_deref().unwrap_or(&d.name) == dep_lib_name && d.kind == kind)
        .or_else(|| {
            pkg.dependencies
                .iter()
                .find(|d| d.rename.as_deref().unwrap_or(&d.name) == dep_lib_name)
        })
}

/// Check whether an optional dependency is activated by the given set of expanded features.
fn is_optional_dep_active(expanded_features: &HashSet<String>, pkg: &Package, dep_lib_name: &str) -> bool {
    // Implicit feature: the dep name itself appears as an enabled feature
    if expanded_features.contains(dep_lib_name) {
        return true;
    }

    let slash_prefix = format!("{dep_lib_name}/");

    for feature_name in expanded_features {
        if let Some(activations) = pkg.features.get(feature_name) {
            for activation in activations {
                // `dep:name` syntax (edition 2021+)
                if activation.strip_prefix("dep:") == Some(dep_lib_name) {
                    return true;
                }
                // dep_name/feature syntax activates the optional dep (but dep_name?/feature does not)
                if activation.starts_with(slash_prefix.as_str()) {
                    return true;
                }
                // Pre-2021: listing an optional dep name directly in a feature activates it
                if activation == dep_lib_name {
                    return true;
                }
            }
        }
    }

    false
}

/// Compute the features to activate on a dependency based on the parent's declaration and features.
fn compute_dep_features(parent_pkg: &Package, dep_decl: &Dependency, parent_expanded_features: &HashSet<String>) -> HashSet<String> {
    let mut features = HashSet::default();

    if dep_decl.uses_default_features {
        _ = features.insert("default".to_string());
    }

    for f in &dep_decl.features {
        _ = features.insert(f.clone());
    }

    // Propagate features from parent feature declarations (dep/feature and dep?/feature syntax)
    let dep_lib_name = dep_decl.rename.as_deref().unwrap_or(&dep_decl.name);
    let prefix = format!("{dep_lib_name}/");
    let weak_prefix = format!("{dep_lib_name}?/");

    for feature_name in parent_expanded_features {
        if let Some(activations) = parent_pkg.features.get(feature_name) {
            for activation in activations {
                if let Some(dep_feature) = activation.strip_prefix(prefix.as_str()) {
                    _ = features.insert(dep_feature.to_string());
                } else if let Some(dep_feature) = activation.strip_prefix(weak_prefix.as_str()) {
                    _ = features.insert(dep_feature.to_string());
                }
            }
        }
    }

    features
}

/// Build the transitive closure of dependencies starting from a target package.
///
/// Uses the resolved dependency graph from `cargo metadata` to walk exact `PackageId`s,
/// avoiding ambiguity when multiple versions of the same crate exist (e.g., syn 1.x and 2.x).
///
/// Feature-aware: only follows optional dependencies whose activating features are enabled,
/// and propagates the correct feature set to each dependency based on the parent's declaration
/// rather than the unified `Node.features` from cargo metadata. This avoids false positives
/// caused by workspace feature unification.
///
/// Dev/build dependencies only apply at the first hop; their transitive deps are Normal.
fn build_transitive_deps<'a>(
    all_packages: &HashMap<&'a PackageId, &'a Package>,
    resolve_index: &HashMap<&'a PackageId, &'a Node>,
    target_package_id: &PackageId,
    dependency_type: DependencyType,
) -> HashSet<(CrateRef, DependencyType)> {
    let initial_kind = match dependency_type {
        DependencyType::Standard => DependencyKind::Normal,
        DependencyType::Dev => DependencyKind::Development,
        DependencyType::Build => DependencyKind::Build,
    };

    let mut result = HashSet::default();
    let mut visited_features: HashMap<&PackageId, HashSet<String>> = HashMap::default();
    let mut queue: Vec<(&PackageId, HashSet<String>)> = Vec::new();

    // Seed the queue with the target package's direct deps of the requested kind
    if let Some(target_pkg) = all_packages.get(target_package_id)
        && let Some(node) = resolve_index.get(target_package_id)
    {
        let root_features: HashSet<String> = node.features.iter().map(ToString::to_string).collect();
        let expanded_root = expand_features(target_pkg, &root_features);

        for node_dep in &node.deps {
            if node_dep.dep_kinds.iter().any(|dk| dk.kind == initial_kind) {
                if let Some(dep_decl) = find_dep_declaration(target_pkg, &node_dep.name, initial_kind) {
                    if dep_decl.optional && !is_optional_dep_active(&expanded_root, target_pkg, &node_dep.name) {
                        continue;
                    }
                    let features = compute_dep_features(target_pkg, dep_decl, &expanded_root);
                    queue.push((&node_dep.pkg, features));
                } else {
                    queue.push((&node_dep.pkg, HashSet::default()));
                }
            }
        }
    }

    while let Some((pkg_id, activated_features)) = queue.pop() {
        #[cfg(test)]
        tests::record_transitive_visit(pkg_id);
        // Only re-process if we have new features to consider
        let was_seen = visited_features.contains_key(pkg_id);
        let entry = visited_features.entry(pkg_id).or_default();
        let prev_len = entry.len();
        entry.extend(activated_features);
        if was_seen && entry.len() == prev_len {
            continue;
        }
        let all_features = entry.clone();

        if let Some(pkg) = all_packages.get(pkg_id) {
            if pkg.source.as_ref().is_some_and(cargo_metadata::Source::is_crates_io) {
                _ = result.insert((CrateRef::new(&pkg.name, Some(pkg.version.clone())), dependency_type));
            }

            let expanded = expand_features(pkg, &all_features);

            // Follow Normal edges for transitive deps, filtered by feature activation
            if let Some(node) = resolve_index.get(pkg_id) {
                for node_dep in &node.deps {
                    if node_dep.dep_kinds.iter().any(|dk| dk.kind == DependencyKind::Normal) {
                        if let Some(dep_decl) = find_dep_declaration(pkg, &node_dep.name, DependencyKind::Normal) {
                            if dep_decl.optional && !is_optional_dep_active(&expanded, pkg, &node_dep.name) {
                                continue;
                            }
                            let dep_features = compute_dep_features(pkg, dep_decl, &expanded);
                            queue.push((&node_dep.pkg, dep_features));
                        } else {
                            queue.push((&node_dep.pkg, HashSet::default()));
                        }
                    }
                }
            }
        }
    }

    result
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::iter::once;

    use camino::Utf8PathBuf;
    use semver::Version;

    use super::*;
    use crate::commands::host::TestHost;

    struct TransitiveVisits {
        remaining: usize,
        ids: Vec<PackageId>,
    }

    thread_local! {
        static TRANSITIVE_VISITS: std::cell::RefCell<Option<TransitiveVisits>> = const { std::cell::RefCell::new(None) };
    }

    fn transitive_visit_budget(remaining: usize) -> impl Drop {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                TRANSITIVE_VISITS.with_borrow_mut(|visits| *visits = None);
            }
        }
        TRANSITIVE_VISITS.with_borrow_mut(|visits| {
            assert!(visits.is_none());
            *visits = Some(TransitiveVisits {
                remaining,
                ids: Vec::new(),
            });
        });
        Restore
    }

    pub(super) fn record_transitive_visit(id: &PackageId) {
        TRANSITIVE_VISITS.with_borrow_mut(|visits| {
            if let Some(visits) = visits {
                assert!(visits.remaining > 0, "a stabilized dependency cycle must not enqueue another visit");
                visits.remaining -= 1;
                visits.ids.push(id.clone());
            }
        });
    }

    #[test]
    fn survivor_dependency_cycle_stops_after_its_first_stabilized_visit() {
        let _budget = transitive_visit_budget(3);
        let root = package("root", &plain_dep("first"), "{}");
        let first = package("first", &plain_dep("second"), "{}");
        let second = package("second", &plain_dep("first"), "{}");
        let packages = [&root, &first, &second];
        let all_packages = packages.iter().map(|package| (&package.id, *package)).collect();
        let root_node = node("root", &["first"]);
        let first_node = node("first", &["second"]);
        let second_node = node("second", &["first"]);
        let nodes = [&root_node, &first_node, &second_node];
        let index = nodes.iter().map(|node| (&node.id, *node)).collect();
        let dependencies = build_transitive_deps(&all_packages, &index, &root.id, DependencyType::Standard);
        let mut names: Vec<_> = dependencies.iter().map(|(reference, _)| reference.name()).collect();
        names.sort_unstable();
        assert_eq!(names, ["first", "second"]);
        TRANSITIVE_VISITS.with_borrow(|visits| {
            let visits = visits.as_ref().unwrap();
            assert_eq!(visits.remaining, 0);
            assert_eq!(visits.ids, [first.id.clone(), second.id.clone(), first.id.clone()]);
        });
    }

    #[test]
    fn build_transitive_deps_does_not_expand_a_stable_diamond_twice() {
        let _budget = transitive_visit_budget(5);
        let root = package("root", &format!("{},{}", plain_dep("left"), plain_dep("right")), "{}");
        let left = package("left", &plain_dep("shared"), "{}");
        let right = package("right", &plain_dep("shared"), "{}");
        let shared = package("shared", &plain_dep("leaf"), "{}");
        let leaf = package("leaf", "", "{}");
        let packages = [&root, &left, &right, &shared, &leaf];
        let all_packages = packages.iter().map(|package| (&package.id, *package)).collect();
        let nodes = [
            node("root", &["left", "right"]),
            node("left", &["shared"]),
            node("right", &["shared"]),
            node("shared", &["leaf"]),
            node("leaf", &[]),
        ];
        let index = nodes.iter().map(|node| (&node.id, node)).collect();
        let dependencies = build_transitive_deps(&all_packages, &index, &root.id, DependencyType::Standard);
        let mut names: Vec<_> = dependencies.iter().map(|(reference, _)| reference.name()).collect();
        names.sort_unstable();
        assert_eq!(names, ["leaf", "left", "right", "shared"]);
        TRANSITIVE_VISITS.with_borrow(|visits| {
            let visits = visits.as_ref().unwrap();
            assert_eq!(visits.remaining, 0);
            assert_eq!(
                visits.ids,
                [
                    right.id.clone(),
                    shared.id.clone(),
                    leaf.id.clone(),
                    left.id.clone(),
                    shared.id.clone()
                ]
            );
        });
    }

    #[test]
    fn dependency_traversal_sends_only_crates_io_packages_to_evaluation() {
        let mut root = package("root", &plain_dep("private"), "{}");
        let mut private = package("private", &plain_dep("public"), "{}");
        let public = package("public", "", "{}");
        root.source = None;
        private.source = None;
        let packages = [&root, &private, &public];
        let all_packages = packages.iter().map(|package| (&package.id, *package)).collect();
        let nodes = [node("root", &["private"]), node("private", &["public"]), node("public", &[])];
        let index = nodes.iter().map(|node| (&node.id, node)).collect();

        let dependencies = build_transitive_deps(&all_packages, &index, &root.id, DependencyType::Standard);
        let names: Vec<_> = dependencies.iter().map(|(reference, _)| reference.name()).collect();

        assert_eq!(names, ["public"]);
    }

    fn make_package(json: &str) -> Package {
        serde_json::from_str(json).expect("valid Package JSON")
    }

    fn make_dep(json: &str) -> Dependency {
        serde_json::from_str(json).expect("valid Dependency JSON")
    }

    fn metadata_with_root(root: Option<&str>) -> Metadata {
        let root = root.map_or_else(|| "null".to_owned(), |name| format!(r#""{name} 1.0.0 (path+file:///{name})""#));
        serde_json::from_str(&format!(
            r#"{{
                "packages": [
                    {{
                        "name": "root", "version": "1.0.0",
                        "id": "root 1.0.0 (path+file:///root)", "source": null,
                        "dependencies": [], "targets": [], "features": {{}},
                        "manifest_path": "/root/Cargo.toml", "categories": [], "keywords": [],
                        "edition": "2021", "metadata": null
                    }},
                    {{
                        "name": "other", "version": "1.0.0",
                        "id": "other 1.0.0 (path+file:///other)", "source": null,
                        "dependencies": [], "targets": [], "features": {{}},
                        "manifest_path": "/other/Cargo.toml", "categories": [], "keywords": [],
                        "edition": "2021", "metadata": null
                    }}
                ],
                "workspace_members": [
                    "root 1.0.0 (path+file:///root)",
                    "other 1.0.0 (path+file:///other)"
                ],
                "workspace_default_members": [
                    "root 1.0.0 (path+file:///root)",
                    "other 1.0.0 (path+file:///other)"
                ],
                "resolve": {{ "nodes": [], "root": {root} }},
                "workspace_root": "/",
                "target_directory": "/target",
                "version": 1,
                "metadata": null
            }}"#
        ))
        .expect("valid Metadata JSON")
    }

    const MINIMAL_PKG: &str = r#"{
        "name": "test-pkg",
        "version": "0.1.0",
        "id": "test-pkg 0.1.0 (path+file:///test)",
        "source": null,
        "dependencies": [],
        "targets": [],
        "features": {},
        "manifest_path": "/test/Cargo.toml",
        "categories": [],
        "keywords": [],
        "edition": "2021",
        "metadata": null
    }"#;

    #[test]
    fn expand_features_empty() {
        let pkg = make_package(MINIMAL_PKG);
        let result = expand_features(&pkg, &HashSet::default());
        assert!(result.is_empty());
    }

    #[test]
    fn expand_features_transitive() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [], "targets": [],
            "features": {
                "default": ["a"],
                "a": ["b"],
                "b": []
            },
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        let initial: HashSet<String> = once("default".to_string()).collect();
        let expanded = expand_features(&pkg, &initial);
        assert!(expanded.contains("default"));
        assert!(expanded.contains("a"));
        assert!(expanded.contains("b"));
    }

    #[test]
    fn expand_features_skips_dep_syntax() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [], "targets": [],
            "features": {
                "extra": ["dep:serde", "itoa/serde", "b"],
                "b": []
            },
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        let initial: HashSet<String> = once("extra".to_string()).collect();
        let expanded = expand_features(&pkg, &initial);
        assert!(expanded.contains("extra"));
        assert!(expanded.contains("b"));
        // `dep:serde` and itoa/serde are dependency syntax, not features
        assert!(!expanded.contains("dep:serde"));
        assert!(!expanded.contains("itoa/serde"));
        assert_eq!(expanded.len(), 2);
    }

    #[test]
    fn find_dep_declaration_by_name_and_kind() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [
                {"name": "serde", "req": "^1", "kind": null, "optional": true, "uses_default_features": true, "features": [], "target": null, "rename": null},
                {"name": "serde", "req": "^1", "kind": "dev", "optional": false, "uses_default_features": true, "features": ["derive"], "target": null, "rename": null}
            ],
            "targets": [], "features": {},
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        let normal = find_dep_declaration(&pkg, "serde", DependencyKind::Normal);
        assert!(normal.is_some());
        assert!(normal.unwrap().optional);

        let dev = find_dep_declaration(&pkg, "serde", DependencyKind::Development);
        assert!(dev.is_some());
        assert!(!dev.unwrap().optional);
    }

    #[test]
    fn find_dep_declaration_with_rename() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [
                {"name": "serde", "req": "^1", "kind": null, "optional": false, "uses_default_features": true, "features": [], "target": null, "rename": "my_serde"}
            ],
            "targets": [], "features": {},
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        // Match by renamed name
        let found = find_dep_declaration(&pkg, "my_serde", DependencyKind::Normal);
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "serde");

        // Original name should NOT match
        let not_found = find_dep_declaration(&pkg, "serde", DependencyKind::Normal);
        assert!(not_found.is_none());
    }

    #[test]
    fn is_optional_dep_active_dep_colon_syntax() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [], "targets": [],
            "features": {
                "extra": ["dep:once_cell"]
            },
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        let features: HashSet<String> = once("extra".to_string()).collect();
        assert!(is_optional_dep_active(&features, &pkg, "once_cell"));
        assert!(!is_optional_dep_active(&features, &pkg, "serde"));
    }

    #[test]
    fn is_optional_dep_active_implicit_feature() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [], "targets": [],
            "features": {},
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        // Pre-2021 style: feature name matches dep name
        let features: HashSet<String> = once("serde".to_string()).collect();
        assert!(is_optional_dep_active(&features, &pkg, "serde"));
        assert!(!is_optional_dep_active(&features, &pkg, "other"));
    }

    #[test]
    fn is_optional_dep_active_not_active() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [], "targets": [],
            "features": {
                "extra": ["dep:once_cell"]
            },
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        // Without the "extra" feature, once_cell should NOT be active
        let empty: HashSet<String> = HashSet::default();
        assert!(!is_optional_dep_active(&empty, &pkg, "once_cell"));
    }

    #[test]
    fn is_optional_dep_active_slash_syntax() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [], "targets": [],
            "features": {
                "extra": ["itoa/serde"],
                "weak": ["itoa?/serde"]
            },
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        // dep/feature syntax activates the optional dep
        let features: HashSet<String> = once("extra".to_string()).collect();
        assert!(is_optional_dep_active(&features, &pkg, "itoa"));

        // dep?/feature (weak) syntax does NOT activate the optional dep
        let weak_features: HashSet<String> = once("weak".to_string()).collect();
        assert!(!is_optional_dep_active(&weak_features, &pkg, "itoa"));
    }

    #[test]
    fn compute_dep_features_basic() {
        let pkg = make_package(MINIMAL_PKG);
        let dep = make_dep(
            r#"{
            "name": "serde", "req": "^1", "kind": null,
            "optional": false, "uses_default_features": true,
            "features": ["derive"], "target": null, "rename": null
        }"#,
        );

        let parent_features = HashSet::default();
        let features = compute_dep_features(&pkg, &dep, &parent_features);
        assert!(features.contains("default"));
        assert!(features.contains("derive"));
        assert_eq!(features.len(), 2);
    }

    #[test]
    fn compute_dep_features_no_default() {
        let pkg = make_package(MINIMAL_PKG);
        let dep = make_dep(
            r#"{
            "name": "serde", "req": "^1", "kind": null,
            "optional": false, "uses_default_features": false,
            "features": ["derive"], "target": null, "rename": null
        }"#,
        );

        let parent_features = HashSet::default();
        let features = compute_dep_features(&pkg, &dep, &parent_features);
        assert!(!features.contains("default"));
        assert!(features.contains("derive"));
        assert_eq!(features.len(), 1);
    }

    #[test]
    fn compute_dep_features_propagates_from_parent() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [], "targets": [],
            "features": {
                "serde": ["dep:serde", "itoa/serde"],
                "extra": ["itoa?/extra_feature"]
            },
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );
        let dep = make_dep(
            r#"{
            "name": "itoa", "req": "^1", "kind": null,
            "optional": false, "uses_default_features": false,
            "features": [], "target": null, "rename": null
        }"#,
        );

        let parent_features: HashSet<String> = ["serde".to_string(), "extra".to_string()].into_iter().collect();
        let features = compute_dep_features(&pkg, &dep, &parent_features);
        // itoa/serde from "serde" feature, itoa?/extra_feature from "extra" feature
        assert!(features.contains("serde"));
        assert!(features.contains("extra_feature"));
    }

    #[test]
    fn is_optional_dep_active_bare_dep_name_in_feature() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [], "targets": [],
            "features": {
                "extra": ["serde"]
            },
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        // Pre-2021 style: a feature that lists the optional dependency's bare name activates it.
        let features: HashSet<String> = once("extra".to_string()).collect();
        assert!(is_optional_dep_active(&features, &pkg, "serde"));
    }

    #[test]
    fn is_optional_dep_active_ignores_unrelated_bare_feature_activations() {
        let pkg = make_package(
            r#"{
            "name": "test-pkg", "version": "0.1.0",
            "id": "test-pkg 0.1.0 (path+file:///test)", "source": null,
            "dependencies": [], "targets": [],
            "features": {
                "extra": ["other"]
            },
            "manifest_path": "/test/Cargo.toml", "categories": [], "keywords": [],
            "edition": "2021", "metadata": null
        }"#,
        );

        let features: HashSet<String> = once("extra".to_string()).collect();
        assert!(!is_optional_dep_active(&features, &pkg, "serde"));
    }

    fn make_node(json: &str) -> Node {
        serde_json::from_str(json).expect("valid Node JSON")
    }

    /// Builds a package with the given name, dependency declarations and features.
    fn package(name: &str, dependencies: &str, features: &str) -> Package {
        make_package(&format!(
            r#"{{
                "name": "{name}", "version": "1.0.0",
                "id": "{name} 1.0.0 (path+file:///{name})", "source": "registry+https://github.com/rust-lang/crates.io-index",
                "dependencies": [{dependencies}], "targets": [],
                "features": {features},
                "manifest_path": "/{name}/Cargo.toml", "categories": [], "keywords": [],
                "edition": "2021", "metadata": null
            }}"#
        ))
    }

    /// A normal, non-optional dependency declaration on `name`, with no features.
    fn plain_dep(name: &str) -> String {
        format!(
            r#"{{"name": "{name}", "req": "^1", "kind": null, "optional": false,
                 "uses_default_features": false, "features": [], "target": null, "rename": null}}"#
        )
    }

    /// A resolve node for `name` whose dependency edges of the given kind point at `deps`.
    fn node_of_kind(name: &str, deps: &[&str], kind: &str) -> Node {
        let edges = deps
            .iter()
            .map(|dep| {
                format!(
                    r#"{{"name": "{dep}", "pkg": "{dep} 1.0.0 (path+file:///{dep})",
                         "dep_kinds": [{{"kind": {kind}, "target": null}}]}}"#
                )
            })
            .collect::<Vec<_>>()
            .join(",");

        make_node(&format!(
            r#"{{
                "id": "{name} 1.0.0 (path+file:///{name})",
                "dependencies": [],
                "deps": [{edges}],
                "features": []
            }}"#
        ))
    }

    /// A resolve node for `name` whose normal dependency edges point at `deps`.
    fn node(name: &str, deps: &[&str]) -> Node {
        node_of_kind(name, deps, "null")
    }

    #[test]
    fn dependency_command_policies_are_explicit() {
        assert_eq!(
            DependencyType::ALL,
            [DependencyType::Standard, DependencyType::Dev, DependencyType::Build]
        );
        const { assert!(!INCLUDE_DEPENDENCY_SUGGESTIONS) };

        let rooted = metadata_with_root(Some("root"));
        let rooted_packages = rooted.packages.iter().map(|package| (&package.id, package)).collect();
        let selected = |args: &[&str]| {
            selected_packages(&rooted, &DepsArgs::parse_from(args), &rooted_packages)
                .into_iter()
                .map(|package| package.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(selected(&["deps"]), ["root"]);
        assert_eq!(selected(&["deps", "--workspace"]), ["root", "other"]);
        assert_eq!(selected(&["deps", "--workspace", "--package", "other"]), ["other"]);

        let virtual_workspace = metadata_with_root(None);
        let virtual_packages = virtual_workspace.packages.iter().map(|package| (&package.id, package)).collect();
        let selected = selected_packages(&virtual_workspace, &DepsArgs::parse_from(["deps"]), &virtual_packages)
            .into_iter()
            .map(|package| package.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(selected, ["root", "other"]);
    }

    #[test]
    fn all_features_is_applied_to_the_metadata_command() {
        let args = DepsArgs::parse_from(["deps", "--all-features"]);
        let mut metadata_cmd = MetadataCommand::new();
        configure_metadata_features(&mut metadata_cmd, &args);
        assert!(
            format!("{metadata_cmd:?}").contains("all_features: true"),
            "all-features was not applied: {metadata_cmd:?}"
        );
    }

    #[test]
    fn explicit_features_and_dependency_type_filters_are_applied() {
        let args = DepsArgs::parse_from(["deps", "--features", "one,two"]);
        let mut metadata_cmd = MetadataCommand::new();
        configure_metadata_features(&mut metadata_cmd, &args);
        let debug = format!("{metadata_cmd:?}");
        assert!(debug.contains("one"), "{debug}");
        assert!(debug.contains("two"), "{debug}");

        assert!(dependency_type_selected(None, DependencyType::Standard));
        assert!(dependency_type_selected(Some(&Vec::new()), DependencyType::Standard));
        assert!(dependency_type_selected(
            Some(&vec![DependencyType::Standard]),
            DependencyType::Standard
        ));
        assert!(!dependency_type_selected(
            Some(&vec![DependencyType::Dev]),
            DependencyType::Standard
        ));

        let args = DepsArgs::parse_from(["deps"]);
        let mut metadata_cmd = MetadataCommand::new();
        configure_metadata_features(&mut metadata_cmd, &args);
        let debug = format!("{metadata_cmd:?}");
        assert!(
            !debug.contains("features: Some"),
            "empty --features must not configure features: {debug}"
        );
    }

    #[tokio::test]
    #[gamma::resource("cargo-aprz-cargo-subprocess")]
    #[cfg_attr(miri, ignore = "cargo metadata process execution is unsupported under Miri")]
    async fn common_initialization_errors_are_returned() {
        let mut args = DepsArgs::parse_from(["deps"]);
        args.common.manifest_path = Utf8PathBuf::from("missing-manifest-for-deps-test.toml");
        let error = process_dependencies(&mut TestHost::new(), &args)
            .await
            .expect_err("a missing manifest must be reported");
        assert!(error.to_string().contains("retrieving workspace metadata"));
    }

    #[test]
    fn build_transitive_deps_walks_every_edge_case() {
        // The graph deliberately contains one instance of every awkward edge:
        // spellotron:ignore-start optoff toptoff tghost
        //   root -> optoff   inactive optional dependency, skipped
        //   root -> kept     ordinary dependency, reached twice with the same features
        //   root -> other    ordinary dependency that also depends on `kept`
        //   root -> lonely   a package with no entry in the resolve graph
        //   root -> ghost    a resolve edge with no matching declaration, and no package either
        //   kept -> toptoff  inactive optional dependency of a transitive package
        //   kept -> tghost   transitive resolve edge with no matching declaration
        // spellotron:ignore-end
        let root = package(
            "root",
            &format!(
                r#"{{"name": "optoff", "req": "^1", "kind": null, "optional": true,
                     "uses_default_features": false, "features": [], "target": null, "rename": null}},{},{},{}"#,
                plain_dep("kept"),
                plain_dep("other"),
                plain_dep("lonely")
            ),
            "{}",
        );
        let kept = package(
            "kept",
            r#"{"name": "toptoff", "req": "^1", "kind": null, "optional": true,
                "uses_default_features": false, "features": [], "target": null, "rename": null}"#,
            "{}",
        );
        let other = package("other", &plain_dep("kept"), "{}");
        let lonely = package("lonely", "", "{}");
        let tghost = package("tghost", "", "{}");
        let devonly = package("devonly", "", "{}");
        let optoff = package("optoff", "", "{}");
        let toptoff = package("toptoff", "", "{}");

        let packages = [&root, &kept, &other, &lonely, &tghost, &devonly, &optoff, &toptoff];
        let all_packages: HashMap<&PackageId, &Package> = packages.iter().map(|p| (&p.id, *p)).collect();

        let root_node = node("root", &["optoff", "kept", "other", "lonely", "ghost"]);
        let mut kept_node = node("kept", &["toptoff", "tghost"]);
        // A dev-only edge: transitive walking follows normal edges only, so this is ignored.
        kept_node.deps.append(&mut node_of_kind("kept", &["devonly"], r#""dev""#).deps);
        let other_node = node("other", &["kept"]);
        let nodes = [&root_node, &kept_node, &other_node];
        let resolve_index: HashMap<&PackageId, &Node> = nodes.iter().map(|n| (&n.id, *n)).collect();

        let result = build_transitive_deps(&all_packages, &resolve_index, &root.id, DependencyType::Standard);

        let mut names: Vec<_> = result.iter().map(|(r, _)| r.name().to_string()).collect();
        names.sort();

        // `optoff` and `toptoff` are inactive optional dependencies, `devonly` is not a normal
        // transitive edge, and `ghost` has no package.
        assert_eq!(names, vec!["kept", "lonely", "other", "tghost"]);
        assert!(result.iter().all(|(_, kind)| *kind == DependencyType::Standard));
    }

    #[test]
    fn build_transitive_deps_returns_nothing_for_an_unknown_target() {
        let root = package("root", "", "{}");
        let all_packages: HashMap<&PackageId, &Package> = HashMap::default();
        let resolve_index: HashMap<&PackageId, &Node> = HashMap::default();

        let result = build_transitive_deps(&all_packages, &resolve_index, &root.id, DependencyType::Standard);

        assert!(result.is_empty(), "a target that is not in the metadata has no dependencies");
    }

    #[test]
    fn transitive_dependency_cycles_terminate_after_features_stabilize() {
        let _budget = transitive_visit_budget(3);
        let root = package("root", &plain_dep("first"), "{}");
        let first = package("first", &plain_dep("second"), "{}");
        let second = package("second", &plain_dep("first"), "{}");
        let packages = [&root, &first, &second];
        let all_packages = packages.iter().map(|package| (&package.id, *package)).collect();
        let root_node = node("root", &["first"]);
        let first_node = node("first", &["second"]);
        let second_node = node("second", &["first"]);
        let nodes = [&root_node, &first_node, &second_node];
        let index = nodes.iter().map(|node| (&node.id, *node)).collect();
        let dependencies = build_transitive_deps(&all_packages, &index, &root.id, DependencyType::Standard);
        let mut names: Vec<_> = dependencies.iter().map(|(reference, _)| reference.name()).collect();
        names.sort_unstable();
        assert_eq!(names, ["first", "second"]);
    }

    #[test]
    fn a_stabilized_cycle_does_not_discard_other_pending_dependencies() {
        let _budget = transitive_visit_budget(3);
        let root = package("root", &format!("{},{}", plain_dep("pending"), plain_dep("cycle")), "{}");
        let pending = package("pending", "", "{}");
        let cycle = package("cycle", &plain_dep("cycle"), "{}");
        let packages = [&root, &pending, &cycle];
        let all_packages = packages.iter().map(|package| (&package.id, *package)).collect();
        let root_node = node("root", &["pending", "cycle"]);
        let cycle_node = node("cycle", &["cycle"]);
        let nodes = [&root_node, &cycle_node];
        let index = nodes.iter().map(|node| (&node.id, *node)).collect();

        let dependencies = build_transitive_deps(&all_packages, &index, &root.id, DependencyType::Standard);
        let mut names: Vec<_> = dependencies.iter().map(|(reference, _)| reference.name()).collect();
        names.sort_unstable();
        assert_eq!(names, ["cycle", "pending"]);
    }

    #[test]
    fn mixed_kind_transitive_edges_include_the_normal_dependency() {
        let root = package("root", &plain_dep("middle"), "{}");
        let middle = package("middle", &plain_dep("leaf"), "{}");
        let leaf = package("leaf", "", "{}");
        let packages = [&root, &middle, &leaf];
        let all_packages = packages.iter().map(|package| (&package.id, *package)).collect();
        let root_node = node("root", &["middle"]);
        let mut middle_node = node("middle", &["leaf"]);
        middle_node.deps[0]
            .dep_kinds
            .extend(node_of_kind("middle", &["leaf"], r#""dev""#).deps.remove(0).dep_kinds);
        let nodes = [&root_node, &middle_node];
        let index = nodes.iter().map(|node| (&node.id, *node)).collect();

        let dependencies = build_transitive_deps(&all_packages, &index, &root.id, DependencyType::Standard);
        let mut names: Vec<_> = dependencies.iter().map(|(reference, _)| reference.name()).collect();
        names.sort_unstable();
        assert_eq!(names, ["leaf", "middle"]);
        assert!(dependencies.iter().all(|(_, kind)| *kind == DependencyType::Standard));
    }

    #[test]
    fn build_transitive_deps_respects_the_requested_first_hop_kind() {
        let normal_dep = plain_dep("normal");
        let build_dep = r#"{"name": "buildonly", "req": "^1", "kind": "build", "optional": false,
                           "uses_default_features": false, "features": [], "target": null, "rename": null}"#;
        let dev_dep = r#"{"name": "devonly", "req": "^1", "kind": "dev", "optional": false,
                         "uses_default_features": false, "features": [], "target": null, "rename": null}"#;
        let root = package("root", &format!("{normal_dep},{build_dep},{dev_dep}"), "{}");
        let normal = package("normal", "", "{}");
        let buildonly = package("buildonly", "", "{}");
        let devonly = package("devonly", "", "{}");

        let packages = [&root, &normal, &buildonly, &devonly];
        let all_packages: HashMap<&PackageId, &Package> = packages.iter().map(|p| (&p.id, *p)).collect();

        let mut root_node = node("root", &["normal"]);
        root_node.deps.append(&mut node_of_kind("root", &["buildonly"], r#""build""#).deps);
        root_node.deps.append(&mut node_of_kind("root", &["devonly"], r#""dev""#).deps);
        let nodes = [&root_node];
        let resolve_index: HashMap<&PackageId, &Node> = nodes.iter().map(|n| (&n.id, *n)).collect();

        let standard = build_transitive_deps(&all_packages, &resolve_index, &root.id, DependencyType::Standard);
        let build = build_transitive_deps(&all_packages, &resolve_index, &root.id, DependencyType::Build);
        let dev = build_transitive_deps(&all_packages, &resolve_index, &root.id, DependencyType::Dev);

        assert_eq!(standard.iter().map(|(r, _)| r.name()).collect::<Vec<_>>(), vec!["normal"]);
        assert_eq!(build.iter().map(|(r, _)| r.name()).collect::<Vec<_>>(), vec!["buildonly"]);
        assert_eq!(dev.iter().map(|(r, _)| r.name()).collect::<Vec<_>>(), vec!["devonly"]);
        assert!(standard.iter().all(|(_, kind)| *kind == DependencyType::Standard));
        assert!(build.iter().all(|(_, kind)| *kind == DependencyType::Build));
        assert!(dev.iter().all(|(_, kind)| *kind == DependencyType::Dev));
    }

    #[test]
    fn build_transitive_deps_accepts_an_edge_with_any_matching_kind() {
        let root = package("root", &plain_dep("mixed"), "{}");
        let mixed = package("mixed", "", "{}");
        let packages = [&root, &mixed];
        let all_packages: HashMap<&PackageId, &Package> = packages.iter().map(|p| (&p.id, *p)).collect();
        let root_node = make_node(
            r#"{
                "id": "root 1.0.0 (path+file:///root)",
                "dependencies": [],
                "deps": [{
                    "name": "mixed",
                    "pkg": "mixed 1.0.0 (path+file:///mixed)",
                    "dep_kinds": [
                        {"kind": null, "target": null},
                        {"kind": "dev", "target": null}
                    ]
                }],
                "features": []
            }"#,
        );
        let resolve_index: HashMap<&PackageId, &Node> = once((&root_node.id, &root_node)).collect();
        let result = build_transitive_deps(&all_packages, &resolve_index, &root.id, DependencyType::Standard);
        assert_eq!(
            result.iter().map(|(crate_ref, _)| crate_ref.name()).collect::<Vec<_>>(),
            vec!["mixed"]
        );
    }

    #[test]
    fn build_transitive_deps_keeps_undeclared_resolve_edges_and_versions() {
        let root = package("root", "", "{}");
        let discovered = package("discovered", "", "{}");
        let packages = [&root, &discovered];
        let all_packages: HashMap<&PackageId, &Package> = packages.iter().map(|package| (&package.id, *package)).collect();
        let root_node = node("root", &["discovered"]);
        let resolve_index: HashMap<&PackageId, &Node> = once((&root_node.id, &root_node)).collect();

        let result = build_transitive_deps(&all_packages, &resolve_index, &root.id, DependencyType::Standard);
        let (crate_ref, kind) = result.iter().next().expect("the resolve-only edge is traversed");
        assert_eq!(result.len(), 1);
        assert_eq!(crate_ref.name(), "discovered");
        assert_eq!(crate_ref.version(), Some(&Version::new(1, 0, 0)));
        assert_eq!(*kind, DependencyType::Standard);
    }

    #[test]
    fn build_transitive_deps_revisits_seen_packages_when_new_features_arrive() {
        let root = package("root", &format!("{},{}", plain_dep("feature_path"), plain_dep("plain_path")), "{}");
        let plain_path = package("plain_path", &plain_dep("shared"), "{}");
        let feature_path = package(
            "feature_path",
            r#"{"name": "shared", "req": "^1", "kind": null, "optional": false,
               "uses_default_features": false, "features": ["extra"], "target": null, "rename": null}"#,
            "{}",
        );
        let shared = package(
            "shared",
            r#"{"name": "activated", "req": "^1", "kind": null, "optional": true,
               "uses_default_features": false, "features": [], "target": null, "rename": null}"#,
            r#"{"extra": ["dep:activated"]}"#,
        );
        let activated = package("activated", "", "{}");

        let packages = [&root, &plain_path, &feature_path, &shared, &activated];
        let all_packages: HashMap<&PackageId, &Package> = packages.iter().map(|p| (&p.id, *p)).collect();

        let root_node = node("root", &["feature_path", "plain_path"]);
        let plain_path_node = node("plain_path", &["shared"]);
        let feature_path_node = node("feature_path", &["shared"]);
        let shared_node = node("shared", &["activated"]);
        let nodes = [&root_node, &plain_path_node, &feature_path_node, &shared_node];
        let resolve_index: HashMap<&PackageId, &Node> = nodes.iter().map(|n| (&n.id, *n)).collect();

        let result = build_transitive_deps(&all_packages, &resolve_index, &root.id, DependencyType::Standard);
        let mut names: Vec<_> = result.iter().map(|(r, _)| r.name().to_string()).collect();
        names.sort();

        assert_eq!(names, vec!["activated", "feature_path", "plain_path", "shared"]);
    }
}
